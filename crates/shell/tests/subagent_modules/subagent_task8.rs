//! End-to-end loop: spawn, send, wait, interrupt, unload, and load again.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationRequest, ConversationResponse,
    SubagentNoticeItem, ThinkingLevel, ToolCall,
};
use sampler::{scripted_handle, SamplerConfig, SamplingEvent, ScriptedResponse};
use shell::{
    AgentHost, ChildConfigResolver, ChildSessionConfig, ConfigSourceRef, FollowUpRoute,
    PersistedChildConfig, ReloadConfigError, SessionCommand, SessionHandle, SessionWiring,
    TurnOutcome,
};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{
    AtomicPermission, FileOpLock, PermissionDecision, PermissionGrant, PermissionHandle,
    PermissionPreview, SubagentControl, SubagentDelivery, SubagentSnapshot, SubagentStatus,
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
                "{\"path\":\"child-write.txt\",\"content\":\"from-beta\"}",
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
            "spawn_subagent",
            "{\"message\":\"alpha task\"}",
        ),
        tool_call(
            "call-spawn-b",
            "spawn_subagent",
            "{\"message\":\"beta task\"}",
        ),
        gated_tool(
            Arc::clone(&parent_hold_started),
            Arc::clone(&parent_hold_release),
            "call-wait",
            "wait_subagent",
            "{\"timeout_ms\":0}",
        ),
        gated_text(
            Arc::clone(&parent_done_started),
            Arc::clone(&parent_done_release),
            "parent-kept-going",
        ),
    ]);
    let permission = Arc::new(ScriptedPermission::new());
    let route = plain_route();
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
        .with_child_config_resolver(Arc::new(RebuildResolver))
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
    let control = parent.subagent_control().expect("real manager");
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
    let ids = spawned_ids(&continued);
    assert_eq!(
        ids.len(),
        2,
        "parent did not start two children: {continued:?}"
    );
    let alpha = ids[0].clone();
    let beta = ids[1].clone();
    let alpha_running = snap(&control, &alpha).await;
    let beta_running = snap(&control, &beta).await;
    assert_eq!(
        alpha_running.status,
        SubagentStatus::Running,
        "{alpha_running:?}"
    );
    assert_eq!(
        beta_running.status,
        SubagentStatus::Running,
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
                preview.source_agent_id.as_deref() == Some(beta.as_str())
                    && preview.summary.contains(&beta)
            }) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("permission preview with the child id");

    control
        .send_message(
            &alpha,
            "queued-one".into(),
            SubagentDelivery::Queue,
            &CancellationToken::new(),
        )
        .await
        .expect("queue first follow-up");
    control
        .send_message(
            &alpha,
            "queued-two".into(),
            SubagentDelivery::Queue,
            &CancellationToken::new(),
        )
        .await
        .expect("queue second follow-up");
    assert_eq!(
        snap(&control, &alpha).await.status,
        SubagentStatus::Running,
        "queue must not cancel the running segment"
    );

    alpha_seg1_release.notify_one();
    let seg1_notice = timeout(Duration::from_secs(15), async {
        loop {
            if let Some(notice) = notices(&parent).await.into_iter().find(|notice| {
                notice.agent_id == alpha && notice.message.starts_with("ALPHA-SEG-1-")
            }) {
                return notice;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first segment notice");
    assert!(seg1_notice.result_truncated, "{seg1_notice:?}");
    assert!(seg1_notice.message.len() <= NOTICE_CAP);
    assert!(seg1_notice.message.len() < seg1.len());
    assert!(seg1.starts_with(&seg1_notice.message));
    assert_eq!(
        snap(&control, &alpha).await.status,
        SubagentStatus::Running,
        "a queued segment keeps the aggregate status running"
    );
    timeout(Duration::from_secs(15), alpha_seg2_started.notified())
        .await
        .expect("queued segment started");
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        3,
        "a parent notice must not wake the parent model"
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
    assert!(waited.get("message").is_none(), "{waited}");
    assert_eq!(waited["timed_out"], false, "{waited}");
    assert_eq!(waited["interrupted"], false, "{waited}");
    let updated = waited["updated"].as_array().expect("updated");
    assert!(!updated.is_empty(), "{waited}");
    assert!(
        updated.iter().any(|row| {
            row.get("message").is_none()
                && row["agent_id"] == alpha
                && row["status"] == "running"
                && row.as_object().is_some_and(|object| object.len() == 2)
        }),
        "{waited}"
    );
    assert!(
        after_wait.items.iter().any(|item| matches!(
            item,
            ConversationItem::SubagentNotice(notice)
                if notice.agent_id == alpha && notice.message == seg1_notice.message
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
        control.wait(0, &CancellationToken::new()),
    )
    .await
    .expect("timeout 0 blocked instead of returning")
    .expect("second wait");
    assert!(
        second.updated.is_empty(),
        "timeout 0 must claim the backlog once: {second:?}"
    );
    assert!(!second.timed_out && !second.interrupted, "{second:?}");

    alpha_seg2_release.notify_one();
    timeout(Duration::from_secs(15), async {
        loop {
            let rows = notices(&parent).await;
            let has_two = rows.iter().any(|notice| notice.message == "ALPHA-SEG-2");
            let has_three = rows.iter().any(|notice| notice.message == "ALPHA-SEG-3");
            let kept_first = rows
                .iter()
                .any(|notice| notice.message == seg1_notice.message);
            if has_two && has_three && kept_first {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("queued segment results");
    let finished = wait_status(&control, &alpha, SubagentStatus::Completed).await;
    assert!(finished.resident && finished.reloadable, "{finished:?}");

    timeout(Duration::from_secs(15), beta_held_started.notified())
        .await
        .expect("beta still running");
    let resident_before = resident_count(&control).await;
    let interrupted = timeout(Duration::from_secs(15), control.interrupt(&beta))
        .await
        .expect("interrupt hung")
        .expect("interrupt");
    assert_eq!(interrupted.previous_status, SubagentStatus::Running);
    assert_eq!(interrupted.status, SubagentStatus::Cancelled);
    assert_ne!(interrupted.status, SubagentStatus::Interrupted);
    let beta_after = snap(&control, &beta).await;
    assert!(
        beta_after.resident,
        "interrupt freed the resident slot: {beta_after:?}"
    );
    assert_eq!(beta_after.status, SubagentStatus::Cancelled);
    assert_eq!(resident_count(&control).await, resident_before);
    assert!(control.has_open_agents());

    for message in ["filler-c", "filler-d"] {
        let spawned = control
            .spawn(message.into(), &CancellationToken::new())
            .await
            .expect(message);
        wait_status(&control, &spawned.agent_id, SubagentStatus::Completed).await;
    }
    assert!(snap(&control, &alpha).await.resident, "alpha left early");
    let evictor = control
        .spawn("filler-e".into(), &CancellationToken::new())
        .await
        .expect("spawn that unloads the idle child");
    wait_status(&control, &evictor.agent_id, SubagentStatus::Completed).await;
    let unloaded = snap(&control, &alpha).await;
    assert!(!unloaded.resident, "{unloaded:?}");
    assert!(unloaded.reloadable, "{unloaded:?}");
    assert_eq!(unloaded.status, SubagentStatus::Completed);

    let reloaded = control
        .send_message(
            &alpha,
            "load again".into(),
            SubagentDelivery::Steer,
            &CancellationToken::new(),
        )
        .await
        .expect("reload");
    assert!(!reloaded.is_empty());
    assert!(
        snap(&control, &alpha).await.resident,
        "send did not load the unloaded runtime"
    );
    timeout(Duration::from_secs(15), async {
        loop {
            if notices(&parent)
                .await
                .iter()
                .any(|notice| notice.agent_id == alpha && notice.message == "ALPHA-RELOADED")
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reloaded result");
    let restored = wait_status(&control, &alpha, SubagentStatus::Completed).await;
    assert!(restored.resident && restored.reloadable, "{restored:?}");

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
    parent.shutdown_subagents().await.expect("children");
    parent.shutdown().await.expect("parent");
}

fn spawned_ids(request: &ConversationRequest) -> Vec<String> {
    let mut ids = Vec::new();
    for item in &request.items {
        let ConversationItem::ToolResult(result) = item else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&result.content) else {
            continue;
        };
        if let Some(id) = value.get("agent_id").and_then(|id| id.as_str()) {
            ids.push(id.to_string());
        }
    }
    ids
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
            ConversationItem::SubagentNotice(notice) => notice.message.clone(),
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

async fn notices(handle: &SessionHandle) -> Vec<SubagentNoticeItem> {
    handle
        .items()
        .await
        .expect("parent items")
        .into_iter()
        .filter_map(|item| match item {
            ConversationItem::SubagentNotice(notice) => Some(notice),
            _ => None,
        })
        .collect()
}

async fn snap(control: &Arc<dyn SubagentControl>, id: &str) -> SubagentSnapshot {
    control
        .snapshots()
        .await
        .expect("snapshots")
        .into_iter()
        .find(|snap| snap.agent_id == id)
        .unwrap_or_else(|| panic!("missing {id}"))
}

async fn resident_count(control: &Arc<dyn SubagentControl>) -> usize {
    control
        .snapshots()
        .await
        .expect("snapshots")
        .into_iter()
        .filter(|snap| snap.resident)
        .count()
}

async fn wait_status(
    control: &Arc<dyn SubagentControl>,
    id: &str,
    status: SubagentStatus,
) -> SubagentSnapshot {
    let control = Arc::clone(control);
    let id = id.to_string();
    let label = id.clone();
    timeout(Duration::from_secs(15), async move {
        loop {
            if let Ok(snaps) = control.snapshots().await {
                if let Some(snap) = snaps.into_iter().find(|snap| snap.agent_id == id) {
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
        super::agent_definition(agent::PermissionMode::Default),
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
            definition: super::agent_definition(agent::PermissionMode::Default),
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
            initial_items: None,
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
