//! End-to-end loop: spawn, send, wait, interrupt, unload, and load again.
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use protocol::{
    AgentMessageItem, AgentMessageKind, ApiBackend, AuthScheme, ConversationItem,
    ConversationRequest, ConversationResponse, ThinkingLevel, ToolCall,
};
use sampler::{scripted_handle, SamplerConfig, SamplingEvent, ScriptedResponse};
use shell::{
    AgentHost, ChildConfigResolver, ChildSessionConfig, ConfigRef, ConfigSourceRef, FollowUpRoute,
    PersistedChildConfig, ProviderOrigin, ReloadConfigError, SessionCommand, SessionHandle,
    SessionWiring, SubagentOrigins, TurnOutcome,
};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{
    AgentControl, AgentMessageMode, AgentSnapshot, AgentStatus, AtomicPermission, FileOpLock,
    PermissionDecision, PermissionGrant, PermissionHandle, PermissionPreview,
};

const NOTICE_CAP: usize = 8 * 1024;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_e2e_spawn_send_wait_unload() {
    let dir = tempfile::tempdir().expect("temp");
    let cwd = dir.path().to_path_buf();
    let seg1 = format!("ALPHA-SEG-1-{}", "Q".repeat(9_000));
    assert!(seg1.len() > NOTICE_CAP);

    let parent_hold_started = Arc::new(Notify::new());
    let parent_hold_release = Arc::new(Notify::new());
    let parent_done_started = Arc::new(Notify::new());
    let parent_done_release = Arc::new(Notify::new());
    let alpha_seg1_started = Arc::new(Notify::new());
    let alpha_seg1_release = Arc::new(Notify::new());
    let alpha_seg2_started = Arc::new(Notify::new());
    let alpha_seg2_release = Arc::new(Notify::new());
    let beta_held_started = Arc::new(Notify::new());
    let beta_held_release = Arc::new(Notify::new());

    let plans = Arc::new(Mutex::new(VecDeque::from([
        vec![
            gated_text(
                Arc::clone(&alpha_seg1_started),
                Arc::clone(&alpha_seg1_release),
                &seg1,
            ),
            gated_text(
                Arc::clone(&alpha_seg2_started),
                Arc::clone(&alpha_seg2_release),
                "ALPHA-SEG-2",
            ),
            super::completed("ALPHA-SEG-3"),
        ],
        vec![
            tool_call(
                "call-write",
                "write_file",
                "{\"file_path\":\"child-write.txt\",\"content\":\"from-beta\"}",
            ),
            gated_text(
                Arc::clone(&beta_held_started),
                Arc::clone(&beta_held_release),
                "BETA-HELD",
            ),
        ],
        vec![super::completed("filler-c")],
        vec![super::completed("filler-d")],
        vec![super::completed("filler-e")],
        vec![super::completed("ALPHA-RELOADED")],
    ])));
    let (sampler, probe) = scripted_handle(vec![
        tool_call(
            "call-spawn-a",
            "spawn_agent",
            r#"{"task_name":"alpha","message":"alpha task","fork_turns":"none"}"#,
        ),
        tool_call(
            "call-spawn-b",
            "spawn_agent",
            r#"{"task_name":"beta","message":"beta task","fork_turns":"none"}"#,
        ),
        gated_tool(
            Arc::clone(&parent_hold_started),
            Arc::clone(&parent_hold_release),
            "call-wait",
            "wait_agent",
            r#"{"timeout_ms":5000}"#,
        ),
        gated_text(
            Arc::clone(&parent_done_started),
            Arc::clone(&parent_done_release),
            "parent-kept-going",
        ),
    ]);
    let permission = Arc::new(ScriptedPermission::new());
    let route = plain_route();
    let mut providers = BTreeMap::new();
    providers.insert(
        "startup".to_string(),
        ProviderOrigin {
            config_ref: ConfigRef {
                source: ConfigSourceRef::Builtin {
                    name: "startup".into(),
                    version: "1".into(),
                },
                selector: "provider:startup".into(),
                revision: "rev1".into(),
            },
            credential_refs: Vec::new(),
        },
    );
    let origins = SubagentOrigins {
        providers,
        mcp: BTreeMap::new(),
    };
    let parent = open_root(
        &cwd,
        SessionWiring::new(protocol::ProviderScope::new(
            ApiBackend::ChatCompletions,
            "startup",
            "startup-model",
        ))
        .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
        .with_active_route(route)
        .with_file_op_lock(FileOpLock::new())
        .with_policy(super::marker_policy(cwd.clone()))
        // Alpha, beta and both fillers must occupy all slots before eviction.
        .with_max_resident_subagents(4)
        .with_wait_bounds(super::fast_wait_bounds())
        .with_child_config_resolver(Arc::new(RebuildResolver))
        .with_subagent_origins(origins)
        .with_child_sampler_factory(move |_config| {
            let scripts = plans
                .lock()
                .expect("plans")
                .pop_front()
                .unwrap_or_else(|| vec![super::completed("unused")]);
            scripted_handle(scripts).0
        })
        .with_sampler_override(sampler),
        Arc::clone(&permission) as Arc<dyn PermissionHandle>,
    )
    .await;
    let control = parent.agent_control().expect("real manager");
    let prompt = begin_prompt(&parent, "e2e");

    timeout(Duration::from_secs(20), parent_hold_started.notified())
        .await
        .expect("parent continued before the children finished");
    assert_eq!(probe.submits.load(Ordering::SeqCst), 3);
    let continued = probe
        .captured_requests()
        .last()
        .cloned()
        .expect("third parent request");
    assert_tool_pairing(&continued);
    let paths = spawned_paths(&continued);
    assert_eq!(
        paths.len(),
        2,
        "parent did not start two children: {continued:?}"
    );
    let alpha = paths[0].clone();
    let beta = paths[1].clone();
    assert_eq!(alpha, "/root/alpha");
    assert_eq!(beta, "/root/beta");
    let alpha_running = snap(&control, &alpha).await;
    let beta_running = snap(&control, &beta).await;
    assert_eq!(
        alpha_running.status,
        AgentStatus::Running,
        "{alpha_running:?}"
    );
    assert_eq!(
        beta_running.status,
        AgentStatus::Running,
        "{beta_running:?}"
    );
    assert!(alpha_running.resident && beta_running.resident);
    assert!(!continued_text(&continued).contains("ALPHA-SEG-1"));
    timeout(Duration::from_secs(15), alpha_seg1_started.notified())
        .await
        .expect("alpha segment started");

    timeout(Duration::from_secs(15), async {
        loop {
            if permission.previews().iter().any(|preview| {
                preview.source_agent_path.as_deref() == Some(beta.as_str())
                    && preview.source_session_id.as_deref()
                        == Some(beta_running.session_id.as_str())
                    && preview.summary.contains(&beta)
            }) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("permission preview with the child path and session id");

    control
        .send_agent_message(
            &alpha,
            "queued-one".into(),
            AgentMessageMode::Queue,
            Some("parent-turn"),
            "call-q1",
            &CancellationToken::new(),
        )
        .await
        .expect("queue first follow-up");
    assert!(control.has_open_agents());
    assert_eq!(
        snap(&control, &alpha).await.status,
        AgentStatus::Running,
        "queue must not cancel the running segment"
    );

    alpha_seg1_release.notify_one();
    timeout(Duration::from_secs(15), alpha_seg2_started.notified())
        .await
        .expect("queued segment started");
    control
        .send_agent_message(
            &alpha,
            "queued-two".into(),
            AgentMessageMode::Queue,
            Some("parent-turn"),
            "call-q2",
            &CancellationToken::new(),
        )
        .await
        .expect("queue second follow-up");
    assert_eq!(
        snap(&control, &alpha).await.status,
        AgentStatus::Running,
        "a queued segment keeps the aggregate status running"
    );
    assert!(
        agent_messages(&parent).await.is_empty(),
        "NodeInbox must wait for turn safe point instead of mutating mid-sample"
    );
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        3,
        "a TurnResult delivered during an active parent turn must not wake a second turn"
    );

    parent_hold_release.notify_one();
    timeout(Duration::from_secs(20), parent_done_started.notified())
        .await
        .expect("request after wait");
    let after_wait = probe
        .captured_requests()
        .last()
        .cloned()
        .expect("post-wait request");
    assert_tool_pairing(&after_wait);
    let wait_body = tool_result(&after_wait, "call-wait");
    assert!(!wait_body.contains("ALPHA-SEG"), "{wait_body}");
    assert_ne!(wait_body, "interrupted");
    let waited: serde_json::Value = serde_json::from_str(wait_body).expect("wait json");
    assert!(waited.get("message").is_some(), "{waited}");
    assert_eq!(waited["timed_out"], false, "{waited}");
    let seg1_msg = agent_messages(&parent)
        .await
        .into_iter()
        .find(|msg| {
            msg.sender_path == alpha
                && msg.kind == AgentMessageKind::TurnResult
                && msg.body.starts_with("ALPHA-SEG-1-")
        })
        .expect("first segment TurnResult drained at post-tool safe point");
    assert!(seg1_msg.truncated, "{seg1_msg:?}");
    assert!(seg1_msg.body.len() <= NOTICE_CAP);
    assert!(seg1_msg.body.len() < seg1.len());
    assert!(seg1.starts_with(&seg1_msg.body));
    assert!(
        after_wait.items.iter().any(|item| matches!(
            item,
            ConversationItem::AgentMessage(msg)
                if msg.sender_path == alpha && msg.body == seg1_msg.body
        )),
        "bounded segment result missing from the next parent request"
    );
    for encoded in [
        protocol::messages::encode_messages(&after_wait).expect("messages"),
        protocol::encode_chat_completions(&after_wait).expect("chat"),
        protocol::responses::encode_responses(&after_wait).expect("responses"),
    ] {
        let blob = serde_json::to_string(&encoded).unwrap();
        assert!(!blob.contains("\"content\":\"interrupted\""), "{blob}");
        assert!(!blob.contains("\"content\": \"interrupted\""), "{blob}");
    }

    let second = timeout(
        Duration::from_secs(2),
        control.wait_agent(1, &CancellationToken::new()),
    )
    .await
    .expect("timeout 1 blocked instead of returning")
    .expect("second wait");
    assert!(
        second.timed_out,
        "second wait must time out after backlog claimed: {second:?}"
    );

    alpha_seg2_release.notify_one();
    let finished = timeout(Duration::from_secs(15), async {
        loop {
            let row = snap(&control, &alpha).await;
            if row.status == AgentStatus::Completed && row.message.as_deref() == Some("ALPHA-SEG-3")
            {
                return row;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queued segments completed");
    assert!(finished.resident && finished.resumable, "{finished:?}");

    timeout(Duration::from_secs(15), beta_held_started.notified())
        .await
        .expect("beta still running");
    assert!(control.has_open_agents());
    let resident_before = resident_count(&control).await;
    let interrupted = timeout(
        Duration::from_secs(15),
        control.interrupt_agent(&beta, None, "int-beta", &CancellationToken::new()),
    )
    .await
    .expect("interrupt hung")
    .expect("interrupt");
    assert_eq!(interrupted.previous_status, AgentStatus::Running);
    let beta_after = snap(&control, &beta).await;
    assert!(
        beta_after.resident,
        "interrupt freed the resident slot: {beta_after:?}"
    );
    assert_eq!(beta_after.status, AgentStatus::Interrupted);
    assert_eq!(resident_count(&control).await, resident_before);
    assert!(
        !control.has_open_agents(),
        "has_open_agents must be false once all children are Completed/Interrupted"
    );

    for (name, message) in [("filler_c", "filler-c"), ("filler_d", "filler-d")] {
        let spawned = control
            .spawn_agent(
                name,
                message.into(),
                None,
                Some(tools::ForkTurns::None),
                None,
                None,
                None,
                &format!("call-{name}"),
                &CancellationToken::new(),
            )
            .await
            .expect(name);
        wait_status(&control, &spawned.task_name, AgentStatus::Completed).await;
    }
    assert!(snap(&control, &alpha).await.resident, "alpha left early");
    let evictor = control
        .spawn_agent(
            "filler_e",
            "filler-e".into(),
            None,
            Some(tools::ForkTurns::None),
            None,
            None,
            None,
            "call-filler_e",
            &CancellationToken::new(),
        )
        .await
        .expect("spawn that unloads the oldest idle child");
    wait_status(&control, &evictor.task_name, AgentStatus::Completed).await;
    let unloaded = snap(&control, &alpha).await;
    assert!(!unloaded.resident, "{unloaded:?}");
    assert!(unloaded.resumable, "{unloaded:?}");
    assert_eq!(unloaded.status, AgentStatus::Completed);

    let reloaded = control
        .send_agent_message(
            &alpha,
            "load again".into(),
            AgentMessageMode::Steer,
            None,
            "call-reload-alpha",
            &CancellationToken::new(),
        )
        .await
        .expect("reload");
    assert!(reloaded.accepted && !reloaded.message_id.is_empty());
    assert!(
        snap(&control, &alpha).await.resident,
        "send did not load the unloaded runtime"
    );
    let restored = timeout(Duration::from_secs(15), async {
        loop {
            let row = snap(&control, &alpha).await;
            if row.status == AgentStatus::Completed
                && row.message.as_deref() == Some("ALPHA-RELOADED")
            {
                return row;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reloaded result");
    assert!(restored.resident && restored.resumable, "{restored:?}");
    assert!(!control.has_open_agents());

    parent_done_release.notify_one();
    beta_held_release.notify_one();
    let outcome = timeout(Duration::from_secs(20), prompt)
        .await
        .expect("parent prompt")
        .expect("parent actor");
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    timeout(Duration::from_secs(15), async {
        loop {
            let rows = agent_messages(&parent).await;
            let kept_first = rows
                .iter()
                .any(|msg| msg.sender_path == alpha && msg.body == seg1_msg.body);
            let has_two = rows
                .iter()
                .any(|msg| msg.sender_path == alpha && msg.body == "ALPHA-SEG-2");
            let has_three = rows
                .iter()
                .any(|msg| msg.sender_path == alpha && msg.body == "ALPHA-SEG-3");
            let has_reloaded = rows
                .iter()
                .any(|msg| msg.sender_path == alpha && msg.body == "ALPHA-RELOADED");
            if kept_first && has_two && has_three && has_reloaded {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queued and reloaded TurnResults flushed after parent turn end");
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        4,
        "idle TurnResult flush must not trigger another parent turn"
    );
    parent.shutdown_subagents().await.expect("children");
    parent.shutdown().await.expect("parent");
}

fn spawned_paths(request: &ConversationRequest) -> Vec<String> {
    let mut paths = Vec::new();
    for item in &request.items {
        let ConversationItem::ToolResult(result) = item else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&result.content) else {
            continue;
        };
        if let Some(path) = value.get("task_name").and_then(|v| v.as_str()) {
            paths.push(path.to_string());
        }
    }
    paths
}

fn tool_result<'a>(request: &'a ConversationRequest, id: &str) -> &'a str {
    request
        .items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(result) if result.tool_call_id == id => {
                Some(result.content.as_str())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing tool result {id}"))
}

fn continued_text(request: &ConversationRequest) -> String {
    request
        .items
        .iter()
        .map(|item| match item {
            ConversationItem::ToolResult(result) => result.content.clone(),
            ConversationItem::AgentMessage(msg) => msg.body.clone(),
            ConversationItem::Assistant(assistant) => assistant.content.clone(),
            _ => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_tool_pairing(request: &ConversationRequest) {
    let mut pending = Vec::new();
    for item in &request.items {
        match item {
            ConversationItem::Assistant(assistant) => {
                assert!(
                    pending.is_empty(),
                    "unpaired tool calls before the next assistant: {pending:?}"
                );
                pending.extend(assistant.tool_calls.iter().map(|call| call.id.clone()));
            }
            ConversationItem::ToolResult(result) => {
                assert_ne!(result.content, "interrupted", "{result:?}");
                let position = pending.iter().position(|id| id == &result.tool_call_id);
                assert!(
                    position.is_some(),
                    "tool result {} has no matching call",
                    result.tool_call_id
                );
                pending.remove(position.expect("position"));
            }
            _ => {}
        }
    }
    assert!(pending.is_empty(), "unpaired tool calls: {pending:?}");
}

async fn agent_messages(handle: &SessionHandle) -> Vec<AgentMessageItem> {
    handle
        .items()
        .await
        .expect("parent items")
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(msg) => Some(msg.clone()),
            _ => None,
        })
        .collect()
}

async fn snap(control: &Arc<dyn AgentControl>, path: &str) -> AgentSnapshot {
    control
        .snapshots()
        .await
        .expect("snapshots")
        .into_iter()
        .find(|snap| snap.canonical_path == path)
        .unwrap_or_else(|| panic!("missing {path}"))
}

async fn resident_count(control: &Arc<dyn AgentControl>) -> usize {
    control
        .snapshots()
        .await
        .expect("snapshots")
        .into_iter()
        .filter(|snap| snap.resident && snap.canonical_path != "/root")
        .count()
}

async fn wait_status(
    control: &Arc<dyn AgentControl>,
    path: &str,
    status: AgentStatus,
) -> AgentSnapshot {
    let control = Arc::clone(control);
    let path = path.to_string();
    let label = path.clone();
    timeout(Duration::from_secs(15), async move {
        loop {
            if let Ok(snaps) = control.snapshots().await {
                if let Some(snap) = snaps.into_iter().find(|snap| snap.canonical_path == path) {
                    if snap.status == status {
                        return snap;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label} to become {status:?}"))
}

fn begin_prompt(handle: &SessionHandle, name: &str) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: format!("prompt-{name}"),
        text: name.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
    });
    rx
}

async fn open_root(
    cwd: &std::path::Path,
    wiring: SessionWiring,
    permission: Arc<dyn PermissionHandle>,
) -> SessionHandle {
    AgentHost::new_session_with_max_turns(
        cwd.to_path_buf(),
        dummy_sampler(),
        permission,
        None,
        None,
        wiring,
    )
    .await
    .expect("session")
}

fn dummy_sampler() -> SamplerConfig {
    SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: None,
        model: "startup-model".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::None,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: 32_000,
        context_window_overridden: true,
        max_completion_tokens: 1_024,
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
        provider_scope: protocol::ProviderScope::new(
            ApiBackend::ChatCompletions,
            "startup",
            "startup-model",
        ),
    }
}

fn plain_route() -> shell::RouteSnapshot {
    super::route_snapshot(
        "startup",
        super::endpoint(
            "startup-model",
            "https://startup.example/v1",
            32_000,
            1_024,
            None,
        ),
        false,
        None,
    )
}

fn gated_text(started: Arc<Notify>, release: Arc<Notify>, text: &str) -> ScriptedResponse {
    ScriptedResponse::Gated {
        started,
        release,
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(text, Vec::new()),
        }],
    }
}

fn gated_tool(
    started: Arc<Notify>,
    release: Arc<Notify>,
    id: &str,
    name: &str,
    arguments: &str,
) -> ScriptedResponse {
    ScriptedResponse::Gated {
        started,
        release,
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: arguments.into(),
                }],
            ),
        }],
    }
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments: arguments.into(),
            }],
        ),
    }])
}

struct RebuildResolver;

#[async_trait]
impl ChildConfigResolver for RebuildResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        if matches!(saved.provider.source, ConfigSourceRef::Ephemeral) {
            return Err(ReloadConfigError::EphemeralConfig);
        }
        let route = super::route_snapshot(
            &saved.route.provider_id,
            super::endpoint(
                &saved.route.model_id,
                &saved.route.base_url,
                saved.route.context_window,
                saved.route.max_completion_tokens,
                None,
            ),
            saved.route.reasoning,
            saved.route.thinking_level,
        );
        Ok(ChildSessionConfig {
            cwd: saved.cwd.clone(),
            prompt_profile: agent::PromptProfile::default(),
            route: route.clone(),
            routes: vec![route],
            thinking_level: saved.route.thinking_level,
            policy: saved
                .policy
                .to_policy()
                .map_err(|_| ReloadConfigError::ConfigChanged)?,
            mcp_servers: Default::default(),
            skills: saved.skills.clone(),
            discovery_roots: saved.discovery_roots.clone(),
            auto_compact_threshold_percent: saved.auto_compact_threshold_percent,
            max_turns: saved.max_turns,
            role: saved.to_role(),
            effective_tool_scope: saved.effective_tool_scope.clone(),
            can_background_bash: saved.can_background_bash,
            service_handoff: false,
            initial_items: None,
            fork_surface: None,
            reload_spec: saved.clone(),
        })
    }
}

struct ScriptedPermission {
    inner: AtomicPermission,
    previews: Mutex<Vec<PermissionPreview>>,
    bypass_sets: AtomicUsize,
    accept_sets: AtomicUsize,
}

impl ScriptedPermission {
    fn new() -> Self {
        Self {
            inner: AtomicPermission::deny_by_default(),
            previews: Mutex::new(Vec::new()),
            bypass_sets: AtomicUsize::new(0),
            accept_sets: AtomicUsize::new(0),
        }
    }

    fn previews(&self) -> Vec<PermissionPreview> {
        self.previews.lock().expect("previews").clone()
    }
}

#[async_trait]
impl PermissionHandle for ScriptedPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.request_preview(name, &PermissionPreview::new("", summary), grant)
            .await
    }

    async fn request_preview(
        &self,
        _name: &str,
        preview: &PermissionPreview,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.previews
            .lock()
            .expect("previews")
            .push(preview.clone());
        PermissionDecision::Allow
    }

    fn set_bypass(&self, on: bool) {
        self.bypass_sets.fetch_add(1, Ordering::SeqCst);
        self.inner.set_bypass(on);
    }

    fn bypass(&self) -> bool {
        self.inner.bypass()
    }

    fn set_accept_edits(&self, on: bool) {
        self.accept_sets.fetch_add(1, Ordering::SeqCst);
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
