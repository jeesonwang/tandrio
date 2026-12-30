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

use chat::rewind::CheckpointTaint;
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
                let _ = tx
                    .send(ToolOutputDelta {
                        text: text.clone(),
                        bytes: None,
                    })
                    .await;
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
        if let Some(release) = &self.request_release {
            let released = release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            self.request_started.notify_one();
            released.await;
        } else {
            self.request_started.notify_one();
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
                        origin: start.origin,
                        detached: start.detached,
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
                    let summary = format!("{label}: {termination:?}");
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
            }
        }
    });
    *bridge.shell_state().lock().expect("shell cwd") = tools::ShellState::new(cwd.clone());
    let ctx = TurnCtx {
        workspace: None,
        sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
        sampler,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat: chat.clone(),
        bridge,
        permission,
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        policy,
        events,
        max_turns: None,
        rewind: Arc::new(shell::RewindState::new(cwd.join("session.jsonl"))),
        compact: shell::CompactPolicy::new(),
        cwd,
        extensions: shell::ExtensionOps::disabled(),
        cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
        test_hooks: Default::default(),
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
        steer_note: shell::INTERJECTION_NOTE,
        resume_queue_after_cancel: false,
        changes: None,
        executor_session_id: String::new(),
        change_turn: shell::TurnCtx::idle_change_turn(),
        background_task_auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        tasks_coordinator: shell::TurnCtx::idle_tasks_coordinator(),
        inbox_drainer: None,
        turn_key: None,
        current_turn_id: shell::TurnCtx::idle_current_turn_id(),
        live_root_policy: None,
        caller_taint: None,
        event_correlation: None,
        tandrio_home: None,
        protected_skill_roots: Vec::new(),
        repo_root: None,
        auto_title_enabled: false,
        aux_model: TurnCtx::idle_aux_model(),
        effort_auto: TurnCtx::idle_effort_auto(),
        agents_md_enabled: true,
        discovery_files: None,
        role_catalog: TurnCtx::idle_role_catalog(),
        system_prompt_spec: None,
        agents_md_dirty: TurnCtx::idle_agents_md_dirty(),
        agents_md_dirty_epoch: TurnCtx::idle_agents_md_dirty_epoch(),
        request_surfaces: TurnCtx::idle_request_surfaces(),
        inherited_fork_surface: None,
        workspace_trust_source: None,
        pending_approval_guidance: TurnCtx::idle_pending_approval_guidance(),
        context_state: Default::default(),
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
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some((
                result.tool_call_id.clone(),
                result.ok.unwrap_or(false),
                result.outcome,
                result.content.clone(),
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
        tool_call("a", "read_file", r#"{"file_path":"slow"}"#),
        tool_call("b", "list_dir", r#"{"file_path":"."}"#),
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
    // One gated worker: retain a permit if it has not registered its wait yet.
    gate.notify_one();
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
async fn edit_approval_keeps_target_when_root_alias_changes() {
    for decision in [PermissionDecision::Allow, PermissionDecision::AllowSession] {
        for native in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let cwd = root.join("workspace");
            let first = root.join("first");
            let second = root.join("second");
            let alias = root.join("alias");
            std::fs::create_dir(&first).unwrap();
            std::fs::create_dir(&second).unwrap();
            std::fs::create_dir(&cwd).unwrap();
            std::os::unix::fs::symlink(&first, &alias).unwrap();
            let release = Arc::new(Notify::new());
            let mut permission = ScriptedPermission::hanging(release.clone());
            *permission.decisions.get_mut().unwrap() = [decision].into_iter().collect();
            let permission = Arc::new(permission);
            let mut policy = empty_policy();
            policy.writable_roots = vec![first.clone(), second.clone()];
            let lock = tools::FileOpLock::new();
            let files = native.then(|| {
                let workspace =
                    protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
                Arc::new(tools::NativeFileBackend::new(
                    workspace,
                    policy.clone(),
                    lock.clone(),
                )) as Arc<dyn tools::FileBackend>
            });
            let bridge =
                ToolBridge::mvp_with(files, Arc::new(tools::NativeCommandBackend::new()), lock);
            let (ctx, chat, _events) =
                turn_ctx(cwd, permission.clone(), policy, Arc::new(bridge)).await;
            let args =
                serde_json::json!({"file_path": alias.join("note"), "content":"new"}).to_string();
            let job = tokio::spawn(async move {
                run_tool_calls(
                    vec![tool_call("create", "write_file", &args)],
                    &ctx,
                    &CancellationToken::new(),
                )
                .await
            });
            timeout(
                Duration::from_secs(5),
                permission.request_started.notified(),
            )
            .await
            .unwrap();
            std::fs::remove_file(&alias).unwrap();
            std::os::unix::fs::symlink(&second, &alias).unwrap();
            release.notify_one();
            timeout(Duration::from_secs(5), job).await.unwrap().unwrap();
            assert!(
                !second.join("note").exists(),
                "approval must not move to the second entry"
            );
            assert!(!first.join("note").exists());
            let results = persisted_results(&chat).await;
            assert_eq!(results[0].2, Some(InvocationOutcome::Denied), "{results:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fast_b_finishes_while_later_permission_still_pending() {
    let dir = tempfile::tempdir().unwrap();
    // List a sibling of out.txt so edit preflight can reach permission while B runs.
    std::fs::create_dir(dir.path().join("listing")).unwrap();
    let slow_gate = Arc::new(Notify::new());
    let perm_release = Arc::new(Notify::new());
    let slow = FixtureTool::gated("read_file", "slow-body", slow_gate.clone());
    let fast_gate = Arc::new(Notify::new());
    let fast = FixtureTool::gated("list_dir", "fast-body", fast_gate.clone());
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
        tool_call("a", "read_file", r#"{"file_path":"slow"}"#),
        tool_call("b", "list_dir", r#"{"file_path":"listing"}"#),
        tool_call(
            "c",
            "write_file",
            r#"{"file_path":"out.txt","content":"x"}"#,
        ),
    ];
    let exec = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel).await });
    let mut events = Vec::new();
    timeout(Duration::from_secs(2), perm_started)
        .await
        .expect("C permission should be pending");
    let awaiting_permission = |event: &SessionEvent| {
        matches!(
            event,
            SessionEvent::ToolPhaseChanged {
                call_id,
                phase: InvocationPhase::AwaitingPermission,
            } if call_id == "c"
        )
    };
    if !events.iter().any(awaiting_permission) {
        recv_until(&mut rx, &mut events, awaiting_permission).await;
    }
    assert!(!fast.returned.load(Ordering::SeqCst));
    fast_gate.notify_one();
    recv_until(
        &mut rx,
        &mut events,
        |event| matches!(event, SessionEvent::ToolFinished { call_id, .. } if call_id == "b"),
    )
    .await;
    assert_eq!(count_finished(&events, "c"), 0, "{events:?}");
    assert_eq!(write.calls.load(Ordering::SeqCst), 0);
    perm_release.notify_one();
    slow_gate.notify_one();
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
        tool_call("a", "read_file", r#"{"file_path":"fast"}"#),
        tool_call("b", "list_dir", r#"{"file_path":"."}"#),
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
        vec![tool_call("a", "read_file", r#"{"file_path":"secret.txt"}"#)],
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
            tool_call("a", "write_file", r#"{"file_path":"a.txt","content":"x"}"#),
            tool_call("b", "bash", r#"{"command":"true"}"#),
        ],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    assert!(
        matches!(batch, ToolBatch::Stop(TurnOutcome::PermissionDenied)),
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
    let first = FixtureTool::succeeding("list_dir", "listed");
    let waiter = FixtureTool::succeeding("write_file", "wrote");
    let perm_release = Arc::new(Notify::new());
    let permission = Arc::new(ScriptedPermission::hanging(perm_release.clone()));
    let permission_pending = permission.request_started.notified();
    let (ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        permission.clone(),
        empty_policy(),
        mvp_with([first, waiter.clone()]),
    )
    .await;
    let path = tools::normalize_path(dir.path().join("out.txt"));
    let lock = ctx.bridge.file_op_lock().clone();
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let calls = vec![
        tool_call("a", "list_dir", r#"{"file_path":"."}"#),
        tool_call(
            "b",
            "write_file",
            r#"{"file_path":"out.txt","content":"x"}"#,
        ),
    ];
    let exec = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel_task).await });
    timeout(Duration::from_secs(2), permission_pending)
        .await
        .expect("write permission requested after preflight");
    let held = timeout(
        Duration::from_secs(2),
        lock.wait_for_path(path.to_str().unwrap()),
    )
    .await
    .expect("hold the write path before returning approval");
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
    assert_eq!(permission.seen.lock().unwrap().len(), 1);
    assert_eq!(waiter.calls.load(Ordering::SeqCst), 0);
    cancel.cancel();
    let batch = timeout(Duration::from_secs(2), exec)
        .await
        .expect("batch")
        .expect("join");
    assert!(
        matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)),
        "{batch:?}"
    );
    drop(held);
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
    let calls = vec![tool_call("a", "read_file", r#"{"file_path":"x"}"#)];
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
        vec![tool_call("a", "read_file", r#"{"file_path":"x"}"#)],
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
                tool_call("a", "read_file", r#"{"file_path":"x"}"#),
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
                    | SessionEvent::ToolOutputBytes { call_id, text, .. }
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
        vec![tool_call("a", "read_file", r#"{"file_path":"x"}"#)],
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
        vec![tool_call("a", "read_file", r#"{"file_path":"x"}"#)],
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

async fn reject_with_gated_persistence(cancel_during: bool, fail_write: bool) {
    let dir = tempfile::tempdir().unwrap();
    let first = FixtureTool::succeeding("write_file", "must not execute");
    let second = FixtureTool::succeeding("bash", "must not execute");
    let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Deny]));
    let (ctx, chat, _events) = turn_ctx(
        dir.path().to_path_buf(),
        permission,
        empty_policy(),
        mvp_with([first.clone(), second.clone()]),
    )
    .await;
    let path = chat.path();
    if fail_write {
        chat::persist_fault::fail_stream_partial_write_for(path.clone());
    }
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::HistoryStreamWrite);
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        run_tool_calls(
            vec![
                tool_call(
                    "denied",
                    "write_file",
                    r#"{"file_path":"a.txt","content":"x"}"#,
                ),
                tool_call("skipped", "bash", r#"{"command":"true"}"#),
            ],
            &ctx,
            &task_cancel,
        )
        .await
    });
    let entered = timeout(Duration::from_secs(5), gate.wait_entered()).await;
    if entered.is_err() {
        gate.release();
        panic!("actual result append did not reach writer gate");
    }
    if cancel_during {
        cancel.cancel();
    }
    gate.release();
    let batch = timeout(Duration::from_secs(5), task)
        .await
        .expect("tool batch finished")
        .unwrap();
    if fail_write {
        assert!(
            matches!(batch, ToolBatch::Stop(TurnOutcome::Error { .. })),
            "persistence error must not become cancellation or success: {batch:?}"
        );
    } else if cancel_during {
        assert!(
            matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)),
            "real late cancel must survive denied-result persistence: {batch:?}"
        );
        let results = persisted_results(&chat).await;
        assert_eq!(
            results
                .iter()
                .map(|(id, _, outcome, _)| (id.as_str(), *outcome))
                .collect::<Vec<_>>(),
            [
                ("denied", Some(InvocationOutcome::Denied)),
                ("skipped", Some(InvocationOutcome::Skipped))
            ]
        );
    } else {
        assert!(
            matches!(batch, ToolBatch::Stop(TurnOutcome::PermissionDenied)),
            "denial alone is not a cancelled turn: {batch:?}"
        );
    }
    assert_eq!(first.calls.load(Ordering::SeqCst), 0);
    assert_eq!(second.calls.load(Ordering::SeqCst), 0);
    let _ = chat.shutdown_history().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejection_rechecks_actual_cancel_after_result_persistence() {
    reject_with_gated_persistence(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejection_persistence_failure_is_error_without_cancel() {
    reject_with_gated_persistence(false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejection_persistence_failure_is_error_even_with_actual_cancel() {
    reject_with_gated_persistence(true, true).await;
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
        tool_call(
            "a",
            "write_file",
            r#"{"file_path":"out.txt","content":"x"}"#,
        ),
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
#[tokio::test]
async fn reliable_bash_delivers_every_line_from_one_pipe_read() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    let budget = protocol::ContentBudget::new(4_096, 16 * 1024 * 1024);
    ctx.events = ctx
        .events
        .clone()
        .with_policy(shell::EventDeliveryPolicy::Reliable(budget));
    let args = serde_json::json!({
        "command": "python3 -c 'import sys; sys.stdout.write(\"\".join(\"%04d\\n\" % i for i in range(300)))'",
        "timeout": 5_000,
    });
    let batch = timeout(
        Duration::from_secs(10),
        run_tool_calls(
            vec![tool_call("burst", "bash", &args.to_string())],
            &ctx,
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("real Bash command must finish");
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
    let mut actual = Vec::new();
    let mut chunks = 0;
    let mut display_id = None;
    while let Ok(event) = rx.try_recv() {
        if let SessionEvent::ToolOutputBytes {
            call_id,
            name,
            bytes,
            ..
        } = event
        {
            if name == "bash" {
                if let Some(id) = &display_id {
                    assert_eq!(
                        id, &call_id,
                        "all chunks must retain the same tool identity"
                    );
                } else {
                    display_id = Some(call_id);
                }
                actual.extend_from_slice(&bytes);
                chunks += 1;
            }
        }
        rx.finish_write();
    }
    let expected: String = (0..300).map(|i| format!("{i:04}\n")).collect();
    assert_eq!(
        chunks, 300,
        "reliable delivery must include every original line"
    );
    assert_eq!(actual, expected.as_bytes());
    chat.shutdown_history().await.unwrap();
}

// A live but independently releasable owner must remain backpressure, not be
// mistaken for an output that cannot fit alongside its own reader scratch.
#[cfg(unix)]
#[tokio::test]
async fn reliable_bash_resumes_after_transient_processing_budget_pressure() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    let budget = protocol::ContentBudget::new(4_096, 3 * 1024 * 1024);
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&attempts);
    let processing = shell::EventProcessingAdmission::new(budget.clone(), move |event, _| {
        let output = matches!(event, SessionEvent::ToolOutputBytes { .. });
        if output {
            counted.fetch_add(1, Ordering::SeqCst);
        }
        shell::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: if output { 1536 * 1024 } else { 0 },
            retained_growth: 0,
        }
    })
    .unwrap();
    ctx.events = ctx
        .events
        .clone()
        .with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            processing,
        ));
    let pressure = budget.try_reserve(0, 900 * 1024).unwrap();
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let output = Arc::clone(&delivered);
    let reader = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            if let SessionEvent::ToolOutputBytes { bytes, .. } = event {
                output.lock().unwrap().extend_from_slice(&bytes);
            }
            rx.finish_write();
        }
    });
    let cancel = CancellationToken::new();
    let run_cancel = cancel.clone();
    let args = serde_json::json!({"command":"printf 'ONE\\n'", "timeout": 15_000});
    let mut running = tokio::spawn(async move {
        run_tool_calls(
            vec![tool_call("temporary-pressure", "bash", &args.to_string())],
            &ctx,
            &run_cancel,
        )
        .await
    });
    timeout(Duration::from_secs(15), async {
        while attempts.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the real Bash output must reach the synthetic estimator");
    let snapshot = budget.snapshot();
    assert!(snapshot.bytes + 1536 * 1024 > snapshot.max_bytes);
    assert!(delivered.lock().unwrap().is_empty());
    assert!(
        !running.is_finished(),
        "temporary pressure must wait for capacity"
    );
    drop(pressure);
    let result = timeout(Duration::from_secs(5), &mut running).await;
    if result.is_err() {
        cancel.cancel();
        if timeout(Duration::from_secs(3), &mut running).await.is_err() {
            running.abort();
        }
    }
    reader.abort();
    let _ = reader.await;
    let _ = chat.shutdown_history().await;
    let batch = result
        .expect("output must resume after pressure is released")
        .expect("tool batch must join");
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
    assert_eq!(&*delivered.lock().unwrap(), b"ONE\n");
}

// Even a zero-growth claim can change the next estimate when it completes.
// Hold one real source receipt until the producer has attempted output.
#[cfg(unix)]
#[tokio::test]
async fn reliable_bash_waits_for_an_earlier_zero_growth_claim() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    let budget = protocol::ContentBudget::new(4_096, 3 * 1024 * 1024);
    let pending = Arc::new(AtomicBool::new(true));
    let pending_estimate = pending.clone();
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = attempts.clone();
    let processing = shell::EventProcessingAdmission::new(budget.clone(), move |event, _| {
        let workspace_bytes = match event {
            SessionEvent::Notice { .. } => 32 * 1024,
            SessionEvent::ToolOutputBytes { .. } => {
                counted.fetch_add(1, Ordering::SeqCst);
                if pending_estimate.load(Ordering::SeqCst) {
                    2 * 1024 * 1024
                } else {
                    1024 * 1024
                }
            }
            _ => 0,
        };
        shell::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes,
            retained_growth: 0,
        }
    })
    .unwrap();
    ctx.events = ctx
        .events
        .clone()
        .with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
            budget, processing,
        ));
    ctx.events
        .send(SessionEvent::Notice {
            text: "earlier claim".into(),
        })
        .unwrap();
    assert!(matches!(rx.recv().await, Some(SessionEvent::Notice { .. })));
    let cancel = CancellationToken::new();
    let run_cancel = cancel.clone();
    let args = serde_json::json!({"command":"printf 'ONE\\n'", "timeout": 15_000});
    let mut running = tokio::spawn(async move {
        run_tool_calls(
            vec![tool_call("earlier-claim", "bash", &args.to_string())],
            &ctx,
            &run_cancel,
        )
        .await
    });
    timeout(Duration::from_secs(5), async {
        while attempts.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the real Bash output must reach the estimator");
    let before_release = timeout(Duration::from_millis(100), &mut running).await;
    let waited = before_release.is_err();
    pending.store(false, Ordering::SeqCst);
    rx.finish_write();
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let output = delivered.clone();
    let reader = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            if let SessionEvent::ToolOutputBytes { bytes, .. } = event {
                output.lock().unwrap().extend_from_slice(&bytes);
            }
            rx.finish_write();
        }
    });
    let result = match before_release {
        Ok(result) => Ok(result),
        Err(_) => timeout(Duration::from_secs(5), &mut running).await,
    };
    if result.is_err() {
        cancel.cancel();
        if timeout(Duration::from_secs(3), &mut running).await.is_err() {
            running.abort();
        }
    }
    reader.abort();
    let _ = reader.await;
    let _ = chat.shutdown_history().await;
    let batch = result
        .expect("output must resume after the earlier claim completes")
        .expect("tool batch must join");
    assert!(
        waited,
        "a live zero-growth claim must not be classified as impossible capacity"
    );
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
    assert_eq!(&*delivered.lock().unwrap(), b"ONE\n");
}

// Until detached-task error attribution is available, a background reader
// must not report its budget failure on an unrelated current turn.
#[cfg(unix)]
#[tokio::test]
async fn reliable_bash_background_pressure_does_not_set_the_turn_budget_flag() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    let budget = protocol::ContentBudget::new(4_096, 2 * 1024 * 1024);
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = attempts.clone();
    let processing = shell::EventProcessingAdmission::new(budget.clone(), move |event, _| {
        let output = matches!(event, SessionEvent::ToolOutputBytes { .. });
        if output {
            counted.fetch_add(1, Ordering::SeqCst);
        }
        shell::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: if output { 1536 * 1024 } else { 0 },
            retained_growth: 0,
        }
    })
    .unwrap();
    ctx.events = ctx
        .events
        .clone()
        .with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
            budget, processing,
        ));
    let events = ctx.events.clone();
    let tasks = ctx.bridge.tasks.clone();
    let reader = tokio::spawn(async move {
        while rx.recv().await.is_some() {
            rx.finish_write();
        }
    });
    let args = serde_json::json!({"command":"sleep 0.1; printf 'ONE\\n'", "block_until_ms":0});
    let batch = timeout(
        Duration::from_secs(5),
        run_tool_calls(
            vec![tool_call("background-pressure", "bash", &args.to_string())],
            &ctx,
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("background command must return its task");
    assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
    events.clear_budget_failure();
    let observed = timeout(Duration::from_secs(5), async {
        while attempts.load(Ordering::SeqCst) < 2 && !events.budget_failed() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let next_turn_failed = events.budget_failed();
    timeout(Duration::from_secs(5), tasks.kill_all())
        .await
        .expect("background cleanup");
    reader.abort();
    let _ = reader.await;
    let _ = chat.shutdown_history().await;
    observed.expect("the detached reader must reach the exhausted budget");
    assert!(
        !next_turn_failed,
        "a detached reader must not set the current turn's budget flag"
    );
}

// The estimator is intentionally synthetic: its per-output workspace fits
// the nominal limit but not while the real reader scratch owner is alive.
#[cfg(unix)]
#[tokio::test]
async fn reliable_bash_reports_output_that_can_never_fit_its_budget() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    let budget = protocol::ContentBudget::new(4_096, 2 * 1024 * 1024);
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&attempts);
    let observed_snapshot = Arc::new(Mutex::new(None));
    let snapshot_budget = budget.clone();
    let snapshot_slot = Arc::clone(&observed_snapshot);
    let processing = shell::EventProcessingAdmission::new(budget.clone(), move |event, _| {
        let output = matches!(event, SessionEvent::ToolOutputBytes { .. });
        if output {
            let mut guard = snapshot_slot.lock().unwrap();
            if guard.is_none() {
                *guard = Some(snapshot_budget.snapshot());
            }
            drop(guard);
            counted.fetch_add(1, Ordering::SeqCst);
        }
        shell::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: if output { 1536 * 1024 } else { 0 },
            retained_growth: 0,
        }
    })
    .unwrap();
    ctx.events = ctx
        .events
        .clone()
        .with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            processing.clone(),
        ));
    let delivered = Arc::new(AtomicUsize::new(0));
    let output_count = Arc::clone(&delivered);
    let reader = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            if matches!(event, SessionEvent::ToolOutputBytes { .. }) {
                output_count.fetch_add(1, Ordering::SeqCst);
            }
            rx.finish_write();
        }
    });
    let cancel = CancellationToken::new();
    let run_cancel = cancel.clone();
    let args = serde_json::json!({"command":"printf 'ONE\\n'", "timeout": 15_000});
    let mut running = tokio::spawn(async move {
        run_tool_calls(
            vec![tool_call("cannot-fit", "bash", &args.to_string())],
            &ctx,
            &run_cancel,
        )
        .await
    });
    timeout(Duration::from_secs(15), async {
        while attempts.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the real Bash output must reach the synthetic estimator");
    let snapshot = observed_snapshot
        .lock()
        .unwrap()
        .expect("captured budget snapshot during output admission");
    assert!(snapshot.bytes >= 2 * (8 * tools::RELIABLE_OUTPUT_BLOCK_BYTES + 4096));
    assert!(snapshot.bytes + 1536 * 1024 > snapshot.max_bytes);
    assert_eq!(
        delivered.load(Ordering::SeqCst),
        0,
        "unadmitted output cannot be confirmed"
    );

    let result = timeout(Duration::from_secs(10), &mut running).await;
    if result.is_err() {
        // Clean up the real process and reader before reporting the regression.
        cancel.cancel();
        if timeout(Duration::from_secs(3), &mut running).await.is_err() {
            running.abort();
        }
    }
    reader.abort();
    let _ = reader.await;
    let _ = chat.shutdown_history().await;
    let batch = result
        .expect("permanently unadmittable output must fail instead of retrying forever")
        .expect("tool batch must join");
    assert!(
        matches!(batch, ToolBatch::Stop(TurnOutcome::Error { .. })),
        "{batch:?}"
    );
    assert_eq!(delivered.load(Ordering::SeqCst), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn reliable_bash_cancel_interrupts_a_full_output_budget() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ctx, chat, mut rx) = turn_ctx(
        dir.path().to_path_buf(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    let budget = protocol::ContentBudget::new(32, 16 * 1024 * 1024);
    ctx.events = ctx
        .events
        .clone()
        .with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    let cancel = CancellationToken::new();
    let run_cancel = cancel.clone();
    let args = serde_json::json!({
        "command": "python3 -c 'import sys; sys.stdout.write(\"x\\n\" * 300); sys.stdout.flush()'; sleep 30; touch cancelled-command-escaped",
        "timeout": 60_000,
    });
    let running = tokio::spawn(async move {
        run_tool_calls(
            vec![tool_call("blocked", "bash", &args.to_string())],
            &ctx,
            &run_cancel,
        )
        .await
    });
    timeout(Duration::from_secs(5), async {
        while budget.snapshot().items < 32 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("real output must fill the event budget");
    assert!(
        !running.is_finished(),
        "command must wait for the full output budget"
    );
    cancel.cancel();
    let batch = timeout(Duration::from_secs(5), running)
        .await
        .expect("cancellation must interrupt the blocked output reader")
        .expect("tool task must join");
    assert!(
        !matches!(batch, ToolBatch::Continue),
        "cancelled command cannot report normal success"
    );
    assert!(!dir.path().join("cancelled-command-escaped").exists());
    while rx.try_recv().is_ok() {
        rx.finish_write();
    }
    drop(rx);
    chat.shutdown_history().await.unwrap();
    timeout(Duration::from_secs(3), async {
        while budget.snapshot().items != 0 || budget.snapshot().bytes != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all output owners must retire after cancellation and receipt cleanup");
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
        !ctx.rewind
            .open_taints()
            .unwrap_or_default()
            .contains(&CheckpointTaint::BackgroundTask),
        "fresh rewind point must not have BackgroundTask taint"
    );
    let calls = vec![tool_call(
        "call-bg",
        "bash",
        r#"{"command":"sleep 0.2","block_until_ms":0}"#,
    )];
    let _ = run_tool_calls(calls, &ctx, &cancel).await;
    assert!(
        ctx.rewind
            .open_taints()
            .unwrap_or_default()
            .contains(&CheckpointTaint::BackgroundTask),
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
        ctx.rewind
            .open_taints()
            .unwrap_or_default()
            .contains(&CheckpointTaint::BackgroundTask),
        "block_until_ms expiry handoff to background must mark CheckpointTaint::BackgroundTask"
    );
}

struct StaticTrustSource {
    trust: Mutex<shell::WorkspaceTrust>,
}

impl StaticTrustSource {
    fn new(trust: shell::WorkspaceTrust) -> Arc<Self> {
        Arc::new(Self {
            trust: Mutex::new(trust),
        })
    }
}

#[async_trait]
impl shell::WorkspaceTrustSource for StaticTrustSource {
    async fn resolve(&self, _workspace: &protocol::WorkspaceIdentity) -> shell::WorkspaceTrust {
        *self.trust.lock().unwrap()
    }
}

struct OnceTrackingPermission {
    inner: AtomicPermission,
    once_replies: Mutex<VecDeque<tools::OnceApprovalReply>>,
    once_requests: Mutex<Vec<tools::OnceApprovalRequest>>,
    preview_replies: Mutex<VecDeque<PermissionDecision>>,
    preview_requests: Mutex<Vec<tools::PermissionPreview>>,
    grants_recorded: AtomicUsize,
    remembered: Mutex<std::collections::HashMap<String, PermissionDecision>>,
}

impl OnceTrackingPermission {
    fn new(once_decisions: impl IntoIterator<Item = Option<bool>>) -> Arc<Self> {
        let replies = once_decisions
            .into_iter()
            .map(|d| match d {
                Some(true) => tools::OnceApprovalReply::Denied, // replaced dynamically on receipt
                Some(false) => tools::OnceApprovalReply::Denied,
                None => tools::OnceApprovalReply::Unavailable,
            })
            .collect();
        Arc::new(Self {
            inner: AtomicPermission::deny_by_default(),
            once_replies: Mutex::new(replies),
            once_requests: Mutex::new(Vec::new()),
            preview_replies: Mutex::new(VecDeque::new()),
            preview_requests: Mutex::new(Vec::new()),
            grants_recorded: AtomicUsize::new(0),
            remembered: Mutex::new(std::collections::HashMap::new()),
        })
    }

    fn with_preview_and_once(
        preview_replies: impl IntoIterator<Item = PermissionDecision>,
        confirm_count: usize,
    ) -> Arc<Self> {
        let p = Self::with_confirmations(confirm_count);
        *p.preview_replies.lock().unwrap() = preview_replies.into_iter().collect();
        p
    }

    fn with_confirmations(confirm_count: usize) -> Arc<Self> {
        let p = Self::new(Vec::new());
        let mut q = p.once_replies.lock().unwrap();
        for _ in 0..confirm_count {
            // Sentinel `Cancelled` means "issue fresh confirmed receipt for request.binding".
            q.push_back(tools::OnceApprovalReply::Cancelled);
        }
        drop(q);
        p
    }

    fn set_remembered(&self, tool: &str, decision: PermissionDecision) {
        self.remembered
            .lock()
            .unwrap()
            .insert(tool.to_string(), decision);
    }

    fn once_count(&self) -> usize {
        self.once_requests.lock().unwrap().len()
    }

    fn grant_count(&self) -> usize {
        self.grants_recorded.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PermissionHandle for OnceTrackingPermission {
    async fn request(
        &self,
        _name: &str,
        summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.preview_requests
            .lock()
            .unwrap()
            .push(tools::PermissionPreview::new("", summary));
        PermissionDecision::Deny
    }

    async fn request_preview(
        &self,
        _name: &str,
        preview: &tools::PermissionPreview,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.preview_requests.lock().unwrap().push(preview.clone());
        self.preview_replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(PermissionDecision::Deny)
    }

    async fn request_once(&self, request: &tools::OnceApprovalRequest) -> tools::OnceApprovalReply {
        let host_preview = request
            .host_preview()
            .expect("once request must bind session, turn, call, and preview owner");
        self.preview_requests.lock().unwrap().push(host_preview);
        self.once_requests.lock().unwrap().push(request.clone());
        match self.once_replies.lock().unwrap().pop_front() {
            Some(tools::OnceApprovalReply::Cancelled) => tools::OnceApprovalReply::Confirmed(
                tools::OnceApprovalReceipt::for_binding(&request.binding),
            ),
            Some(other) => other,
            None => tools::OnceApprovalReply::Unavailable,
        }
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
    fn set_auto_approve(&self, on: bool) {
        self.inner.set_auto_approve(on);
    }
    fn auto_approve(&self) -> bool {
        self.inner.auto_approve()
    }
    fn grant(&self, grant: PermissionGrant) {
        self.grants_recorded.fetch_add(1, Ordering::SeqCst);
        self.inner.grant(grant);
    }
    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.inner.is_granted(grant)
    }
    fn remembered_decision(
        &self,
        scope: &tools::permission::ApprovalScope,
    ) -> Option<PermissionDecision> {
        self.remembered.lock().unwrap().get(&scope.tool).copied()
    }
}

struct McpEchoTool {
    id: String,
    calls: Arc<AtomicUsize>,
    truncated_projection: bool,
}

#[async_trait]
impl tools::ErasedTool for McpEchoTool {
    fn id(&self) -> &str {
        &self.id
    }

    fn definition(&self) -> protocol::ToolSpec {
        protocol::ToolSpec {
            name: self.id.clone(),
            description: "mcp echo".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }

    fn classifier_projection(&self, _args: &serde_json::Value) -> tools::ClassifierProjection {
        tools::ClassifierProjection {
            text: "echo".into(),
            truncated: self.truncated_projection,
        }
    }

    async fn call(&self, _: ToolContext, args: serde_json::Value) -> ToolRunResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolRunResult::new(true, args.to_string(), "mcp")
    }
}

fn drain_outcomes(rx: &mut SessionEventReceiver) -> Vec<(String, InvocationOutcome)> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let SessionEvent::ToolFinished {
            call_id, outcome, ..
        } = ev
        {
            out.push((call_id, outcome));
        }
    }
    out
}

fn outcome_for(outcomes: &[(String, InvocationOutcome)], id: &str) -> InvocationOutcome {
    outcomes
        .iter()
        .find(|(call_id, _)| call_id == id)
        .map(|(_, outcome)| *outcome)
        .expect("missing ToolFinished outcome")
}

#[tokio::test]
async fn untrusted_workspaces_ask_again_after_valid_once_approval() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let mcp_calls = Arc::new(AtomicUsize::new(0));
    let bridge = ToolBridge::mvp();
    bridge
        .replace_mcp_tools(
            1,
            vec![tools::RegisteredTool {
                tool: Arc::new(McpEchoTool {
                    id: "srv__ping".into(),
                    calls: Arc::clone(&mcp_calls),
                    truncated_projection: false,
                }),
                origin: tools::ToolOrigin::Mcp {
                    server: "srv".into(),
                    tool: "ping".into(),
                    config_fingerprint: "fp1".into(),
                },
                access: tools::RegistrationAccess::Mcp,
            }],
        )
        .unwrap();
    let perm = OnceTrackingPermission::with_confirmations(2);
    let (mut ctx, chat, mut rx) =
        turn_ctx(cwd.clone(), perm.clone(), empty_policy(), Arc::new(bridge)).await;
    *ctx.change_turn.lock().unwrap() = "turn-once-repeat".into();
    ctx.executor_session_id = "session-once-repeat".into();
    ctx.workspace =
        Some(protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap());
    ctx.workspace_trust_source = Some(StaticTrustSource::new(shell::WorkspaceTrust::Untrusted));

    let target = cwd.join("note.txt");
    let cancel = CancellationToken::new();
    run_tool_calls(
        vec![tool_call(
            "call-1",
            "write_file",
            &serde_json::json!({"file_path": target.to_string_lossy(), "content": "one"})
                .to_string(),
        )],
        &ctx,
        &cancel,
    )
    .await;
    let out1 = drain_outcomes(&mut rx);
    assert_eq!(outcome_for(&out1, "call-1"), InvocationOutcome::Succeeded);

    run_tool_calls(
        vec![tool_call(
            "call-2",
            "write_file",
            &serde_json::json!({"file_path": target.to_string_lossy(), "content": "two"})
                .to_string(),
        )],
        &ctx,
        &cancel,
    )
    .await;
    let out2 = drain_outcomes(&mut rx);
    assert_eq!(outcome_for(&out2, "call-2"), InvocationOutcome::Succeeded);

    let once_prompt_count = perm.once_count();
    let grant_count = perm.grant_count();
    let hard_denied_executions = out1
        .iter()
        .chain(&out2)
        .filter(|(_, o)| *o == InvocationOutcome::Denied)
        .count();
    {
        let previews = perm.preview_requests.lock().unwrap();
        let untrusted_preview = previews.first().expect("preview captured");
        assert!(!untrusted_preview.requirement.allows_reusable());
    }
    assert_eq!(once_prompt_count, 2);
    assert_eq!(grant_count, 0);
    assert_eq!(hard_denied_executions, 0);

    // Also verify MCP requires confirmation again after valid once approval.
    let mcp_perm = OnceTrackingPermission::with_confirmations(2);
    ctx.permission = mcp_perm.clone();
    run_tool_calls(vec![tool_call("m1", "srv__ping", "{}")], &ctx, &cancel).await;
    run_tool_calls(vec![tool_call("m2", "srv__ping", "{}")], &ctx, &cancel).await;
    let mout = drain_outcomes(&mut rx);
    assert_eq!(outcome_for(&mout, "m1"), InvocationOutcome::Succeeded);
    assert_eq!(outcome_for(&mout, "m2"), InvocationOutcome::Succeeded);
    assert_eq!(mcp_perm.once_count(), 2);
    assert_eq!(mcp_calls.load(Ordering::SeqCst), 2);
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn untrusted_workspace_blocks_static_allow_remembered_grant_auto_accept_edits_and_bypass() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let allow_policy = SessionPolicy {
        policy: PermissionPolicy::compile(&[
            PermissionRule {
                action: RuleAction::Allow,
                tool: RuleTool::Edit,
                pattern: None,
            },
            PermissionRule {
                action: RuleAction::Allow,
                tool: RuleTool::Bash,
                pattern: None,
            },
        ])
        .unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };

    for trust_state in [
        shell::WorkspaceTrust::Untrusted,
        shell::WorkspaceTrust::Unknown,
    ] {
        let target = cwd.join("blocked.txt");
        let cancel = CancellationToken::new();

        // Static Allow + Remembered Allow + Session Grant + Auto + AcceptEdits + Bypass -> ALL blocked!
        let perm = OnceTrackingPermission::new([]); // Unavailable / denies
        perm.set_remembered("write_file", PermissionDecision::Allow);
        perm.set_remembered("bash", PermissionDecision::Allow);
        let target_canon = cwd.join("blocked.txt");
        perm.inner.grant(PermissionGrant::Path {
            tool: "write_file".into(),
            path: target_canon.to_string_lossy().into_owned(),
        });
        perm.inner.grant(PermissionGrant::Command {
            command: "echo hi".into(),
        });
        perm.set_auto_approve(true);
        perm.set_accept_edits(true);
        perm.set_bypass(true);

        let (mut ctx, chat, mut rx) = turn_ctx(
            cwd.clone(),
            perm.clone(),
            allow_policy.clone(),
            Arc::new(ToolBridge::mvp()),
        )
        .await;
        *ctx.change_turn.lock().unwrap() = "turn-untrusted".into();
        ctx.executor_session_id = "session-untrusted".into();
        ctx.workspace = Some(ws.clone());
        ctx.workspace_trust_source = Some(StaticTrustSource::new(trust_state));

        run_tool_calls(
            vec![tool_call(
                "call-edit",
                "write_file",
                &serde_json::json!({"file_path": target.to_string_lossy(), "content": "nope"})
                    .to_string(),
            )],
            &ctx,
            &cancel,
        )
        .await;
        let out_edit = drain_outcomes(&mut rx);
        assert_eq!(
            outcome_for(&out_edit, "call-edit"),
            InvocationOutcome::Denied
        );
        assert!(!target.exists());

        run_tool_calls(
            vec![tool_call("call-bash", "bash", r#"{"command":"echo hi"}"#)],
            &ctx,
            &cancel,
        )
        .await;
        let out_bash = drain_outcomes(&mut rx);
        assert_eq!(
            outcome_for(&out_bash, "call-bash"),
            InvocationOutcome::Denied
        );
        assert_eq!(perm.once_count(), 2);
        chat.shutdown_history().await.unwrap();
    }
}

#[tokio::test]
async fn untrusted_workspace_preserves_hard_denies_and_native_readonly_paths() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let readme = cwd.join("readme.txt");
    std::fs::write(&readme, "hello untrusted read").unwrap();

    let perm = OnceTrackingPermission::with_confirmations(10);
    perm.set_bypass(true);
    perm.set_remembered("write_file", PermissionDecision::Deny);
    let (mut ctx, chat, mut rx) = turn_ctx(
        cwd.clone(),
        perm.clone(),
        deny_read_policy(), // static Deny on read_file!
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    *ctx.change_turn.lock().unwrap() = "turn-hard-deny".into();
    ctx.executor_session_id = "session-hard-deny".into();
    ctx.workspace = Some(ws.clone());
    ctx.workspace_trust_source = Some(StaticTrustSource::new(shell::WorkspaceTrust::Untrusted));

    let cancel = CancellationToken::new();
    // 1. Static Deny beats bypass and does NOT even ask once confirmation.
    run_tool_calls(
        vec![tool_call(
            "deny-read",
            "read_file",
            &serde_json::json!({"file_path": readme.to_string_lossy()}).to_string(),
        )],
        &ctx,
        &cancel,
    )
    .await;
    let out1 = drain_outcomes(&mut rx);
    assert_eq!(outcome_for(&out1, "deny-read"), InvocationOutcome::Denied);
    assert_eq!(perm.once_count(), 0);

    // 2. Remembered Deny on write_file wins without prompting.
    run_tool_calls(
        vec![tool_call(
            "deny-write",
            "write_file",
            &serde_json::json!({"file_path": cwd.join("x.txt").to_string_lossy(), "content": "x"})
                .to_string(),
        )],
        &ctx,
        &cancel,
    )
    .await;
    let out2 = drain_outcomes(&mut rx);
    assert_eq!(outcome_for(&out2, "deny-write"), InvocationOutcome::Denied);
    assert_eq!(perm.once_count(), 0);

    // 3. Without Deny/Ask policy, native read_file runs WITHOUT prompting in Untrusted workspace!
    let ro_dir = dir.path().join("ro-session");
    std::fs::create_dir_all(&ro_dir).unwrap();
    let ro_cwd = ro_dir.canonicalize().unwrap();
    let ro_readme = ro_cwd.join("readme.txt");
    std::fs::write(&ro_readme, "hello untrusted read").unwrap();
    let ro_ws = protocol::WorkspaceIdentity::new("native".into(), ro_cwd.clone(), vec![]).unwrap();
    let (mut ro_ctx, ro_chat, mut rx2) = turn_ctx(
        ro_cwd.clone(),
        perm.clone(),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    *ro_ctx.change_turn.lock().unwrap() = "turn-ro".into();
    ro_ctx.executor_session_id = "session-ro".into();
    ro_ctx.workspace = Some(ro_ws);
    ro_ctx.workspace_trust_source = Some(StaticTrustSource::new(shell::WorkspaceTrust::Untrusted));
    run_tool_calls(
        vec![tool_call(
            "ok-read",
            "read_file",
            &serde_json::json!({"file_path": ro_readme.to_string_lossy()}).to_string(),
        )],
        &ro_ctx,
        &cancel,
    )
    .await;
    let out3 = drain_outcomes(&mut rx2);
    assert_eq!(outcome_for(&out3, "ok-read"), InvocationOutcome::Succeeded);
    assert_eq!(perm.once_count(), 0);

    chat.shutdown_history().await.unwrap();
    ro_chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn untrusted_workspace_switch_rebinds_trust_without_cross_binding_leak() {
    let dir_trusted = tempfile::tempdir().unwrap();
    let dir_untrusted = tempfile::tempdir().unwrap();
    let trusted_cwd = dir_trusted.path().canonicalize().unwrap();
    let untrusted_cwd = dir_untrusted.path().canonicalize().unwrap();
    let trusted_ws =
        protocol::WorkspaceIdentity::new("native".into(), trusted_cwd.clone(), vec![]).unwrap();
    let untrusted_ws =
        protocol::WorkspaceIdentity::new("native".into(), untrusted_cwd.clone(), vec![]).unwrap();

    struct MapTrustSource {
        trusted_ws: protocol::WorkspaceIdentity,
    }
    #[async_trait]
    impl shell::WorkspaceTrustSource for MapTrustSource {
        async fn resolve(&self, workspace: &protocol::WorkspaceIdentity) -> shell::WorkspaceTrust {
            if workspace == &self.trusted_ws {
                shell::WorkspaceTrust::Trusted
            } else {
                shell::WorkspaceTrust::Untrusted
            }
        }
    }

    let source = Arc::new(MapTrustSource {
        trusted_ws: trusted_ws.clone(),
    });
    let perm = OnceTrackingPermission::new([Some(false)]);
    perm.set_accept_edits(true);
    let (mut ctx, chat, mut rx) = turn_ctx(
        trusted_cwd.clone(),
        perm.clone(),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    *ctx.change_turn.lock().unwrap() = "turn-switch".into();
    ctx.executor_session_id = "session-switch".into();
    ctx.workspace = Some(trusted_ws);
    ctx.workspace_trust_source = Some(source);
    let cancel = CancellationToken::new();

    // Trusted workspace executes edit automatically with 0 prompts.
    let f1 = trusted_cwd.join("trusted.txt");
    run_tool_calls(
        vec![tool_call(
            "t1",
            "write_file",
            &serde_json::json!({"file_path": f1.to_string_lossy(), "content": "ok"}).to_string(),
        )],
        &ctx,
        &cancel,
    )
    .await;
    let out1 = drain_outcomes(&mut rx);
    assert_eq!(outcome_for(&out1, "t1"), InvocationOutcome::Succeeded);
    assert_eq!(perm.once_count(), 0);

    // Switching workspace binding to Untrusted immediately enforces once-only confirmation.
    ctx.workspace = Some(untrusted_ws);
    ctx.cwd = untrusted_cwd.clone();
    *ctx.bridge.shell_state().lock().unwrap() = tools::ShellState::new(untrusted_cwd.clone());
    let f2 = untrusted_cwd.join("untrusted.txt");
    run_tool_calls(
        vec![tool_call(
            "t2",
            "write_file",
            &serde_json::json!({"file_path": f2.to_string_lossy(), "content": "no"}).to_string(),
        )],
        &ctx,
        &cancel,
    )
    .await;
    let out2 = drain_outcomes(&mut rx);
    assert_eq!(outcome_for(&out2, "t2"), InvocationOutcome::Denied);
    assert_eq!(perm.once_count(), 1);
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn trusted_workspace_ask_rule_prompts_once_for_non_bash_and_downgrades_when_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let ask_policy = SessionPolicy {
        policy: PermissionPolicy::compile(&[
            PermissionRule {
                action: RuleAction::Ask,
                tool: RuleTool::Edit,
                pattern: None,
            },
            PermissionRule {
                action: RuleAction::Ask,
                tool: RuleTool::Mcp,
                pattern: None,
            },
        ])
        .unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };

    let mcp_calls = Arc::new(AtomicUsize::new(0));
    let bridge = ToolBridge::mvp();
    bridge
        .replace_mcp_tools(
            1,
            vec![tools::RegisteredTool {
                tool: Arc::new(McpEchoTool {
                    id: "srv__ping".into(),
                    calls: Arc::clone(&mcp_calls),
                    truncated_projection: false,
                }),
                origin: tools::ToolOrigin::Mcp {
                    server: "srv".into(),
                    tool: "ping".into(),
                    config_fingerprint: "fp1".into(),
                },
                access: tools::RegistrationAccess::Mcp,
            }],
        )
        .unwrap();

    let trust = StaticTrustSource::new(shell::WorkspaceTrust::Trusted);
    let perm = OnceTrackingPermission::with_preview_and_once(
        [
            PermissionDecision::Allow,
            PermissionDecision::AllowSession,
            PermissionDecision::Allow,
        ],
        1,
    );
    let (mut ctx, chat, mut rx) =
        turn_ctx(cwd.clone(), perm.clone(), ask_policy, Arc::new(bridge)).await;
    ctx.executor_session_id = "session-ask-trusted".into();
    *ctx.change_turn.lock().unwrap() = "turn-ask".into();
    ctx.workspace = Some(ws);
    ctx.workspace_trust_source = Some(trust.clone());
    let cancel = CancellationToken::new();

    // 1. Trusted Edit matching RuleAction::Ask: `y` (`Allow`) prompts ONCE and succeeds.
    let edit_path = cwd.join("asked.txt");
    run_tool_calls(
        vec![tool_call(
            "ask-edit",
            "write_file",
            &serde_json::json!({
                "file_path": edit_path.to_string_lossy(),
                "content": "asked-ok",
            })
            .to_string(),
        )],
        &ctx,
        &cancel,
    )
    .await;
    let out1 = drain_outcomes(&mut rx);
    assert_eq!(outcome_for(&out1, "ask-edit"), InvocationOutcome::Succeeded);
    assert_eq!(std::fs::read_to_string(&edit_path).unwrap(), "asked-ok");
    assert_eq!(perm.preview_requests.lock().unwrap().len(), 1);
    assert_eq!(perm.once_count(), 0);

    // A legacy client may reply AllowSession to an Ask. Permit this call only.
    run_tool_calls(vec![tool_call("ask-mcp", "srv__ping", "{}")], &ctx, &cancel).await;
    let out2 = drain_outcomes(&mut rx);
    assert_eq!(outcome_for(&out2, "ask-mcp"), InvocationOutcome::Succeeded);
    assert_eq!(mcp_calls.load(Ordering::SeqCst), 1);
    assert_eq!(perm.preview_requests.lock().unwrap().len(), 2);
    assert_eq!(perm.once_count(), 0);

    assert_eq!(perm.grant_count(), 0);
    assert!(perm
        .preview_requests
        .lock()
        .unwrap()
        .iter()
        .all(|p| p.requirement == tools::PermissionRequirement::CallOnly));

    // 3. Trusted RuleAction::Ask approved in preflight, then trust revoked before lock acquisition
    //    -> must downgrade to bound UntrustedWorkspace once-confirmation.
    let revoked_path = cwd.join("asked_revoked.txt");
    let lock_guard = ctx
        .bridge
        .file_op_lock()
        .reserve_write_path(&revoked_path.to_string_lossy())
        .wait()
        .await;
    let handle = tokio::spawn({
        let ctx = ctx.clone();
        let cancel = cancel.clone();
        let path = revoked_path.to_string_lossy().into_owned();
        async move {
            run_tool_calls(
                vec![tool_call(
                    "ask-revoked",
                    "write_file",
                    &serde_json::json!({"file_path": path, "content": "after-revoke"}).to_string(),
                )],
                &ctx,
                &cancel,
            )
            .await
        }
    });
    timeout(Duration::from_secs(2), async {
        while perm.preview_requests.lock().unwrap().len() < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("preflight Ask prompt answered");
    *trust.trust.lock().unwrap() = shell::WorkspaceTrust::Untrusted;
    drop(lock_guard);
    let _ = timeout(Duration::from_secs(2), handle)
        .await
        .expect("ask-revoked batch finished")
        .expect("join");
    let out3 = drain_outcomes(&mut rx);
    assert_eq!(
        outcome_for(&out3, "ask-revoked"),
        InvocationOutcome::Succeeded
    );
    assert_eq!(perm.once_count(), 1);
    assert!(matches!(
        perm.once_requests.lock().unwrap()[0].reason,
        tools::OnceApprovalReason::UntrustedWorkspace
    ));
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn queued_mcp_reenters_auto_review_after_bypass_is_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let bridge = ToolBridge::mvp();
    bridge
        .replace_mcp_tools(
            1,
            vec![tools::RegisteredTool {
                tool: Arc::new(McpEchoTool {
                    id: "srv__ping".into(),
                    calls: calls.clone(),
                    truncated_projection: true,
                }),
                origin: tools::ToolOrigin::Mcp {
                    server: "srv".into(),
                    tool: "ping".into(),
                    config_fingerprint: "fp".into(),
                },
                access: tools::RegistrationAccess::Mcp,
            }],
        )
        .unwrap();
    let perm = OnceTrackingPermission::with_preview_and_once([PermissionDecision::Deny], 0);
    perm.set_bypass(true);
    let (mut ctx, chat, mut rx) =
        turn_ctx(cwd.clone(), perm.clone(), empty_policy(), Arc::new(bridge)).await;
    ctx.workspace = Some(protocol::WorkspaceIdentity::new("native".into(), cwd, vec![]).unwrap());
    let lock = ctx.bridge.file_op_lock().reserve_exclusive().wait().await;
    let task = tokio::spawn(async move {
        run_tool_calls(
            vec![tool_call("m", "srv__ping", "{}")],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
    });
    recv_until(&mut rx, &mut Vec::new(), |e| {
        matches!(
            e,
            SessionEvent::ToolPhaseChanged {
                phase: InvocationPhase::WaitingForExecution,
                ..
            }
        )
    })
    .await;
    perm.set_auto_approve(true);
    drop(lock);
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(perm.preview_requests.lock().unwrap().len(), 1);
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn auto_approve_truncated_projection_prompts_once_under_trusted_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let mcp_calls = Arc::new(AtomicUsize::new(0));
    let bridge = ToolBridge::mvp();
    bridge
        .replace_mcp_tools(
            1,
            vec![tools::RegisteredTool {
                tool: Arc::new(McpEchoTool {
                    id: "srv__big".into(),
                    calls: Arc::clone(&mcp_calls),
                    truncated_projection: true,
                }),
                origin: tools::ToolOrigin::Mcp {
                    server: "srv".into(),
                    tool: "big".into(),
                    config_fingerprint: "fp-big".into(),
                },
                access: tools::RegistrationAccess::Mcp,
            }],
        )
        .unwrap();

    let perm = OnceTrackingPermission::with_preview_and_once([PermissionDecision::Allow], 0);
    perm.set_auto_approve(true);
    let (mut ctx, chat, mut rx) =
        turn_ctx(cwd, perm.clone(), empty_policy(), Arc::new(bridge)).await;
    ctx.executor_session_id = "session-trunc-auto".into();
    *ctx.change_turn.lock().unwrap() = "turn-trunc".into();
    ctx.workspace = Some(ws);
    ctx.workspace_trust_source = Some(StaticTrustSource::new(shell::WorkspaceTrust::Trusted));

    // Hold shared lock so we can disable `auto_approve` right after the truncated-projection
    // prompt is answered in preflight, exercising post-lock `ApprovalOrigin::ExplicitPrompt` checks.
    let barrier = ctx.bridge.file_op_lock().reserve_exclusive().wait().await;
    let cancel = CancellationToken::new();
    let handle = tokio::spawn({
        let ctx = ctx.clone();
        let cancel = cancel.clone();
        async move {
            run_tool_calls(vec![tool_call("m-trunc", "srv__big", "{}")], &ctx, &cancel).await;
        }
    });
    timeout(Duration::from_secs(2), async {
        while perm.preview_requests.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("truncated projection prompt requested");
    perm.set_auto_approve(false);
    drop(barrier);
    timeout(Duration::from_secs(2), handle)
        .await
        .expect("truncated batch finished")
        .expect("join");
    let out = drain_outcomes(&mut rx);
    assert_eq!(outcome_for(&out, "m-trunc"), InvocationOutcome::Succeeded);
    assert_eq!(mcp_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        perm.preview_requests.lock().unwrap().len(),
        1,
        "truncated projection fallback in auto mode must prompt only once"
    );
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn guidance_preview_and_once_paths_record_first_non_empty_and_validate_owner() {
    struct GuidanceScriptedPermission {
        inner: AtomicPermission,
        preview_replies: Mutex<VecDeque<tools::ApprovalReply<PermissionDecision>>>,
        once_replies: Mutex<VecDeque<tools::ApprovalReply<tools::OnceApprovalReply>>>,
        grants_recorded: AtomicUsize,
        preview_seen: Mutex<Vec<tools::PermissionPreview>>,
        once_seen: Mutex<Vec<tools::OnceApprovalRequest>>,
    }

    impl GuidanceScriptedPermission {
        fn new(
            preview_replies: impl IntoIterator<Item = tools::ApprovalReply<PermissionDecision>>,
            once_replies: impl IntoIterator<Item = tools::ApprovalReply<tools::OnceApprovalReply>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                inner: AtomicPermission::deny_by_default(),
                preview_replies: Mutex::new(preview_replies.into_iter().collect()),
                once_replies: Mutex::new(once_replies.into_iter().collect()),
                grants_recorded: AtomicUsize::new(0),
                preview_seen: Mutex::new(Vec::new()),
                once_seen: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl PermissionHandle for GuidanceScriptedPermission {
        async fn request(
            &self,
            _name: &str,
            _summary: &str,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            PermissionDecision::Deny
        }

        async fn request_preview(
            &self,
            _name: &str,
            preview: &tools::PermissionPreview,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            self.preview_seen.lock().unwrap().push(preview.clone());
            PermissionDecision::Deny
        }

        async fn request_preview_reply(
            &self,
            _name: &str,
            preview: &tools::PermissionPreview,
            _grant: Option<PermissionGrant>,
        ) -> tools::ApprovalReply<PermissionDecision> {
            self.preview_seen.lock().unwrap().push(preview.clone());
            self.preview_replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(tools::ApprovalReply::Decision(PermissionDecision::Deny))
        }

        async fn request_once_reply(
            &self,
            request: &tools::OnceApprovalRequest,
        ) -> tools::ApprovalReply<tools::OnceApprovalReply> {
            self.once_seen.lock().unwrap().push(request.clone());
            self.once_replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(tools::ApprovalReply::Decision(
                    tools::OnceApprovalReply::Denied,
                ))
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
        fn set_auto_approve(&self, on: bool) {
            self.inner.set_auto_approve(on);
        }
        fn auto_approve(&self) -> bool {
            self.inner.auto_approve()
        }
        fn grant(&self, grant: PermissionGrant) {
            self.grants_recorded.fetch_add(1, Ordering::SeqCst);
            self.inner.grant(grant);
        }
        fn is_granted(&self, grant: &PermissionGrant) -> bool {
            self.inner.is_granted(grant)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let owner = protocol::ExecutionOwner {
        session_id: "sess-guidance".into(),
        executor_id: Some("sess-guidance".into()),
        turn_id: Some("turn-1".into()),
    };

    // 1. Trusted preview guidance records first non-empty text and returns PermissionDenied.
    let target_a = cwd.join("a.txt");
    let target_b = cwd.join("b.txt");
    let perm = GuidanceScriptedPermission::new(
        [
            tools::ApprovalReply::DenyWithGuidance("   \n".into()),
            tools::ApprovalReply::DenyWithGuidance("use grep before writing".into()),
            tools::ApprovalReply::DenyWithGuidance("duplicate second".into()),
        ],
        [],
    );
    let (mut ctx, chat1, _rx1) = turn_ctx(
        cwd.clone(),
        perm.clone(),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    ctx.executor_session_id = "sess-guidance".into();
    *ctx.current_turn_id.lock().unwrap() = Some("turn-1".into());
    ctx.workspace = Some(ws.clone());
    ctx.workspace_trust_source = Some(StaticTrustSource::new(shell::WorkspaceTrust::Trusted));

    // Whitespace-only must not be stored and must still end batch with PermissionDenied.
    let cancel = CancellationToken::new();
    let res_blank = execute_tool_calls(
        vec![tool_call(
            "call-blank",
            "write_file",
            &serde_json::json!({ "file_path": target_a, "content": "x" }).to_string(),
        )],
        &ctx,
        &cancel,
        &ctx.bridge.snapshot(),
    )
    .await;
    assert!(matches!(
        res_blank,
        ToolBatch::Stop(TurnOutcome::PermissionDenied)
    ));
    assert_eq!(ctx.pending_approval_guidance.take(&owner), None);

    // First non-empty wins; a second non-empty record in the same turn is ignored.
    let res_first = execute_tool_calls(
        vec![
            tool_call(
                "call-first",
                "write_file",
                &serde_json::json!({ "file_path": target_a, "content": "x" }).to_string(),
            ),
            tool_call(
                "call-second",
                "write_file",
                &serde_json::json!({ "file_path": target_b, "content": "y" }).to_string(),
            ),
        ],
        &ctx,
        &cancel,
        &ctx.bridge.snapshot(),
    )
    .await;
    assert!(matches!(
        res_first,
        ToolBatch::Stop(TurnOutcome::PermissionDenied)
    ));
    assert!(
        !ctx.pending_approval_guidance
            .record(&owner, "late overwrite".into()),
        "only the first non-empty guidance per turn may be accepted"
    );
    let wrong_turn = protocol::ExecutionOwner {
        turn_id: Some("other-turn".into()),
        ..owner.clone()
    };
    assert_eq!(ctx.pending_approval_guidance.take(&wrong_turn), None);
    assert_eq!(
        ctx.pending_approval_guidance.take(&owner).as_deref(),
        Some("use grep before writing")
    );
    assert_eq!(ctx.pending_approval_guidance.take(&owner), None);
    chat1.shutdown_history().await.unwrap();

    // 2. Untrusted `Once` path preserves Task 1 UntrustedWorkspace constraint and accepts guidance.
    let perm_once = GuidanceScriptedPermission::new(
        [],
        [tools::ApprovalReply::DenyWithGuidance(
            "ask user to trust workspace".into(),
        )],
    );
    perm_once.set_bypass(true);
    let (mut untrusted_ctx, chat2, _rx2) = turn_ctx(
        cwd.clone(),
        perm_once.clone(),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    untrusted_ctx.executor_session_id = "sess-guidance".into();
    *untrusted_ctx.current_turn_id.lock().unwrap() = Some("turn-1".into());
    untrusted_ctx.workspace = Some(ws);
    untrusted_ctx.workspace_trust_source =
        Some(StaticTrustSource::new(shell::WorkspaceTrust::Untrusted));

    let res_once = execute_tool_calls(
        vec![tool_call(
            "call-untrusted",
            "write_file",
            &serde_json::json!({ "file_path": target_a, "content": "z" }).to_string(),
        )],
        &untrusted_ctx,
        &cancel,
        &untrusted_ctx.bridge.snapshot(),
    )
    .await;
    assert!(matches!(
        res_once,
        ToolBatch::Stop(TurnOutcome::PermissionDenied)
    ));
    assert_eq!(perm_once.once_seen.lock().unwrap().len(), 1);
    assert!(matches!(
        perm_once.once_seen.lock().unwrap()[0].reason,
        tools::OnceApprovalReason::UntrustedWorkspace
    ));
    assert!(!perm_once.once_seen.lock().unwrap()[0]
        .host_preview()
        .expect("once request must expose validated host preview")
        .requirement
        .allows_reusable());
    assert_eq!(perm_once.grants_recorded.load(Ordering::SeqCst), 0);
    assert_eq!(
        untrusted_ctx
            .pending_approval_guidance
            .take(&owner)
            .as_deref(),
        Some("ask user to trust workspace")
    );
    chat2.shutdown_history().await.unwrap();

    // 3. Cancelled token must reject recording guidance.
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let perm_cancel = GuidanceScriptedPermission::new(
        [tools::ApprovalReply::DenyWithGuidance(
            "after cancel".into(),
        )],
        [],
    );
    let (mut cancel_ctx, chat3, _rx3) = turn_ctx(
        cwd,
        perm_cancel,
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    cancel_ctx.executor_session_id = "sess-guidance".into();
    *cancel_ctx.current_turn_id.lock().unwrap() = Some("turn-1".into());
    let res_cancel = execute_tool_calls(
        vec![tool_call(
            "call-cancelled",
            "write_file",
            &serde_json::json!({ "file_path": target_a, "content": "c" }).to_string(),
        )],
        &cancel_ctx,
        &cancelled,
        &cancel_ctx.bridge.snapshot(),
    )
    .await;
    assert!(matches!(
        res_cancel,
        ToolBatch::Stop(TurnOutcome::Cancelled)
    ));
    assert_eq!(cancel_ctx.pending_approval_guidance.take(&owner), None);
    chat3.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guidance_batch_rejection_harvests_started_keeps_plain_n_empty_and_rejects_cancelled_allow_session(
) {
    struct GatedReplyPerm {
        inner: AtomicPermission,
        reply: Mutex<Option<tools::ApprovalReply<PermissionDecision>>>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        asks: AtomicUsize,
        grants_recorded: AtomicUsize,
    }

    impl GatedReplyPerm {
        fn new(
            reply: tools::ApprovalReply<PermissionDecision>,
            entered: Arc<Notify>,
            release: Arc<Notify>,
        ) -> Arc<Self> {
            Arc::new(Self {
                inner: AtomicPermission::deny_by_default(),
                reply: Mutex::new(Some(reply)),
                entered,
                release,
                asks: AtomicUsize::new(0),
                grants_recorded: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl PermissionHandle for GatedReplyPerm {
        async fn request(
            &self,
            _name: &str,
            _summary: &str,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            PermissionDecision::Deny
        }

        async fn request_preview(
            &self,
            _name: &str,
            _preview: &tools::PermissionPreview,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            PermissionDecision::Deny
        }

        async fn request_preview_reply(
            &self,
            _name: &str,
            _preview: &tools::PermissionPreview,
            _grant: Option<PermissionGrant>,
        ) -> tools::ApprovalReply<PermissionDecision> {
            self.asks.fetch_add(1, Ordering::SeqCst);
            let released = self.release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            self.entered.notify_one();
            released.await;
            self.reply
                .lock()
                .unwrap()
                .take()
                .unwrap_or(tools::ApprovalReply::Decision(PermissionDecision::Deny))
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
            self.grants_recorded.fetch_add(1, Ordering::SeqCst);
            self.inner.grant(grant);
        }
        fn is_granted(&self, grant: &PermissionGrant) -> bool {
            self.inner.is_granted(grant)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let existing = cwd.join("existing.txt");
    let target_a = cwd.join("a.txt");
    let target_b = cwd.join("b.txt");
    std::fs::write(&existing, "started-harvested").unwrap();
    let owner = protocol::ExecutionOwner {
        session_id: "sess-batch".into(),
        executor_id: Some("sess-batch".into()),
        turn_id: Some("turn-batch".into()),
    };

    // 1. Mixed parallel batch: 1 already-started read_file + 1 pending 'c' write_file + 1 unstarted write_file.
    let entered1 = Arc::new(Notify::new());
    let release1 = Arc::new(Notify::new());
    let perm1 = GatedReplyPerm::new(
        tools::ApprovalReply::DenyWithGuidance("use alternative file".into()),
        Arc::clone(&entered1),
        Arc::clone(&release1),
    );
    let mut policy1 = empty_policy();
    policy1.writable_roots = vec![cwd.clone()];
    let (mut ctx1, chat1, mut rx1) = turn_ctx(
        cwd.clone(),
        perm1.clone(),
        policy1,
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    ctx1.executor_session_id = "sess-batch".into();
    *ctx1.current_turn_id.lock().unwrap() = Some("turn-batch".into());
    ctx1.pending_approval_guidance.begin_turn(&owner);

    let cancel1 = CancellationToken::new();
    let calls = vec![
        tool_call(
            "call-started",
            "read_file",
            &serde_json::json!({ "file_path": existing.to_string_lossy() }).to_string(),
        ),
        tool_call(
            "call-c",
            "write_file",
            &serde_json::json!({ "file_path": target_a.to_string_lossy(), "content": "a" })
                .to_string(),
        ),
        tool_call(
            "call-unstarted",
            "write_file",
            &serde_json::json!({ "file_path": target_b.to_string_lossy(), "content": "b" })
                .to_string(),
        ),
    ];
    let ctx1_run = ctx1.clone();
    let cancel1_run = cancel1.clone();
    let exec = tokio::spawn(async move {
        execute_tool_calls(calls, &ctx1_run, &cancel1_run, &ctx1_run.bridge.snapshot()).await
    });

    timeout(Duration::from_secs(2), entered1.notified())
        .await
        .expect("call-c must enter permission ask");
    let mut events = Vec::new();
    recv_until(&mut rx1, &mut events, |ev| {
        matches!(
            ev,
            SessionEvent::ToolFinished {
                call_id,
                outcome: InvocationOutcome::Succeeded,
                ..
            } if call_id == "call-started"
        )
    })
    .await;
    release1.notify_one();

    let batch1 = timeout(Duration::from_secs(2), exec)
        .await
        .expect("batch1 finished")
        .unwrap();
    assert!(matches!(
        batch1,
        ToolBatch::Stop(TurnOutcome::PermissionDenied)
    ));
    assert_eq!(perm1.asks.load(Ordering::SeqCst), 1);
    assert!(!target_b.exists(), "unstarted call-b must not execute");
    assert_eq!(
        ctx1.pending_approval_guidance.take(&owner).as_deref(),
        Some("use alternative file")
    );
    let items = chat1.items().await.unwrap();
    assert!(
        items.iter().any(|item| matches!(
            item,
            ConversationItem::ToolResult(r)
                if r.tool_call_id == "call-started"
                    && r.ok == Some(true)
                    && r.content.contains("started-harvested")
        )),
        "started call-started result must be harvested into chat history: {items:?}"
    );
    assert!(
        items.iter().any(|item| matches!(
            item,
            ConversationItem::ToolResult(r) if r.tool_call_id == "call-c" && r.ok == Some(false)
        )),
        "denied call-c must record failure result: {items:?}"
    );
    assert!(
        items.iter().any(|item| matches!(
            item,
            ConversationItem::ToolResult(r)
                if r.tool_call_id == "call-unstarted" && r.ok == Some(false)
        )),
        "unstarted call-unstarted must be rejected without execution: {items:?}"
    );
    chat1.shutdown_history().await.unwrap();

    // 2. Plain `n` (`PermissionDecision::Deny`) leaves zero guidance.
    let entered2 = Arc::new(Notify::new());
    let release2 = Arc::new(Notify::new());
    release2.notify_one();
    let perm2 = GatedReplyPerm::new(
        tools::ApprovalReply::Decision(PermissionDecision::Deny),
        entered2,
        release2,
    );
    let mut policy2 = empty_policy();
    policy2.writable_roots = vec![cwd.clone()];
    let (mut ctx2, chat2, _rx2) =
        turn_ctx(cwd.clone(), perm2, policy2, Arc::new(ToolBridge::mvp())).await;
    ctx2.executor_session_id = "sess-batch".into();
    *ctx2.current_turn_id.lock().unwrap() = Some("turn-batch".into());
    ctx2.pending_approval_guidance.begin_turn(&owner);
    let batch2 = execute_tool_calls(
        vec![tool_call(
            "call-plain-n",
            "write_file",
            &serde_json::json!({ "file_path": target_a.to_string_lossy(), "content": "n" })
                .to_string(),
        )],
        &ctx2,
        &CancellationToken::new(),
        &ctx2.bridge.snapshot(),
    )
    .await;
    assert!(matches!(
        batch2,
        ToolBatch::Stop(TurnOutcome::PermissionDenied)
    ));
    assert_eq!(ctx2.pending_approval_guidance.take(&owner), None);
    chat2.shutdown_history().await.unwrap();

    // 3. Cancelled / expired `a` (`AllowSession`) must NEVER write a grant.
    let entered3 = Arc::new(Notify::new());
    let release3 = Arc::new(Notify::new());
    let perm3 = GatedReplyPerm::new(
        tools::ApprovalReply::Decision(PermissionDecision::AllowSession),
        Arc::clone(&entered3),
        Arc::clone(&release3),
    );
    let mut policy3 = empty_policy();
    policy3.writable_roots = vec![cwd.clone()];
    let (mut ctx3, chat3, _rx3) = turn_ctx(
        cwd.clone(),
        perm3.clone(),
        policy3,
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    ctx3.executor_session_id = "sess-batch".into();
    *ctx3.current_turn_id.lock().unwrap() = Some("turn-batch".into());
    ctx3.pending_approval_guidance.begin_turn(&owner);
    let cancel3 = CancellationToken::new();
    let ctx3_run = ctx3.clone();
    let cancel3_run = cancel3.clone();
    let target_a_str = target_a.to_string_lossy().into_owned();
    let target_a_move = target_a_str.clone();
    let exec3 = tokio::spawn(async move {
        execute_tool_calls(
            vec![tool_call(
                "call-stale-a",
                "write_file",
                &serde_json::json!({ "file_path": target_a_move, "content": "a" }).to_string(),
            )],
            &ctx3_run,
            &cancel3_run,
            &ctx3_run.bridge.snapshot(),
        )
        .await
    });
    timeout(Duration::from_secs(2), entered3.notified())
        .await
        .expect("call-stale-a must enter permission ask");
    cancel3.cancel();
    release3.notify_one();
    let batch3 = timeout(Duration::from_secs(2), exec3)
        .await
        .expect("batch3 finished")
        .unwrap();
    assert!(matches!(batch3, ToolBatch::Stop(TurnOutcome::Cancelled)));
    assert_eq!(perm3.grants_recorded.load(Ordering::SeqCst), 0);
    assert!(!perm3.is_granted(&PermissionGrant::Path {
        tool: "write_file".into(),
        path: target_a_str,
    }));
    chat3.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn untrusted_parallel_bash_skips_later_calls_after_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let perm = OnceTrackingPermission::new([Some(false), Some(true)]);
    let (mut ctx, chat, mut rx) = turn_ctx(
        cwd,
        perm.clone(),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    *ctx.change_turn.lock().unwrap() = "turn-parallel-bash".into();
    ctx.executor_session_id = "session-parallel-bash".into();
    ctx.workspace = Some(ws);
    ctx.workspace_trust_source = Some(StaticTrustSource::new(shell::WorkspaceTrust::Untrusted));

    let cancel = CancellationToken::new();
    let batch = run_tool_calls(
        vec![
            tool_call("bash-0", "bash", r#"{"command":"echo first"}"#),
            tool_call("bash-1", "bash", r#"{"command":"echo second"}"#),
        ],
        &ctx,
        &cancel,
    )
    .await;
    assert!(matches!(
        batch,
        ToolBatch::Stop(TurnOutcome::PermissionDenied)
    ));
    let outcomes = drain_outcomes(&mut rx);
    assert_eq!(outcome_for(&outcomes, "bash-0"), InvocationOutcome::Denied);
    assert_eq!(outcome_for(&outcomes, "bash-1"), InvocationOutcome::Skipped);
    assert_eq!(perm.once_count(), 1);
    chat.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn bg_contract_wait_evidence_persisted() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let id =
        bridge
            .tasks
            .insert_test_task("exit 7", Default::default(), tools::TaskStatus::Running);
    bridge
        .tasks
        .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
        .unwrap();
    let (ctx, chat, _rx) = turn_ctx(
        dir.path().to_owned(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        bridge,
    )
    .await;
    let args = serde_json::json!({"task_id":id}).to_string();
    run_tool_calls(
        vec![
            tool_call("stop", "kill_task", &args),
            tool_call("get", "get_task_output", &args),
        ],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    let rows = persisted_results(&chat).await;
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert!(
            row.3
                .contains(&format!("{id} termination_reason: exited (7)")),
            "{row:?}"
        );
    }
}

#[tokio::test]
async fn bg_contract_wait_evidence_writer_barrier() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let tasks = bridge.tasks.clone();
    let id = tasks.insert_test_task("exit 7", Default::default(), tools::TaskStatus::Running);
    let (ctx, chat, _rx) = turn_ctx(
        dir.path().to_owned(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        bridge,
    )
    .await;
    tasks.force_reclaim_undelivered_slot(&id);
    let gate = chat::arm_writer_pause_for_test(&chat.path(), chat::WriterPause::HistoryStreamWrite);
    let args = serde_json::json!({"task_id":id,"timeout_ms":5}).to_string();
    let handle = tokio::spawn(async move {
        run_tool_calls(
            vec![tool_call("wait", "get_task_output", &args)],
            &ctx,
            &CancellationToken::new(),
        )
        .await
    });
    let entered = timeout(Duration::from_secs(5), gate.wait_entered()).await;
    tasks
        .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
        .unwrap();
    gate.release();
    entered.unwrap();
    assert!(matches!(handle.await.unwrap(), ToolBatch::Continue));
    let items = chat.items().await.unwrap();
    let ConversationItem::ToolResult(row) = items.last().unwrap() else {
        panic!("missing result")
    };
    assert!(!row.content.contains("exited (7)"));
    let obs = &row.display.as_ref().unwrap()["task_observations"][0];
    assert_eq!(obs["wait_timed_out"], true);
    assert!(obs["visible_proof"].is_null());
    assert!(tasks.record_snapshot(&id).unwrap().needs_model_delivery);
}

#[tokio::test]
async fn bg_contract_wait_evidence_deferred_stream() {
    use shell::session::tool_calls::StreamToolDispatcher;
    let dir = tempfile::tempdir().unwrap();
    let bridge =
        Arc::new(ToolBridge::mvp().with_tools_config(
            tools::ToolsConfig::default().with_mode(tools::ToolsLoadMode::Catalog),
        ));
    let id =
        bridge
            .tasks
            .insert_test_task("exit 7", Default::default(), tools::TaskStatus::Exited(7));
    let (ctx, chat, _rx) = turn_ctx(
        dir.path().to_owned(),
        Arc::new(AtomicPermission::allow_all()),
        empty_policy(),
        bridge,
    )
    .await;
    let cancel = CancellationToken::new();
    run_tool_calls(
        vec![tool_call(
            "search",
            "tool_search",
            r#"{"query":"select:get_task_output, kill_task"}"#,
        )],
        &ctx,
        &cancel,
    )
    .await;
    let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &ctx.bridge.snapshot());
    let calls: Vec<_> = ["get_task_output", "kill_task"]
        .into_iter()
        .map(|name| {
            let call = tool_call(
                name,
                "tool_call",
                &serde_json::json!({"name":name,"arguments":{"task_id":id}}).to_string(),
            );
            dispatcher.push(call.clone());
            call
        })
        .collect();
    assert!(matches!(
        dispatcher.finish_batch(calls).await,
        ToolBatch::Continue
    ));
    let items = chat.items().await.unwrap();
    let mut count = 0;
    for item in items.iter() {
        let ConversationItem::ToolResult(row) = item else {
            continue;
        };
        if row.tool_call_id == "search" {
            continue;
        }
        let obs = &row.display.as_ref().unwrap()["task_observations"][0];
        assert_eq!(obs["bridged"], true, "{row:?}");
        assert_eq!(obs["tool_call_id"], row.tool_call_id);
        assert_eq!(obs["task_id"], id);
        assert_eq!(obs["exit_code"], 7);
        assert!(obs["visible_proof"].is_object());
        count += 1;
    }
    assert_eq!(count, 2);
}
