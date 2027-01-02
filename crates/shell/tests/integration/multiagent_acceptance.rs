//! Spec §9 End-to-End Acceptance Matrix for Multi-Agent (`s9_01`..`s9_10`).
//!
//! Exercises the real public/crate stack (`AgentHost`, `SessionWiring`, `RoleCatalog`,
//! `WaitBounds`, the 5 coordination tools, `SubagentBoot`, `AgentTreeManager`, `TaskRegistry`,
//! `SessionHandle`, `ChildPermissionHandle`, `ChatStateHandle`, `TreeCleanupCoordinator`)
//! inside isolated `tempfile::tempdir()` workspaces with deterministic barriers/`Notify`
//! and real spawned `bash` OS processes.

use crate::aux_fixture;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent::{AgentRole, RoleCatalog};
use async_trait::async_trait;
use chat::persist_fault::fail_remove_for;
use chat::rewind::{load_points, rewind_points_path, CheckpointTaint};
use chat::usage::{meta_path_for, read_meta};
use chat::{
    is_fork_boundary_reminder, last_turn_anchor_index, ChatStateHandle, JSONL_SCHEMA_VERSION,
};
use protocol::{
    encode_chat_completions, messages::encode_messages, responses::encode_responses,
    AgentMessageItem, AgentMessageKind, ApiBackend, AuthScheme, BackgroundTaskNoticeEntry,
    BackgroundTaskNoticeItem, BackgroundTaskNoticeStatus, ContentBudget, ConversationItem,
    ConversationRequest, ConversationResponse, InvocationOutcome, ProviderScope, ThinkingLevel,
    TokenUsage, ToolCall, UsageCompleteness,
};
use sampler::{
    scripted_handle, scripted_handle_with_limits, EndpointUpdate, SamplerConfig, SamplingEvent,
    ScriptedProbe, ScriptedResponse,
};
use serde_json::{json, Value};
use shell::session::ShutdownTestHold;
use shell::{
    definition_fingerprint, root_control, AgentHost, AgentInboxDrainer, AgentInboxDrainerSlot,
    AgentTreeManager, AgentTreeManagerConfig, ChildConfigResolver, ChildSessionConfig,
    ChildSessionFactory, ConfigRef, ConfigSourceRef, CredentialRef, EventDeliveryPolicy,
    EventProcessingAdmission, EventProcessingEstimate, FollowUpRoute, PersistedChildConfig,
    PersistedRouteSettings, ProviderOrigin, ReloadConfigError, RewindReport, RouteSnapshot,
    SessionCommand, SessionEvent, SessionHandle, SessionWiring, SpawnPause, SpawnTestGate,
    SubagentBoot, SubagentOrigins, SubagentStore, SubagentWriteStatus, TurnEffectKind,
    TurnEffectState, TurnOutcome, WaitTestHooks,
};
use tokio::sync::{oneshot, Barrier, Notify};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::implementations::kill_task::KillTaskTool;
use tools::implementations::task_output::TaskOutputTool;
use tools::{
    AgentControl, AgentListResult, AgentMessageMode, AgentSnapshot, AgentStatus, AgentWaitResult,
    AtomicPermission, BashEnforcement, ErasedTool, FileOpLock, ForkTurns, ListAgentsTool,
    PermissionDecision, PermissionGrant, PermissionHandle, PermissionPolicy, PermissionPreview,
    PermissionRule, RuleAction, RuleTool, SessionPolicy, SubagentError, TaskRegistry, TaskStatus,
    ToolAdapter, ToolContext, ToolRunResult, WaitAgentTool, WaitBounds, AGENT_COORDINATION_TOOLS,
};

const NOTICE_CAP: usize = 8 * 1024;
const SECRET_API_KEY: &str = "sk-v2-accept-secret";
const SECRET_URL_CRED: &str = "url-secret-token";
const SECRET_QUERY: &str = "query-secret-val";
const SECRET_HEADER: &str = "header-secret-val";
const SECRET_MCP_ENV: &str = "mcp-env-secret-val";
const SECRET_MCP_ARG: &str = "mcp-arg-secret-val";
const SECRET_MCP_HDR: &str = "mcp-hdr-secret-val";
const SECRET_MCP_URL: &str = "mcp-url-secret-val";

fn read_jsonl_items(path: &Path) -> Vec<ConversationItem> {
    let text = std::fs::read_to_string(path).unwrap();
    text.lines()
        .filter_map(|line| serde_json::from_str::<ConversationItem>(line).ok())
        .collect()
}

fn role_catalog_with_structured_checker() -> RoleCatalog {
    let mut roles = RoleCatalog::builtin();
    let schema = agent::RoleOutputSchema::from_json(json!({
        "type": "object",
        "required": ["overall_correctness", "explanation", "confidence"],
        "additionalProperties": false,
        "properties": {
            "overall_correctness": {
                "type": "string",
                "enum": ["correct", "incorrect"]
            },
            "explanation": { "type": "string" },
            "confidence": { "type": "number", "minimum": 0, "maximum": 1 }
        }
    }))
    .unwrap();
    roles
        .register(AgentRole {
            name: "structured_checker".to_string(),
            description: "Structured check".to_string(),
            fork_turns: Some(ForkTurns::None),
            output: Some(schema),
            ..Default::default()
        })
        .unwrap();
    roles
}

fn assert_store_deleted_except_lock_anchors(dir: &Path) {
    if !dir.exists() {
        return;
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for entry in std::fs::read_dir(&cur).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                stack.push(path);
            } else {
                let name = path.file_name().unwrap().to_string_lossy();
                assert!(
                    name.ends_with(".jsonl.writer.lock"),
                    "unexpected leftover artifact after delete: {}",
                    path.display()
                );
            }
        }
    }
}

// ============================================================================
// Shared Deterministic Helpers & Fixtures
// ============================================================================

fn endpoint(
    model: &str,
    base_url: &str,
    context_window: u64,
    max_completion_tokens: u32,
) -> EndpointUpdate {
    EndpointUpdate {
        base_url: base_url.to_string(),
        api_key: Some(SECRET_API_KEY.to_string()),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: vec![("X-Custom-Secret".into(), SECRET_HEADER.into())],
        header_values: Default::default(),
        command_cwd: None,
        query_params: vec![("secret_q".into(), SECRET_QUERY.into())],
        model: model.to_string(),
        context_window,
        max_completion_tokens,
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
    }
}

fn plain_route(name: &str, model: &str, context_window: u64, reasoning: bool) -> RouteSnapshot {
    let mut thinking_map = BTreeMap::new();
    if reasoning {
        thinking_map.insert(ThinkingLevel::Low, "low".into());
        thinking_map.insert(ThinkingLevel::Medium, "medium".into());
        thinking_map.insert(ThinkingLevel::High, "high".into());
    }
    RouteSnapshot {
        route_name: name.to_string(),
        model_id: model.to_string(),
        endpoint: endpoint(
            model,
            &format!("https://{name}.example.invalid/v1"),
            context_window,
            512,
        ),
        parallel_tool_calls: Some(true),
        reasoning,
        startup_thinking: reasoning.then_some(ThinkingLevel::Medium),
        thinking_map,
    }
}

fn secret_route(name: &str, model: &str) -> RouteSnapshot {
    let mut r = plain_route(name, model, 64_000, true);
    r.endpoint.base_url =
        format!("https://user:{SECRET_URL_CRED}@{name}.example.invalid/v1?api_key={SECRET_QUERY}");
    r
}

fn dummy_sampler_cfg(model: &str, context_window: u64) -> SamplerConfig {
    SamplerConfig {
        base_url: "https://startup.example.invalid/v1".into(),
        api_key: None,
        model: model.into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::None,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window,
        context_window_overridden: true,
        max_completion_tokens: 512,
        max_completion_tokens_overridden: true,
        parallel_tool_calls: Some(true),
        parallel_tool_calls_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "startup", model),
    }
}

fn completed(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, Vec::new()),
    }])
}

fn compact_summary(marker: &str) -> ScriptedResponse {
    completed(&format!(
        "<summary>{marker} {}</summary>",
        sampler::scripted::summary_body(520)
    ))
}

fn completed_with_usage(text: &str, total: u64) -> ScriptedResponse {
    let mut response = ConversationResponse::assistant(text, Vec::new());
    response.usage = Some(TokenUsage {
        total_tokens: Some(total),
        completeness: UsageCompleteness::Complete,
        ..TokenUsage::default()
    });
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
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

fn gated_with_events(
    started: Arc<Notify>,
    release: Arc<Notify>,
    events: Vec<SamplingEvent>,
) -> ScriptedResponse {
    ScriptedResponse::Gated {
        started,
        release,
        events,
    }
}

fn tool_call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: args.to_string(),
    }
}

fn calls_response(calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant("", calls),
    }])
}

fn gated_calls(
    started: Arc<Notify>,
    release: Arc<Notify>,
    calls: Vec<ToolCall>,
) -> ScriptedResponse {
    ScriptedResponse::Gated {
        started,
        release,
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("", calls),
        }],
    }
}

fn marker_policy(root: PathBuf) -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::default(),
        writable_roots: vec![root],
        enforce_workspace_boundary: false,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

async fn prompt_outcome(handle: &SessionHandle, prompt_id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: prompt_id.into(),
        text: text.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        accepted_to: None,
        client_submission: None,
    });
    timeout(Duration::from_secs(10), rx)
        .await
        .expect("prompt completion timeout")
        .expect("prompt channel closed")
}

fn begin_prompt(
    handle: &SessionHandle,
    prompt_id: &str,
    text: &str,
) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: prompt_id.into(),
        text: text.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        accepted_to: None,
        client_submission: None,
    });
    rx
}

async fn retain_one(
    handle: &SessionHandle,
    prompt_id: &str,
    prompt: &str,
    ready: Arc<Notify>,
    answer: oneshot::Sender<Vec<SamplingEvent>>,
    text: &str,
) -> TurnOutcome {
    let turn = begin_prompt(handle, prompt_id, prompt);
    timeout(Duration::from_secs(8), ready.notified())
        .await
        .expect("retention sample");
    let tasks = handle.tasks().unwrap();
    let active = tasks.running_snapshots();
    assert_eq!(active.len(), 1);
    let id = &active[0].id;
    let content = json!({"answer":text,"retain_task_ids":[id]}).to_string();
    answer
        .send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(content, vec![]),
        }])
        .unwrap();
    let result = timeout(Duration::from_secs(8), turn)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&result, TurnOutcome::Completed{final_text} if final_text==text),
        "{result:?}"
    );
    assert!(tasks.is_retained(id));
    result
}

async fn rewind_outcome(handle: &SessionHandle, target: Option<u64>) -> RewindReport {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("rewind timeout")
        .expect("rewind channel closed")
}

async fn wait_for_status(
    control: &dyn AgentControl,
    canonical_path: &str,
    expected: AgentStatus,
) -> AgentSnapshot {
    timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(snaps) = control.snapshots().await {
                if let Some(snap) = snaps
                    .into_iter()
                    .find(|s| s.canonical_path == canonical_path)
                {
                    if snap.status == expected {
                        return snap;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {canonical_path} to reach {expected:?}"))
}

async fn wait_for_settled_message(
    control: &dyn AgentControl,
    canonical_path: &str,
    expected_status: AgentStatus,
    expected_message: &str,
) -> AgentSnapshot {
    let mut last_snap = None;
    let res = timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(snaps) = control.snapshots().await {
                if let Some(snap) = snaps
                    .into_iter()
                    .find(|s| s.canonical_path == canonical_path)
                {
                    if snap.status == expected_status
                        && snap.message.as_deref() == Some(expected_message)
                    {
                        return snap;
                    }
                    last_snap = Some(snap);
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    res.unwrap_or_else(|_| {
        panic!("timed out waiting for {canonical_path} to settle {expected_status:?} with {expected_message:?}; last observed: {last_snap:?}")
    })
}

fn builtin_origins(provider_names: &[&str]) -> SubagentOrigins {
    let mut providers = BTreeMap::new();
    for name in provider_names {
        providers.insert(
            (*name).to_string(),
            ProviderOrigin {
                config_ref: ConfigRef {
                    source: ConfigSourceRef::Builtin {
                        name: (*name).to_string(),
                        version: "1".to_string(),
                    },
                    selector: (*name).to_string(),
                    revision: "builtin-v1".to_string(),
                },
                credential_refs: vec![CredentialRef::Env {
                    name: "TEST_API_KEY".to_string(),
                }],
            },
        );
    }
    SubagentOrigins {
        providers,
        mcp: BTreeMap::new(),
    }
}

async fn wait_for_resident(
    control: &dyn AgentControl,
    canonical_path: &str,
    resident: bool,
) -> AgentSnapshot {
    timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(snaps) = control.snapshots().await {
                if let Some(snap) = snaps
                    .into_iter()
                    .find(|s| s.canonical_path == canonical_path)
                {
                    if snap.resident == resident {
                        return snap;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {canonical_path} resident={resident}"))
}

async fn wait_until(desc: &str, mut cond: impl FnMut() -> bool) {
    timeout(Duration::from_secs(20), async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for condition: {desc}"));
}

async fn wait_until_async<F, Fut>(desc: &str, mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    timeout(Duration::from_secs(20), async {
        while !cond().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for async condition: {desc}"));
}

async fn snap_by_path(control: &dyn AgentControl, path: &str) -> AgentSnapshot {
    control
        .snapshots()
        .await
        .expect("snapshots")
        .into_iter()
        .find(|s| s.canonical_path == path)
        .unwrap_or_else(|| panic!("missing snapshot for {path}"))
}

async fn call_coord_tool<T: tools::Tool>(
    tool: T,
    cwd: &Path,
    turn_id: Option<&str>,
    call_id: &str,
    args: Value,
) -> ToolRunResult {
    let erased = ToolAdapter(tool);
    let ctx = ToolContext::new(cwd.to_path_buf(), CancellationToken::new())
        .with_call_id(call_id)
        .with_turn_id(turn_id.map(str::to_string));
    erased.call(ctx, args).await
}

fn assert_tool_pairing(request: &ConversationRequest) {
    let mut open_calls: BTreeSet<String> = BTreeSet::new();
    for item in &request.items {
        match item {
            ConversationItem::Assistant(a) => {
                assert!(
                    open_calls.is_empty(),
                    "assistant emitted while previous tool calls unclosed: {open_calls:?}"
                );
                for c in &a.tool_calls {
                    open_calls.insert(c.id.clone());
                }
            }
            ConversationItem::ToolResult(r) => {
                open_calls.remove(&r.tool_call_id);
            }
            ConversationItem::TurnAborted(_) => {
                assert!(
                    open_calls.is_empty(),
                    "TurnAborted reached with unclosed tool calls: {open_calls:?}"
                );
            }
            _ => {}
        }
    }
    assert!(
        open_calls.is_empty(),
        "request ended with unclosed tool calls: {open_calls:?}"
    );
}

fn route_from_persisted(saved: &PersistedRouteSettings) -> RouteSnapshot {
    RouteSnapshot {
        route_name: saved.provider_id.clone(),
        model_id: saved.model_id.clone(),
        endpoint: EndpointUpdate {
            base_url: saved.base_url.clone(),
            api_key: Some(SECRET_API_KEY.to_string()),
            api_backend: saved.api_backend,
            auth_scheme: saved.auth_scheme,
            headers: vec![("X-Custom-Secret".into(), SECRET_HEADER.into())],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![("secret_q".into(), SECRET_QUERY.into())],
            model: saved.model_id.clone(),
            context_window: saved.context_window,
            max_completion_tokens: saved.max_completion_tokens,
            context_window_overridden: saved.context_window_overridden,
            max_completion_tokens_overridden: saved.max_completion_tokens_overridden,
            parallel_tool_calls: saved.parallel_tool_calls,
            parallel_tool_calls_overridden: saved.parallel_tool_calls.is_some(),
            model_discovery: saved.model_discovery,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: saved.include_stream_options,
            accepts_images: saved.accepts_images,
        },
        parallel_tool_calls: saved.parallel_tool_calls,
        reasoning: saved.reasoning,
        startup_thinking: saved.thinking_level,
        thinking_map: saved.thinking_map.clone(),
    }
}

struct ConfigurableResolver {
    fail_with: Mutex<Option<ReloadConfigError>>,
    resolve_calls: AtomicUsize,
    barrier: Mutex<Option<Arc<Barrier>>>,
    routes_override: Mutex<Vec<RouteSnapshot>>,
}

impl ConfigurableResolver {
    fn ok() -> Arc<Self> {
        Arc::new(Self {
            fail_with: Mutex::new(None),
            resolve_calls: AtomicUsize::new(0),
            barrier: Mutex::new(None),
            routes_override: Mutex::new(Vec::new()),
        })
    }

    fn set_fail(&self, err: Option<ReloadConfigError>) {
        *self.fail_with.lock().unwrap() = err;
    }

    fn set_routes(&self, routes: Vec<RouteSnapshot>) {
        *self.routes_override.lock().unwrap() = routes;
    }
}

#[async_trait]
impl ChildConfigResolver for ConfigurableResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        self.resolve_calls.fetch_add(1, Ordering::SeqCst);
        let barrier = self.barrier.lock().unwrap().clone();
        if let Some(b) = barrier {
            b.wait().await;
        }
        if let Some(err) = *self.fail_with.lock().unwrap() {
            return Err(err);
        }
        match &saved.provider.source {
            ConfigSourceRef::Ephemeral => return Err(ReloadConfigError::EphemeralConfig),
            ConfigSourceRef::File { path } if !path.exists() => {
                return Err(ReloadConfigError::SourceMissing);
            }
            _ => {}
        }
        for cred in &saved.credential_refs {
            if matches!(cred, CredentialRef::Unavailable) {
                return Err(ReloadConfigError::CredentialMissing);
            }
        }
        let route = route_from_persisted(&saved.route);
        let mut routes = self.routes_override.lock().unwrap().clone();
        if routes.is_empty() {
            routes.push(route.clone());
        }
        let prompt_profile = saved.definition.to_prompt_profile().unwrap_or_default();
        let policy = saved
            .policy
            .to_policy()
            .unwrap_or_else(|_| marker_policy(saved.cwd.clone()));
        Ok(ChildSessionConfig {
            cwd: saved.cwd.clone(),
            prompt_profile,
            route,
            routes,
            thinking_level: saved.route.thinking_level,
            policy,
            mcp_servers: BTreeMap::new(),
            skills: saved.skills.clone(),
            discovery_roots: saved.discovery_roots.clone(),
            auto_compact_threshold_percent: saved.auto_compact_threshold_percent,
            max_turns: saved.max_turns,
            role: saved.to_role(),
            effective_tool_scope: saved.effective_tool_scope.clone(),
            can_background_bash: saved.can_background_bash,
            initial_items: None,
            fork_surface: None,
            reload_spec: saved.clone(),
        })
    }
}

type ScriptedDecisionQueue = VecDeque<(PermissionDecision, Option<(Arc<Notify>, Arc<Notify>)>)>;

/// Interactive permission mock supporting queued/gated per-ask responses (`AllowSession`, `Allow`, `Deny`, `Cancelled`).
struct QueuedAskPermission {
    bypass: AtomicBool,
    accept_edits: AtomicBool,
    grants: Mutex<BTreeSet<PermissionGrantKey>>,
    previews: Mutex<Vec<PermissionPreview>>,
    /// When false, auto-allows unmatched asks; when true, denies unmatched asks.
    default_deny: bool,
    /// Per `source_agent_path` queued (decision, optional gate `(entered, release)`).
    scripted: Mutex<HashMap<String, ScriptedDecisionQueue>>,
    /// Also records `(source_agent_path, tool_name)` in arrival order.
    asked: Mutex<Vec<(Option<String>, String)>>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PermissionGrantKey(String);

impl QueuedAskPermission {
    fn new(default_deny: bool) -> Arc<Self> {
        Arc::new(Self {
            bypass: AtomicBool::new(false),
            accept_edits: AtomicBool::new(false),
            grants: Mutex::new(BTreeSet::new()),
            previews: Mutex::new(Vec::new()),
            default_deny,
            scripted: Mutex::new(HashMap::new()),
            asked: Mutex::new(Vec::new()),
        })
    }

    fn push_for_path(
        &self,
        path: &str,
        decision: PermissionDecision,
        gate: Option<(Arc<Notify>, Arc<Notify>)>,
    ) {
        self.scripted
            .lock()
            .unwrap()
            .entry(path.to_string())
            .or_default()
            .push_back((decision, gate));
    }

    fn asked(&self) -> Vec<(Option<String>, String)> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl PermissionHandle for QueuedAskPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        let preview = PermissionPreview::new("", summary);
        self.request_preview(name, &preview, grant).await
    }

    async fn request_preview(
        &self,
        name: &str,
        preview: &PermissionPreview,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.previews.lock().unwrap().push(preview.clone());
        self.asked
            .lock()
            .unwrap()
            .push((preview.source_agent_path.clone(), name.to_string()));
        let key = preview
            .source_agent_path
            .clone()
            .unwrap_or_else(|| "/root".to_string());
        let next = self
            .scripted
            .lock()
            .unwrap()
            .get_mut(&key)
            .and_then(VecDeque::pop_front);
        if let Some((decision, gate)) = next {
            if let Some((entered, release)) = gate {
                let released = release.notified();
                tokio::pin!(released);
                released.as_mut().enable();
                entered.notify_one();
                released.await;
            }
            return decision;
        }
        if self.default_deny {
            PermissionDecision::Deny
        } else {
            PermissionDecision::Allow
        }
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
        self.grants
            .lock()
            .unwrap()
            .insert(PermissionGrantKey(format!("{grant:?}")));
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants
            .lock()
            .unwrap()
            .contains(&PermissionGrantKey(format!("{grant:?}")))
    }
}

struct ObservedChildInfo {
    session_id: String,
    session_path: PathBuf,
    tool_names: Vec<String>,
    probe: shell::session::ActorExitProbe,
    tasks: Option<Arc<TaskRegistry>>,
}

fn fork_tag(fork_turns: ForkTurns) -> &'static str {
    match fork_turns {
        ForkTurns::All => "all",
        ForkTurns::None => "none",
    }
}

fn replace_dynamic_task_id_in_events(
    events: Vec<SamplingEvent>,
    task_id: &str,
) -> Vec<SamplingEvent> {
    events
        .into_iter()
        .map(|ev| match ev {
            SamplingEvent::Completed {
                request_id,
                mut response,
            } => {
                for item in &mut response.items {
                    if let ConversationItem::Assistant(a) = item {
                        for call in &mut a.tool_calls {
                            if call.arguments.contains("__DYNAMIC_TASK_ID__") {
                                call.arguments =
                                    call.arguments.replace("__DYNAMIC_TASK_ID__", task_id);
                            }
                        }
                    }
                }
                SamplingEvent::Completed {
                    request_id,
                    response,
                }
            }
            other => other,
        })
        .collect()
}

fn resolve_dynamic_task_id(
    batch: Vec<ScriptedResponse>,
    dynamic_task_id: &Arc<Mutex<Option<String>>>,
) -> Vec<ScriptedResponse> {
    let Some(task_id) = dynamic_task_id.lock().unwrap().clone() else {
        return batch;
    };
    batch
        .into_iter()
        .map(|resp| match resp {
            ScriptedResponse::Events(events) => {
                ScriptedResponse::Events(replace_dynamic_task_id_in_events(events, &task_id))
            }
            ScriptedResponse::Gated {
                started,
                release,
                events,
            } => ScriptedResponse::Gated {
                started,
                release,
                events: replace_dynamic_task_id_in_events(events, &task_id),
            },
            ScriptedResponse::PrefixGated {
                prefix,
                started,
                release,
                suffix,
            } => ScriptedResponse::PrefixGated {
                prefix: replace_dynamic_task_id_in_events(prefix, &task_id),
                started,
                release,
                suffix: replace_dynamic_task_id_in_events(suffix, &task_id),
            },
            other => other,
        })
        .collect()
}

struct HostFixture {
    _p0_no_receiver: Option<tools::CommandPause>,
    _dir: tempfile::TempDir,
    cwd: PathBuf,
    root_path: PathBuf,
    root_chat: ChatStateHandle,
    root_probe: ScriptedProbe,
    root_handle: Arc<SessionHandle>,
    resolver: Arc<ConfigurableResolver>,
    child_probes: Arc<Mutex<HashMap<String, Vec<ScriptedProbe>>>>,
    child_configs: Arc<Mutex<Vec<ChildSessionConfig>>>,
    observed_children: Arc<Mutex<Vec<ObservedChildInfo>>>,
    dynamic_task_id: Arc<Mutex<Option<String>>>,
}

impl HostFixture {
    async fn new(
        root_scripts: Vec<ScriptedResponse>,
        child_batches: Vec<(&str, Vec<Vec<ScriptedResponse>>)>,
        permission: Arc<dyn PermissionHandle>,
        wiring_fn: impl FnOnce(SessionWiring, &Path) -> SessionWiring,
    ) -> Self {
        Self::open(
            tempfile::tempdir().unwrap(),
            root_scripts,
            child_batches,
            permission,
            wiring_fn,
        )
        .await
    }

    async fn open(
        dir: tempfile::TempDir,
        root_scripts: Vec<ScriptedResponse>,
        child_batches: Vec<(&str, Vec<Vec<ScriptedResponse>>)>,
        permission: Arc<dyn PermissionHandle>,
        wiring_fn: impl FnOnce(SessionWiring, &Path) -> SessionWiring,
    ) -> Self {
        let cwd = dir.path().to_path_buf();
        let root_path = cwd.join("root.jsonl");
        let root_chat = if root_path.exists() {
            ChatStateHandle::load(root_path.clone(), "sys".into())
                .await
                .unwrap()
        } else {
            ChatStateHandle::spawn(root_path.clone(), "sys".into())
                .await
                .unwrap()
        };
        let (root_sampler, root_probe) = scripted_handle(root_scripts);

        let queues: Arc<Mutex<HashMap<String, VecDeque<Vec<ScriptedResponse>>>>> =
            Arc::new(Mutex::new(
                child_batches
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), VecDeque::from(v)))
                    .collect(),
            ));
        let child_probes: Arc<Mutex<HashMap<String, Vec<ScriptedProbe>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let child_configs: Arc<Mutex<Vec<ChildSessionConfig>>> = Arc::new(Mutex::new(Vec::new()));
        let observed_children: Arc<Mutex<Vec<ObservedChildInfo>>> =
            Arc::new(Mutex::new(Vec::new()));
        let dynamic_task_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let resolver = ConfigurableResolver::ok();
        let boot = SubagentBoot::load(root_path.clone(), resolver.as_ref())
            .await
            .unwrap();

        let route = plain_route("startup", "startup-model", 64_000, true);
        let q_f = Arc::clone(&queues);
        let cp_f = Arc::clone(&child_probes);
        let cfg_f = Arc::clone(&child_configs);
        let obs_f = Arc::clone(&observed_children);
        let dyn_tid_f = Arc::clone(&dynamic_task_id);

        let base_wiring = SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "startup",
            "startup-model",
        ))
        .with_active_route(route.clone())
        .with_route_catalog(vec![route], ThinkingLevel::Medium)
        .with_subagent_origins(builtin_origins(&["startup"]))
        .with_policy(marker_policy(cwd.clone()))
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_prepared_subagent_boot(boot)
        .with_max_resident_subagents(4)
        .with_wait_bounds(WaitBounds::default())
        .with_role_catalog(RoleCatalog::builtin())
        .with_child_sampler_factory(move |cfg| {
            cfg_f.lock().unwrap().push(cfg.clone());
            let ftag = fork_tag(cfg.reload_spec.fork_turns);
            let role_fork_key = format!("role:{}:fork:{ftag}", cfg.role.name);
            let fork_only_key = format!("fork:{ftag}");
            let mut map = q_f.lock().unwrap();
            let batch = map
                .get_mut(&role_fork_key)
                .and_then(VecDeque::pop_front)
                .or_else(|| map.get_mut(&cfg.role.name).and_then(VecDeque::pop_front))
                .or_else(|| map.get_mut(&fork_only_key).and_then(VecDeque::pop_front))
                .or_else(|| map.get_mut("default").and_then(VecDeque::pop_front))
                .unwrap_or_else(|| vec![completed("child-ok")]);
            drop(map);
            let batch = resolve_dynamic_task_id(batch, &dyn_tid_f);
            let (sampler, probe) = scripted_handle_with_limits(
                batch,
                cfg.route.endpoint.context_window,
                cfg.route.endpoint.max_completion_tokens,
            );
            sampler.set_auto_compact_threshold_percent(cfg.auto_compact_threshold_percent);
            {
                let mut probes = cp_f.lock().unwrap();
                probes
                    .entry(cfg.role.name.clone())
                    .or_default()
                    .push(probe.clone());
                probes
                    .entry(format!("{}:{ftag}", cfg.role.name))
                    .or_default()
                    .push(probe);
            }
            sampler
        })
        .with_child_observer(move |child| {
            obs_f.lock().unwrap().push(ObservedChildInfo {
                session_id: child.session_id(),
                session_path: child.session_path(),
                tool_names: child.tool_names(),
                probe: child.actor_exit_probe(),
                tasks: child.tasks(),
            });
        });

        let wiring = wiring_fn(base_wiring, &cwd);
        let root_handle = Arc::new(AgentHost::new_session_with_handles(
            cwd.clone(),
            root_sampler,
            root_chat.clone(),
            permission,
            wiring,
        ));
        Self {
            _dir: dir,
            cwd,
            root_path,
            root_chat,
            root_probe,
            root_handle,
            resolver,
            child_probes,
            _p0_no_receiver: None,
            child_configs,
            observed_children,
            dynamic_task_id,
        }
    }
}

impl HostFixture {
    fn set_dynamic_task_id(&self, id: String) {
        *self.dynamic_task_id.lock().unwrap() = Some(id);
    }
    fn control(&self) -> Arc<dyn AgentControl> {
        self.root_handle
            .agent_control()
            .expect("host must wire AgentControl")
    }

    fn store(&self) -> SubagentStore {
        SubagentStore::open(&self.root_path).expect("subagent store")
    }

    fn observed(&self, session_id: &str) -> ObservedChildInfo {
        let guard = self.observed_children.lock().unwrap();
        let found = guard
            .iter()
            .rev()
            .find(|c| c.session_id == session_id)
            .unwrap_or_else(|| panic!("missing observed child {session_id}"));
        ObservedChildInfo {
            session_id: found.session_id.clone(),
            session_path: found.session_path.clone(),
            tool_names: found.tool_names.clone(),
            probe: found.probe.clone(),
            tasks: found.tasks.clone(),
        }
    }

    async fn read_agent_messages_on_root(&self) -> Vec<AgentMessageItem> {
        agent_messages(&self.root_handle).await
    }
}

async fn agent_messages(root: &SessionHandle) -> Vec<AgentMessageItem> {
    root.items()
        .await
        .unwrap()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(m) => Some(m.clone()),
            _ => None,
        })
        .collect()
}

struct GatedTreeFixture {
    _dir: tempfile::TempDir,
    cwd: PathBuf,
    root_path: PathBuf,
    root_chat: ChatStateHandle,
    root_probe: ScriptedProbe,
    root_handle: Arc<SessionHandle>,
    manager: AgentTreeManager,
    factory: ChildSessionFactory,
    child_probes: Arc<Mutex<Vec<ScriptedProbe>>>,
    observed_children: Arc<Mutex<Vec<ObservedChildInfo>>>,
    child_shutdown_holds: Arc<Mutex<VecDeque<ShutdownTestHold>>>,
    _drain_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for GatedTreeFixture {
    fn drop(&mut self) {
        if let Some(task) = self._drain_task.take() {
            task.abort();
        }
    }
}

impl GatedTreeFixture {
    async fn new(
        max_resident: usize,
        wait_bounds: WaitBounds,
        root_scripts: Vec<ScriptedResponse>,
        child_scripts: Vec<Vec<ScriptedResponse>>,
        permission: Arc<dyn PermissionHandle>,
    ) -> Self {
        Self::new_with_wiring(
            max_resident,
            wait_bounds,
            root_scripts,
            child_scripts,
            permission,
            None,
            |w, _| w,
        )
        .await
    }

    async fn new_reliable(
        max_resident: usize,
        wait_bounds: WaitBounds,
        root_scripts: Vec<ScriptedResponse>,
        child_scripts: Vec<Vec<ScriptedResponse>>,
        permission: Arc<dyn PermissionHandle>,
    ) -> Self {
        let budget = ContentBudget::new(4096, 8 * 1024 * 1024);
        let processing =
            EventProcessingAdmission::new(Arc::clone(&budget), |ev, _| EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: if matches!(ev, SessionEvent::HistoryPosition { .. }) {
                    0
                } else {
                    2048
                },
                retained_growth: 0,
            })
            .unwrap();
        let policy = EventDeliveryPolicy::ReliablePrepared(Arc::clone(&budget), processing);
        Self::new_with_wiring(
            max_resident,
            wait_bounds,
            root_scripts,
            child_scripts,
            permission,
            Some(policy),
            |w, _| w,
        )
        .await
    }

    async fn new_with_wiring(
        max_resident: usize,
        wait_bounds: WaitBounds,
        root_scripts: Vec<ScriptedResponse>,
        child_scripts: Vec<Vec<ScriptedResponse>>,
        permission: Arc<dyn PermissionHandle>,
        delivery_policy: Option<EventDeliveryPolicy>,
        wiring_fn: impl FnOnce(SessionWiring, &Path) -> SessionWiring,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        let root_path = cwd.join("gated-root.jsonl");
        let root_chat = match delivery_policy
            .as_ref()
            .and_then(EventDeliveryPolicy::budget)
        {
            Some(budget) => ChatStateHandle::spawn_with_environment_budget(
                root_path.clone(),
                "sys".into(),
                None,
                Some(Arc::clone(budget)),
            )
            .await
            .unwrap(),
            None => ChatStateHandle::spawn(root_path.clone(), "sys".into())
                .await
                .unwrap(),
        };
        let (root_sampler, root_probe) = scripted_handle(root_scripts);
        let root_drainer_slot = AgentInboxDrainerSlot::new();
        let route = plain_route("startup", "startup-model", 64_000, true);
        let mut base_wiring = SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "startup",
            "startup-model",
        ))
        .with_active_route(route.clone())
        .with_route_catalog(vec![route], ThinkingLevel::Medium)
        .with_subagent_origins(builtin_origins(&["startup"]))
        .with_policy(marker_policy(cwd.clone()))
        .with_file_op_lock(FileOpLock::new())
        .with_wait_bounds(wait_bounds)
        .with_max_resident_subagents(max_resident)
        .with_inbox_drainer(Arc::clone(&root_drainer_slot) as Arc<dyn AgentInboxDrainer>);
        if let Some(policy) = &delivery_policy {
            base_wiring = base_wiring.with_delivery_policy(policy.clone());
        }
        let wiring = wiring_fn(base_wiring, &cwd);

        let root_handle = Arc::new(AgentHost::new_session_with_handles_and_max_turns(
            cwd.clone(),
            root_sampler,
            root_chat.clone(),
            Arc::clone(&permission),
            wiring,
            Some(100),
        ));

        let store = SubagentStore::open(&root_path).unwrap();
        let store_dir = store.directory().to_path_buf();
        let script_queue = Arc::new(Mutex::new(VecDeque::from(child_scripts)));
        let child_probes = Arc::new(Mutex::new(Vec::new()));
        let cp_f = Arc::clone(&child_probes);
        let observed_children = Arc::new(Mutex::new(Vec::new()));
        let obs_f = Arc::clone(&observed_children);
        let child_shutdown_holds = Arc::new(Mutex::new(VecDeque::new()));
        let holds_f = Arc::clone(&child_shutdown_holds);

        let mut factory = ChildSessionFactory::new(permission, store_dir)
            .with_sampler_factory(move |cfg| {
                let batch = script_queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| vec![completed("child-ok")]);
                let (sampler, probe) = scripted_handle_with_limits(
                    batch,
                    cfg.route.endpoint.context_window,
                    cfg.route.endpoint.max_completion_tokens,
                );
                cp_f.lock().unwrap().push(probe);
                sampler
            })
            .on_created(move |child| {
                if let Some(hold) = holds_f.lock().unwrap().pop_front() {
                    child.set_shutdown_test_hold(Some(hold));
                }
                obs_f.lock().unwrap().push(ObservedChildInfo {
                    session_id: child.session_id(),
                    session_path: child.session_path(),
                    tool_names: child.tool_names(),
                    probe: child.actor_exit_probe(),
                    tasks: child.tasks(),
                });
            });
        if let Some(policy) = &delivery_policy {
            factory = factory.with_delivery(policy.clone());
        }

        let resolver = ConfigurableResolver::ok();
        let boot = SubagentBoot::empty(store);
        let manager = AgentTreeManager::new(
            &root_handle,
            factory.clone(),
            boot,
            resolver as Arc<dyn ChildConfigResolver>,
            AgentTreeManagerConfig {
                role_catalog: std::sync::Arc::new(std::sync::RwLock::new(RoleCatalog::builtin())),
                default_thinking_level: ThinkingLevel::Medium,
                max_resident_subagents: max_resident,
                wait_bounds,
                origins: Default::default(),
            },
        );
        root_drainer_slot.bind(manager.drainer_for_session(&root_handle.session_id()));
        root_handle.begin_idle_checkpoint_for_test(1);
        let drain_task = if delivery_policy.is_some() {
            let mut root_rx = root_handle.subscribe().unwrap();
            let root_cmd = Arc::clone(&root_handle);
            Some(tokio::spawn(async move {
                while let Some(ev) = root_rx.recv().await {
                    let release_id = match &ev {
                        SessionEvent::TurnEnded { prompt_id, .. }
                        | SessionEvent::PromptCompletedBeforeStart { prompt_id, .. } => {
                            Some(prompt_id.clone())
                        }
                        _ => None,
                    };
                    match &ev {
                        SessionEvent::OutputBarrier { receipt } => receipt.confirm(),
                        SessionEvent::SubagentTranscript {
                            written: Some(receipt),
                            ..
                        } => receipt.confirm(SubagentWriteStatus::Written),
                        _ => {}
                    }
                    if let Some(tok) = root_rx.last_write_token() {
                        root_rx.finish_write_token(tok);
                    } else {
                        root_rx.finish_write();
                    }
                    if let Some(prompt_id) = release_id {
                        root_cmd.send(SessionCommand::ReleaseTurn { prompt_id });
                    }
                }
            }))
        } else {
            None
        };

        Self {
            _dir: dir,
            cwd,
            root_path,
            root_chat,
            root_probe,
            root_handle,
            manager,
            factory,
            child_probes,
            observed_children,
            child_shutdown_holds,
            _drain_task: drain_task,
        }
    }

    fn control(&self) -> Arc<dyn AgentControl> {
        root_control(&self.manager) as Arc<dyn AgentControl>
    }

    fn observed(&self, session_id: &str) -> ObservedChildInfo {
        let guard = self.observed_children.lock().unwrap();
        let found = guard
            .iter()
            .rev()
            .find(|c| c.session_id == session_id)
            .unwrap_or_else(|| panic!("missing observed child {session_id}"));
        ObservedChildInfo {
            session_id: found.session_id.clone(),
            session_path: found.session_path.clone(),
            tool_names: found.tool_names.clone(),
            probe: found.probe.clone(),
            tasks: found.tasks.clone(),
        }
    }

    fn push_next_shutdown_hold(&self, hold: ShutdownTestHold) {
        self.child_shutdown_holds.lock().unwrap().push_back(hold);
    }
}

// ============================================================================
// §9.1: Multi-level tree, concurrent duplicate, idempotency, cross-tree, prefix
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s9_01_multi_level_tree_concurrent_duplicate_and_cross_tree() {
    let sibling_ready = Arc::new(Notify::new());
    let mut catalog = RoleCatalog::builtin();
    for role_name in [
        "r_build",
        "r_review",
        "r_builder",
        "r_build_rec",
        "r_review_rec",
    ] {
        catalog
            .register(AgentRole {
                name: role_name.into(),
                description: "Full-capability branch test role.".into(),
                instructions: String::new(),
                allowed_tools: None,
                default_model: None,
                default_reasoning_effort: None,
                can_delegate: true,
                can_background_bash: true,
                ..Default::default()
            })
            .unwrap();
    }

    let f = HostFixture::new(
        vec![
            // Turn 1 on root: spawn /root/build, /root/review, and /root/builder via real model tool calls.
            calls_response(vec![
                tool_call(
                    "r-spawn-build",
                    "spawn_agent",
                    json!({"task_name": "build", "message": "spawn recovery and inspect", "agent_type": "r_build", "fork_turns": "none"}),
                ),
                tool_call(
                    "r-spawn-review",
                    "spawn_agent",
                    json!({"task_name": "review", "message": "spawn sibling recovery", "agent_type": "r_review", "fork_turns": "none"}),
                ),
                tool_call(
                    "r-spawn-builder",
                    "spawn_agent",
                    json!({"task_name": "builder", "message": "unrelated builder", "agent_type": "r_builder", "fork_turns": "none"}),
                ),
            ]),
            completed("root-spawned-tree"),
            // Turn 2 on root: invoke relative 2-hop target "build/recovery" directly from /root!
            calls_response(vec![tool_call(
                "r-send-2hop",
                "send_agent_message",
                json!({"target": "build/recovery", "message": "relative two-hop ping from root", "mode": "queue"}),
            )]),
            completed("root-sent-2hop"),
        ],
        vec![
            (
                "r_build",
                vec![vec![
                    calls_response(vec![tool_call(
                        "b-spawn-rec",
                        "spawn_agent",
                        json!({"task_name": "recovery", "message": "build recovery task", "agent_type": "r_build_rec", "fork_turns": "none"}),
                    )]),
                    calls_response(vec![tool_call(
                        "b-note-rec",
                        "send_agent_message",
                        json!({"target": "recovery", "message": "note from direct parent", "mode": "note"}),
                    )]),
                    completed("build-done"),
                ]],
            ),
            (
                "r_review",
                vec![vec![
                    calls_response(vec![tool_call(
                        "rev-spawn-rec",
                        "spawn_agent",
                        json!({"task_name": "recovery", "message": "review recovery task", "agent_type": "r_review_rec", "fork_turns": "none"}),
                    )]),
                    completed("review-done"),
                ]],
            ),
            ("r_builder", vec![vec![completed("builder-done")]]),
            (
                "r_build_rec",
                vec![vec![
                    gated_calls(Arc::new(Notify::new()), sibling_ready.clone(), vec![
                        tool_call(
                            "br-steer-root",
                            "send_agent_message",
                            json!({"target": "/root", "message": "forbidden root wake", "mode": "steer"}),
                        ),
                        tool_call(
                            "br-note-root",
                            "send_agent_message",
                            json!({"target": "/root", "message": "grandchild note to root", "mode": "note"}),
                        ),
                        tool_call(
                            "br-send-sib",
                            "send_agent_message",
                            json!({"target": "/root/review/recovery", "message": "cross-branch sibling ping", "mode": "queue"}),
                        ),
                    ]),
                    completed("build-recovery-done"),
                    completed("build-recovery-after-2hop"),
                ]],
            ),
            (
                "r_review_rec",
                vec![vec![
                    completed("review-recovery-init"),
                    completed("review-recovery-after-ping"),
                ]],
            ),
        ],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w.with_role_catalog(catalog).with_max_resident_subagents(8),
    )
    .await;

    let ctrl = f.control();
    let out = prompt_outcome(&f.root_handle, "p1", "create 3-level tree").await;
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");

    // The branches spawn concurrently. The sender must not address a sibling
    // that hasn't been created yet or mistake its initial turn for the reply.
    wait_for_settled_message(
        ctrl.as_ref(),
        "/root/review/recovery",
        AgentStatus::Completed,
        "review-recovery-init",
    )
    .await;
    sibling_ready.notify_one();
    for path in ["/root/build", "/root/review", "/root/builder"] {
        wait_for_status(ctrl.as_ref(), path, AgentStatus::Completed).await;
    }

    // Verify /root/review/recovery actually saw cross-branch message from /root/build/recovery!
    let rev_rec_snap = wait_for_settled_message(
        ctrl.as_ref(),
        "/root/review/recovery",
        AgentStatus::Completed,
        "review-recovery-after-ping",
    )
    .await;
    let rev_rec_items =
        read_jsonl_items(&PathBuf::from(rev_rec_snap.session_path.clone().unwrap()));
    assert!(rev_rec_items.iter().any(|item| matches!(
        item,
        ConversationItem::AgentMessage(m)
            if m.sender_path == "/root/build/recovery"
                && m.recipient_path == "/root/review/recovery"
                && m.body == "cross-branch sibling ping"
    )));

    // Verify /root/build/recovery saw steer->/root failure in tool result while note->/root succeeded.
    let br_snap = wait_for_settled_message(
        ctrl.as_ref(),
        "/root/build/recovery",
        AgentStatus::Completed,
        "build-recovery-done",
    )
    .await;
    let br_items = read_jsonl_items(&PathBuf::from(br_snap.session_path.clone().unwrap()));
    assert!(br_items.iter().any(|item| matches!(
        item,
        ConversationItem::ToolResult(r) if r.tool_call_id == "br-steer-root" && r.ok == Some(false) && r.content.contains("invalid_arguments")
    )));
    assert!(
        br_items.iter().any(|item| matches!(
            item,
            ConversationItem::AgentMessage(m)
                if m.sender_path == "/root/build"
                    && m.recipient_path == "/root/build/recovery"
                    && m.kind == AgentMessageKind::Message
                    && m.body == "note from direct parent"
        )),
        "expected note from direct parent /root/build in /root/build/recovery items"
    );
    assert!(f
        .read_agent_messages_on_root()
        .await
        .iter()
        .any(|m| m.sender_path == "/root/build/recovery" && m.body == "grandchild note to root"));

    // Relative 2-hop target "build/recovery" from /root delivers into /root/build/recovery,
    // and list_agents(path_prefix="build") excludes /root/builder!
    let out2 = prompt_outcome(&f.root_handle, "p2", "send relative 2-hop ping").await;
    assert!(matches!(out2, TurnOutcome::Completed { .. }), "{out2:?}");
    let root_reqs = f.root_probe.captured_requests();
    assert!(
        root_reqs.last().unwrap().items.iter().any(|item| matches!(
            item,
            ConversationItem::ToolResult(r) if r.tool_call_id == "r-send-2hop" && r.ok == Some(true)
        )),
        "root relative 2-hop send_agent_message must succeed: {:?}",
        root_reqs.last().unwrap().items
    );
    wait_for_settled_message(
        ctrl.as_ref(),
        "/root/build/recovery",
        AgentStatus::Completed,
        "build-recovery-after-2hop",
    )
    .await;
    let br_items_after_2hop =
        read_jsonl_items(&PathBuf::from(br_snap.session_path.clone().unwrap()));
    assert!(
        br_items_after_2hop.iter().any(|item| matches!(
            item,
            ConversationItem::AgentMessage(m)
                if m.sender_path == "/root"
                    && m.recipient_path == "/root/build/recovery"
                    && m.kind == AgentMessageKind::Followup
                    && m.body == "relative two-hop ping from root"
        )),
        "relative two-hop target build/recovery must deliver from /root"
    );

    let list_res = call_coord_tool(
        ListAgentsTool::new(Arc::clone(&ctrl)),
        &f.cwd,
        Some("p1"),
        "call-list-build",
        json!({"path_prefix": "build"}),
    )
    .await;
    assert!(list_res.ok, "{}", list_res.prompt_text);
    let parsed_list: AgentListResult = serde_json::from_str(&list_res.prompt_text).unwrap();
    let names: Vec<_> = parsed_list
        .agents
        .iter()
        .map(|r| r.agent_name.as_str())
        .collect();
    assert_eq!(names, vec!["/root/build", "/root/build/recovery"]);

    // Cross-tree isolation: independent root2 session UUID is not_found in root1!
    let f2 = HostFixture::new(
        vec![],
        vec![("default", vec![vec![completed("r2-child")]])],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;
    let r2_ctrl = f2.control();
    f2.root_handle.begin_idle_checkpoint_for_test(1);
    let r2_spawn = r2_ctrl
        .spawn_agent(
            "secret_worker",
            "secret".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "r2-call",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(r2_spawn.task_name, "/root/secret_worker");
    let r2_sid = snap_by_path(r2_ctrl.as_ref(), "/root/secret_worker")
        .await
        .session_id;
    let build_sid = snap_by_path(ctrl.as_ref(), "/root/build").await.session_id;

    for raw_uuid in [&r2_sid, &build_sid] {
        let send_err = ctrl
            .send_agent_message(
                raw_uuid,
                "should not find uuid".into(),
                AgentMessageMode::Note,
                None,
                "uuid-check",
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            send_err,
            SubagentError::NotFound,
            "raw UUID {raw_uuid} must be NotFound"
        );
    }
    for bad_path in ["", "/root/", ".", "..", "root", "BadUpper", "bad--dash"] {
        let res = ctrl
            .send_agent_message(
                bad_path,
                "invalid".into(),
                AgentMessageMode::Note,
                None,
                "bad-path",
                &CancellationToken::new(),
            )
            .await;
        assert!(
            matches!(res, Err(SubagentError::InvalidArguments(_))),
            "expected InvalidArguments for '{bad_path}', got {res:?}"
        );
    }

    // Barrier concurrent duplicate spawn("alpha") under /root -> one Ok, one Err(NameConflict)
    // + Idempotent retry of pending/evicted spawn & send receipts.
    let gf = GatedTreeFixture::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![
            vec![completed("alpha-ok")],
            vec![completed("beta-ok")],
            vec![completed("other-0")],
            vec![completed("other-1")],
            vec![completed("other-2")],
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    gf.root_handle.begin_idle_checkpoint_for_test(1);
    let g_ctrl = gf.control();
    let cancel = CancellationToken::new();
    let barrier = Arc::new(Barrier::new(2));

    let (dup1, dup2) = tokio::join!(
        {
            let ctrl = Arc::clone(&g_ctrl);
            let b = Arc::clone(&barrier);
            let c = cancel.clone();
            async move {
                b.wait().await;
                ctrl.spawn_agent(
                    "alpha",
                    "first".into(),
                    None,
                    Some(ForkTurns::None),
                    None,
                    None,
                    Some("t1"),
                    "dup-call-1",
                    &c,
                )
                .await
            }
        },
        {
            let ctrl = Arc::clone(&g_ctrl);
            let b = Arc::clone(&barrier);
            let c = cancel.clone();
            async move {
                b.wait().await;
                ctrl.spawn_agent(
                    "alpha",
                    "second".into(),
                    None,
                    Some(ForkTurns::None),
                    None,
                    None,
                    Some("t1"),
                    "dup-call-2",
                    &c,
                )
                .await
            }
        }
    );
    match (&dup1, &dup2) {
        (Ok(ok), Err(SubagentError::NameConflict(_)))
        | (Err(SubagentError::NameConflict(_)), Ok(ok)) => {
            assert_eq!(ok.task_name, "/root/alpha");
        }
        other => panic!("expected exactly one Ok and one NameConflict, got {other:?}"),
    }
    wait_for_status(g_ctrl.as_ref(), "/root/alpha", AgentStatus::Completed).await;

    // Retry lost accepted spawn & send receipt while pending (AfterAcceptBeforeCommit) and after eviction!
    let gate_spawn = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    gf.manager.set_test_gate(Some(gate_spawn.clone()));
    let (r1_tx, r1_rx) = oneshot::channel();
    tokio::spawn({
        let ctrl = Arc::clone(&g_ctrl);
        let c = cancel.clone();
        async move {
            let res = ctrl
                .spawn_agent(
                    "beta",
                    "beta work".into(),
                    None,
                    Some(ForkTurns::None),
                    None,
                    None,
                    Some("t1"),
                    "idem-spawn-beta",
                    &c,
                )
                .await;
            let _ = r1_tx.send(res);
        }
    });
    gate_spawn.entered.notified().await;
    // Overlapping retry with SAME caller_call_id joins in-flight operation; distinct call_id sees NameConflict.
    let retry_pending_spawn = tokio::spawn({
        let ctrl = Arc::clone(&g_ctrl);
        let c = cancel.clone();
        async move {
            ctrl.spawn_agent(
                "beta",
                "beta work".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                "idem-spawn-beta",
                &c,
            )
            .await
        }
    });
    let distinct_conflict = g_ctrl
        .spawn_agent(
            "beta",
            "beta work".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "distinct-beta-call",
            &cancel,
        )
        .await;
    assert!(matches!(
        distinct_conflict,
        Err(SubagentError::NameConflict(_))
    ));
    drop(r1_rx);
    gf.manager.set_test_gate(None);
    gate_spawn.release.notify_waiters();
    let spawn_receipt = retry_pending_spawn.await.unwrap().unwrap();
    assert_eq!(spawn_receipt.task_name, "/root/beta");
    wait_for_status(g_ctrl.as_ref(), "/root/beta", AgentStatus::Completed).await;

    // Same idempotency check for send_agent_message while pending and after unrelated traffic + eviction.
    let gate_send = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    gf.manager.set_test_gate(Some(gate_send.clone()));
    let (s1_tx, s1_rx) = oneshot::channel();
    tokio::spawn({
        let ctrl = Arc::clone(&g_ctrl);
        let c = cancel.clone();
        async move {
            let res = ctrl
                .send_agent_message(
                    "/root/beta",
                    "idempotent note".into(),
                    AgentMessageMode::Note,
                    Some("t1"),
                    "idem-send-beta",
                    &c,
                )
                .await;
            let _ = s1_tx.send(res);
        }
    });
    gate_send.entered.notified().await;
    let retry_pending_send = tokio::spawn({
        let ctrl = Arc::clone(&g_ctrl);
        let c = cancel.clone();
        async move {
            ctrl.send_agent_message(
                "/root/beta",
                "idempotent note".into(),
                AgentMessageMode::Note,
                Some("t1"),
                "idem-send-beta",
                &c,
            )
            .await
        }
    });
    drop(s1_rx);
    gf.manager.set_test_gate(None);
    gate_send.release.notify_waiters();
    let send_receipt = retry_pending_send.await.unwrap().unwrap();
    assert!(send_receipt.accepted);

    // Unrelated traffic evicts /root/beta under cap=2.
    for i in 0..3 {
        let name = format!("traffic_{i}");
        g_ctrl
            .spawn_agent(
                &name,
                "traffic".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                &format!("traffic-call-{i}"),
                &cancel,
            )
            .await
            .unwrap();
        wait_for_status(
            g_ctrl.as_ref(),
            &format!("/root/{name}"),
            AgentStatus::Completed,
        )
        .await;
    }
    let beta_evicted = wait_for_resident(g_ctrl.as_ref(), "/root/beta", false).await;
    assert!(!beta_evicted.resident);

    // Retry BOTH lost receipts after eviction -> identical receipts, single side effect!
    let retry_spawn_after = g_ctrl
        .spawn_agent(
            "beta",
            "beta work".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "idem-spawn-beta",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(retry_spawn_after, spawn_receipt);
    let retry_send_after = g_ctrl
        .send_agent_message(
            "/root/beta",
            "idempotent note".into(),
            AgentMessageMode::Note,
            Some("t1"),
            "idem-send-beta",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(retry_send_after, send_receipt);

    let beta_items = read_jsonl_items(&PathBuf::from(beta_evicted.session_path.unwrap()));
    let note_count = beta_items
        .iter()
        .filter(|i| matches!(i, ConversationItem::AgentMessage(m) if m.message_id == send_receipt.message_id))
        .count();
    assert_eq!(
        note_count, 1,
        "idempotent retry must produce exactly 1 note"
    );

    gf.root_handle.shutdown().await.unwrap();
    f2.root_handle.shutdown().await.unwrap();
    f.root_handle.shutdown().await.unwrap();
}

// ============================================================================
// §9.2: fork_turns="all" vs "none", unclosed tools, min_skeleton rejection, async first-turn compaction
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s9_02_fork_all_vs_none_and_unclosed_tool_boundary() {
    let perm = QueuedAskPermission::new(false);
    let sibling_read_release = Arc::new(Notify::new());
    // Parent first runs a single-op write_file (Allow) and a background bash, compacts history,
    // then in a parallel batch emits [write_file(unclosed), spawn_agent(all), spawn_agent(none)].
    // Note: child_all and child_none each attempt write_file (proving single-op Allow is NOT inherited)
    // and get_task_output for parent's background bash ID (proving live Bash handle is NOT inherited).
    let mut catalog = RoleCatalog::builtin();
    catalog
        .register(AgentRole {
            name: "tiny_role".into(),
            description: "Minimal tool scope for window budget testing.".into(),
            instructions: "Minimal role.".into(),
            allowed_tools: Some(vec!["read_file".into()]),
            default_model: Some("tiny-window-model".into()),
            default_reasoning_effort: None,
            can_delegate: false,
            can_background_bash: false,
            ..Default::default()
        })
        .unwrap();

    let small_route = plain_route("small", "tiny-window-model", 120, false);
    let compact_route = plain_route("compact_fit", "compact-fit-model", 8_000, false);
    let large_route = plain_route("startup", "startup-model", 64_000, true);

    let flag_dir = tempfile::tempdir().unwrap();
    let parent_bg_go = flag_dir.path().join("parent_bg_go.flag");
    let parent_bg_cmd = format!(
        "echo PARENT_BG_MARKER; while [ ! -f '{}' ]; do sleep 0.05; done",
        parent_bg_go.display()
    );
    let (one, r1, a1) = deferred_call();
    let (two, r2, a2) = deferred_call();
    let (three, r3, a3) = deferred_call();
    let f = HostFixture::new(
        vec![
            // Prompt 0: seed compactable turn before Prompt 1 so Compact summarizes Prompt 0!
            completed("PARENT_PRE_COMPACT_REPLY"),
            // Prompt 1: parent runs a single-op write_file + persistent background bash
            calls_response(vec![
                tool_call(
                    "p-write-1",
                    "write_file",
                    json!({"file_path": "parent-seeded.txt", "content": "seed-from-parent\n"}),
                ),
                tool_call(
                    "p-bg-1",
                    "bash",
                    json!({"command": parent_bg_cmd, "block_until_ms": 0}),
                ),
            ]),
            one,
            // Compaction call (SessionCommand::Compact) -> summarizes Prompt 0
            compact_summary("PARENT_COMPACTED_SUMMARY_MARKER"),
            // Prompt 2: large prompt to seed plenty of tokens for async first-turn compaction test later
            two,
            // Prompt 3: mid-turn parallel tool batch [write_file(unclosed), spawn(all), spawn(none)]
            calls_response(vec![
                tool_call(
                    "p-parallel-write",
                    "write_file",
                    json!({"file_path": "midturn.txt", "content": "during-fork"}),
                ),
                tool_call(
                    "p-spawn-all",
                    "spawn_agent",
                    json!({"task_name": "child_all", "message": "all task", "fork_turns": "all"}),
                ),
                tool_call(
                    "p-spawn-none",
                    "spawn_agent",
                    json!({"task_name": "child_none", "message": "none task", "fork_turns": "none"}),
                ),
            ]),
            three,
        ],
        vec![
            (
                "fork:all",
                vec![vec![
                    calls_response(vec![
                        tool_call(
                            "ca-write",
                            "write_file",
                            json!({"file_path": "parent-seeded.txt", "content": "child-all-edit\n"}),
                        ),
                        tool_call(
                            "ca-bg",
                            "get_task_output",
                            json!({"task_id": "__DYNAMIC_TASK_ID__"}),
                        ),
                    ]),
                    completed("child-all-done"),
                ]],
            ),
            (
                "fork:none",
                vec![vec![
                    gated_calls(
                        Arc::new(Notify::new()),
                        Arc::clone(&sibling_read_release),
                        vec![tool_call(
                            "cn-read",
                            "read_file",
                            json!({"file_path": "parent-seeded.txt"}),
                        )],
                    ),
                    calls_response(vec![tool_call(
                        "cn-write",
                        "write_file",
                        json!({"file_path": "parent-seeded.txt", "content": "child-none-edit\n"}),
                    )]),
                    completed("child-none-done"),
                ]],
            ),
            (
                "tiny_role",
                vec![
                    // compact_fit child: 1) compaction summary response, 2) actual first-turn reply!
                    vec![
                        compact_summary("CHILD_FIRST_TURN_COMPACT_SUMMARY"),
                        completed("CHILD_COMPACTED_TURN_RESULT"),
                    ],
                ],
            ),
        ],
        Arc::clone(&perm) as Arc<dyn PermissionHandle>,
        |w, _| {
            w.with_active_route(large_route.clone())
                .with_route_catalog(
                    vec![large_route.clone(), small_route, compact_route],
                    ThinkingLevel::Medium,
                )
                .with_role_catalog(catalog)
                .with_background_task_auto_wake(false)
        },
    )
    .await;

    // Seed single-op Allow for parent's write_file; subsequent child writes MUST ask PermissionHandle again!
    perm.push_for_path("/root", PermissionDecision::Allow, None);
    perm.push_for_path("/root/child_all", PermissionDecision::Allow, None);
    perm.push_for_path("/root/child_none", PermissionDecision::Allow, None);

    let o0 = prompt_outcome(&f.root_handle, "p0", "seed pre-compact turn").await;
    assert!(matches!(o0, TurnOutcome::Completed { .. }), "{o0:?}");
    let o1 = retain_one(
        &f.root_handle,
        "p1",
        "seed parent history and bg",
        r1,
        a1,
        "PARENT_HISTORY_MARKER_TURN1",
    )
    .await;
    assert!(matches!(o1, TurnOutcome::Completed { .. }), "{o1:?}");
    let parent_tasks = f.root_handle.list_tasks().await.unwrap();
    assert_eq!(parent_tasks.len(), 1);
    let parent_task_id = parent_tasks[0].id.clone();
    assert!(parent_task_id.starts_with("b-"), "{parent_task_id}");
    f.set_dynamic_task_id(parent_task_id.clone());

    // Compact parent so parent history carries an authoritative compaction summary.
    let (cmp_tx, cmp_rx) = oneshot::channel();
    f.root_handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: cmp_tx,
    });
    let cmp_report = timeout(Duration::from_secs(5), cmp_rx)
        .await
        .unwrap()
        .unwrap()
        .expect("parent compact");
    assert!(cmp_report);

    // Seed a large turn on parent so later compact_fit child triggers async first-turn auto-compaction.
    let o2 = retain_one(
        &f.root_handle,
        "p2",
        &format!("LARGE_USER_{}", "U".repeat(12_000)),
        r2,
        a2,
        &format!("PARENT_LARGE_REPLY_{}", "L".repeat(12_000)),
    )
    .await;
    assert!(matches!(o2, TurnOutcome::Completed { .. }), "{o2:?}");

    // Mid-turn parallel batch spawning child_all and child_none while p-parallel-write is unclosed!
    perm.push_for_path("/root", PermissionDecision::Allow, None);
    let o3 = retain_one(
        &f.root_handle,
        "p3",
        "parallel batch spawn",
        r3,
        a3,
        "parent-after-parallel-forks",
    )
    .await;
    assert!(matches!(o3, TurnOutcome::Completed { .. }), "{o3:?}");

    let ctrl = f.control();
    let all_snap = wait_for_status(ctrl.as_ref(), "/root/child_all", AgentStatus::Completed).await;
    // Both children edit the same file; read after the inherited edit to avoid a stale baseline.
    sibling_read_release.notify_one();
    let none_snap =
        wait_for_status(ctrl.as_ref(), "/root/child_none", AgentStatus::Completed).await;

    // Verify neither child inherited parent's single-op Allow grant -> permission asked for /root/child_all and /root/child_none!
    let asked = perm.asked();
    assert!(
        asked
            .iter()
            .any(|(p, t)| p.as_deref() == Some("/root/child_all") && t == "write_file"),
        "child_all must ask permission independently: {asked:?}"
    );
    assert!(
        asked
            .iter()
            .any(|(p, t)| p.as_deref() == Some("/root/child_none") && t == "write_file"),
        "child_none must ask permission independently: {asked:?}"
    );

    // Verify neither child inherited parent's live Bash task handle.
    assert!(f
        .observed(&all_snap.session_id)
        .tasks
        .as_ref()
        .unwrap()
        .snapshots()
        .is_empty());
    assert!(f
        .observed(&none_snap.session_id)
        .tasks
        .as_ref()
        .unwrap()
        .snapshots()
        .is_empty());

    // Inspect child_all raw JSONL and first sampling request:
    // - SystemReminder(<fork_context...>) after <environment_context>
    // - Inherited parent compaction summary (PARENT_COMPACTED_SUMMARY_MARKER)
    // - Unclosed parallel tool calls [p-parallel-write, p-spawn-all, p-spawn-none] + TurnAborted("fork_boundary")
    // - First sampling request fills missing "interrupted" ToolResults BEFORE TurnAborted, with zero orphans!
    let all_raw = read_jsonl_items(&PathBuf::from(all_snap.session_path.clone().unwrap()));
    let env_idx = all_raw
        .iter()
        .position(|i| i.is_environment_context())
        .unwrap();
    let fork_idx = all_raw.iter().position(is_fork_boundary_reminder).unwrap();
    assert!(
        env_idx < fork_idx,
        "fork boundary must follow environment_context"
    );
    assert!(all_raw.iter().any(|i| matches!(
        i,
        ConversationItem::SystemReminder(r) if r.content.contains("PARENT_COMPACTED_SUMMARY_MARKER")
    )));
    assert!(all_raw.iter().any(|i| matches!(
        i,
        ConversationItem::TurnAborted(a) if a.reason == "fork_boundary"
    )));
    assert!(
        all_raw.iter().all(|i| !matches!(
            i,
            ConversationItem::User(u) if u.prompt_index.is_some()
        )),
        "inherited user messages must strip prompt_index"
    );
    let all_probe = f.child_probes.lock().unwrap()["default:all"][0].clone();
    let all_reqs = all_probe.captured_requests();
    assert_tool_pairing(&all_reqs[0]);
    let aborted_pos = all_reqs[0]
        .items
        .iter()
        .position(|i| matches!(i, ConversationItem::TurnAborted(_)))
        .unwrap();
    let interrupted_count = all_reqs[0]
        .items
        .iter()
        .enumerate()
        .filter(|(idx, i)| {
            *idx < aborted_pos
                && matches!(i, ConversationItem::ToolResult(r) if r.content == protocol::INTERRUPTED_TOOL_RESULT)
        })
        .count();
    assert_eq!(
        interrupted_count, 3,
        "all 3 unclosed parallel calls must receive interrupted results before TurnAborted"
    );
    // Verify parent's task_id lookup failed in child_all!
    assert!(all_reqs[1].items.iter().any(|i| matches!(
        i,
        ConversationItem::ToolResult(r) if r.tool_call_id == "ca-bg" && r.ok == Some(false) && parent_task_id.starts_with("b-")
    )));

    // Verify exact mid-turn `fork_turns="none"` shape: [System(child), User(env), AgentMessage(Followup), ...]
    // NO fork_context reminder, NO parent compaction summary, NO unclosed parent calls, NO TurnAborted!
    let none_probe = f.child_probes.lock().unwrap()["default:none"][0].clone();
    let none_req0 = &none_probe.captured_requests()[0];
    assert_tool_pairing(none_req0);
    assert!(!none_req0.items.iter().any(is_fork_boundary_reminder));
    assert!(!none_req0
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::TurnAborted(_))));
    assert!(!none_req0
        .items
        .iter()
        .any(|i| format!("{i:?}").contains("PARENT_COMPACTED_SUMMARY_MARKER")));
    assert!(matches!(
        none_req0.items.first(),
        Some(ConversationItem::System(_))
    ));
    assert!(none_req0
        .items
        .get(1)
        .is_some_and(|i| i.is_environment_context()));
    assert!(matches!(
        none_req0.items.get(2),
        Some(ConversationItem::AgentMessage(m)) if m.kind == AgentMessageKind::Followup && m.body == "none task"
    ));

    // Verify fork_turns="none" child IS compactable via Followup anchor!
    let none_items_done = read_jsonl_items(&PathBuf::from(none_snap.session_path.clone().unwrap()));
    assert!(last_turn_anchor_index(&none_items_done).is_some());
    assert!(chat::is_compactable(&none_items_done));

    // Switch parent route to compact_route (8k window), lower auto_compact threshold to 45% (3_600 tokens),
    // and spawn from idle checkpoint 4 so `too_small` (window=120) rejects pre-accept and
    // `compact_fit` (`fork_turns="all"`, no explicit model) triggers async first-turn auto-compaction!
    f.root_handle
        .set_route("compact_fit".into(), "compact-fit-model".into())
        .await
        .unwrap();
    f.root_handle.set_auto_compact_threshold(45);
    assert_eq!(
        f.root_handle
            .auto_compact_threshold_percent()
            .await
            .unwrap(),
        45
    );
    f.root_handle.begin_idle_checkpoint_for_test(4);
    let cancel_p4 = CancellationToken::new();

    // 1. too_small (window=120 < min_skeleton) is rejected pre-accept without falling back to empty context!
    let too_small_err = ctrl
        .spawn_agent(
            "too_small",
            "reject me".into(),
            Some("tiny_role"),
            Some(ForkTurns::None),
            None,
            None,
            None,
            "p-spawn-too-small",
            &cancel_p4,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(too_small_err, SubagentError::InvalidArguments(_)),
        "expected InvalidArguments for tiny window, got {too_small_err:?}"
    );
    assert!(
        ctrl.snapshots()
            .await
            .unwrap()
            .iter()
            .all(|s| s.canonical_path != "/root/too_small"),
        "pre-accept rejected spawn must not create /root/too_small"
    );

    // 2. compact_fit succeeds preflight and runs async first-turn compaction on its first turn,
    //    preserving <environment_context>, fork boundary, and Followup anchor!
    ctrl.spawn_agent(
        "compact_fit",
        "compact on first turn".into(),
        Some("tiny_role"),
        Some(ForkTurns::All),
        None,
        None,
        None,
        "p-spawn-compact-fit",
        &cancel_p4,
    )
    .await
    .expect("compact_fit spawn must pass preflight");
    let compact_snap = wait_for_settled_message(
        ctrl.as_ref(),
        "/root/compact_fit",
        AgentStatus::Completed,
        "CHILD_COMPACTED_TURN_RESULT",
    )
    .await;
    assert_eq!(
        compact_snap.message.as_deref(),
        Some("CHILD_COMPACTED_TURN_RESULT")
    );
    let compact_probe = f.child_probes.lock().unwrap()["tiny_role"][0].clone();
    let compact_reqs = compact_probe.captured_requests();
    assert_eq!(
        compact_reqs.len(),
        2,
        "expected [compaction summary request, post-compact first turn request]"
    );
    let post_compact_req = &compact_reqs[1];
    assert!(post_compact_req
        .items
        .iter()
        .any(|i| i.is_environment_context()));
    assert!(post_compact_req.items.iter().any(is_fork_boundary_reminder));
    assert!(post_compact_req.items.iter().any(|i| matches!(
        i,
        ConversationItem::AgentMessage(m)
            if m.kind == AgentMessageKind::Followup && m.body == "compact on first turn"
    )));
    assert!(post_compact_req.items.iter().any(|i| matches!(
        i,
        ConversationItem::SystemReminder(r) if r.content.contains("CHILD_FIRST_TURN_COMPACT_SUMMARY")
    )));

    std::fs::write(&parent_bg_go, b"go").unwrap();
    f.root_handle.shutdown().await.unwrap();
}

// ============================================================================
// §9.3: Config precedence, role intersection, policy tightening, approval isolation
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s9_03_config_precedence_role_intersection_and_approval_isolation() {
    let mut catalog = RoleCatalog::builtin();
    // Role with default_model + default_reasoning_effort to test that a role pins its model even with an explicit grade.
    catalog
        .register(AgentRole {
            name: "roled_model".into(),
            description: "Role with default model and effort.".into(),
            instructions: "Use role model defaults.".into(),
            allowed_tools: None,
            default_model: Some("role-model".into()),
            default_reasoning_effort: Some(ThinkingLevel::Low),
            can_delegate: true,
            can_background_bash: true,
            ..Default::default()
        })
        .unwrap();
    // Restricted delegating role: foreground-only bash, no skills, no write_file.
    catalog
        .register(AgentRole {
            name: "fg_delegator".into(),
            description: "Foreground bash + read_file + delegation only.".into(),
            instructions: "No skills, no background bash.".into(),
            allowed_tools: Some(vec![
                "read_file".into(),
                "bash".into(),
                "spawn_agent".into(),
            ]),
            default_model: None,
            default_reasoning_effort: None,
            can_delegate: true,
            can_background_bash: false,
            ..Default::default()
        })
        .unwrap();
    catalog
        .register(AgentRole {
            name: "no_delegate".into(),
            description: "Non-delegating role.".into(),
            instructions: "Cannot spawn or coordinate subagents.".into(),
            allowed_tools: None,
            default_model: None,
            default_reasoning_effort: None,
            can_delegate: false,
            can_background_bash: true,
            ..Default::default()
        })
        .unwrap();
    catalog
        .register(AgentRole {
            name: "filler_role".into(),
            description: "Filler leaf role for eviction.".into(),
            instructions: "Minimal leaf.".into(),
            allowed_tools: None,
            default_model: None,
            default_reasoning_effort: None,
            can_delegate: false,
            can_background_bash: false,
            ..Default::default()
        })
        .unwrap();

    let perm = QueuedAskPermission::new(false);
    let route_startup = plain_route("startup", "startup-model", 64_000, true);
    let route_switched = plain_route("switched", "switched-model", 64_000, true);
    let route_role = plain_route("role_prov", "role-model", 64_000, true);
    let route_explicit = plain_route("explicit_prov", "explicit-model", 64_000, true);
    let route_noreason = plain_route("noreason_prov", "noreason-model", 64_000, false);

    let sib_a_ask_entered = Arc::new(Notify::new());
    let sib_a_ask_release = Arc::new(Notify::new());
    let sib_b_ask_entered = Arc::new(Notify::new());
    let sib_b_ask_release = Arc::new(Notify::new());

    let f = HostFixture::new(
        vec![
            // Turn 1 (on switched-model, High):
            // - inherit_parent (no override -> switched-model + High)
            // - roled_default (roled_model -> role-model + Low)
            // - explicit_over (pinned role-model despite small grade + Medium)
            // - bad_role, bad_model, bad_effort (all rejected pre-spawn!)
            calls_response(vec![
                tool_call("s-inh", "spawn_agent", json!({"task_name": "inherit_parent", "message": "go", "fork_turns": "none"})),
                tool_call("s-role", "spawn_agent", json!({"task_name": "roled_default", "message": "go", "agent_type": "roled_model", "fork_turns": "none"})),
                tool_call("s-exp", "spawn_agent", json!({"task_name": "explicit_over", "message": "go", "agent_type": "roled_model", "fork_turns": "none", "model": "small", "reasoning_effort": "medium"})),
                tool_call("s-bad-role", "spawn_agent", json!({"task_name": "bad1", "message": "go", "agent_type": "no_such_role"})),
                // A full fork rejects any model override before route and effort validation.
                tool_call("s-bad-model", "spawn_agent", json!({"task_name": "bad2", "message": "go", "fork_turns": "none", "model": "unknown-model"})),
                tool_call("s-bad-eff", "spawn_agent", json!({"task_name": "bad3", "message": "go", "fork_turns": "none", "model": "small", "reasoning_effort": "high"})),
            ]),
            completed("turn1-done"),
            // Turn 2 (after root switches to explicit-model): spawns after_switch -> inherits explicit-model.
            calls_response(vec![tool_call(
                "s-after",
                "spawn_agent",
                json!({"task_name": "after_switch", "message": "go", "fork_turns": "none"}),
            )]),
            completed("turn2-done"),
            // Turn 3 (after earlier children are idle): spawns fg_worker -> spawns grandchild gc cleanly within cap=4.
            calls_response(vec![tool_call(
                "s-fg",
                "spawn_agent",
                json!({"task_name": "fg_worker", "message": "run restricted", "agent_type": "fg_delegator", "fork_turns": "none"}),
            )]),
            completed("turn3-done"),
        ],
        vec![
            ("roled_model", vec![vec![completed("role-done")], vec![completed("exp-done")]]),
            (
                "no_delegate",
                vec![
                    vec![
                        calls_response(vec![tool_call(
                            "nd-spawn",
                            "spawn_agent",
                            json!({"task_name": "illegal_gc", "message": "should fail", "fork_turns": "none"}),
                        )]),
                        completed("nd-turn1"),
                    ],
                    vec![
                        calls_response(vec![tool_call(
                            "nd-spawn-reload",
                            "spawn_agent",
                            json!({"task_name": "illegal_gc_reload", "message": "should fail after reload", "fork_turns": "none"}),
                        )]),
                        completed("nd-reloaded-done"),
                    ],
                ],
            ),
            (
                "filler_role",
                vec![
                    vec![completed("fill1")],
                    vec![completed("fill2")],
                    vec![completed("fill3")],
                    vec![completed("fill4")],
                ],
            ),
            (
                "fg_delegator",
                vec![vec![
                    // Turn 1 of fg_worker: tries denied load_skill, tries bg bash (rejected), runs fg bash, spawns grandchild `gc` (with role "default")!
                    calls_response(vec![
                        tool_call("fg-skill", "load_skill", json!({"skill": "secret_skill"})),
                        tool_call("fg-bg", "bash", json!({"command": "echo nope", "block_until_ms": 0})),
                        tool_call("fg-ok", "bash", json!({"command": "echo FG_ALLOWED_OK"})),
                        tool_call("fg-spawn-gc", "spawn_agent", json!({"task_name": "gc", "message": "grandchild check", "agent_type": "default", "fork_turns": "none"})),
                    ]),
                    completed("fg-worker-init"),
                    // Turn 2 of fg_worker (after live policy tightening on root!): bash "echo FORBIDDEN_CMD" must be denied!
                    calls_response(vec![tool_call(
                        "fg-tight-bash",
                        "bash",
                        json!({"command": "echo FORBIDDEN_CMD"}),
                    )]),
                    completed("fg-worker-after-tighten"),
                ]],
            ),
            (
                "default",
                vec![
                    vec![completed("inherit-done")], // 0: inherit_parent
                    vec![completed("after-switch-done")], // 1: after_switch
                    vec![
                        // 2: /root/fg_worker/gc initial turn: restricted (no load_skill, no bg bash)!
                        calls_response(vec![
                            tool_call("gc-skill", "load_skill", json!({"skill": "secret_skill"})),
                            tool_call("gc-bg", "bash", json!({"command": "echo nope", "block_until_ms": 50})),
                            tool_call("gc-ok", "bash", json!({"command": "echo GC_FG_OK"})),
                        ]),
                        completed("gc-done-1"),
                    ],
                    // 3: sib_a (2 writes to shared.txt -> AllowSession caches locally)
                    vec![
                        calls_response(vec![tool_call("sa-w1", "write_file", json!({"file_path": "shared.txt", "content": "from-a-1"}))]),
                        calls_response(vec![tool_call("sa-w2", "write_file", json!({"file_path": "shared.txt", "content": "from-a-2"}))]),
                        completed("sib-a-done"),
                    ],
                    // 4: sib_b (must NOT inherit sib_a's AllowSession)
                    vec![
                        calls_response(vec![tool_call("sb-w1", "write_file", json!({"file_path": "shared.txt", "content": "from-b-1"}))]),
                        completed("sib-b-done"),
                    ],
                    // 5..=7: evict_1, evict_2, evict_3 to ensure /root/fg_worker/gc is evicted under cap=4
                    vec![completed("e1")],
                    vec![completed("e2")],
                    vec![completed("e3")],
                    // 8: /root/fg_worker/gc RELOADED (must enforce tightened live_root_policy + restricted ToolScope!)
                    vec![
                        calls_response(vec![tool_call(
                            "gc-tight-bash",
                            "bash",
                            json!({"command": "echo FORBIDDEN_CMD"}),
                        )]),
                        completed("gc-done-after-reload"),
                    ],
                    // 9: cancel_a (interrupted mid-permission) & 10: stay_b (sibling permission stays alive!)
                    vec![calls_response(vec![tool_call("ca-w", "write_file", json!({"file_path": "iso.txt", "content": "a"}))]), completed("ca-after")],
                    vec![calls_response(vec![tool_call("sb2-w", "write_file", json!({"file_path": "iso.txt", "content": "b"}))]), completed("sb2-done")],
                ],
            ),
        ],
        Arc::clone(&perm) as Arc<dyn PermissionHandle>,
        |w, root_dir| {
            let skill_dir = root_dir.join(".tandrio").join("skills").join("secret_skill");
            std::fs::create_dir_all(&skill_dir).unwrap();
            std::fs::write(
                skill_dir.join("SKILL.md"),
                "---\nname: secret_skill\ndescription: hidden\n---\nSECRET_SKILL_PAYLOAD\n",
            )
            .unwrap();
            w.with_small_model(shell::SmallModelRoute::Available(route_noreason.clone()))
            .with_route_catalog(
                vec![
                    route_startup,
                    route_switched,
                    route_role,
                    route_explicit,
                    route_noreason,
                ],
                ThinkingLevel::Medium,
            )
            .with_subagent_origins(builtin_origins(&[
                "startup",
                "switched",
                "role_prov",
                "explicit_prov",
                "noreason_prov",
            ]))
            .with_role_catalog(catalog)
            .with_max_resident_subagents(4)
        },
    )
    .await;
    f.resolver.set_routes(vec![
        plain_route("startup", "startup-model", 64_000, true),
        plain_route("switched", "switched-model", 64_000, true),
        plain_route("role_prov", "role-model", 64_000, true),
        plain_route("explicit_prov", "explicit-model", 64_000, true),
        plain_route("noreason_prov", "noreason-model", 64_000, false),
    ]);

    // Root switches to switched-model + High BEFORE Turn 1.
    f.root_handle
        .set_route("switched".into(), "switched-model".into())
        .await
        .unwrap();
    f.root_handle.set_effort(ThinkingLevel::High).await.unwrap();

    let o1 = prompt_outcome(&f.root_handle, "p1", "spawn config precedence").await;
    assert!(matches!(o1, TurnOutcome::Completed { .. }), "{o1:?}");

    let ctrl = f.control();
    for path in [
        "/root/inherit_parent",
        "/root/roled_default",
        "/root/explicit_over",
    ] {
        wait_for_status(ctrl.as_ref(), path, AgentStatus::Completed).await;
    }

    // Root switches to explicit-model AFTER Turn 1; existing inherit_parent keeps switched-model, new after_switch gets explicit-model.
    f.root_handle
        .set_route("explicit_prov".into(), "explicit-model".into())
        .await
        .unwrap();
    let o2 = prompt_outcome(&f.root_handle, "p2", "spawn after route switch").await;
    assert!(matches!(o2, TurnOutcome::Completed { .. }), "{o2:?}");
    wait_for_status(ctrl.as_ref(), "/root/after_switch", AgentStatus::Completed).await;

    let o3 = prompt_outcome(
        &f.root_handle,
        "p3",
        "spawn restricted worker and grandchild",
    )
    .await;
    assert!(matches!(o3, TurnOutcome::Completed { .. }), "{o3:?}");
    wait_for_status(ctrl.as_ref(), "/root/fg_worker", AgentStatus::Completed).await;
    wait_for_status(ctrl.as_ref(), "/root/fg_worker/gc", AgentStatus::Completed).await;

    // Verify captured ChildSessionConfig model & effort precedence + restricted ToolScope on worker & grandchild!
    let cfgs = f.child_configs.lock().unwrap().clone();
    let cfg_for = |role_name: &str, model: &str| {
        cfgs.iter()
            .find(|c| c.role.name == role_name && c.route.model_id == model)
            .cloned()
    };
    let inh_cfg = cfg_for("default", "switched-model").expect("inherit_parent");
    assert_eq!(inh_cfg.thinking_level, Some(ThinkingLevel::High));
    for effort in [ThinkingLevel::Low, ThinkingLevel::Medium] {
        assert!(cfgs.iter().any(|c| c.role.name == "roled_model"
            && c.route.model_id == "role-model"
            && c.thinking_level == Some(effort)));
    }
    assert!(
        cfg_for("default", "explicit-model").is_some(),
        "after_switch inherits new parent model"
    );

    // Verify invalid combos rejected pre-spawn without creating agents.
    let root_req1 = &f.root_probe.captured_requests()[1];
    for (bad_call_id, reason) in [
        ("s-bad-role", "unknown agent_type"),
        ("s-bad-model", "unknown model"),
        ("s-bad-eff", "does not support reasoning_effort"),
    ] {
        let result = root_req1
            .items
            .iter()
            .find_map(|item| match item {
                ConversationItem::ToolResult(r) if r.tool_call_id == bad_call_id => Some(r),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing result for {bad_call_id}"));
        assert_eq!(result.ok, Some(false));
        assert!(
            result.content.contains("invalid_arguments") && result.content.contains(reason),
            "expected {reason} for {bad_call_id}, got {}",
            result.content
        );
    }

    // Verify fg_worker and grandchild fg_worker/gc both omitted load_skill, get_task_output, kill_task, and block_until_ms!
    let fg_probe = f.child_probes.lock().unwrap()["fg_delegator"][0].clone();
    let gc_probe = f.child_probes.lock().unwrap()["default"][2].clone();
    for (label, probe) in [("fg_worker", &fg_probe), ("gc", &gc_probe)] {
        let reqs = probe.captured_requests();
        let req0 = &reqs[0];
        let tool_names: Vec<_> = req0.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(
            !tool_names.contains(&"load_skill"),
            "{label} must omit load_skill: {tool_names:?}"
        );
        assert!(
            !tool_names.contains(&"get_task_output"),
            "{label} must omit get_task_output"
        );
        assert!(
            !tool_names.contains(&"kill_task"),
            "{label} must omit kill_task"
        );
        let bash_spec = req0.tools.iter().find(|t| t.name == "bash").unwrap();
        assert!(bash_spec.parameters["properties"]
            .get("block_until_ms")
            .is_none());
        let sys = match req0.items.first() {
            Some(ConversationItem::System(s)) => s.content.as_str(),
            _ => panic!("missing system"),
        };
        assert!(!sys.contains("SECRET_SKILL_PAYLOAD"));
        assert!(!sys.contains("<skill_catalog>\n") && !sys.contains("</skill_catalog>"));
        let last_blob = format!("{:?}", reqs.last().unwrap().items);
        assert!(
            !last_blob.contains("SECRET_SKILL_PAYLOAD"),
            "denied load_skill leaked"
        );
    }

    let fg_req1 = &fg_probe.captured_requests()[1];
    assert!(fg_req1.items.iter().any(|i| matches!(
        i,
        ConversationItem::ToolResult(r)
            if r.tool_call_id == "fg-skill" && r.ok == Some(false) && !r.content.contains("SECRET_SKILL_PAYLOAD")
    )), "fg_worker load_skill must fail cleanly");
    assert!(
        fg_req1.items.iter().any(|i| matches!(
            i,
            ConversationItem::ToolResult(r) if r.tool_call_id == "fg-bg" && r.ok == Some(false)
        )),
        "fg_worker background bash must fail cleanly"
    );
    assert!(fg_req1.items.iter().any(|i| matches!(
        i,
        ConversationItem::ToolResult(r)
            if r.tool_call_id == "fg-ok" && r.ok == Some(true) && r.content.contains("FG_ALLOWED_OK")
    )), "fg_worker foreground bash must succeed");
    assert!(
        fg_req1.items.iter().any(|i| matches!(
            i,
            ConversationItem::ToolResult(r) if r.tool_call_id == "fg-spawn-gc" && r.ok == Some(true)
        )),
        "fg_worker spawn_agent must succeed"
    );

    let gc_req1 = &gc_probe.captured_requests()[1];
    assert!(gc_req1.items.iter().any(|i| matches!(
        i,
        ConversationItem::ToolResult(r)
            if r.tool_call_id == "gc-skill" && r.ok == Some(false) && !r.content.contains("SECRET_SKILL_PAYLOAD")
    )), "grandchild load_skill must fail cleanly");
    assert!(
        gc_req1.items.iter().any(|i| matches!(
            i,
            ConversationItem::ToolResult(r) if r.tool_call_id == "gc-bg" && r.ok == Some(false)
        )),
        "grandchild background bash must fail cleanly"
    );
    assert!(
        gc_req1.items.iter().any(|i| matches!(
            i,
            ConversationItem::ToolResult(r)
                if r.tool_call_id == "gc-ok" && r.ok == Some(true) && r.content.contains("GC_FG_OK")
        )),
        "grandchild foreground bash must succeed"
    );

    // Tighten live policy on /root BEFORE execution of next fg_worker turn and BEFORE reload of fg_worker/gc!
    let mut tightened = f.root_handle.policy().clone();
    tightened.policy = PermissionPolicy::compile(&[PermissionRule {
        action: RuleAction::Deny,
        tool: RuleTool::Bash,
        pattern: Some("*FORBIDDEN_CMD*".into()),
    }])
    .unwrap();
    f.root_handle.update_live_policy(tightened);

    // Wake resident /root/fg_worker -> live policy deny blocks "echo FORBIDDEN_CMD" BEFORE execution!
    let cancel = CancellationToken::new();
    f.root_handle.begin_idle_checkpoint_for_test(3);
    ctrl.send_agent_message(
        "/root/fg_worker",
        "try forbidden cmd".into(),
        AgentMessageMode::Queue,
        None,
        "call-tight-fg",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/fg_worker", AgentStatus::Completed).await;
    let fg_last = fg_probe.captured_requests().last().unwrap().clone();
    assert!(fg_last.items.iter().any(|i| matches!(
        i,
        ConversationItem::ToolResult(r) if r.tool_call_id == "fg-tight-bash" && r.ok == Some(false)
    )), "resident child must observe live tightened policy");

    // Now test concurrent AllowSession isolation across /root/sib_a and /root/sib_b!
    perm.push_for_path(
        "/root/sib_a",
        PermissionDecision::AllowSession,
        Some((
            Arc::clone(&sib_a_ask_entered),
            Arc::clone(&sib_a_ask_release),
        )),
    );
    perm.push_for_path(
        "/root/sib_b",
        PermissionDecision::Deny,
        Some((
            Arc::clone(&sib_b_ask_entered),
            Arc::clone(&sib_b_ask_release),
        )),
    );
    ctrl.spawn_agent(
        "sib_a",
        "write twice".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "spawn-siba",
        &cancel,
    )
    .await
    .unwrap();
    sib_a_ask_entered.notified().await;
    ctrl.spawn_agent(
        "sib_b",
        "write once".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "spawn-sibb",
        &cancel,
    )
    .await
    .unwrap();
    sib_b_ask_entered.notified().await;
    sib_a_ask_release.notify_waiters();
    sib_b_ask_release.notify_waiters();
    wait_for_status(ctrl.as_ref(), "/root/sib_a", AgentStatus::Completed).await;
    wait_for_status(ctrl.as_ref(), "/root/sib_b", AgentStatus::Interrupted).await;

    // sib_a ran 2 writes to shared.txt -> PermissionHandle asked ONLY ONCE for /root/sib_a (AllowSession cached locally!),
    // NOT leaked to /root or /root/sib_b!
    let asked_a = perm
        .asked()
        .iter()
        .filter(|(p, t)| p.as_deref() == Some("/root/sib_a") && t == "write_file")
        .count();
    assert_eq!(
        asked_a, 1,
        "AllowSession must prevent second ask inside /root/sib_a"
    );
    let sib_b_snap = snap_by_path(ctrl.as_ref(), "/root/sib_b").await;
    let sib_b_items = read_jsonl_items(&PathBuf::from(sib_b_snap.session_path.unwrap()));
    assert!(sib_b_items.iter().any(|i| matches!(
        i,
        ConversationItem::ToolResult(r) if r.tool_call_id == "sb-w1" && r.outcome == Some(InvocationOutcome::Denied)
    )), "sib_b must not inherit sib_a's AllowSession grant");

    // Evict /root/fg_worker/gc via 3 more spawns, then reload /root/fg_worker/gc -> reloaded grandchild STILL has
    // tightened policy AND restricted ToolScope!
    for idx in 1..=3 {
        ctrl.spawn_agent(
            &format!("evict_{idx}"),
            "fill cap".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            &format!("evict-c-{idx}"),
            &cancel,
        )
        .await
        .unwrap();
        wait_for_status(
            ctrl.as_ref(),
            &format!("/root/evict_{idx}"),
            AgentStatus::Completed,
        )
        .await;
    }
    wait_for_resident(ctrl.as_ref(), "/root/fg_worker/gc", false).await;
    let probes_before_reload = f.child_probes.lock().unwrap()["default"].len();
    ctrl.send_agent_message(
        "/root/fg_worker/gc",
        "after reload check".into(),
        AgentMessageMode::Queue,
        None,
        "wake-gc-reload",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/fg_worker/gc", AgentStatus::Completed).await;
    let gc_reloaded_probe = f.child_probes.lock().unwrap()["default"][probes_before_reload].clone();
    let gc_reloaded_reqs = gc_reloaded_probe.captured_requests();
    assert!(!gc_reloaded_reqs[0]
        .tools
        .iter()
        .any(|t| t.name == "load_skill"));
    assert!(gc_reloaded_reqs[0]
        .tools
        .iter()
        .find(|t| t.name == "bash")
        .unwrap()
        .parameters["properties"]
        .get("block_until_ms")
        .is_none());
    assert!(gc_reloaded_reqs.last().unwrap().items.iter().any(|i| matches!(
        i,
        ConversationItem::ToolResult(r) if r.tool_call_id == "gc-tight-bash" && r.ok == Some(false)
    )), "reloaded grandchild must enforce tightened live_root_policy");

    // Concurrent permission cancel isolation: spawn cancel_a and stay_b, hold both on PermissionHandle,
    // interrupt cancel_a -> cancel_a's turn cancels while stay_b's ask completes on Allow!
    let ca_entered = Arc::new(Notify::new());
    let ca_release = Arc::new(Notify::new());
    let sb_entered = Arc::new(Notify::new());
    let sb_release = Arc::new(Notify::new());
    perm.push_for_path(
        "/root/cancel_a",
        PermissionDecision::Allow,
        Some((Arc::clone(&ca_entered), Arc::clone(&ca_release))),
    );
    perm.push_for_path(
        "/root/stay_b",
        PermissionDecision::Allow,
        Some((Arc::clone(&sb_entered), Arc::clone(&sb_release))),
    );
    ctrl.spawn_agent(
        "cancel_a",
        "ask".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "ca",
        &cancel,
    )
    .await
    .unwrap();
    ca_entered.notified().await;
    ctrl.spawn_agent(
        "stay_b",
        "ask".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sb",
        &cancel,
    )
    .await
    .unwrap();
    sb_entered.notified().await;

    let int_res = ctrl
        .interrupt_agent("/root/cancel_a", None, "int-ca", &cancel)
        .await
        .unwrap();
    assert_eq!(int_res.previous_status, AgentStatus::Running);
    wait_for_status(ctrl.as_ref(), "/root/cancel_a", AgentStatus::Interrupted).await;
    assert_eq!(
        snap_by_path(ctrl.as_ref(), "/root/stay_b").await.status,
        AgentStatus::Running
    );

    sb_release.notify_waiters();
    wait_for_status(ctrl.as_ref(), "/root/stay_b", AgentStatus::Completed).await;
    ca_release.notify_waiters();

    // `can_delegate: false` capability cap: coordination tools stripped both initially and across reload,
    // `spawn_agent` rejected, and descendant role intersection preserves the non-delegation cap!
    ctrl.spawn_agent(
        "leaf_nd",
        "attempt delegation".into(),
        Some("no_delegate"),
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-nd",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_settled_message(
        ctrl.as_ref(),
        "/root/leaf_nd",
        AgentStatus::Completed,
        "nd-turn1",
    )
    .await;
    let nd_probe0 = f.child_probes.lock().unwrap()["no_delegate"][0].clone();
    let nd_reqs0 = nd_probe0.captured_requests();
    let nd_tool_names0: Vec<_> = nd_reqs0[0].tools.iter().map(|t| t.name.as_str()).collect();
    for coord_tool in AGENT_COORDINATION_TOOLS {
        assert!(
            !nd_tool_names0.contains(coord_tool),
            "no_delegate must strip coordination tool {coord_tool}: {nd_tool_names0:?}"
        );
    }
    assert!(
        nd_reqs0[1].items.iter().any(|i| matches!(
            i,
            ConversationItem::ToolResult(r) if r.tool_call_id == "nd-spawn" && r.ok == Some(false)
        )),
        "no_delegate spawn_agent invocation must fail"
    );
    let nd_cfg = f
        .child_configs
        .lock()
        .unwrap()
        .iter()
        .find(|c| c.role.name == "no_delegate")
        .cloned()
        .expect("captured no_delegate ChildSessionConfig");
    assert!(!nd_cfg.reload_spec.can_delegate);
    let default_role = RoleCatalog::builtin().get("default").unwrap().clone();
    assert!(default_role.can_delegate);
    let inherited_descendant_scope = nd_cfg
        .effective_tool_scope
        .intersect(&default_role.tool_scope());
    for coord_tool in AGENT_COORDINATION_TOOLS {
        assert!(
            !inherited_descendant_scope.allows(coord_tool),
            "descendant of can_delegate=false must inherit stripped {coord_tool}"
        );
    }

    for idx in 1..=4 {
        ctrl.spawn_agent(
            &format!("nd_fill_{idx}"),
            "evict nd".into(),
            Some("filler_role"),
            Some(ForkTurns::None),
            None,
            None,
            None,
            &format!("sp-nd-fill-{idx}"),
            &cancel,
        )
        .await
        .unwrap();
        wait_for_status(
            ctrl.as_ref(),
            &format!("/root/nd_fill_{idx}"),
            AgentStatus::Completed,
        )
        .await;
    }
    wait_for_resident(ctrl.as_ref(), "/root/leaf_nd", false).await;
    ctrl.send_agent_message(
        "/root/leaf_nd",
        "retry spawn after reload".into(),
        AgentMessageMode::Queue,
        None,
        "wake-nd-reload",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_settled_message(
        ctrl.as_ref(),
        "/root/leaf_nd",
        AgentStatus::Completed,
        "nd-reloaded-done",
    )
    .await;
    let nd_probe1 = f.child_probes.lock().unwrap()["no_delegate"][1].clone();
    let nd_reqs1 = nd_probe1.captured_requests();
    let nd_tool_names1: Vec<_> = nd_reqs1[0].tools.iter().map(|t| t.name.as_str()).collect();
    for coord_tool in AGENT_COORDINATION_TOOLS {
        assert!(
            !nd_tool_names1.contains(coord_tool),
            "reloaded no_delegate must still strip coordination tool {coord_tool}: {nd_tool_names1:?}"
        );
    }
    assert!(nd_reqs1[1].items.iter().any(|i| matches!(
        i,
        ConversationItem::ToolResult(r) if r.tool_call_id == "nd-spawn-reload" && r.ok == Some(false)
    )), "reloaded no_delegate spawn_agent invocation must fail");

    f.root_handle.shutdown().await.unwrap();
}

// ============================================================================
// §9.4: Delivery modes (note / steer / queue), parallel tool group, eviction, budget, not_resumable
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s9_04_delivery_modes_running_idle_evicted_and_reload_failure() {
    let t1_step1_started = Arc::new(Notify::new());
    let t1_step1_release = Arc::new(Notify::new());
    let t1_parallel_ask_entered = Arc::new(Notify::new());
    let t1_parallel_ask_release = Arc::new(Notify::new());

    // Prepare 101 tool-call steps for budget verification on turn 1 (50 initial + steer + 51 more -> hits 100!)
    // followed by turn 2 (queued) running 60 steps and completing (proving reset 100-step budget!).
    let mut worker_scripts = Vec::new();
    // 1. Initial turn (T1): gated step 1 -> parallel batch [read_file, write_file] -> 98 list_dir steps -> hits limit 100!
    worker_scripts.push(gated_calls(
        Arc::clone(&t1_step1_started),
        Arc::clone(&t1_step1_release),
        vec![
            tool_call(
                "w-par-read",
                "read_file",
                json!({"file_path": "missing.txt"}),
            ),
            tool_call(
                "w-par-write",
                "write_file",
                json!({"file_path": "par.txt", "content": "ok"}),
            ),
        ],
    ));
    // Spam 350 TextDelta events on step 2 to stress SessionEvent channel alongside on_turn_finished_and_claim_next!
    let mut spam_events: Vec<SamplingEvent> = (0..350)
        .map(|i| SamplingEvent::TextDelta {
            request_id: String::new(),
            text: format!("d{i} "),
        })
        .collect();
    spam_events.push(SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![tool_call("w-step-2", "list_dir", json!({"file_path": "."}))],
        ),
    });
    worker_scripts.push(ScriptedResponse::Events(spam_events));
    for idx in 3..=100 {
        worker_scripts.push(calls_response(vec![tool_call(
            &format!("w-step-{idx}"),
            "read_file",
            json!({"file_path": format!("missing-t1-{idx}.txt")}),
        )]));
    }
    // Turn 2 (queued T2, fresh 100-loop budget): runs 60 tool calls + completes!
    for idx in 0..60 {
        worker_scripts.push(calls_response(vec![tool_call(
            &format!("w-t2-{idx}"),
            "read_file",
            json!({"path": format!("missing-t2-{idx}.txt")}),
        )]));
    }
    worker_scripts.push(completed("T2_FRESH_BUDGET_DONE"));

    // Turn 3 (idle note + finishing-turn steer + deferred queue)
    let t3_started = Arc::new(Notify::new());
    let t3_release = Arc::new(Notify::new());
    worker_scripts.push(gated_text(
        Arc::clone(&t3_started),
        Arc::clone(&t3_release),
        "T3_BEFORE_FINISHING_STEER",
    ));
    worker_scripts.push(completed("T3_AFTER_FINISHING_STEER"));
    worker_scripts.push(completed("T4_DEFERRED_QUEUE_DONE"));

    let perm = QueuedAskPermission::new(false);
    perm.push_for_path(
        "/root/worker",
        PermissionDecision::Allow,
        Some((
            Arc::clone(&t1_parallel_ask_entered),
            Arc::clone(&t1_parallel_ask_release),
        )),
    );

    let f = HostFixture::new(
        vec![completed("root-drained")],
        vec![(
            "default",
            vec![
                worker_scripts,
                vec![completed("filler1")],
                vec![completed("filler2")],
                vec![completed("filler3")],
                vec![completed("filler4")],
                // Turn 5 (after eviction + reload with buffered notes!)
                vec![completed("T5_RELOADED_AFTER_EVICTION")],
            ],
        )],
        Arc::clone(&perm) as Arc<dyn PermissionHandle>,
        |w, _| w.with_max_resident_subagents(4),
    )
    .await;

    let ctrl = f.control();
    let cancel = CancellationToken::new();
    f.root_handle.begin_idle_checkpoint_for_test(1);
    ctrl.spawn_agent(
        "worker",
        "start T1".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "spawn-w",
        &cancel,
    )
    .await
    .unwrap();
    t1_step1_started.notified().await;

    // During T1 step 1: send note + queue + steer -> queue stays held for T2, note+steer join T1 AFTER parallel tool group!
    ctrl.send_agent_message(
        "/root/worker",
        "N1_MID_TURN".into(),
        AgentMessageMode::Note,
        None,
        "c-n1",
        &cancel,
    )
    .await
    .unwrap();
    ctrl.send_agent_message(
        "/root/worker",
        "Q1_NEXT_TURN".into(),
        AgentMessageMode::Queue,
        None,
        "c-q1",
        &cancel,
    )
    .await
    .unwrap();
    t1_step1_release.notify_waiters();

    // Parallel tool group [read_file, write_file] blocks on write_file's permission!
    t1_parallel_ask_entered.notified().await;
    // Send steer while parallel group is STILL open!
    ctrl.send_agent_message(
        "/root/worker",
        "S1_MID_PARALLEL".into(),
        AgentMessageMode::Steer,
        None,
        "c-s1",
        &cancel,
    )
    .await
    .unwrap();
    t1_parallel_ask_release.notify_waiters();

    // Observe progress through both long turns without continuously taking
    // tree snapshots while the worker runs its 100 + 60 tool steps.
    let worker_probe = f.child_probes.lock().unwrap()["default"][0].clone();
    wait_until("queued T2 starts after T1 reaches its step limit", || {
        worker_probe.submits.load(Ordering::SeqCst) >= 101
    })
    .await;
    wait_until("T2 reaches its final sample", || {
        worker_probe.submits.load(Ordering::SeqCst) >= 161
    })
    .await;
    let done_t2 = wait_for_settled_message(
        ctrl.as_ref(),
        "/root/worker",
        AgentStatus::Completed,
        "T2_FRESH_BUDGET_DONE",
    )
    .await;
    assert_eq!(done_t2.message.as_deref(), Some("T2_FRESH_BUDGET_DONE"));

    let worker_reqs = worker_probe.captured_requests();
    // Verify parallel tool group finished BEFORE S1_MID_PARALLEL / N1_MID_TURN entered!
    let step2_req = &worker_reqs[1];
    assert_tool_pairing(step2_req);
    let par_read_pos = step2_req
        .items
        .iter()
        .position(
            |i| matches!(i, ConversationItem::ToolResult(r) if r.tool_call_id == "w-par-read"),
        )
        .unwrap();
    let par_write_pos = step2_req
        .items
        .iter()
        .position(
            |i| matches!(i, ConversationItem::ToolResult(r) if r.tool_call_id == "w-par-write"),
        )
        .unwrap();
    let n1_pos = step2_req
        .items
        .iter()
        .position(|i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "N1_MID_TURN"))
        .unwrap();
    let s1_pos = step2_req
        .items
        .iter()
        .position(|i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "S1_MID_PARALLEL"))
        .unwrap();
    assert!(par_read_pos < n1_pos && par_write_pos < n1_pos && n1_pos < s1_pos);
    // Q1_NEXT_TURN was NOT in T1 (steps 0..100); it arrived in T2!
    assert!(!worker_reqs[99]
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "Q1_NEXT_TURN")));
    assert!(worker_reqs[100]
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "Q1_NEXT_TURN")));
    // Verify 100-step cap enforced on T1 even with in-turn steer (100 calls -> MaxTurnsReached), and T2 ran 61 calls with fresh budget!
    assert_eq!(worker_reqs.len(), 161);

    // Idle note does NOT wake idle worker!
    let submits_before_note = worker_probe.submits.load(Ordering::SeqCst);
    ctrl.send_agent_message(
        "/root/worker",
        "N_IDLE_1".into(),
        AgentMessageMode::Note,
        None,
        "c-nidle",
        &cancel,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        snap_by_path(ctrl.as_ref(), "/root/worker").await.status,
        AgentStatus::Completed
    );
    assert_eq!(
        worker_probe.submits.load(Ordering::SeqCst),
        submits_before_note
    );

    // Wake T3 with steer -> receives N_IDLE_1 + T3_WAKE_STEER; send late Note, deferred Queue, and finishing Steer while gated in T3!
    // Earlier notes + finishing steer drain in T3; deferred Q_NEXT waits until T4.
    ctrl.send_agent_message(
        "/root/worker",
        "T3_WAKE_STEER".into(),
        AgentMessageMode::Steer,
        None,
        "c-t3",
        &cancel,
    )
    .await
    .unwrap();
    t3_started.notified().await;

    ctrl.send_agent_message(
        "/root/worker",
        "N3_ALONGSIDE_STEER".into(),
        AgentMessageMode::Note,
        None,
        "c-n3",
        &cancel,
    )
    .await
    .unwrap();
    ctrl.send_agent_message(
        "/root/worker",
        "Q4_DEFERRED".into(),
        AgentMessageMode::Queue,
        None,
        "c-q4",
        &cancel,
    )
    .await
    .unwrap();
    ctrl.send_agent_message(
        "/root/worker",
        "S3_KEEP_OPEN".into(),
        AgentMessageMode::Steer,
        None,
        "c-s3",
        &cancel,
    )
    .await
    .unwrap();
    t3_release.notify_waiters();

    wait_until_async("T4_DEFERRED_QUEUE_DONE", || async {
        snap_by_path(ctrl.as_ref(), "/root/worker")
            .await
            .message
            .as_deref()
            == Some("T4_DEFERRED_QUEUE_DONE")
    })
    .await;
    let reqs_after_t4 = worker_probe.captured_requests();
    let t3_cont_req = &reqs_after_t4[162];
    let t4_req = &reqs_after_t4[163];
    // T3 continuation saw N3_ALONGSIDE_STEER + S3_KEEP_OPEN in order, WITHOUT Q4_DEFERRED.
    let n3_p = t3_cont_req
        .items
        .iter()
        .position(
            |i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "N3_ALONGSIDE_STEER"),
        )
        .unwrap();
    let s3_p = t3_cont_req
        .items
        .iter()
        .position(|i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "S3_KEEP_OPEN"))
        .unwrap();
    assert!(n3_p < s3_p);
    assert!(!t3_cont_req
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "Q4_DEFERRED")));
    // T4 saw Q4_DEFERRED!
    assert!(t4_req
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "Q4_DEFERRED")));

    // Evict /root/worker after sending pre-eviction note, send post-eviction note while unloaded, then queue ->
    // all messages delivered ONCE in sequence order across eviction!
    ctrl.send_agent_message(
        "/root/worker",
        "EV_NOTE_BEFORE".into(),
        AgentMessageMode::Note,
        None,
        "c-ev1",
        &cancel,
    )
    .await
    .unwrap();
    for idx in 1..=4 {
        ctrl.spawn_agent(
            &format!("filler_{idx}"),
            "fill".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            &format!("c-fil-{idx}"),
            &cancel,
        )
        .await
        .unwrap();
        wait_for_status(
            ctrl.as_ref(),
            &format!("/root/filler_{idx}"),
            AgentStatus::Completed,
        )
        .await;
    }
    wait_for_resident(ctrl.as_ref(), "/root/worker", false).await;
    ctrl.send_agent_message(
        "/root/worker",
        "EV_NOTE_WHILE_UNLOADED".into(),
        AgentMessageMode::Note,
        None,
        "c-ev2",
        &cancel,
    )
    .await
    .unwrap();
    // Note while unloaded does NOT reload!
    assert!(!snap_by_path(ctrl.as_ref(), "/root/worker").await.resident);

    let probe_count_before = f.child_probes.lock().unwrap()["default"].len();
    ctrl.send_agent_message(
        "/root/worker",
        "EV_QUEUE_RELOAD".into(),
        AgentMessageMode::Queue,
        None,
        "c-ev3",
        &cancel,
    )
    .await
    .unwrap();
    wait_until_async("T5_RELOADED_AFTER_EVICTION", || async {
        snap_by_path(ctrl.as_ref(), "/root/worker")
            .await
            .message
            .as_deref()
            == Some("T5_RELOADED_AFTER_EVICTION")
    })
    .await;
    let reloaded_probe = f.child_probes.lock().unwrap()["default"][probe_count_before].clone();
    let rel_req0 = &reloaded_probe.captured_requests()[0];
    let seq_bodies: Vec<&str> = rel_req0
        .items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::AgentMessage(m) => Some(m.body.as_str()),
            _ => None,
        })
        .collect();
    let p_ev1 = seq_bodies
        .iter()
        .position(|b| *b == "EV_NOTE_BEFORE")
        .unwrap();
    let p_ev2 = seq_bodies
        .iter()
        .position(|b| *b == "EV_NOTE_WHILE_UNLOADED")
        .unwrap();
    let p_ev3 = seq_bodies
        .iter()
        .position(|b| *b == "EV_QUEUE_RELOAD")
        .unwrap();
    assert!(
        p_ev1 < p_ev2 && p_ev2 < p_ev3,
        "expected ordered delivery once: {seq_bodies:?}"
    );
    assert_eq!(
        seq_bodies
            .iter()
            .filter(|b| **b == "EV_NOTE_BEFORE")
            .count(),
        1
    );
    assert_eq!(
        seq_bodies
            .iter()
            .filter(|b| **b == "EV_NOTE_WHILE_UNLOADED")
            .count(),
        1
    );
    assert_eq!(
        seq_bodies
            .iter()
            .filter(|b| **b == "EV_QUEUE_RELOAD")
            .count(),
        1
    );

    // Reload failure returns distinguishable `NotResumable(reason)` and updates snapshot!
    // Evict filler_1 (or worker) -> set resolver failure ConfigChanged -> send queue -> Err(NotResumable("config_changed")).
    let filler1 = wait_for_resident(ctrl.as_ref(), "/root/filler_1", false).await;
    assert!(!filler1.resident);
    f.resolver.set_fail(Some(ReloadConfigError::ConfigChanged));
    let reload_err = ctrl
        .send_agent_message(
            "/root/filler_1",
            "try reload".into(),
            AgentMessageMode::Queue,
            None,
            "c-reload-fail",
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(
        reload_err,
        SubagentError::NotResumable("config_changed".into())
    );
    let failed_snap = snap_by_path(ctrl.as_ref(), "/root/filler_1").await;
    assert!(!failed_snap.resumable);
    assert_eq!(
        failed_snap.reload_failure.as_deref(),
        Some("config_changed")
    );

    // A steer after input closes must still reach the child.
    let gf = GatedTreeFixture::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![vec![
            gated_text(Arc::clone(&t3_started), Arc::clone(&t3_release), "SEG1"),
            completed("SEG2_FINISHING_STEER"),
        ]],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let gc = gf.control();
    gc.spawn_agent(
        "late",
        "go".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "g-sp",
        &cancel,
    )
    .await
    .unwrap();
    t3_started.notified().await;
    let late_sid = snap_by_path(gc.as_ref(), "/root/late").await.session_id;
    let empty_hit = Arc::new(Notify::new());
    let empty_rel = Arc::new(Notify::new());
    gf.manager
        .hold_child_input_closed(&late_sid, Arc::clone(&empty_hit), Arc::clone(&empty_rel));
    t3_release.notify_waiters();
    empty_hit.notified().await;
    gc.send_agent_message(
        "/root/late",
        "finishing-steer".into(),
        AgentMessageMode::Steer,
        None,
        "g-st",
        &cancel,
    )
    .await
    .unwrap();
    empty_rel.notify_waiters();
    let late_done = wait_for_settled_message(
        gc.as_ref(),
        "/root/late",
        AgentStatus::Completed,
        "SEG2_FINISHING_STEER",
    )
    .await;
    assert_eq!(late_done.message.as_deref(), Some("SEG2_FINISHING_STEER"));

    gf.root_handle.shutdown().await.unwrap();
    f.root_handle.shutdown().await.unwrap();
}

// ============================================================================
// §9.5: Turn terminal routing, dual cursors, WaitBounds, ParentInputWatch
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_wait_agent_waits_for_mail_and_subtask_results() {
    let bounds = WaitBounds {
        min_ms: 10,
        default_ms: 200,
        max_ms: 3_000,
    };
    let finish_subtask = Arc::new(Notify::new());
    let fixture = GatedTreeFixture::new(
        2,
        bounds,
        vec![],
        vec![
            vec![
                calls_response(vec![tool_call(
                    "wait-for-mail",
                    "wait_agent",
                    json!({"timeout_ms": 3_000}),
                )]),
                calls_response(vec![tool_call(
                    "spawn-subtask",
                    "spawn_agent",
                    json!({"task_name": "check", "message": "Check the clarification", "fork_turns": "none"}),
                )]),
                calls_response(vec![tool_call(
                    "wait-for-subtask",
                    "wait_agent",
                    json!({"timeout_ms": 3_000}),
                )]),
                completed("review result"),
            ],
            vec![gated_text(
                Arc::new(Notify::new()),
                Arc::clone(&finish_subtask),
                "check complete",
            )],
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let root = fixture.control();
    let cancel = CancellationToken::new();
    let parked = Arc::new(Notify::new());
    fixture.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked)),
        ..Default::default()
    });
    root.spawn_agent(
        "reviewer",
        "Review independently and return the result.".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "spawn-reviewer",
        &cancel,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(2), parked.notified())
        .await
        .expect("mailbox wait must park even with no direct subagent tasks");
    root.send_agent_message(
        "/root/reviewer",
        "REVIEW_CLARIFICATION".into(),
        AgentMessageMode::Note,
        None,
        "new-note",
        &cancel,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(2), parked.notified())
        .await
        .expect("default wait must park for an in-flight subtask");
    finish_subtask.notify_one();
    let child = wait_for_status(root.as_ref(), "/root/reviewer", AgentStatus::Completed).await;
    let items = read_jsonl_items(Path::new(child.session_path.as_deref().unwrap()));
    let wait_result = |id| {
        let result = items.iter().find_map(|item| match item {
            ConversationItem::ToolResult(result) if result.tool_call_id == id => Some(result),
            _ => None,
        });
        let result = result.expect("recorded wait_agent result");
        assert_eq!(result.ok, Some(true), "{}", result.content);
        serde_json::from_str::<AgentWaitResult>(&result.content).unwrap()
    };
    let mail_wait = wait_result("wait-for-mail");
    assert!(!mail_wait.timed_out, "{mail_wait:?}");
    assert!(
        mail_wait.message.contains("[/root message]"),
        "{mail_wait:?}"
    );
    assert!(!mail_wait.message.contains("REVIEW_CLARIFICATION"));
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::AgentMessage(note) if note.body == "REVIEW_CLARIFICATION"
    )));
    let subtask_wait = wait_result("wait-for-subtask");
    assert!(!subtask_wait.timed_out, "{subtask_wait:?}");
    assert!(subtask_wait
        .message
        .contains("[/root/reviewer/check turn_result]"));
    fixture.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s9_05_turn_terminal_routing_wait_cursors_and_timeout_bounds() {
    // Part A: <= 8 KiB UTF-8-truncated TurnResult persisted on idle /root immediately;
    // on_sampling_submitted advances cursor despite higher-notice_seq BackgroundTaskNotice;
    // subsequent wait_agent blocks on /root/review without stale wakeup or swallowing newer inbox mail!
    let long_utf8 = format!("前{}", "界".repeat(3_500)); // > 8 KiB multibyte UTF-8
    assert!(long_utf8.len() > NOTICE_CAP);

    let review_started = Arc::new(Notify::new());
    let review_release = Arc::new(Notify::new());
    let bounds = WaitBounds {
        min_ms: 80,
        default_ms: 500,
        max_ms: 3_000,
    };

    let gf = GatedTreeFixture::new(
        4,
        bounds,
        vec![
            completed("root-consumed-turnresult"),
            gated_text(
                Arc::new(Notify::new()),
                Arc::new(Notify::new()),
                "root-held-for-input",
            ),
        ],
        vec![
            vec![completed(&long_utf8)],
            vec![gated_text(
                Arc::clone(&review_started),
                Arc::clone(&review_release),
                "review-done",
            )],
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let ctrl = gf.control();
    let cancel = CancellationToken::new();

    // Seed a higher-notice_seq BackgroundTaskNotice in /root's JSONL before /root/a finishes.
    gf.root_handle
        .push_item(ConversationItem::BackgroundTaskNotice(
            BackgroundTaskNoticeItem {
                notice_seq: 9,
                delivery_id: "bg-interleaved".into(),
                entries: vec![BackgroundTaskNoticeEntry {
                    task_id: "t-bg".into(),
                    status: BackgroundTaskNoticeStatus::Completed,
                    exit_code: Some(0),
                    signal: None,
                    duration_ms: Some(5),
                    label: "bg".into(),
                    output_note: None,
                    cleanup_unconfirmed: false,
                }],
                remaining_pending: 0,
                summary: "bg done".into(),
            },
        ))
        .await
        .unwrap();

    ctrl.spawn_agent(
        "a",
        "produce long utf8".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "c-a",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/a", AgentStatus::Completed).await;

    // Idle /root persists TurnResult immediately without starting a /root model turn!
    wait_until_async("idle root persisted TurnResult", || async {
        gf.root_handle.items().await.unwrap().iter().any(|i| {
            matches!(i, ConversationItem::AgentMessage(m) if m.kind == AgentMessageKind::TurnResult && m.sender_path == "/root/a")
        })
    })
    .await;
    assert_eq!(gf.root_probe.submits.load(Ordering::SeqCst), 0);

    let tr_msg = gf
        .root_handle
        .items()
        .await
        .unwrap()
        .to_vec()
        .into_iter()
        .filter_map(|i| match i {
            ConversationItem::AgentMessage(m)
                if m.sender_path == "/root/a" && m.kind == AgentMessageKind::TurnResult =>
            {
                Some(m)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tr_msg.len(), 1, "exactly one TurnResult to direct parent");
    assert!(tr_msg[0].truncated);
    assert!(tr_msg[0].body.len() <= NOTICE_CAP);
    assert!(long_utf8.starts_with(&tr_msg[0].body));

    // Submit prompt on /root -> next sampling request submits the TurnResult and triggers on_sampling_submitted!
    let o_root = prompt_outcome(&gf.root_handle, "rp1", "read TurnResult").await;
    assert!(matches!(o_root, TurnOutcome::Completed { .. }));
    let root_reqs = gf.root_probe.captured_requests();
    assert!(root_reqs[0].items.iter().any(|i| matches!(
        i,
        ConversationItem::AgentMessage(m) if m.message_id == tr_msg[0].message_id
    )));

    // Spawn /root/review (blocked) -> subsequent wait_agent on /root MUST NOT return stale /root/a activity;
    // it parks until /root/review finishes!
    gf.root_handle.begin_idle_checkpoint_for_test(2);
    let parked = Arc::new(Notify::new());
    gf.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked)),
        ..Default::default()
    });
    ctrl.spawn_agent(
        "review",
        "running".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "c-rev",
        &cancel,
    )
    .await
    .unwrap();
    review_started.notified().await;

    let wait_task = tokio::spawn({
        let ctrl = Arc::clone(&ctrl);
        let c = cancel.clone();
        async move { ctrl.wait_agent(2_000, &c).await }
    });
    parked.notified().await;
    assert!(
        !wait_task.is_finished(),
        "must not return stale /root/a after on_sampling_submitted"
    );
    review_release.notify_waiters();
    let wait_res = wait_task.await.unwrap().unwrap();
    assert!(!wait_res.timed_out);
    assert!(wait_res.message.contains("/root/review"));
    assert!(!wait_res.message.contains("/root/a"));
    gf.manager.set_wait_hooks(WaitTestHooks::default());

    // Part B: Delay segment A's terminal until segment B is running on the SAME actor!
    let seg_a_start = Arc::new(Notify::new());
    let seg_a_rel = Arc::new(Notify::new());
    let seg_b_start = Arc::new(Notify::new());
    let seg_b_rel = Arc::new(Notify::new());
    let gf2 = GatedTreeFixture::new(
        2,
        bounds,
        vec![],
        vec![
            vec![
                gated_text(
                    Arc::clone(&seg_a_start),
                    Arc::clone(&seg_a_rel),
                    "DELAYED_A_BODY",
                ),
                gated_text(
                    Arc::clone(&seg_b_start),
                    Arc::clone(&seg_b_rel),
                    "RUNNING_B_BODY",
                ),
            ],
            vec![completed("slot-b-filler")],
            vec![completed("slot-c-filler")],
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let c2 = gf2.control();
    c2.spawn_agent(
        "w",
        "seg-a".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-w",
        &cancel,
    )
    .await
    .unwrap();
    seg_a_start.notified().await;

    let term_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    gf2.manager.set_terminal_route_gate(Some(term_gate.clone()));
    c2.send_agent_message(
        "/root/w",
        "seg-b".into(),
        AgentMessageMode::Queue,
        None,
        "q-b",
        &cancel,
    )
    .await
    .unwrap();
    seg_a_rel.notify_one();
    seg_b_start.notified().await;
    wait_until("terminal route parked", || {
        term_gate.entered_count.load(Ordering::SeqCst) >= 1
    })
    .await;
    gf2.manager.set_terminal_route_gate(None);
    term_gate.release.notify_waiters();

    // Wait for delayed A TurnResult while B is STILL running on /root/w!
    let mut waited_a = String::new();
    timeout(Duration::from_secs(3), async {
        loop {
            let w = c2.wait_agent(200, &cancel).await.unwrap();
            if !w.timed_out {
                waited_a.push_str(&w.message);
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(waited_a.contains("/root/w"));
    let w_snap = snap_by_path(c2.as_ref(), "/root/w").await;
    assert_eq!(w_snap.status, AgentStatus::Running);
    assert_eq!(w_snap.task_line.as_deref(), Some("seg-b"));
    assert_ne!(w_snap.message.as_deref(), Some("DELAYED_A_BODY"));
    // B still owns its slot and is ineligible for eviction under cap=2!
    c2.spawn_agent(
        "fill1",
        "f1".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "f1",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c2.as_ref(), "/root/fill1", AgentStatus::Completed).await;
    c2.spawn_agent(
        "fill2",
        "f2".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "f2",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c2.as_ref(), "/root/fill2", AgentStatus::Completed).await;
    assert!(
        snap_by_path(c2.as_ref(), "/root/w").await.resident,
        "running B must not be evicted"
    );
    assert!(
        !snap_by_path(c2.as_ref(), "/root/fill1").await.resident,
        "idle fill1 evicted instead of running B"
    );

    seg_b_rel.notify_one();
    wait_for_status(c2.as_ref(), "/root/w", AgentStatus::Completed).await;

    // Completed can be visible before the parent receives the TurnResult.
    // Wait for both segments and both fillers before draining the activity cursor.
    wait_until_async("all four TurnResults persisted on the idle root", || async {
        let items = gf2.root_handle.items().await.unwrap();
        ["DELAYED_A_BODY", "RUNNING_B_BODY", "slot-b-filler", "slot-c-filler"]
            .iter()
            .all(|body| {
                items.iter().any(|i| matches!(
                    i,
                    ConversationItem::AgentMessage(m) if m.kind == AgentMessageKind::TurnResult && m.body == *body
                ))
            })
    })
    .await;
    let a_bodies = gf2
        .root_handle
        .items()
        .await
        .unwrap()
        .into_iter()
        .filter(|i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "DELAYED_A_BODY"))
        .count();
    assert_eq!(a_bodies, 1);

    // Part C: wait_agent backlog / subscribe-before-check / ParentInputWatch (root-only!) / cancel / timeout / clamp!
    // The earlier wait consumed segment A. Drain the other three direct-child results.
    let backlog = c2.wait_agent(80, &cancel).await.unwrap();
    for path in ["/root/fill1", "/root/fill2", "/root/w"] {
        assert!(
            backlog.message.contains(path),
            "missing {path} in {backlog:?}"
        );
    }
    // 1. Timeout bounds via WaitAgentTool: negative or > max -> invalid_arguments; < min -> clamped to min_ms (80 ms)!
    let bad_neg = call_coord_tool(
        WaitAgentTool::new(Arc::clone(&c2), bounds),
        &gf2.cwd,
        None,
        "w-neg",
        json!({"timeout_ms": -1}),
    )
    .await;
    assert!(!bad_neg.ok && bad_neg.prompt_text.contains("invalid_arguments"));
    let bad_over = call_coord_tool(
        WaitAgentTool::new(Arc::clone(&c2), bounds),
        &gf2.cwd,
        None,
        "w-over",
        json!({"timeout_ms": 3_001}),
    )
    .await;
    assert!(!bad_over.ok && bad_over.prompt_text.contains("invalid_arguments"));
    let clamped = call_coord_tool(
        WaitAgentTool::new(Arc::clone(&c2), bounds),
        &gf2.cwd,
        None,
        "w-clamp",
        json!({"timeout_ms": 1}),
    )
    .await;
    assert!(clamped.ok);
    let clamped_json: AgentWaitResult = serde_json::from_str(&clamped.prompt_text).unwrap();
    assert!(clamped_json.timed_out, "{clamped_json:?}");
    assert!(
        clamped_json.message.contains("80 ms"),
        "{}",
        clamped_json.message
    );

    // Verify WaitBounds::default() exact spec constants (10_000 / 30_000 / 3_600_000).
    assert_eq!(WaitBounds::DEFAULT.min_ms, 10_000);
    assert_eq!(WaitBounds::DEFAULT.default_ms, 30_000);
    assert_eq!(WaitBounds::DEFAULT.max_ms, 3_600_000);

    // 2. Subscribe-before-check race: send note from /root/w -> /root between subscribe and recheck!
    let w_sid = snap_by_path(c2.as_ref(), "/root/w").await.session_id;
    let w_ctrl = gf2.manager.control_for_session(&w_sid).unwrap();
    let sub_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    gf2.manager.set_wait_hooks(WaitTestHooks {
        after_subscribe_before_recheck: Some(sub_gate.clone()),
        ..Default::default()
    });
    let wait_race = tokio::spawn({
        let c2 = Arc::clone(&c2);
        let c = cancel.clone();
        async move { c2.wait_agent(2_000, &c).await }
    });
    sub_gate.entered.notified().await;
    w_ctrl
        .send_agent_message(
            "/root",
            "DO_NOT_CONSUME_BODY".into(),
            AgentMessageMode::Note,
            None,
            "note-race",
            &cancel,
        )
        .await
        .unwrap();
    gf2.manager.set_wait_hooks(WaitTestHooks::default());
    sub_gate.release.notify_waiters();
    let w_race_res = wait_race.await.unwrap().unwrap();
    assert!(!w_race_res.timed_out);
    assert!(w_race_res.message.contains("/root/w"));
    assert!(!w_race_res.message.contains("DO_NOT_CONSUME_BODY"));
    // Second wait_agent does NOT spin on same already-reported activity!
    let no_spin = c2.wait_agent(80, &cancel).await.unwrap();
    assert!(no_spin.timed_out);

    // 3. Cancellation on parked wait_agent returns Cancelled without touching agents or losing later mail!
    let cancel_parked = Arc::new(Notify::new());
    gf2.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&cancel_parked)),
        ..Default::default()
    });
    let cancel_tok = CancellationToken::new();
    let cancelled_wait = tokio::spawn({
        let c2 = Arc::clone(&c2);
        let ct = cancel_tok.clone();
        async move { c2.wait_agent(2_000, &ct).await }
    });
    cancel_parked.notified().await;
    cancel_tok.cancel();
    assert_eq!(
        cancelled_wait.await.unwrap().unwrap_err(),
        SubagentError::Cancelled
    );
    gf2.manager.set_wait_hooks(WaitTestHooks::default());

    // 4. ParentInputWatch on /root ONLY: while a real root turn is held on gf, submit a queued real user prompt
    //    on /root -> sets ParentInputWatch pending on /root -> /root's wait_agent returns "Wait interrupted by new input."
    //    without advancing activity cursor, while a child's wait_agent does NOT wake from /root's ParentInputWatch!
    let root_hold_started = Arc::new(Notify::new());
    let root_hold_release = Arc::new(Notify::new());
    let gf3 = GatedTreeFixture::new(
        2,
        bounds,
        vec![
            gated_text(
                Arc::clone(&root_hold_started),
                Arc::clone(&root_hold_release),
                "held-1",
            ),
            completed("queued-user-interjection"),
        ],
        vec![vec![completed("c-init")]],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let c3 = gf3.control();
    c3.spawn_agent(
        "c",
        "go".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-c",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c3.as_ref(), "/root/c", AgentStatus::Completed).await;
    let _ = c3.wait_agent(80, &cancel).await.unwrap();
    let c_sid = snap_by_path(c3.as_ref(), "/root/c").await.session_id;
    let c_ctrl = gf3.manager.control_for_session(&c_sid).unwrap();

    // Start a held root turn, then queue a real user prompt -> ParentInputWatch becomes pending!
    let held_rx = begin_prompt(&gf3.root_handle, "hold-turn", "hold");
    root_hold_started.notified().await;

    let gate_piw = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    gf3.manager.set_wait_hooks(WaitTestHooks {
        after_subscribe_before_recheck: Some(gate_piw.clone()),
        ..Default::default()
    });
    let wait_piw = tokio::spawn({
        let c3 = Arc::clone(&c3);
        let c = cancel.clone();
        async move { c3.wait_agent(2_000, &c).await }
    });
    gate_piw.entered.notified().await;

    c_ctrl
        .send_agent_message(
            "/root",
            "PRESERVED_MAIL".into(),
            AgentMessageMode::Note,
            None,
            "n-piw",
            &cancel,
        )
        .await
        .unwrap();
    // Real user prompt queued while turn is held -> updates queue & activates ParentInputWatch!
    let mut root_events = gf3.root_handle.subscribe().unwrap();
    let queued_user_rx = begin_prompt(&gf3.root_handle, "user-interject", "user interjection!");
    timeout(Duration::from_secs(5), async {
        while let Some(ev) = root_events.recv().await {
            if let SessionEvent::PromptQueueState { queued, .. } = ev {
                if queued.iter().any(|q| q.prompt_id == "user-interject") {
                    break;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for queued PromptQueueState");
    gf3.manager.set_wait_hooks(WaitTestHooks::default());
    gate_piw.release.notify_waiters();

    let interjected = wait_piw.await.unwrap().unwrap();
    assert!(!interjected.timed_out);
    assert!(
        interjected
            .message
            .contains("Wait interrupted by new input."),
        "{}",
        interjected.message
    );

    // While user prompt is STILL queued/unleased on /root, child /root/c calling wait_agent must NOT wake early!
    let child_wait = c_ctrl.wait_agent(80, &cancel).await.unwrap();
    assert!(
        child_wait.timed_out,
        "child must ignore /root ParentInputWatch: {child_wait:?}"
    );

    // Cancel and drop queued user prompt BEFORE it samples PRESERVED_MAIL, then settle held turn.
    let (cancel_tx, cancel_rx) = oneshot::channel();
    gf3.root_handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    root_hold_release.notify_waiters();
    let _ = timeout(Duration::from_secs(5), cancel_rx).await.unwrap();
    let _ = timeout(Duration::from_secs(5), held_rx).await.unwrap();
    let _ = timeout(Duration::from_secs(5), queued_user_rx)
        .await
        .unwrap();
    // Subsequent wait_agent on /root STILL sees the unconsumed activity from PRESERVED_MAIL!
    let after_piw = c3.wait_agent(200, &cancel).await.unwrap();
    assert!(!after_piw.timed_out);
    assert!(after_piw.message.contains("/root/c"));

    gf3.root_handle.shutdown().await.unwrap();
    gf2.root_handle.shutdown().await.unwrap();
    gf.root_handle.shutdown().await.unwrap();
}

// ============================================================================
// §9.6: Capacity contention, PendingSpawnGuard, residency_gate, 2-tier LRU, evicted parent + grandchild
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s9_06_capacity_contention_and_evicted_parent_with_running_grandchild() {
    let cancel = CancellationToken::new();

    // Part A: Default cap = 4 shared across depths (depth 1, 2, 3), all-busy -> CapacityExceeded,
    // concurrent spawn/reload contention never exceeds cap 4, AND PendingSpawnGuard releases slot & placeholder
    // on both failed init and cancelled/dropped mid-await Future!
    let a_start = Arc::new(Notify::new());
    let a_rel = Arc::new(Notify::new());
    let b_start = Arc::new(Notify::new());
    let b_rel = Arc::new(Notify::new());
    let c_start = Arc::new(Notify::new());
    let c_rel = Arc::new(Notify::new());
    let d_start = Arc::new(Notify::new());
    let d_rel = Arc::new(Notify::new());

    let gf = GatedTreeFixture::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![
            vec![gated_text(
                Arc::clone(&a_start),
                Arc::clone(&a_rel),
                "a-done",
            )],
            vec![gated_text(
                Arc::clone(&b_start),
                Arc::clone(&b_rel),
                "b-done",
            )],
            vec![gated_text(
                Arc::clone(&c_start),
                Arc::clone(&c_rel),
                "c-done",
            )],
            vec![gated_text(
                Arc::clone(&d_start),
                Arc::clone(&d_rel),
                "d-done",
            )],
            vec![completed("reused-after-drop")],
            vec![completed("after-factory-fail")],
            vec![completed("burst-1")],
            vec![completed("burst-2")],
            vec![completed("burst-3")],
            vec![completed("burst-4")],
            vec![completed("burst-5")],
            vec![completed("burst-6")],
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let ctrl = gf.control();

    // Spawn 4 running agents across 3 levels: /root/a -> /root/a/b -> /root/a/b/c, plus /root/d!
    ctrl.spawn_agent(
        "a",
        "a".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-a",
        &cancel,
    )
    .await
    .unwrap();
    a_start.notified().await;
    let a_sid = snap_by_path(ctrl.as_ref(), "/root/a").await.session_id;
    let a_ctrl = gf.manager.control_for_session(&a_sid).unwrap();
    a_ctrl
        .spawn_agent(
            "b",
            "b".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "s-b",
            &cancel,
        )
        .await
        .unwrap();
    b_start.notified().await;
    let b_sid = snap_by_path(ctrl.as_ref(), "/root/a/b").await.session_id;
    let b_ctrl = gf.manager.control_for_session(&b_sid).unwrap();
    b_ctrl
        .spawn_agent(
            "c",
            "c".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "s-c",
            &cancel,
        )
        .await
        .unwrap();
    c_start.notified().await;
    ctrl.spawn_agent(
        "d",
        "d".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-d",
        &cancel,
    )
    .await
    .unwrap();
    d_start.notified().await;

    let snaps_full = ctrl.snapshots().await.unwrap();
    assert_eq!(
        snaps_full
            .iter()
            .filter(|s| s.canonical_path != "/root" && s.resident)
            .count(),
        4
    );
    assert_eq!(
        snaps_full
            .iter()
            .filter(|s| s.canonical_path != "/root" && s.status == AgentStatus::Running)
            .count(),
        4
    );

    // All 4 slots are busy Running -> 5th spawn returns CapacityExceeded immediately!
    let full_err = ctrl
        .spawn_agent(
            "e",
            "overflow".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "s-e",
            &cancel,
        )
        .await
        .unwrap_err();
    assert_eq!(full_err, SubagentError::CapacityExceeded);

    // Release 1 running slot (/root/d), then test PendingSpawnGuard on:
    // (1) dropped/cancelled mid-await Future at BeforeFactoryReturn -> releases slot & placeholder cleanly!
    d_rel.notify_waiters();
    wait_for_status(ctrl.as_ref(), "/root/d", AgentStatus::Completed).await;
    // Also release a, b, c so we can test failed init + dropped Future cleanly.
    a_rel.notify_waiters();
    b_rel.notify_waiters();
    c_rel.notify_waiters();
    wait_for_status(ctrl.as_ref(), "/root/a", AgentStatus::Completed).await;
    wait_for_status(ctrl.as_ref(), "/root/a/b", AgentStatus::Completed).await;
    wait_for_status(ctrl.as_ref(), "/root/a/b/c", AgentStatus::Completed).await;

    let pause = SpawnTestGate::new(SpawnPause::BeforeFactoryReturn);
    gf.factory.set_return_gate(Some(pause.clone()));
    let dropped_fut = {
        let ctrl = Arc::clone(&ctrl);
        let cancel = cancel.clone();
        tokio::spawn(async move {
            ctrl.spawn_agent(
                "drop_me",
                "aborted mid-await".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                None,
                "s-drop",
                &cancel,
            )
            .await
        })
    };
    pause.entered.notified().await;
    // Abort the future handle mid-await (drops PendingSpawnGuard without running rollback_now)!
    dropped_fut.abort();
    let _ = dropped_fut.await;
    gf.factory.set_return_gate(None);
    pause.release.notify_waiters();

    // Wait for detached PendingSpawnGuard cleanup -> placeholder "drop_me" is reusable & slot freed!
    wait_until("PendingSpawnGuard cleanup finished", || {
        gf.manager.reserved_slots() == 0 && !gf.manager.has_open_agents()
    })
    .await;
    // Reuse exact same task_name "drop_me"!
    ctrl.spawn_agent(
        "drop_me",
        "reused".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-reuse",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/drop_me", AgentStatus::Completed).await;

    // (2) Failed init (factory.fail_next_creates(1)) releases slot & placeholder cleanly!
    gf.factory.fail_next_creates(1);
    let init_err = ctrl
        .spawn_agent(
            "fail_init",
            "boom".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "s-fail",
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(init_err, SubagentError::Runtime(_)));
    ctrl.spawn_agent(
        "fail_init",
        "retry after fail".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-fail-ok",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/fail_init", AgentStatus::Completed).await;

    // Concurrent spawn burst under cap=4 never exceeds 4 resident subagents!
    let burst_barrier = Arc::new(Barrier::new(6));
    let mut burst_tasks = Vec::new();
    for i in 0..6 {
        let ctrl = Arc::clone(&ctrl);
        let b = Arc::clone(&burst_barrier);
        let c = cancel.clone();
        burst_tasks.push(tokio::spawn(async move {
            b.wait().await;
            let res = ctrl
                .spawn_agent(
                    &format!("burst_{i}"),
                    "burst".into(),
                    None,
                    Some(ForkTurns::None),
                    None,
                    None,
                    None,
                    &format!("s-burst-{i}"),
                    &c,
                )
                .await;
            let resident = ctrl
                .snapshots()
                .await
                .unwrap()
                .into_iter()
                .filter(|s| s.canonical_path != "/root" && s.resident)
                .count();
            assert!(
                resident <= 4,
                "resident subagents exceeded cap 4: {resident}"
            );
            res
        }));
    }
    for t in burst_tasks {
        let _ = t.await.unwrap();
        let resident = ctrl
            .snapshots()
            .await
            .unwrap()
            .into_iter()
            .filter(|s| s.canonical_path != "/root" && s.resident)
            .count();
        assert!(
            resident <= 4,
            "resident subagents exceeded cap 4: {resident}"
        );
    }
    gf.root_handle.shutdown().await.unwrap();

    // Part B: `max_resident > 4` supports > 4 hops (6 hops!) with ZERO hardcoded depth cap!
    let gf_deep = GatedTreeFixture::new(
        6,
        WaitBounds::default(),
        vec![],
        (0..6).map(|_| vec![completed("hop-ok")]).collect(),
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let deep_root_ctrl = gf_deep.control();
    let mut parent_ctrl = Arc::clone(&deep_root_ctrl);
    let mut expected_path = "/root".to_string();
    for hop in 1..=6 {
        let name = format!("h{hop}");
        let spawned = parent_ctrl
            .spawn_agent(
                &name,
                "hop".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                None,
                &format!("deep-{hop}"),
                &cancel,
            )
            .await
            .unwrap();
        expected_path = format!("{expected_path}/{name}");
        assert_eq!(spawned.task_name, expected_path);
        let snap = wait_for_status(
            deep_root_ctrl.as_ref(),
            &expected_path,
            AgentStatus::Completed,
        )
        .await;
        parent_ctrl = gf_deep
            .manager
            .control_for_session(&snap.session_id)
            .unwrap();
    }
    assert_eq!(expected_path, "/root/h1/h2/h3/h4/h5/h6");
    gf_deep.root_handle.shutdown().await.unwrap();

    // Part C: `residency_gate` read pin skips busy LRU candidate for next candidate +
    // 2-tier LRU eviction (idle w/o bash -> idle w/ bash) + permission_waiting_count protection +
    // evicted parent receives grandchild TurnResult in inbox!
    let perm = QueuedAskPermission::new(false);
    let wait_perm_entered = Arc::new(Notify::new());
    let wait_perm_release = Arc::new(Notify::new());
    perm.push_for_path(
        "/root/perm_wait",
        PermissionDecision::Allow,
        Some((
            Arc::clone(&wait_perm_entered),
            Arc::clone(&wait_perm_release),
        )),
    );

    let bg_flag = tempfile::tempdir().unwrap();
    let bg_go = bg_flag.path().join("lru_go.flag");
    let bg_cmd = format!(
        "while [ ! -f '{}' ]; do sleep 0.02; done; echo BG_LRU_DONE",
        bg_go.display()
    );

    let legacy1 = Arc::new(Notify::new());
    let legacy1_release = Arc::new(Notify::new());
    let gf2 = GatedTreeFixture::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![
            // 1: /root/a_pinned (idle w/o bash, oldest LRU)
            vec![completed("a-pinned-done")],
            // 2: /root/b_next (idle w/o bash, second LRU)
            vec![completed("b-next-done")],
            // 3: /root/c_new (triggers eviction of b_next while a_pinned is residency_gate-pinned!)
            vec![completed("c-new-done")],
            // 4: /root/d_tier2 (has real background bash!)
            vec![
                calls_response(vec![tool_call(
                    "d-bg",
                    "bash",
                    json!({"command": bg_cmd, "block_until_ms": 0}),
                )]),
                gated_text(legacy1.clone(), legacy1_release.clone(), "d-bg-started"),
            ],
            // 5: /root/e_tier1 (idle w/o bash, newer than d_tier2!)
            vec![completed("e-tier1-done")],
            // 6: /root/f_evict_tier1 (evicts e_tier1 FIRST, keeping older d_tier2 with background bash!)
            vec![completed("f-done")],
        ],
        Arc::clone(&perm) as Arc<dyn PermissionHandle>,
    )
    .await;
    let c2 = gf2.control();
    c2.spawn_agent(
        "a_pinned",
        "a".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "p-a",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c2.as_ref(), "/root/a_pinned", AgentStatus::Completed).await;
    c2.spawn_agent(
        "b_next",
        "b".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "p-b",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c2.as_ref(), "/root/b_next", AgentStatus::Completed).await;

    // Pin /root/a_pinned via residency_gate: park send_agent_message(note) at BeforeInitialSubmit
    // so PendingSendGuard holds `rt.try_pin_residency()` without marking a_pinned Running or blocking /root.
    // Then bump b_next's LRU so a_pinned is strictly oldest LRU AND pinned -> c_new skips a_pinned and evicts b_next!
    gf2.root_handle.begin_idle_checkpoint_for_test(1);
    let pin_gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    gf2.manager.set_test_gate(Some(pin_gate.clone()));
    let pin_send = tokio::spawn({
        let c2 = Arc::clone(&c2);
        let cancel = cancel.clone();
        async move {
            c2.send_agent_message(
                "/root/a_pinned",
                "pinning residency gate".into(),
                AgentMessageMode::Note,
                Some("t-pin"),
                "pin-note-1",
                &cancel,
            )
            .await
        }
    });
    pin_gate.entered.notified().await;
    gf2.manager.set_test_gate(None);
    c2.send_agent_message(
        "/root/b_next",
        "bump lru newer than a_pinned".into(),
        AgentMessageMode::Note,
        None,
        "bump-b-lru",
        &cancel,
    )
    .await
    .unwrap();

    // Spawning /root/c_new tries oldest LRU /root/a_pinned -> try_write_owned() fails -> skips to /root/b_next!
    c2.spawn_agent(
        "c_new",
        "c".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "p-c",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c2.as_ref(), "/root/c_new", AgentStatus::Completed).await;
    assert!(
        snap_by_path(c2.as_ref(), "/root/a_pinned").await.resident,
        "pinned /root/a_pinned must be skipped"
    );
    assert!(
        !snap_by_path(c2.as_ref(), "/root/b_next").await.resident,
        "/root/b_next must be evicted instead"
    );

    pin_gate.release.notify_waiters();
    pin_send.await.unwrap().unwrap();

    // 2-tier LRU: /root/d_tier2 (has background bash, older) + /root/e_tier1 (no bash, newer)
    // First spawn d_tier2 (evicts c_new or a_pinned), then e_tier1 (evicts remaining w/o bash -> leaves d_tier2 & e_tier1!).
    c2.spawn_agent(
        "d_tier2",
        "d".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "p-d",
        &cancel,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(5), legacy1.notified())
        .await
        .unwrap();
    gf2.observed(&snap_by_path(c2.as_ref(), "/root/d_tier2").await.session_id)
        .tasks
        .unwrap()
        .restore_legacy_services_for_test(1);
    legacy1_release.notify_one();
    wait_for_status(c2.as_ref(), "/root/d_tier2", AgentStatus::Completed).await;
    c2.spawn_agent(
        "e_tier1",
        "e".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "p-e",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c2.as_ref(), "/root/e_tier1", AgentStatus::Completed).await;
    // Now resident set is {d_tier2 (with bash, older), e_tier1 (no bash, newer)}.
    assert!(snap_by_path(c2.as_ref(), "/root/d_tier2").await.resident);
    assert!(snap_by_path(c2.as_ref(), "/root/e_tier1").await.resident);

    // Spawn f_evict_tier1 -> Tier 1 MUST evict e_tier1 (no bash) even though d_tier2 is older LRU!
    c2.spawn_agent(
        "f_evict_tier1",
        "f".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "p-f",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c2.as_ref(), "/root/f_evict_tier1", AgentStatus::Completed).await;
    assert!(
        snap_by_path(c2.as_ref(), "/root/d_tier2").await.resident,
        "Tier 1 must spare d_tier2 with active bash"
    );
    assert!(
        !snap_by_path(c2.as_ref(), "/root/e_tier1").await.resident,
        "Tier 1 must evict e_tier1 without bash"
    );

    std::fs::write(&bg_go, b"go").unwrap();
    gf2.root_handle.shutdown().await.unwrap();

    // Verify ChildPermissionHandle + TreeState permission_waiting_count protection AND evicted parent receiving grandchild TurnResult!
    let gc_start = Arc::new(Notify::new());
    let gc_rel = Arc::new(Notify::new());
    let gf3 = GatedTreeFixture::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![
            vec![completed("p-init"), completed("p-reloaded")], // /root/parent
            vec![gated_text(
                Arc::clone(&gc_start),
                Arc::clone(&gc_rel),
                "GC_RESULT_TO_EVICTED_PARENT",
            )], // /root/parent/gc
            vec![completed("fill1")],
            vec![
                calls_response(vec![tool_call(
                    "pw-w",
                    "write_file",
                    json!({"file_path": "pw.txt", "content": "pw"}),
                )]),
                completed("pw-done"),
            ],
        ],
        Arc::clone(&perm) as Arc<dyn PermissionHandle>,
    )
    .await;
    let c3 = gf3.control();
    c3.spawn_agent(
        "parent",
        "p".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-p",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c3.as_ref(), "/root/parent", AgentStatus::Completed).await;
    let p_sid = snap_by_path(c3.as_ref(), "/root/parent").await.session_id;
    let p_ctrl = gf3.manager.control_for_session(&p_sid).unwrap();
    p_ctrl
        .spawn_agent(
            "gc",
            "gc".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "sp-gc",
            &cancel,
        )
        .await
        .unwrap();
    gc_start.notified().await;

    // Spawn /root/fill1 -> evicts idle /root/parent while /root/parent/gc stays Running!
    c3.spawn_agent(
        "fill1",
        "f".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-f1",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c3.as_ref(), "/root/fill1", AgentStatus::Completed).await;
    assert!(!snap_by_path(c3.as_ref(), "/root/parent").await.resident);
    assert_eq!(
        snap_by_path(c3.as_ref(), "/root/parent/gc").await.status,
        AgentStatus::Running
    );

    // Release /root/parent/gc -> TurnResult enters evicted /root/parent's inbox atomically before snapshot settles!
    gc_rel.notify_waiters();
    wait_for_settled_message(
        c3.as_ref(),
        "/root/parent/gc",
        AgentStatus::Completed,
        "GC_RESULT_TO_EVICTED_PARENT",
    )
    .await;
    assert!(!snap_by_path(c3.as_ref(), "/root/parent").await.resident);

    // Also test permission_waiting_count: evict fill1 when /root/perm_wait is waiting permission -> cannot evict perm_wait!
    c3.spawn_agent(
        "perm_wait",
        "pw".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-pw",
        &cancel,
    )
    .await
    .unwrap();
    wait_perm_entered.notified().await;
    // Now slots are {gc (completed, idle), perm_wait (waiting permission)} -> reloading /root/parent evicts gc, NOT perm_wait!
    c3.send_agent_message(
        "/root/parent",
        "PARENT_RELOAD_Q".into(),
        AgentMessageMode::Queue,
        None,
        "q-p",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c3.as_ref(), "/root/parent", AgentStatus::Completed).await;
    assert!(
        snap_by_path(c3.as_ref(), "/root/perm_wait").await.resident,
        "permission_waiting node must never be evicted"
    );
    assert!(!snap_by_path(c3.as_ref(), "/root/parent/gc").await.resident);

    // Verify reloaded /root/parent saw GC_RESULT_TO_EVICTED_PARENT before PARENT_RELOAD_Q!
    let p_reloaded_reqs = gf3
        .child_probes
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .captured_requests();
    let gc_pos = p_reloaded_reqs[0].items.iter().position(|i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "GC_RESULT_TO_EVICTED_PARENT")).unwrap();
    let q_pos = p_reloaded_reqs[0]
        .items
        .iter()
        .position(|i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "PARENT_RELOAD_Q"))
        .unwrap();
    assert!(gc_pos < q_pos);

    wait_perm_release.notify_waiters();
    wait_for_status(c3.as_ref(), "/root/perm_wait", AgentStatus::Completed).await;
    gf3.root_handle.shutdown().await.unwrap();
}

// ============================================================================
// §9.7: Long-lived subagent real Bash ownership & natural exit
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s9_07_long_lived_subagent_real_bash_ownership() {
    let legacy1 = Arc::new(Notify::new());
    let legacy1_release = Arc::new(Notify::new());
    let working = Arc::new(Notify::new());
    let flag_dir = tempfile::tempdir().unwrap();
    let go_flag = flag_dir.path().join("child_bg_go.flag");
    let started_flag = flag_dir.path().join("child_bg_started.flag");
    let bg_cmd = format!(
        "printf 'CHILD_BG_STARTED\\n'; touch '{}'; while [ ! -f '{}' ]; do sleep 0.02; done; printf 'CHILD_BG_FINISHED\\n'",
        started_flag.display(),
        go_flag.display()
    );

    let f = HostFixture::new(
        vec![completed("root-drained")],
        vec![(
            "default",
            vec![
                // /root/worker: Turn 1 starts real background bash -> ends turn;
                // Turn 2 is interrupted, then Turn 3 reads the natural exit notice.
                vec![
                    calls_response(vec![tool_call(
                        "w-start-bg",
                        "bash",
                        json!({"command": bg_cmd, "block_until_ms": 0}),
                    )]),
                    gated_text(
                        legacy1.clone(),
                        legacy1_release.clone(),
                        "worker-bg-launched",
                    ),
                    gated_text(working.clone(), Arc::new(Notify::new()), "discarded turn"),
                    completed("worker-read-real-output"),
                ],
                // /root/sibling: spawned AFTER worker starts bash -> dynamically gets real task_id!
                vec![
                    calls_response(vec![
                        tool_call(
                            "sib-get",
                            "get_task_output",
                            json!({"task_id": "__DYNAMIC_TASK_ID__"}),
                        ),
                        tool_call(
                            "sib-kill",
                            "kill_task",
                            json!({"task_id": "__DYNAMIC_TASK_ID__"}),
                        ),
                    ]),
                    completed("sibling-checked-ownership"),
                ],
            ],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;

    let ctrl = f.control();
    let cancel = CancellationToken::new();
    f.root_handle.begin_idle_checkpoint_for_test(1);
    ctrl.spawn_agent(
        "worker",
        "start bg".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-w",
        &cancel,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(5), legacy1.notified())
        .await
        .unwrap();
    f.observed(&snap_by_path(ctrl.as_ref(), WORKER).await.session_id)
        .tasks
        .unwrap()
        .restore_legacy_services_for_test(1);
    legacy1_release.notify_one();
    wait_for_status(ctrl.as_ref(), "/root/worker", AgentStatus::Completed).await;
    wait_until("real bash started", || started_flag.exists()).await;

    let worker_snap = snap_by_path(ctrl.as_ref(), "/root/worker").await;
    let worker_tasks = f.observed(&worker_snap.session_id).tasks.clone().unwrap();
    let running = worker_tasks.running_snapshots();
    assert_eq!(
        running.len(),
        1,
        "real bash task must remain alive after child turn ends"
    );
    let task_id = running[0].id.clone();
    assert!(task_id.starts_with("b-"), "{task_id}");
    f.set_dynamic_task_id(task_id.clone());

    // Tree task listing attributes the task to `/root/worker`.
    let tree_tasks = f.root_handle.list_tree_tasks().await.unwrap();
    assert!(tree_tasks
        .iter()
        .any(|t| t.id == task_id && t.owner_agent_path.as_deref() == Some("/root/worker")));

    // Bare IDs never cross sessions, even for the parent.
    let root_tasks = f.root_handle.tasks().expect("root TaskRegistry");
    let r_get = call_coord_tool(
        TaskOutputTool {
            tasks: Arc::clone(&root_tasks),
        },
        &f.cwd,
        None,
        "r-get-child-task",
        json!({"task_id": task_id}),
    )
    .await;
    assert!(
        !r_get.ok,
        "parent must not read child task output: {r_get:?}"
    );
    let r_kill = call_coord_tool(
        KillTaskTool {
            tasks: Arc::clone(&root_tasks),
        },
        &f.cwd,
        None,
        "r-kill-child-task",
        json!({"task_id": task_id}),
    )
    .await;
    assert!(!r_kill.ok, "parent must not kill child task: {r_kill:?}");

    f.root_handle.begin_idle_checkpoint_for_test(2);
    ctrl.spawn_agent(
        "sibling",
        "try child task".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-sib",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/sibling", AgentStatus::Completed).await;
    let sib_probe = f.child_probes.lock().unwrap()["default"][1].clone();
    let sib_reqs = sib_probe.captured_requests();
    assert!(sib_reqs[1].items.iter().any(|i| matches!(i, ConversationItem::ToolResult(r) if r.tool_call_id == "sib-get" && r.ok == Some(false))));
    assert!(sib_reqs[1].items.iter().any(|i| matches!(i, ConversationItem::ToolResult(r) if r.tool_call_id == "sib-kill" && r.ok == Some(false))));

    let sibling = snap_by_path(ctrl.as_ref(), "/root/sibling").await;
    let sibling_tasks = f.observed(&sibling.session_id).tasks.clone().unwrap();
    let address = json!({"task_id":format!("/root/worker:{task_id}")});
    let read = call_coord_tool(
        TaskOutputTool {
            tasks: sibling_tasks.clone(),
        },
        &f.cwd,
        None,
        "s-read-qualified",
        address.clone(),
    )
    .await;
    let kill = call_coord_tool(
        KillTaskTool {
            tasks: sibling_tasks,
        },
        &f.cwd,
        None,
        "s-kill-qualified",
        address,
    )
    .await;
    assert!(!read.ok && !kill.ok);

    // Child's background task is STILL alive!
    assert_eq!(worker_tasks.running_snapshots().len(), 1);

    // Hold a second worker turn open while the parent attempts to interrupt.
    wait_until_async(
        "worker and sibling TurnResults persisted on root",
        || async {
            let msgs = f.read_agent_messages_on_root().await;
            msgs.iter().any(|m| m.body == "worker-bg-launched")
                && msgs.iter().any(|m| m.body == "sibling-checked-ownership")
        },
    )
    .await;
    ctrl.send_agent_message(
        "/root/worker",
        "interim task".into(),
        AgentMessageMode::Steer,
        None,
        "interim",
        &cancel,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(5), working.notified())
        .await
        .unwrap();
    let queued = ctrl
        .send_agent_message(
            "/root/worker",
            "discard queued".into(),
            AgentMessageMode::Queue,
            None,
            "queued",
            &cancel,
        )
        .await
        .unwrap();
    assert!(ctrl
        .interrupt_agent("/root/worker", None, "hard-stop", &cancel)
        .await
        .is_err());
    // A model interruption must leave the service untouched. Release it
    // before trusted cancellation, which would otherwise stop owned work.
    assert_eq!(worker_tasks.running_snapshots().len(), 1);
    assert!(worker_tasks.stop_reason(&task_id).is_none());
    let root_msgs_before_exit = f.read_agent_messages_on_root().await.len();
    let worker_probe = f.child_probes.lock().unwrap()["default"][0].clone();
    let worker_submits_before_exit = worker_probe.submits.load(Ordering::SeqCst);
    std::fs::write(&go_flag, b"go").unwrap();
    wait_until("real bash exited naturally", || {
        worker_tasks
            .snapshot(&task_id)
            .is_some_and(|s| matches!(s.status, TaskStatus::Exited(0)))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        worker_probe.submits.load(Ordering::SeqCst),
        worker_submits_before_exit,
        "natural bash exit must NOT auto-wake child"
    );
    assert_eq!(
        f.read_agent_messages_on_root().await.len(),
        root_msgs_before_exit,
        "natural bash exit must NOT wake or notify parent"
    );

    let turn = snap_by_path(ctrl.as_ref(), WORKER)
        .await
        .active_turn_id
        .unwrap();
    let (outcome, report) = f
        .root_handle
        .cancel_subagent_turn_with_report(
            &f.root_handle.session_id(),
            &worker_snap.session_id,
            &turn,
        )
        .await
        .unwrap();
    assert_eq!(outcome, tools::HostCancelOutcome::Confirmed);
    let [natural] = report.as_slice() else {
        panic!("{report:?}")
    };
    assert_eq!(natural.id, task_id);
    assert_eq!(
        natural.confirmed_termination(),
        Some(&tools::TerminationReason::Exited(0))
    );
    assert!(worker_tasks.stop_reason(&task_id).is_none());
    let interrupted = snap_by_path(ctrl.as_ref(), "/root/worker").await;
    assert_eq!(interrupted.status, AgentStatus::Interrupted);
    assert!(worker_tasks.running_snapshots().is_empty());
    wait_until_async("both interrupt results persisted", || async {
        let msgs = f.read_agent_messages_on_root().await;
        msgs.iter()
            .any(|m| m.sender_path == "/root/worker" && m.turn_id == interrupted.last_turn_id)
            && msgs.iter().any(|m| m.body.contains(&queued.message_id))
    })
    .await;
    // Parent sends steer follow-up -> child wakes in its original session and receives BOTH Steer + BackgroundTaskNotice!
    ctrl.send_agent_message(
        "/root/worker",
        "read task output".into(),
        AgentMessageMode::Steer,
        None,
        "s-read",
        &cancel,
    )
    .await
    .unwrap();
    let woken_snap = wait_for_settled_message(
        ctrl.as_ref(),
        "/root/worker",
        AgentStatus::Completed,
        "worker-read-real-output",
    )
    .await;
    assert_eq!(woken_snap.session_id, worker_snap.session_id);
    assert!(worker_probe.submits.load(Ordering::SeqCst) > worker_submits_before_exit);
    let worker_reqs = worker_probe.captured_requests();
    let resumed_req = worker_reqs.last().expect("resumed worker request");
    assert!(
        resumed_req.items.iter().any(|i| matches!(
            i,
            ConversationItem::AgentMessage(m)
                if m.sender_path == "/root"
                    && m.kind == AgentMessageKind::Followup
                    && m.body == "read task output"
        )),
        "Resumed turn must deliver parent Steer message: {:?}",
        resumed_req.items
    );
    assert!(
        resumed_req.items.iter().any(|i| matches!(
            i,
            ConversationItem::BackgroundTaskNotice(n)
                if n.entries.iter().any(|e| {
                    e.task_id == task_id
                        && e.status == BackgroundTaskNoticeStatus::Completed
                        && e.exit_code == Some(0)
                })
        )),
        "Resumed turn must deliver natural-exit BackgroundTaskNotice alongside Steer: {:?}",
        resumed_req.items
    );
    let read_res = call_coord_tool(
        TaskOutputTool {
            tasks: Arc::clone(&worker_tasks),
        },
        &f.cwd,
        None,
        "w-read-bg",
        json!({"task_id": task_id}),
    )
    .await;
    assert!(read_res.ok, "{}", read_res.prompt_text);
    assert!(
        read_res.prompt_text.contains("CHILD_BG_STARTED")
            && read_res.prompt_text.contains("CHILD_BG_FINISHED"),
        "{}",
        read_res.prompt_text
    );

    f.root_handle.shutdown().await.unwrap();
}

// ============================================================================
// §9.8: Interrupt, eviction bash stop, cancelled eviction, terminate, post-order JoinSet shutdown & delete
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s9_08_interrupt_eviction_terminate_and_root_shutdown() {
    let cancel = CancellationToken::new();
    let flag_dir = tempfile::tempdir().unwrap();
    let command = |name: &str| {
        format!(
            "ps -o pgid= -p $$ > '{}'; exec sleep 60",
            flag_dir.path().join(name).display()
        )
    };
    let read_group = |name: &str| {
        std::fs::read_to_string(flag_dir.path().join(name))
            .ok()?
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|group| *group > 1)
    };
    let group_alive = |group: i32| {
        // SAFETY: signal zero probes only the fixture's recorded process group.
        if unsafe { libc::kill(-group, 0) } == 0 {
            true
        } else {
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
            false
        }
    };
    let victim_ready = Arc::new(Notify::new());
    let victim_release = Arc::new(Notify::new());
    let sibling_ready = Arc::new(Notify::new());
    let sibling_release = Arc::new(Notify::new());
    let legacy_worker = |name: &str, ready: Arc<Notify>, release: Arc<Notify>| {
        vec![
            calls_response(vec![tool_call(
                name,
                "bash",
                json!({"command": command(name), "block_until_ms": 0}),
            )]),
            gated_text(ready, release, "ready"),
        ]
    };

    // Part A: Model interrupt cannot stop active commands. Trusted host
    // cancellation closes both jobs still owned by this child.
    let f1 = GatedTreeFixture::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![
            vec![
                calls_response(vec![tool_call(
                    "iw-bg",
                    "bash",
                    json!({"command": command("background"), "block_until_ms": 0}),
                )]),
                calls_response(vec![tool_call(
                    "iw-fg",
                    "bash",
                    json!({"command": command("foreground")}),
                )]),
            ],
            legacy_worker("victim", victim_ready.clone(), victim_release.clone()),
            legacy_worker("sibling", sibling_ready.clone(), sibling_release.clone()),
            vec![completed("newcomer-done")],
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let c1 = f1.control();
    f1.root_handle.begin_idle_checkpoint_for_test(1);
    c1.spawn_agent(
        "int_w",
        "start bg and fg".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-iw",
        &cancel,
    )
    .await
    .unwrap();
    wait_until("both worker groups started", || {
        read_group("foreground").is_some() && read_group("background").is_some()
    })
    .await;
    let foreground = read_group("foreground").unwrap();
    let background = read_group("background").unwrap();
    assert_ne!(foreground, background);
    let worker = snap_by_path(c1.as_ref(), "/root/int_w").await;
    let iw_tasks = f1.observed(&worker.session_id).tasks.unwrap();
    let running = iw_tasks.running_snapshots();
    assert_eq!(running.len(), 1);
    let id = &running[0].id;
    assert!(id.starts_with("b-"));
    assert!(matches!(
        c1.interrupt_agent("/root/int_w", None, "int-iw", &cancel)
            .await,
        Err(SubagentError::InvalidArguments(_))
    ));
    assert!(group_alive(foreground) && group_alive(background));
    assert_eq!(iw_tasks.stop_reason(id), None);
    let int_snap = c1.cancel_agent("/root/int_w").await.unwrap();
    assert_eq!(int_snap.previous_status, AgentStatus::Running);
    let iw_done = wait_for_status(c1.as_ref(), "/root/int_w", AgentStatus::Interrupted).await;
    assert_eq!(iw_done.session_id, worker.session_id);
    assert!(iw_tasks.running_snapshots().is_empty());
    let stopped = iw_tasks.record_snapshot(id).unwrap();
    assert_eq!(stopped.owner_session_id.as_ref(), Some(&worker.session_id));
    assert_eq!(
        stopped.confirmed_termination(),
        Some(&tools::TerminationReason::SessionClosed)
    );
    assert!(!stopped.output_drain_incomplete);
    assert!(f1
        .root_handle
        .tasks()
        .unwrap()
        .record_snapshot(id)
        .is_none());
    wait_until("cancelled worker groups reaped", || {
        !group_alive(foreground) && !group_alive(background)
    })
    .await;
    assert!(f1
        .root_handle
        .terminate_agent("/root/int_w")
        .await
        .unwrap()
        .is_clean());

    // The cancellation left no live eviction candidate. Restore two separate
    // legacy residents, oldest first, with a real running command in each.
    for (name, ready, release) in [
        ("evict_w", victim_ready, victim_release),
        ("sib_keep", sibling_ready, sibling_release),
    ] {
        c1.spawn_agent(
            name,
            "start background job".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            &format!("spawn-{name}"),
            &cancel,
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(5), ready.notified())
            .await
            .unwrap();
        let path = format!("/root/{name}");
        let sid = snap_by_path(c1.as_ref(), &path).await.session_id;
        f1.observed(&sid)
            .tasks
            .unwrap()
            .restore_legacy_services_for_test(1);
        release.notify_one();
        wait_for_status(c1.as_ref(), &path, AgentStatus::Completed).await;
    }
    wait_until("both eviction groups started", || {
        read_group("victim").is_some() && read_group("sibling").is_some()
    })
    .await;
    let victim_group = read_group("victim").unwrap();
    let sibling_group = read_group("sibling").unwrap();
    assert!(group_alive(victim_group) && group_alive(sibling_group));
    let victim_sid = snap_by_path(c1.as_ref(), "/root/evict_w").await.session_id;
    let sk_sid = snap_by_path(c1.as_ref(), "/root/sib_keep").await.session_id;
    let victim_tasks = f1.observed(&victim_sid).tasks.unwrap();
    let sk_tasks = f1.observed(&sk_sid).tasks.unwrap();
    let victim_task_id = victim_tasks.running_snapshots()[0].id.clone();
    let sibling_task_id = sk_tasks.running_snapshots()[0].id.clone();
    // Model-driven allocation cannot retire either running task.
    assert!(matches!(
        c1.spawn_agent(
            "blocked",
            "no slot".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "sp-blocked",
            &cancel
        )
        .await,
        Err(SubagentError::CapacityExceeded)
    ));
    assert_eq!(victim_tasks.running_snapshots().len(), 1);
    assert_eq!(sk_tasks.running_snapshots().len(), 1);
    assert_eq!(victim_tasks.stop_reason(&victim_task_id), None);
    assert_eq!(sk_tasks.stop_reason(&sibling_task_id), None);
    assert!(group_alive(victim_group) && group_alive(sibling_group));
    assert!(f1
        .manager
        .evict_lru_victim(&Default::default(), &cancel)
        .await
        .unwrap());
    c1.spawn_agent(
        "newcomer",
        "evict victim".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-nc",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(c1.as_ref(), "/root/newcomer", AgentStatus::Completed).await;
    wait_for_resident(c1.as_ref(), "/root/evict_w", false).await;
    wait_until("victim bg bash stopped on eviction", || {
        victim_tasks.running_snapshots().is_empty()
    })
    .await;
    assert_eq!(
        victim_tasks
            .record_snapshot(&victim_task_id)
            .unwrap()
            .confirmed_termination(),
        Some(&tools::TerminationReason::SessionClosed)
    );
    assert!(!group_alive(victim_group));
    assert!(group_alive(sibling_group));
    assert_eq!(
        sk_tasks.running_snapshots().len(),
        1,
        "sibling bg bash must continue after victim eviction"
    );
    // The parent should learn which task stopped even if it never queries
    // the evicted worker again. No command contents or sibling IDs are needed.
    wait_until_async("eviction notice reached parent history", || async {
        agent_messages(&f1.root_handle).await.iter().any(|m| {
            m.kind == AgentMessageKind::Message
                && m.sender_path == "/root/evict_w"
                && m.body.contains(&victim_task_id)
        })
    })
    .await;
    let mail = agent_messages(&f1.root_handle).await;
    let notices = mail
        .iter()
        .filter(|m| m.kind == AgentMessageKind::Message && m.body.contains(&victim_task_id))
        .collect::<Vec<_>>();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].body.contains("resident limit"));
    assert!(notices[0].body.contains("stopped"));
    assert!(!notices[0].body.contains(&sibling_task_id));
    assert_eq!(sk_tasks.stop_reason(&sibling_task_id), None);
    assert!(f1
        .root_handle
        .shutdown_tree_with_report()
        .await
        .unwrap()
        .is_clean());
    assert!(!group_alive(sibling_group));
    assert_eq!(
        sk_tasks
            .record_snapshot(&sibling_task_id)
            .unwrap()
            .confirmed_termination(),
        Some(&tools::TerminationReason::SessionClosed)
    );

    // Part B: Cancelled mid-eviction spawn completes detached victim teardown & rejects late mail behind shutdown!
    let gf_ev = GatedTreeFixture::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![
            vec![completed("pinned-done")],
            vec![completed("victim-done")],
            vec![completed("repl-done")],
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let ce = gf_ev.control();
    ce.spawn_agent(
        "pinned",
        "p".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "ev-p",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(ce.as_ref(), "/root/pinned", AgentStatus::Completed).await;

    let v_hold_started = Arc::new(Notify::new());
    let v_hold_release = Arc::new(Notify::new());
    gf_ev.push_next_shutdown_hold(ShutdownTestHold {
        started: Arc::clone(&v_hold_started),
        release: Arc::clone(&v_hold_release),
        fail_with: None,
    });
    ce.spawn_agent(
        "victim",
        "v".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "ev-v",
        &cancel,
    )
    .await
    .unwrap();
    let v_snap = wait_for_status(ce.as_ref(), "/root/victim", AgentStatus::Completed).await;
    let v_probe = gf_ev.observed(&v_snap.session_id).probe.clone();

    // Pin /root/pinned via residency_gate (BeforeInitialSubmit on Note) and bump victim's LRU so
    // /root/pinned is strictly older AND pinned -> spawning repl picks /root/victim as eviction victim!
    gf_ev.root_handle.begin_idle_checkpoint_for_test(1);
    let pin_gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    gf_ev.manager.set_test_gate(Some(pin_gate.clone()));
    let pin_task = tokio::spawn({
        let ce = Arc::clone(&ce);
        let c = cancel.clone();
        async move {
            ce.send_agent_message(
                "/root/pinned",
                "pin".into(),
                AgentMessageMode::Note,
                Some("t1"),
                "pin-s",
                &c,
            )
            .await
        }
    });
    pin_gate.entered.notified().await;
    gf_ev.manager.set_test_gate(None);
    ce.send_agent_message(
        "/root/victim",
        "bump lru".into(),
        AgentMessageMode::Note,
        None,
        "bump-v-lru",
        &cancel,
    )
    .await
    .unwrap();

    let cancel_repl = CancellationToken::new();
    let repl_task = tokio::spawn({
        let ce = Arc::clone(&ce);
        let cr = cancel_repl.clone();
        async move {
            ce.spawn_agent(
                "repl",
                "repl".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                None,
                "ev-r1",
                &cr,
            )
            .await
        }
    });
    v_hold_started.notified().await;
    cancel_repl.cancel();
    assert_eq!(
        repl_task.await.unwrap().unwrap_err(),
        SubagentError::Cancelled
    );

    // Late mail to /root/victim while stopping is rejected with ShuttingDown!
    let late_mail = ce
        .send_agent_message(
            "/root/victim",
            "late".into(),
            AgentMessageMode::Note,
            None,
            "late-v",
            &cancel,
        )
        .await;
    assert_eq!(late_mail, Err(SubagentError::ShuttingDown));

    v_hold_release.notify_waiters();
    wait_until("detached victim teardown exited", || v_probe.exited()).await;
    wait_for_resident(ce.as_ref(), "/root/victim", false).await;

    pin_gate.release.notify_waiters();
    pin_task.await.unwrap().unwrap();
    ce.spawn_agent(
        "repl",
        "repl".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "ev-r2",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(ce.as_ref(), "/root/repl", AgentStatus::Completed).await;
    gf_ev.root_handle.shutdown().await.unwrap();

    // Part C: terminate_agent recursive Shutdown + JoinSet post-order shutdown covering grandchildren
    // + concurrent spawns without restarting sampling + direct root delete aggregating failures & retrying & deleting root last!
    let leaf1_hold_started = Arc::new(Notify::new());
    let leaf1_hold_rel = Arc::new(Notify::new());
    let leaf2_hold_started = Arc::new(Notify::new());
    let leaf2_hold_rel = Arc::new(Notify::new());
    let a_hold_started = Arc::new(Notify::new());
    let a_hold_rel = Arc::new(Notify::new());

    let gf_tree = GatedTreeFixture::new(
        6,
        WaitBounds::default(),
        vec![],
        vec![
            vec![completed("branch-ok")],
            vec![completed("branch-leaf-ok")],
            vec![completed("a-ok")],
            vec![completed("b-ok")],
            vec![completed("leaf1-ok")],
            vec![completed("leaf2-ok")],
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let ct = gf_tree.control();

    // 1. Recursive terminate_agent on /root/branch -> /root/branch/leaf!
    ct.spawn_agent(
        "branch",
        "br".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "t-br",
        &cancel,
    )
    .await
    .unwrap();
    let br_snap = wait_for_status(ct.as_ref(), "/root/branch", AgentStatus::Completed).await;
    let br_ctrl = gf_tree
        .manager
        .control_for_session(&br_snap.session_id)
        .unwrap();
    br_ctrl
        .spawn_agent(
            "leaf",
            "lf".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "t-lf",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(ct.as_ref(), "/root/branch/leaf", AgentStatus::Completed).await;

    let term_report = gf_tree
        .root_handle
        .terminate_agent("/root/branch")
        .await
        .unwrap();
    assert!(term_report.is_clean());
    let br_after = snap_by_path(ct.as_ref(), "/root/branch").await;
    let lf_after = snap_by_path(ct.as_ref(), "/root/branch/leaf").await;
    assert_eq!(br_after.status, AgentStatus::Shutdown);
    assert_eq!(lf_after.status, AgentStatus::Shutdown);
    assert!(!br_after.resumable && !lf_after.resumable);
    assert!(matches!(
        ct.send_agent_message(
            "/root/branch/leaf",
            "wake".into(),
            AgentMessageMode::Steer,
            None,
            "dead",
            &cancel
        )
        .await,
        Err(SubagentError::NotResumable(_))
    ));

    // 2. Build /root/a -> /root/a/leaf1 & /root/b -> /root/b/leaf2 with ShutdownTestHolds to verify
    //    parallel sibling JoinSet, strict post-order (leaf before parent before root), TreeAdmissionFence
    //    cancelling paused in-flight spawn, zero sampling restarts, root failure aggregation + child artifact unlink failure + retry!
    gf_tree.push_next_shutdown_hold(ShutdownTestHold {
        started: Arc::clone(&a_hold_started),
        release: Arc::clone(&a_hold_rel),
        fail_with: None,
    });
    ct.spawn_agent(
        "a",
        "a".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "t-a",
        &cancel,
    )
    .await
    .unwrap();
    let a_snap = wait_for_status(ct.as_ref(), "/root/a", AgentStatus::Completed).await;

    ct.spawn_agent(
        "b",
        "b".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "t-b",
        &cancel,
    )
    .await
    .unwrap();
    let b_snap = wait_for_status(ct.as_ref(), "/root/b", AgentStatus::Completed).await;

    let a_ctrl = gf_tree
        .manager
        .control_for_session(&a_snap.session_id)
        .unwrap();
    let b_ctrl = gf_tree
        .manager
        .control_for_session(&b_snap.session_id)
        .unwrap();
    gf_tree.push_next_shutdown_hold(ShutdownTestHold {
        started: Arc::clone(&leaf1_hold_started),
        release: Arc::clone(&leaf1_hold_rel),
        fail_with: None,
    });
    a_ctrl
        .spawn_agent(
            "leaf1",
            "l1".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "t-l1",
            &cancel,
        )
        .await
        .unwrap();
    let leaf1_snap = wait_for_status(ct.as_ref(), "/root/a/leaf1", AgentStatus::Completed).await;

    gf_tree.push_next_shutdown_hold(ShutdownTestHold {
        started: Arc::clone(&leaf2_hold_started),
        release: Arc::clone(&leaf2_hold_rel),
        fail_with: None,
    });
    b_ctrl
        .spawn_agent(
            "leaf2",
            "l2".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "t-l2",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(ct.as_ref(), "/root/b/leaf2", AgentStatus::Completed).await;

    // Pause an in-flight spawn /root/c in BeforeTaint so delete() must freeze admissions & cancel it.
    gf_tree.root_handle.begin_idle_checkpoint_for_test(2);
    let inflight_gate = SpawnTestGate::new(SpawnPause::BeforeTaint);
    gf_tree.manager.set_test_gate(Some(inflight_gate.clone()));
    let inflight_spawn = tokio::spawn({
        let ct = Arc::clone(&ct);
        let c = cancel.clone();
        async move {
            ct.spawn_agent(
                "c",
                "paused".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                None,
                "t-c",
                &c,
            )
            .await
        }
    });
    inflight_gate.entered.notified().await;
    gf_tree.manager.set_test_gate(None);

    let root_hold_started = Arc::new(Notify::new());
    let root_hold_rel = Arc::new(Notify::new());
    gf_tree
        .root_handle
        .set_shutdown_test_hold(Some(ShutdownTestHold {
            started: Arc::clone(&root_hold_started),
            release: Arc::clone(&root_hold_rel),
            fail_with: Some("root stop failure".into()),
        }));

    let root_submits_before = gf_tree.root_probe.submits.load(Ordering::SeqCst);
    let del_task = tokio::spawn({
        let rh = Arc::clone(&gf_tree.root_handle);
        async move { rh.delete().await }
    });

    // Both sibling leaves enter shutdown concurrently!
    timeout(Duration::from_secs(3), leaf1_hold_started.notified())
        .await
        .unwrap();
    timeout(Duration::from_secs(3), leaf2_hold_started.notified())
        .await
        .unwrap();
    // Admissions frozen -> late spawn fails & paused in-flight spawn cancels cleanly!
    assert!(ct
        .spawn_agent(
            "late",
            "late".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "t-late",
            &cancel
        )
        .await
        .is_err());
    inflight_gate.release.notify_waiters();
    assert!(inflight_spawn.await.unwrap().is_err());

    // Strict post-order: /root/a and /root do NOT stop while leaf1 is held!
    tokio::select! {
        _ = a_hold_started.notified() => panic!("/root/a stopped before /root/a/leaf1"),
        _ = root_hold_started.notified() => panic!("/root stopped before descendants"),
        _ = tokio::time::sleep(Duration::from_millis(30)) => {}
    }
    leaf2_hold_rel.notify_one();
    leaf1_hold_rel.notify_one();
    timeout(Duration::from_secs(3), a_hold_started.notified())
        .await
        .unwrap();
    tokio::select! {
        _ = root_hold_started.notified() => panic!("/root stopped before /root/a"),
        _ = tokio::time::sleep(Duration::from_millis(30)) => {}
    }
    a_hold_rel.notify_one();
    timeout(Duration::from_secs(3), root_hold_started.notified())
        .await
        .unwrap();
    root_hold_rel.notify_one();

    let del_err = del_task.await.unwrap().unwrap_err();
    assert!(
        del_err.contains("/root") || del_err.contains("root stop failure"),
        "{del_err}"
    );
    assert!(gf_tree.root_path.exists() && gf_tree.manager.store_directory().exists());
    assert_eq!(
        gf_tree.root_probe.submits.load(Ordering::SeqCst),
        root_submits_before
    );

    // Clear root hold, inject partial child artifact unlink failure -> fails BEFORE removing root JSONL,
    // then retry delete() -> succeeds and removes children + root last!
    gf_tree.root_handle.set_shutdown_test_hold(None);
    let leaf1_jsonl = PathBuf::from(leaf1_snap.session_path.unwrap());
    fail_remove_for(leaf1_jsonl.clone());
    let partial_err = gf_tree.root_handle.delete().await.unwrap_err();
    assert!(!partial_err.is_empty());
    assert!(
        leaf1_jsonl.exists() && gf_tree.root_path.exists(),
        "root must remain until child artifacts unlink"
    );
    gf_tree
        .root_handle
        .delete()
        .await
        .expect("retry delete must succeed");
    assert!(!gf_tree.root_path.exists());
    assert_store_deleted_except_lock_anchors(gf_tree.manager.store_directory());

    // 3. Aggregate BOTH leaf and root failures together in shutdown_tree_with_report!
    let gf_agg = GatedTreeFixture::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![
            vec![completed("a")],
            vec![completed("b")],
            vec![completed("l1")],
            vec![completed("l2")],
        ],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let ca = gf_agg.control();
    ca.spawn_agent(
        "a",
        "a".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "a",
        &cancel,
    )
    .await
    .unwrap();
    let a_s = wait_for_status(ca.as_ref(), "/root/a", AgentStatus::Completed).await;
    ca.spawn_agent(
        "b",
        "b".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "b",
        &cancel,
    )
    .await
    .unwrap();
    let b_s = wait_for_status(ca.as_ref(), "/root/b", AgentStatus::Completed).await;
    let ac = gf_agg.manager.control_for_session(&a_s.session_id).unwrap();
    let bc = gf_agg.manager.control_for_session(&b_s.session_id).unwrap();

    let l1_rel = Arc::new(Notify::new());
    l1_rel.notify_one();
    gf_agg.push_next_shutdown_hold(ShutdownTestHold {
        started: Arc::new(Notify::new()),
        release: l1_rel,
        fail_with: Some("leaf1 stop error".into()),
    });
    ac.spawn_agent(
        "leaf1",
        "l1".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "l1",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(ca.as_ref(), "/root/a/leaf1", AgentStatus::Completed).await;
    bc.spawn_agent(
        "leaf2",
        "l2".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "l2",
        &cancel,
    )
    .await
    .unwrap();
    let l2_s = wait_for_status(ca.as_ref(), "/root/b/leaf2", AgentStatus::Completed).await;
    let l2_probe = gf_agg.observed(&l2_s.session_id).probe.clone();

    let r_rel = Arc::new(Notify::new());
    r_rel.notify_one();
    gf_agg
        .root_handle
        .set_shutdown_test_hold(Some(ShutdownTestHold {
            started: Arc::new(Notify::new()),
            release: r_rel,
            fail_with: Some("root stop error".into()),
        }));
    let agg_report = gf_agg
        .root_handle
        .shutdown_tree_with_report()
        .await
        .unwrap();
    assert!(agg_report
        .unconfirmed_agent_paths
        .contains(&"/root/a/leaf1".to_string()));
    assert!(agg_report
        .unconfirmed_agent_paths
        .contains(&"/root/a".to_string()));
    assert!(agg_report
        .unconfirmed_agent_paths
        .contains(&"/root".to_string()));
    assert!(!agg_report
        .unconfirmed_agent_paths
        .contains(&"/root/b/leaf2".to_string()));
    assert!(l2_probe.exited(), "sibling leaf2 must still stop cleanly");
}

// ============================================================================
// §9.9: Strict record persistence (reject unsupported version, skip .jsonl.meta.json), secret isolation, lazy reload
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s9_09_persistence_and_lazy_reload() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let origin_file = cwd.join("config.toml");
    std::fs::write(&origin_file, "v2-config-source").unwrap();
    let rev = definition_fingerprint("v2-config-source");

    let secret_r = secret_route("secret_prov", "secret-model");
    let ephem_r = plain_route("ephem_prov", "ephem-model", 64_000, true);
    let cred_gap_r = plain_route("cred_gap_prov", "cred-gap-model", 64_000, true);
    let mut mcp_servers = BTreeMap::new();
    let mut docs = shell::McpServerConfig::http(
        "docs",
        format!("https://user:{SECRET_MCP_URL}@mcp.example.invalid/mcp?token={SECRET_MCP_URL}"),
    );
    docs.enabled = false;
    docs.args = vec![format!("--token={SECRET_MCP_ARG}")];
    docs.env.insert("API_KEY".into(), SECRET_MCP_ENV.into());
    docs.headers
        .insert("Authorization".into(), SECRET_MCP_HDR.into());
    mcp_servers.insert("docs".into(), docs);

    let mut providers = BTreeMap::new();
    providers.insert(
        "secret_prov".to_string(),
        ProviderOrigin {
            config_ref: ConfigRef {
                source: ConfigSourceRef::File {
                    path: origin_file.clone(),
                },
                selector: "provider:secret_prov".into(),
                revision: rev.clone(),
            },
            credential_refs: vec![CredentialRef::Env {
                name: "TEST_SECRET_KEY".into(),
            }],
        },
    );
    providers.insert(
        "cred_gap_prov".to_string(),
        ProviderOrigin {
            config_ref: ConfigRef {
                source: ConfigSourceRef::Builtin {
                    name: "cred-gap".into(),
                    version: "1".into(),
                },
                selector: "provider:cred_gap_prov".into(),
                revision: "1".into(),
            },
            credential_refs: vec![CredentialRef::Unavailable],
        },
    );
    // Notice `ephem_prov` is intentionally omitted from `origins.providers` -> persists `ConfigSourceRef::Ephemeral`.
    let mut mcp_origins = BTreeMap::new();
    mcp_origins.insert(
        "docs".to_string(),
        ConfigRef {
            source: ConfigSourceRef::File {
                path: origin_file.clone(),
            },
            selector: "mcp:docs".into(),
            revision: rev.clone(),
        },
    );
    let origins = SubagentOrigins {
        providers,
        mcp: mcp_origins,
    };

    let root_path = cwd.join("persist-root.jsonl");
    let root_chat = ChatStateHandle::spawn(root_path.clone(), "sys".into())
        .await
        .unwrap();
    let (root_sampler, _root_probe) = scripted_handle(vec![completed("unused")]);
    let resolver = ConfigurableResolver::ok();
    let boot = SubagentBoot::load(root_path.clone(), resolver.as_ref())
        .await
        .unwrap();
    let creates = Arc::new(AtomicUsize::new(0));
    let creates_c = Arc::clone(&creates);
    let plans = Arc::new(Mutex::new(VecDeque::from([
        vec![completed_with_usage("build-pre-restart", 1_234)],
        vec![completed("ephem-pre-restart")],
        vec![completed("cred-gap-pre-restart")],
    ])));
    let plans_c = Arc::clone(&plans);

    let wiring1 = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "secret_prov",
        "secret-model",
    ))
    .with_active_route(secret_r.clone())
    .with_route_catalog(
        vec![secret_r.clone(), ephem_r.clone(), cred_gap_r.clone()],
        ThinkingLevel::Medium,
    )
    .with_mcp_servers(mcp_servers.clone())
    .with_subagent_origins(origins.clone())
    .with_policy(marker_policy(cwd.clone()))
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
    .with_prepared_subagent_boot(boot)
    .with_child_sampler_factory(move |_| {
        creates_c.fetch_add(1, Ordering::SeqCst);
        let batch = plans_c
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| vec![completed("unused")]);
        scripted_handle(batch).0
    });
    let root1 = Arc::new(AgentHost::new_session_with_handles(
        cwd.clone(),
        root_sampler,
        root_chat,
        Arc::new(AtomicPermission::allow_all()),
        wiring1,
    ));

    let cancel = CancellationToken::new();
    let ctrl1 = root1.agent_control().unwrap();
    root1.begin_idle_checkpoint_for_test(3);
    ctrl1
        .spawn_agent(
            "build",
            "build task".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "p-b",
            &cancel,
        )
        .await
        .unwrap();
    let build_snap1 = wait_for_status(ctrl1.as_ref(), "/root/build", AgentStatus::Completed).await;
    // Switch active route on root1 before spawning `ephem_node` & `cred_gap_node` so each inherits
    // the corresponding `SubagentOrigins` entry (`Ephemeral` vs `CredentialRef::Unavailable`).
    root1
        .set_route("ephem_prov".into(), "ephem-model".into())
        .await
        .unwrap();
    ctrl1
        .spawn_agent(
            "ephem_node",
            "ephem task".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "p-ep",
            &cancel,
        )
        .await
        .unwrap();
    let ephem_snap1 =
        wait_for_status(ctrl1.as_ref(), "/root/ephem_node", AgentStatus::Completed).await;
    root1
        .set_route("cred_gap_prov".into(), "cred-gap-model".into())
        .await
        .unwrap();
    ctrl1
        .spawn_agent(
            "cred_gap_node",
            "cred gap task".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "p-cg",
            &cancel,
        )
        .await
        .unwrap();
    let cred_snap1 = wait_for_status(
        ctrl1.as_ref(),
        "/root/cred_gap_node",
        AgentStatus::Completed,
    )
    .await;
    assert_eq!(creates.load(Ordering::SeqCst), 3);
    // Wait until all 3 pre-restart TurnResults are persisted on idle root1.
    wait_until_async("pre-restart TurnResults persisted", || async {
        let items = root1.items().await.unwrap();
        ["build-pre-restart", "ephem-pre-restart", "cred-gap-pre-restart"]
            .iter()
            .all(|body| {
                items.iter().any(|i| matches!(
                    i,
                    ConversationItem::AgentMessage(m) if m.kind == AgentMessageKind::TurnResult && m.body == *body
                ))
            })
    })
    .await;

    let store = SubagentStore::open(&root_path).unwrap();
    // Inspect EVERY file under store.directory() for zero secret leakage!
    for entry in std::fs::read_dir(store.directory()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let content = std::fs::read_to_string(&path).unwrap();
            for secret in [
                SECRET_API_KEY,
                SECRET_URL_CRED,
                SECRET_QUERY,
                SECRET_HEADER,
                SECRET_MCP_ENV,
                SECRET_MCP_ARG,
                SECRET_MCP_HDR,
                SECRET_MCP_URL,
            ] {
                assert!(
                    !content.contains(secret),
                    "secret '{secret}' leaked into {}",
                    path.display()
                );
            }
        }
    }
    // Verify <build_sid>.jsonl.meta.json usage sidecar exists on disk (and SubagentBoot skips it!).
    let build_jsonl = PathBuf::from(build_snap1.session_path.clone().unwrap());
    let build_usage_sidecar = meta_path_for(&build_jsonl);
    assert!(
        build_usage_sidecar.exists(),
        "chat usage sidecar must exist for skip test"
    );

    root1.shutdown().await.unwrap();
    root1.shutdown_history().await.unwrap();

    // Seed an abnormal-exit grandchild `/root/build/recovery` record with `status: Running` & a pre-restart task
    // to also verify `Running -> Interrupted` normalization + no PID re-adoption!
    let gc_sid = uuid::Uuid::now_v7().to_string();
    let gc_jsonl = store.directory().join(format!("{gc_sid}.jsonl"));
    let gc_chat = ChatStateHandle::spawn(gc_jsonl.clone(), "sys".into())
        .await
        .unwrap();
    gc_chat.shutdown_history().await.unwrap();
    drop(gc_chat);
    let build_rec = store.read_record(&build_snap1.session_id).unwrap();
    let mut gc_rec = build_rec.clone();
    gc_rec.session_id = gc_sid.clone();
    gc_rec.parent_session_id = build_snap1.session_id.clone();
    gc_rec.canonical_path = "/root/build/recovery".into();
    gc_rec.task_name = "recovery".into();
    gc_rec.status = AgentStatus::Running;
    gc_rec.resumable = true;
    gc_rec.snapshot.session_id = gc_sid.clone();
    gc_rec.snapshot.parent_session_id = build_snap1.session_id.clone();
    gc_rec.snapshot.canonical_path = "/root/build/recovery".into();
    gc_rec.snapshot.task_name = "recovery".into();
    gc_rec.snapshot.status = AgentStatus::Running;
    gc_rec.snapshot.session_path = Some(gc_jsonl.display().to_string());
    store.write_record(&gc_rec).unwrap();

    // Test 1: Reopen V2 tree via AgentHost::new_session(..., Some(root_path), ...) -> skips .jsonl.meta.json,
    //         normalizes Running -> Interrupted, keeps both !resident, zero child actors created, zero pre-restart replays!
    let creates2 = Arc::new(AtomicUsize::new(0));
    let creates2_c = Arc::clone(&creates2);
    let reopened_probes = Arc::new(Mutex::new(Vec::new()));
    let rp_c = Arc::clone(&reopened_probes);
    let (root_sampler2, root_probe2) = scripted_handle(vec![completed("post-restart-root")]);
    let wiring2 = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "secret_prov",
        "secret-model",
    ))
    .with_active_route(secret_r.clone())
    .with_route_catalog(vec![secret_r.clone()], ThinkingLevel::Medium)
    .with_policy(marker_policy(cwd.clone()))
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
    .with_sampler_override(root_sampler2)
    .with_wait_bounds(WaitBounds {
        min_ms: 50,
        default_ms: 200,
        max_ms: 1_000,
    })
    .with_child_sampler_factory(move |_| {
        creates2_c.fetch_add(1, Ordering::SeqCst);
        let (s, p) = scripted_handle(vec![completed("lazy-reloaded-recovery")]);
        rp_c.lock().unwrap().push(p);
        s
    });
    let root2 = AgentHost::new_session(
        cwd.clone(),
        dummy_sampler_cfg("secret-model", 64_000),
        Arc::new(AtomicPermission::allow_all()),
        Some(root_path.clone()),
        wiring2,
    )
    .await
    .expect("reopen V2 tree");

    assert_eq!(
        creates2.load(Ordering::SeqCst),
        0,
        "reopen must NOT spawn child actors eagerly"
    );
    assert_eq!(
        root_probe2.submits.load(Ordering::SeqCst),
        0,
        "reopen must NOT replay root turns"
    );
    let ctrl2 = root2.agent_control().unwrap();
    root2.begin_idle_checkpoint_for_test(1);
    let snaps2 = ctrl2.snapshots().await.unwrap();
    let b2 = snaps2
        .iter()
        .find(|s| s.canonical_path == "/root/build")
        .unwrap();
    let g2 = snaps2
        .iter()
        .find(|s| s.canonical_path == "/root/build/recovery")
        .unwrap();
    let ep2 = snaps2
        .iter()
        .find(|s| s.canonical_path == "/root/ephem_node")
        .unwrap();
    let cg2 = snaps2
        .iter()
        .find(|s| s.canonical_path == "/root/cred_gap_node")
        .unwrap();
    assert_eq!(b2.session_id, build_snap1.session_id);
    assert_eq!(g2.session_id, gc_sid);
    assert_eq!(ep2.session_id, ephem_snap1.session_id);
    assert_eq!(cg2.session_id, cred_snap1.session_id);
    assert!(!b2.resident && b2.resumable && b2.status == AgentStatus::Completed);
    assert!(!g2.resident && g2.resumable && g2.status == AgentStatus::Interrupted);
    assert!(
        !ep2.resident
            && !ep2.resumable
            && ep2.reload_failure.as_deref() == Some("ephemeral_config")
    );
    assert!(
        !cg2.resident
            && !cg2.resumable
            && cg2.reload_failure.as_deref() == Some("credential_missing")
    );
    assert!(
        root2.list_tree_tasks().await.unwrap().is_empty(),
        "no pre-restart PIDs re-adopted"
    );

    // Old pre-restart TurnResult is NOT broadcast as new wait_agent activity!
    let wait_reopen = ctrl2.wait_agent(50, &cancel).await.unwrap();
    assert!(
        wait_reopen.timed_out,
        "old pre-restart TurnResult must not replay as new wait activity"
    );

    // Explicit `EphemeralConfig` & `CredentialMissing` reload failures reject sends cleanly without spawning actors or waking root!
    let ep_err = ctrl2
        .send_agent_message(
            "/root/ephem_node",
            "try ephem".into(),
            AgentMessageMode::Steer,
            None,
            "s-ep-err",
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&ep_err, SubagentError::NotResumable(msg) if msg.contains("ephemeral_config")),
        "expected EphemeralConfig NotResumable error: {ep_err:?}"
    );
    let cg_err = ctrl2
        .send_agent_message(
            "/root/cred_gap_node",
            "try cred gap".into(),
            AgentMessageMode::Steer,
            None,
            "s-cg-err",
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&cg_err, SubagentError::NotResumable(msg) if msg.contains("credential_missing")),
        "expected CredentialMissing NotResumable error: {cg_err:?}"
    );
    assert_eq!(creates2.load(Ordering::SeqCst), 0);

    // Lazy note to `/root/build/recovery` does NOT load child OR ancestor `/root/build`!
    ctrl2
        .send_agent_message(
            "/root/build/recovery",
            "NOTE_BEFORE_LAZY_LOAD".into(),
            AgentMessageMode::Note,
            None,
            "n-lazy",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(creates2.load(Ordering::SeqCst), 0);
    assert!(
        !snap_by_path(ctrl2.as_ref(), "/root/build/recovery")
            .await
            .resident
    );
    assert!(!snap_by_path(ctrl2.as_ref(), "/root/build").await.resident);

    // Lazy steer to `/root/build/recovery` loads ONLY `/root/build/recovery` WITHOUT waking ancestor `/root/build`!
    ctrl2
        .send_agent_message(
            "/root/build/recovery",
            "STEER_LAZY_LOAD".into(),
            AgentMessageMode::Steer,
            None,
            "s-lazy",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        ctrl2.as_ref(),
        "/root/build/recovery",
        AgentStatus::Completed,
    )
    .await;
    assert_eq!(creates2.load(Ordering::SeqCst), 1);
    assert!(
        !snap_by_path(ctrl2.as_ref(), "/root/build").await.resident,
        "ancestor must stay unloaded"
    );
    let rec_reqs = reopened_probes.lock().unwrap()[0].captured_requests();
    assert!(rec_reqs[0].items.iter().any(
        |i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "NOTE_BEFORE_LAZY_LOAD")
    ));
    assert!(rec_reqs[0]
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::AgentMessage(m) if m.body == "STEER_LAZY_LOAD")));

    // Explicit runtime `SourceMissing` on lazy reload: delete `origin_file` before sending to `/root/build`!
    std::fs::remove_file(&origin_file).unwrap();
    let src_err = ctrl2
        .send_agent_message(
            "/root/build",
            "try deleted origin".into(),
            AgentMessageMode::Steer,
            None,
            "s-src-miss",
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&src_err, SubagentError::NotResumable(msg) if msg.contains("source_missing")),
        "expected SourceMissing NotResumable error: {src_err:?}"
    );
    let b2_failed = snap_by_path(ctrl2.as_ref(), "/root/build").await;
    assert!(!b2_failed.resident && !b2_failed.resumable);
    assert_eq!(b2_failed.reload_failure.as_deref(), Some("source_missing"));
    assert_eq!(
        creates2.load(Ordering::SeqCst),
        1,
        "reload failures must not spawn child actors"
    );
    assert_eq!(
        root_probe2.submits.load(Ordering::SeqCst),
        0,
        "reload failures must not wake root"
    );

    // Spec §7: Persisted JSONL history of all non-resumable nodes remains readable!
    for (snap_ref, expected_text) in [
        (&b2_failed, "build-pre-restart"),
        (ep2, "ephem-pre-restart"),
        (cg2, "cred-gap-pre-restart"),
    ] {
        let hist_items = read_jsonl_items(&PathBuf::from(snap_ref.session_path.clone().unwrap()));
        assert!(
            hist_items
                .iter()
                .any(|i| matches!(i, ConversationItem::Assistant(a) if a.content == expected_text)),
            "persisted history for {} must remain readable: {hist_items:?}",
            snap_ref.canonical_path
        );
    }

    // Repeated names retain the persisted unloaded path and allocate a fresh one.
    let duplicate = ctrl2
        .spawn_agent(
            "build",
            "dup".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "dup",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(duplicate.task_name, "/root/build-2");
    wait_for_status(ctrl2.as_ref(), "/root/build-2", AgentStatus::Completed).await;
    assert_eq!(
        snap_by_path(ctrl2.as_ref(), "/root/build").await.session_id,
        b2_failed.session_id
    );
    root2.shutdown().await.unwrap();

    // Test 2: Unsupported metadata version (`version: 99`) in subagents dir is REJECTED on reopen!
    let unsupported_sid = uuid::Uuid::now_v7().to_string();
    std::fs::write(
        store
            .directory()
            .join(format!("{unsupported_sid}.meta.json")),
        json!({"version": 99, "agent_id": unsupported_sid, "task_name": "unsupported_old"})
            .to_string(),
    )
    .unwrap();
    let unsupported_err = SubagentBoot::load(root_path.clone(), resolver.as_ref())
        .await
        .err()
        .expect("unsupported metadata version must be rejected");
    assert!(
        matches!(unsupported_err, SubagentError::Persistence(_)),
        "{unsupported_err:?}"
    );
}

// ============================================================================
// §9.10: Transcript attribution, zero-dup usage/rows across compact/reconnect, /rewind refusal, wake turn_effects
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn s9_10_transcript_usage_and_rewind_refusal() {
    let cancel = CancellationToken::new();
    let a_started = Arc::new(Notify::new());
    let a_release = Arc::new(Notify::new());
    let leaf_started = Arc::new(Notify::new());
    let leaf_release = Arc::new(Notify::new());
    let direct_started = Arc::new(Notify::new());
    let interrupts_ready = Arc::new(Notify::new());
    let allow_interrupts = Arc::new(Notify::new());
    let peer_running_started = Arc::new(Notify::new());
    let peer_running_release = Arc::new(Notify::new());

    let f = HostFixture::new(
        vec![
            // Prompt 1: denied spawn_agent + list_agents + wait_agent -> NO taint!
            calls_response(vec![
                tool_call("c-bad", "spawn_agent", json!({"task_name": "bad", "message": "x", "agent_type": "no_such_role"})),
                tool_call("c-list", "list_agents", json!({})),
                tool_call("c-wait", "wait_agent", json!({"timeout_ms": 50})),
            ]),
            completed_with_usage("p1-done", 3_333),
            // Prompt 2: spawns /root/a (worker) which spawns /root/a/leaf (default) -> TAINTS prompt 2!
            calls_response(vec![tool_call(
                "c-spawn-a",
                "spawn_agent",
                json!({"task_name": "a", "message": "spawn leaf and report", "agent_type": "worker", "fork_turns": "none"}),
            )]),
            completed_with_usage("p2-done", 4_444),
            // Prompt 3 (after /root/a & /root/a/leaf are idle completed): edits foo.rs without touching subagents -> NO taint!
            calls_response(vec![tool_call("c-write-foo", "write_file", json!({"file_path": "foo.rs", "content": "pub fn ok() {}\n"}))]),
            completed("p3-done"),
            // Compaction on /root
            compact_summary("ROOT_COMPACT_SUMMARY"),
        ],
        vec![
            (
                "worker",
                vec![
                    // /root/a: spawns /root/a/leaf, then completes with usage 11_111
                    vec![
                        calls_response(vec![tool_call(
                            "a-spawn-leaf",
                            "spawn_agent",
                            json!({"task_name": "leaf", "message": "leaf work", "agent_type": "default", "fork_turns": "none"}),
                        )]),
                        gated_with_events(
                            Arc::clone(&a_started),
                            Arc::clone(&a_release),
                            vec![SamplingEvent::Completed {
                                request_id: String::new(),
                                response: {
                                    let mut r = ConversationResponse::assistant("a-finished-11111", Vec::new());
                                    r.usage = Some(TokenUsage {
                                        total_tokens: Some(11_111),
                                        completeness: UsageCompleteness::Complete,
                                        ..TokenUsage::default()
                                    });
                                    r
                                },
                            }],
                        ),
                    ],
                    // /root/lead: init -> AgentWake executes mixed ops (rejected spawn, accepted spawn, accepted note, effective interrupt, noop interrupt)
                    vec![
                        calls_response(vec![tool_call(
                            "l-init-running",
                            "spawn_agent",
                            json!({"task_name": "running", "message": "keep running", "agent_type": "default", "fork_turns": "none"}),
                        )]),
                        completed_with_usage("lead-init", 22_222),
                        calls_response(vec![
                            tool_call("l-bad-spawn", "spawn_agent", json!({"task_name": "bad", "message": "x", "agent_type": "no_such_role"})),
                            tool_call("l-good-spawn", "spawn_agent", json!({"task_name": "sub", "message": "sub work", "agent_type": "default", "fork_turns": "none"})),
                            tool_call("l-note-idle", "send_agent_message", json!({"target": "/root/peer_idle", "message": "sibling note", "mode": "note"})),
                        ]),
                        gated_calls(
                            Arc::clone(&interrupts_ready),
                            Arc::clone(&allow_interrupts),
                            vec![
                                tool_call("l-int-sibling", "interrupt_agent", json!({"target": "/root/peer_running"})),
                                tool_call("l-int-run", "interrupt_agent", json!({"target": "/root/lead/running"})),
                                tool_call("l-int-noop", "interrupt_agent", json!({"target": "/root/lead/sub"})),
                            ],
                        ),
                        completed("lead-wake-done"),
                    ],
                ],
            ),
            (
                "default",
                vec![
                    // /root/a/leaf
                    vec![gated_with_events(
                        Arc::clone(&leaf_started),
                        Arc::clone(&leaf_release),
                        vec![SamplingEvent::Completed {
                            request_id: String::new(),
                            response: {
                                let mut r = ConversationResponse::assistant("leaf-finished-7777", Vec::new());
                                r.usage = Some(TokenUsage {
                                    total_tokens: Some(7_777),
                                    completeness: UsageCompleteness::Complete,
                                    ..TokenUsage::default()
                                });
                                r
                            },
                        }],
                    )],
                    // /root/lead/running stays live until its direct parent interrupts it.
                    vec![gated_text(Arc::clone(&direct_started), Arc::new(Notify::new()), "unexpected exit")],
                    // /root/peer_idle
                    vec![completed("peer-idle-done")],
                    // /root/peer_running
                    vec![gated_text(Arc::clone(&peer_running_started), Arc::clone(&peer_running_release), "peer-run-done")],
                    // /root/lead/sub
                    vec![completed("lead-sub-done")],
                ],
            ),
        ],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| {
            let mut roles = RoleCatalog::builtin();
            roles
                .register(AgentRole {
                    name: "worker".into(),
                    description: "Custom delegating test worker.".into(),
                    can_delegate: true,
                    can_background_bash: true,
                    ..Default::default()
                })
                .unwrap();
            w.with_role_catalog(roles)
                .with_wait_bounds(WaitBounds {
                    min_ms: 50,
                    default_ms: 100,
                    max_ms: 5_000,
                })
                .with_max_resident_subagents(8)
        },
    )
    .await;

    // 1. Prompt 1: denied spawn + list + wait -> zero CheckpointTaint::Subagent, root usage == 3_333!
    let o1 = prompt_outcome(&f.root_handle, "p1", "denied & queries").await;
    assert!(matches!(o1, TurnOutcome::Completed { .. }));
    let pts1 = load_points(&rewind_points_path(&f.root_path))
        .await
        .unwrap();
    assert!(!pts1[0]
        .taints
        .iter()
        .any(|t| matches!(t, CheckpointTaint::Subagent { .. })));

    // 2. Prompt 2: spawn running subtree /root/a -> /root/a/leaf; /rewind 2 refuses pre-flight & keeps both Running!
    let o2 = prompt_outcome(&f.root_handle, "p2", "spawn subtree").await;
    assert!(matches!(o2, TurnOutcome::Completed { .. }));
    a_started.notified().await;
    leaf_started.notified().await;

    let refused = rewind_outcome(&f.root_handle, Some(2)).await;
    assert!(refused.message.contains("Rewind refused"), "{refused:?}");
    let ctrl = f.control();
    assert_eq!(
        snap_by_path(ctrl.as_ref(), "/root/a").await.status,
        AgentStatus::Running
    );
    assert_eq!(
        snap_by_path(ctrl.as_ref(), "/root/a/leaf").await.status,
        AgentStatus::Running
    );

    // 3. Release subtree -> idle completed residents permit later unrelated root rewinds (active-only has_open_agents)!
    leaf_release.notify_waiters();
    a_release.notify_waiters();
    wait_for_status(ctrl.as_ref(), "/root/a/leaf", AgentStatus::Completed).await;
    let a_snap = wait_for_status(ctrl.as_ref(), "/root/a", AgentStatus::Completed).await;

    // Wait for /root/a TurnResult to persist on /root.
    wait_until_async("a TurnResult persisted on root", || async {
        f.read_agent_messages_on_root()
            .await
            .iter()
            .any(|m| m.body == "a-finished-11111")
    })
    .await;

    // Prompt 3 edits foo.rs -> zero Subagent taint -> /rewind 3 succeeds while keeping /root/a resident!
    let o3 = prompt_outcome(&f.root_handle, "p3", "unrelated edit").await;
    assert!(matches!(o3, TurnOutcome::Completed { .. }));
    let pts3 = load_points(&rewind_points_path(&f.root_path))
        .await
        .unwrap();
    let p3_pt = pts3.iter().find(|p| p.prompt_index == 3).unwrap();
    assert!(!p3_pt
        .taints
        .iter()
        .any(|t| matches!(t, CheckpointTaint::Subagent { .. })));
    let rew3 = rewind_outcome(&f.root_handle, Some(3)).await;
    assert_eq!(rew3.message, "rewound");
    assert!(snap_by_path(ctrl.as_ref(), "/root/a").await.resident);

    // 4. Nested operations inside child AgentWake turn recorded in child's AgentRecord.turn_effects
    //    against the child wake turn_id without adding any User.prompt_index on /root!
    f.root_handle.begin_idle_checkpoint_for_test(4);
    ctrl.spawn_agent(
        "lead",
        "init lead".into(),
        Some("worker"),
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-lead",
        &cancel,
    )
    .await
    .unwrap();
    let setup = wait_for_status(ctrl.as_ref(), "/root/lead", AgentStatus::Completed).await;
    let setup_turn = setup.last_turn_id.expect("lead setup turn");
    direct_started.notified().await;
    ctrl.spawn_agent(
        "peer_idle",
        "init pi".into(),
        Some("default"),
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-pi",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/peer_idle", AgentStatus::Completed).await;
    ctrl.spawn_agent(
        "peer_running",
        "init pr".into(),
        Some("default"),
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-pr",
        &cancel,
    )
    .await
    .unwrap();
    peer_running_started.notified().await;

    let user_prompts_before = f
        .root_chat
        .items()
        .await
        .unwrap()
        .iter()
        .filter(|i| matches!(i, ConversationItem::User(u) if u.prompt_index.is_some()))
        .count();

    ctrl.send_agent_message(
        "/root/lead",
        "wake and run mixed ops".into(),
        AgentMessageMode::Queue,
        None,
        "wake-lead",
        &cancel,
    )
    .await
    .unwrap();
    interrupts_ready.notified().await;
    wait_for_status(ctrl.as_ref(), "/root/lead/sub", AgentStatus::Completed).await;
    allow_interrupts.notify_one();
    wait_for_status(
        ctrl.as_ref(),
        "/root/lead/running",
        AgentStatus::Interrupted,
    )
    .await;
    let lead_snap = wait_for_settled_message(
        ctrl.as_ref(),
        "/root/lead",
        AgentStatus::Completed,
        "lead-wake-done",
    )
    .await;
    assert_eq!(
        snap_by_path(ctrl.as_ref(), "/root/peer_running")
            .await
            .status,
        AgentStatus::Running,
        "a sibling cannot interrupt the peer"
    );
    ctrl.interrupt_agent("/root/peer_running", None, "root-int-peer", &cancel)
        .await
        .unwrap();
    wait_for_status(
        ctrl.as_ref(),
        "/root/peer_running",
        AgentStatus::Interrupted,
    )
    .await;
    let user_prompts_after = f
        .root_chat
        .items()
        .await
        .unwrap()
        .iter()
        .filter(|i| matches!(i, ConversationItem::User(u) if u.prompt_index.is_some()))
        .count();
    assert_eq!(
        user_prompts_after, user_prompts_before,
        "child wake must not allocate root User.prompt_index"
    );

    let store = f.store();
    let lead_rec = store.read_record(&lead_snap.session_id).unwrap();
    // The initial spawn belongs to the setup turn. Count every subsequent effect.
    let accepted: Vec<_> = lead_rec
        .turn_effects
        .iter()
        .filter(|e| e.state == TurnEffectState::Accepted && e.turn_id != setup_turn)
        .collect();
    assert_eq!(
        accepted.len(),
        3,
        "expected 3 accepted wake effects: {accepted:?}"
    );
    assert!(accepted
        .iter()
        .any(|e| e.kind == TurnEffectKind::SpawnAgent));
    assert!(accepted
        .iter()
        .any(|e| e.kind == TurnEffectKind::SendAgentMessage));
    assert!(accepted
        .iter()
        .any(|e| e.kind == TurnEffectKind::InterruptAgent));
    assert!(accepted
        .iter()
        .all(|e| Some(&e.turn_id) == lead_snap.last_turn_id.as_ref()));
    let wake_turn_ids: BTreeSet<_> = accepted.iter().map(|e| e.turn_id.as_str()).collect();
    assert_eq!(
        wake_turn_ids.len(),
        1,
        "all wake effects must share initiating child wake turn_id"
    );

    // 5. Usage isolation + zero-duplicate rows/usage across compaction, reconnect & three wire adapters!
    let root_meta = read_meta(&meta_path_for(&f.root_path)).unwrap().unwrap();
    assert_ne!(root_meta.usage.authoritative_total, Some(11_111));
    assert_ne!(root_meta.usage.authoritative_total, Some(7_777));
    assert_ne!(root_meta.usage.authoritative_total, Some(22_222));
    let a_meta = read_meta(&meta_path_for(&PathBuf::from(a_snap.session_path.unwrap())))
        .unwrap()
        .unwrap();
    assert_eq!(a_meta.usage.authoritative_total, Some(11_111));

    // Compact root & verify zero duplicate AgentMessage rows + TokenLedger::restore_against_items no double-count
    // + all 3 wire adapters encode multi-party messages cleanly!
    wait_until_async(
        "all child TurnResults persisted on root before compact",
        || async {
            let msgs = f.read_agent_messages_on_root().await;
            msgs.iter().any(|m| m.body == "lead-init")
                && msgs.iter().any(|m| m.body == "lead-wake-done")
                && msgs.iter().any(|m| m.body == "peer-idle-done")
                && msgs.iter().any(|m| m.sender_path == "/root/peer_running")
        },
    )
    .await;
    let (cmp_tx, cmp_rx) = oneshot::channel();
    f.root_handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: cmp_tx,
    });
    let _ = timeout(Duration::from_secs(5), cmp_rx)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // Check three wire adapters on /root's items + verify JSONL schema v4 & zero duplicate message_ids on reopen!
    let root_items_after_compact = f.root_handle.items().await.unwrap();
    let agent_msgs: Vec<_> = root_items_after_compact
        .iter()
        .filter_map(|i| match i {
            ConversationItem::AgentMessage(m) => Some(m),
            _ => None,
        })
        .collect();
    assert!(
        !agent_msgs.is_empty(),
        "post-compact transcript must retain AgentMessage items"
    );
    let msg_ids: Vec<_> = agent_msgs.iter().map(|m| m.message_id.as_str()).collect();
    let unique_ids: BTreeSet<_> = msg_ids.iter().copied().collect();
    assert_eq!(
        msg_ids.len(),
        unique_ids.len(),
        "no duplicate AgentMessage rows: {msg_ids:?}"
    );

    let req = ConversationRequest::new(
        ProviderScope::new(ApiBackend::ChatCompletions, "p", "m"),
        root_items_after_compact.to_vec(),
        vec![],
    );
    let cc = encode_chat_completions(&req).unwrap();
    let anth = encode_messages(&ConversationRequest::new(
        ProviderScope::new(ApiBackend::Messages, "p", "m"),
        root_items_after_compact.to_vec(),
        vec![],
    ))
    .unwrap();
    let resp = encode_responses(&ConversationRequest::new(
        ProviderScope::new(ApiBackend::Responses, "p", "m"),
        root_items_after_compact.to_vec(),
        vec![],
    ))
    .unwrap();

    fn collect_json_strings(val: &Value, out: &mut Vec<String>) {
        match val {
            Value::String(s) => out.push(s.clone()),
            Value::Array(arr) => {
                for item in arr {
                    collect_json_strings(item, out);
                }
            }
            Value::Object(map) => {
                for v in map.values() {
                    collect_json_strings(v, out);
                }
            }
            _ => {}
        }
    }
    fn assert_wire_encodes_agent_msgs(
        backend: &str,
        container: &Value,
        msgs: &[&AgentMessageItem],
    ) {
        let mut texts = Vec::new();
        collect_json_strings(container, &mut texts);
        assert!(
            !texts.is_empty(),
            "{backend} encoded payload must not be empty"
        );
        for msg in msgs {
            let needle = format!("message_id=\"{}\"", msg.message_id);
            let container_text = texts
                .iter()
                .find(|t| t.contains(&needle))
                .unwrap_or_else(|| panic!("{backend} missing {needle} in {texts:?}"));
            let idx = container_text.find(&needle).unwrap();
            let start = container_text[..idx]
                .rfind("<agent_message ")
                .unwrap_or_else(|| panic!("{backend} missing <agent_message start for {needle}"));
            let rel_end = container_text[idx..]
                .find("</agent_message>")
                .unwrap_or_else(|| panic!("{backend} missing </agent_message> end for {needle}"));
            let frag = &container_text[start..idx + rel_end + "</agent_message>".len()];
            let kind_str = match msg.kind {
                AgentMessageKind::Message => "message",
                AgentMessageKind::Followup => "followup",
                AgentMessageKind::TurnResult => "turn_result",
            };
            assert!(
                frag.contains(&format!("from=\"{}\"", msg.sender_path)),
                "{backend}: {frag}"
            );
            assert!(
                frag.contains(&format!("to=\"{}\"", msg.recipient_path)),
                "{backend}: {frag}"
            );
            assert!(
                frag.contains(&format!("kind=\"{kind_str}\"")),
                "{backend}: {frag}"
            );
            if let Some(tid) = &msg.turn_id {
                assert!(
                    frag.contains(&format!("turn_id=\"{tid}\"")),
                    "{backend}: {frag}"
                );
            }
            let (_, payload) = frag.split_once(">\n").unwrap();
            let encoded_body = payload.strip_suffix("\n</agent_message>").unwrap();
            assert_eq!(
                serde_json::from_str::<String>(encoded_body).unwrap(),
                msg.body,
                "{backend}"
            );
        }
    }

    assert_wire_encodes_agent_msgs("chat_completions", &cc["messages"], &agent_msgs);
    assert_wire_encodes_agent_msgs("messages", &anth["messages"], &agent_msgs);
    assert_wire_encodes_agent_msgs("responses", &resp["input"], &agent_msgs);

    let header_line = std::fs::read_to_string(&f.root_path).unwrap();
    let first_line = header_line.lines().next().unwrap();
    let header_val: Value = serde_json::from_str(first_line).unwrap();
    assert_eq!(header_val["schema_version"], json!(JSONL_SCHEMA_VERSION));

    peer_running_release.notify_waiters();
    f.root_handle.shutdown().await.unwrap();
    f.root_handle.shutdown_history().await.unwrap();

    // Reconnect/reload root JSONL via ChatStateHandle::load and verify identical message_ids + TokenLedger restore!
    let reconnected = ChatStateHandle::load(f.root_path.clone(), "sys".into())
        .await
        .unwrap();
    let reconnected_items = reconnected.items().await.unwrap();
    let reconnected_ids: Vec<_> = reconnected_items
        .iter()
        .filter_map(|i| match i {
            ConversationItem::AgentMessage(m) => Some(m.message_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reconnected_ids, msg_ids);
    let restored_meta = read_meta(&meta_path_for(&f.root_path)).unwrap().unwrap();
    let mut restored_ledger = restored_meta.usage.clone();
    restored_ledger.restore_against_items(&reconnected_items);
    assert_eq!(
        restored_ledger.authoritative_total,
        restored_meta.usage.authoritative_total
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compact_reminds_parent_of_active_children_only() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let spawn = |name: &str| {
        calls_response(vec![tool_call(
            name,
            "spawn_agent",
            json!({"task_name": name, "message": "inspect files", "fork_turns": "none"}),
        )])
    };
    let f = HostFixture::new(
        vec![
            spawn("finished"),
            completed("first"),
            spawn("active"),
            completed("last"),
            compact_summary("parent summary"),
        ],
        vec![(
            "default",
            vec![
                vec![completed("done")],
                vec![gated_text(started.clone(), release.clone(), "later")],
            ],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;
    let control = f.control();
    for name in ["finished", "active"] {
        assert!(matches!(
            prompt_outcome(&f.root_handle, name, name).await,
            TurnOutcome::Completed { .. }
        ));
        if name == "finished" {
            wait_for_status(control.as_ref(), "/root/finished", AgentStatus::Completed).await;
        }
    }
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let (tx, rx) = oneshot::channel();
    f.root_handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let compacted = timeout(Duration::from_secs(5), rx).await.unwrap().unwrap();
    release.notify_one();
    assert_eq!(compacted, Ok(true));
    let items = f.root_handle.items().await.unwrap();
    assert!(
        items.iter().any(|item| matches!(item,
            ConversationItem::SystemReminder(r)
                if r.content.contains("Active child agents at compaction")
                && r.content.contains("/root/active") && !r.content.contains("/root/finished")
        )),
        "{items:?}"
    );
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn root_background_wake_can_spawn_subagent_and_taints_anchored_rewind_point() {
    // 1. BackgroundWake on /root spawns /root/bgchild -> succeeds and taints anchored rewind point 1.
    let dir = tempfile::tempdir().unwrap();
    let (reply, ready, send) = deferred_call();
    let f = HostFixture::new(
        vec![
            barrier_bash(dir.path(),"c-bg-sleep",0),
            reply,
            // Triggered on BackgroundWake after background bash exits:
            calls_response(vec![tool_call(
                "c-wake-spawn",
                "spawn_agent",
                json!({"task_name": "bgchild", "message": "check wake", "agent_type": "default", "fork_turns": "none"}),
            )]),
            completed("wake-spawned"),
        ],
        vec![("default", vec![vec![completed("bgchild-ok")]])],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;

    let mut events = f.root_handle.subscribe().unwrap();
    let o1 = retain_one(
        &f.root_handle,
        "p1",
        "start background sleep",
        ready,
        send,
        "started-bg-task",
    )
    .await;
    std::fs::write(dir.path().join("c-bg-sleep.release"), "").unwrap();
    assert!(matches!(o1, TurnOutcome::Completed { .. }));

    // Wait for the BackgroundWake turn to start and finish cleanly.
    timeout(Duration::from_secs(10), async {
        let mut wake_turn_id = None;
        loop {
            match events.recv().await.expect("event channel") {
                SessionEvent::BackgroundWakeStarted { turn_id, .. } => {
                    wake_turn_id = Some(turn_id);
                }
                SessionEvent::TurnEnded { prompt_id, outcome, .. }
                    if wake_turn_id.as_deref() == Some(prompt_id.as_str()) =>
                {
                    assert!(
                        matches!(outcome, TurnOutcome::Completed { .. }),
                        "BackgroundWake must complete cleanly after spawning subagent, got {outcome:?}"
                    );
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for BackgroundWake turn");

    let ctrl = f.control();
    wait_for_settled_message(
        ctrl.as_ref(),
        "/root/bgchild",
        AgentStatus::Completed,
        "bgchild-ok",
    )
    .await;

    let points = load_points(&rewind_points_path(&f.root_path))
        .await
        .unwrap();
    assert!(
        points
            .iter()
            .any(|p| p.prompt_index == 1 && p.taints.iter().any(|t| matches!(t, CheckpointTaint::Subagent { .. }))),
        "persisted rewind points must record CheckpointTaint::Subagent on anchored prompt 1: {points:?}"
    );

    let rewound = rewind_outcome(&f.root_handle, Some(1)).await;
    assert_eq!(
        rewound.message,
        "rewound",
        "anchored checkpoint 1 should allow rewind once BackgroundWake child completed: {rewound:?}"
    );
    assert!(
        rewound
            .taints
            .iter()
            .any(|t| matches!(t, CheckpointTaint::Subagent { .. })),
        "rewinding across BackgroundWake subagent taint should emit advisory taint: {:?}",
        rewound.taints
    );
    assert_eq!(
        snap_by_path(ctrl.as_ref(), "/root/bgchild").await.status,
        AgentStatus::Completed
    );
    f.root_handle.shutdown().await.unwrap();

    // 2. BackgroundWake WITHOUT subagent calls must NOT append an extra spurious RewindPoint.
    let (reply, ready, send) = deferred_call();
    let f_clean = HostFixture::new(
        vec![
            barrier_bash(dir.path(), "c-bg-clean", 0),
            reply,
            completed("wake-no-subagent"),
        ],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;
    let mut events_clean = f_clean.root_handle.subscribe().unwrap();
    let oc = retain_one(
        &f_clean.root_handle,
        "p1",
        "start clean background sleep",
        ready,
        send,
        "started-clean-bg",
    )
    .await;
    std::fs::write(dir.path().join("c-bg-clean.release"), "").unwrap();
    assert!(matches!(oc, TurnOutcome::Completed { .. }));
    timeout(Duration::from_secs(10), async {
        let mut wake_turn_id = None;
        loop {
            match events_clean.recv().await.expect("event channel") {
                SessionEvent::BackgroundWakeStarted { turn_id, .. } => {
                    wake_turn_id = Some(turn_id);
                }
                SessionEvent::TurnEnded { prompt_id, .. }
                    if wake_turn_id.as_deref() == Some(prompt_id.as_str()) =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for clean BackgroundWake");

    let clean_points = load_points(&rewind_points_path(&f_clean.root_path))
        .await
        .unwrap();
    assert_eq!(
        clean_points.len(),
        1,
        "BackgroundWake without subagent calls must not append extra RewindPoint: {clean_points:?}"
    );
    f_clean.root_handle.shutdown().await.unwrap();

    // 3. [I-3] Non-contiguous prompt_index [1, 3] rewound at 3: BackgroundWake must anchor at 1 (not phantom 2),
    //    and [I-5] Shutdown during active BackgroundWake after accepted spawn must persist Subagent taint on prompt 1.
    let hold_wake_started = Arc::new(Notify::new());
    let hold_wake_release = Arc::new(Notify::new());
    let (one, r1, a1) = deferred_call();
    let (two, r2, a2) = deferred_call();
    let (three, r3, a3) = deferred_call();
    let f_rew = HostFixture::new(
        vec![
            // p1: background task stays running while p2 and p3 finish.
            calls_response(vec![tool_call(
                "c-bg-slow",
                "bash",
                json!({"command": "i=0; while [ ! -f release_bg_gate ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done", "block_until_ms": 0}),
            )]),
            one,
            // p2 (will be rewound)
            two,
            // p3 (gets prompt_index = 3; will also be rewound before slow task exits)
            three,
            // BackgroundWake after /rewind 3: spawns child, then pauses until test shuts down host.
            calls_response(vec![tool_call(
                "c-wake-spawn-shut",
                "spawn_agent",
                json!({"task_name": "shut_worker", "message": "do work", "agent_type": "default", "fork_turns": "none"}),
            )]),
            gated_text(
                Arc::clone(&hold_wake_started),
                Arc::clone(&hold_wake_release),
                "wake-after-shut",
            ),
        ],
        vec![("default", vec![vec![completed("child-shut-done")]])],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;
    let mut ev_rew = f_rew.root_handle.subscribe().unwrap();
    assert!(matches!(
        retain_one(&f_rew.root_handle, "p1", "start bg", r1, a1, "p1-done").await,
        TurnOutcome::Completed { .. }
    ));
    assert!(matches!(
        retain_one(&f_rew.root_handle, "p2", "turn two", r2, a2, "p2-done").await,
        TurnOutcome::Completed { .. }
    ));
    let (rw2_tx, rw2_rx) = oneshot::channel();
    f_rew.root_handle.send(SessionCommand::Rewind {
        target: Some(2),
        respond_to: rw2_tx,
    });
    assert_eq!(rw2_rx.await.unwrap().message, "rewound");

    assert!(matches!(
        retain_one(&f_rew.root_handle, "p3", "turn three", r3, a3, "p3-done").await,
        TurnOutcome::Completed { .. }
    ));
    let (rw3_tx, rw3_rx) = oneshot::channel();
    f_rew.root_handle.send(SessionCommand::Rewind {
        target: Some(3),
        respond_to: rw3_tx,
    });
    assert_eq!(rw3_rx.await.unwrap().message, "rewound");
    std::fs::write(
        f_rew.root_path.parent().unwrap().join("release_bg_gate"),
        "go",
    )
    .unwrap();

    // Wait for slow bg task to complete and trigger BackgroundWake -> spawn_agent -> hold before wake finishes.
    timeout(Duration::from_secs(10), async {
        loop {
            match ev_rew.recv().await.expect("event channel") {
                SessionEvent::SubagentUpdated { snapshot }
                    if snapshot.canonical_path == "/root/shut_worker" =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for BackgroundWake spawn during rewound session");
    timeout(Duration::from_secs(5), hold_wake_started.notified())
        .await
        .expect("timed out waiting for paused wake follow-up sample");

    // Shut down while BackgroundWake is still open. Prompt 1 (NOT phantom 2) must carry Subagent taint on disk.
    f_rew.root_handle.shutdown().await.unwrap();
    let final_points = load_points(&rewind_points_path(&f_rew.root_path))
        .await
        .unwrap();
    assert_eq!(
        final_points.iter().map(|p| p.prompt_index).collect::<Vec<_>>(),
        vec![1],
        "rewound non-contiguous history must anchor BackgroundWake at prompt 1 without phantom point 2: {final_points:?}"
    );
    assert!(
        final_points[0]
            .taints
            .iter()
            .any(|t| matches!(t, CheckpointTaint::Subagent { .. })),
        "Shutdown during active BackgroundWake must persist Subagent taint on prompt 1: {final_points:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sibling_write_invalidates_another_childs_shared_file_baseline() {
    let permission = QueuedAskPermission::new(true);
    permission.push_for_path("/root/writer", PermissionDecision::Allow, None);
    let reader_ready = Arc::new(Notify::new());
    let release_reader = Arc::new(Notify::new());
    let read_shared = |id| {
        calls_response(vec![tool_call(
            id,
            "read_file",
            json!({"file_path":"shared.txt"}),
        )])
    };
    let overwrite_shared = |id, text| {
        tool_call(
            id,
            "write_file",
            json!({"file_path":"shared.txt","content":text}),
        )
    };
    let reader_write = calls_response(vec![overwrite_shared("stale-writer", "wrong")]);
    let ScriptedResponse::Events(reader_events) = reader_write else {
        unreachable!("tool response has events");
    };
    let fixture = HostFixture::new(
        vec![],
        vec![(
            "fork:none",
            vec![
                vec![
                    read_shared("reader-baseline"),
                    ScriptedResponse::Gated {
                        started: reader_ready.clone(),
                        release: release_reader.clone(),
                        events: reader_events,
                    },
                    completed("reader finished"),
                ],
                vec![
                    read_shared("writer-baseline"),
                    calls_response(vec![overwrite_shared("fresh-writer", "second")]),
                    completed("writer finished"),
                ],
            ],
        )],
        permission.clone(),
        |wiring, _| wiring.with_background_task_auto_wake(false),
    )
    .await;
    let path = fixture.cwd.join("shared.txt");
    std::fs::write(&path, "before").unwrap();
    let control = fixture.control();
    let cancel = CancellationToken::new();
    fixture.root_handle.begin_idle_checkpoint_for_test(1);
    control
        .spawn_agent(
            "reader",
            "read and then edit shared.txt".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "spawn-reader",
            &cancel,
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), reader_ready.notified())
        .await
        .expect("reader submitted a request after reading the shared file");

    fixture.root_handle.begin_idle_checkpoint_for_test(2);
    control
        .spawn_agent(
            "writer",
            "edit shared.txt".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "spawn-writer",
            &cancel,
        )
        .await
        .unwrap();
    let writer = wait_for_status(control.as_ref(), "/root/writer", AgentStatus::Completed).await;
    assert_eq!(std::fs::read(&path).unwrap(), b"second");
    release_reader.notify_one();
    let reader = wait_for_status(control.as_ref(), "/root/reader", AgentStatus::Completed).await;

    for (snapshot, call_id, outcome, message) in [
        (
            writer,
            "fresh-writer",
            protocol::InvocationOutcome::Succeeded,
            "wrote",
        ),
        (
            reader,
            "stale-writer",
            protocol::InvocationOutcome::Failed,
            "changed since",
        ),
    ] {
        let history = read_jsonl_items(&PathBuf::from(snapshot.session_path.unwrap()));
        assert!(
            history.iter().any(|item| matches!(
                item,
                ConversationItem::ToolResult(result)
                    if result.tool_call_id == call_id
                        && result.outcome == Some(outcome)
                        && result.content.contains(message)
            )),
            "missing {call_id} {outcome:?}: {history:?}"
        );
    }
    assert_eq!(
        permission.asked(),
        [(Some("/root/writer".into()), "write_file".into())]
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"second");
    crate::temp_session::retire_test_session(&fixture.root_handle).await;
}

// ============================================================================
// MultiAgent V2 Delta E2E Acceptance Coverage
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_delta_fork_all_prefix_cache_sidecar_effort_auto_and_reload() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let sessions_dir = cwd.join("sessions");
    let route = plain_route("startup", "startup-model", 64_000, true);
    let sampler_cfg = shell::sampler_config_from_route(&route, 75).unwrap();
    let resolver = ConfigurableResolver::ok();

    let (root_sampler, root_probe) = scripted_handle_with_limits(
        vec![
            calls_response(vec![tool_call(
                "sp-all",
                "spawn_agent",
                // Omitted `fork_turns` resolves via role(None) -> default `all`.
                json!({"task_name": "cached_child", "message": "continue with full cache"}),
            )]),
            calls_response(vec![tool_call(
                "wt-all",
                "wait_agent",
                json!({"timeout_ms": 5000}),
            )]),
            completed("root-finished"),
        ],
        64_000,
        512,
    );

    let child_flags: Arc<Mutex<HashMap<String, (bool, bool)>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let flags_obs = Arc::clone(&child_flags);
    let child_probes: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let probes_obs = Arc::clone(&child_probes);
    let child_batches = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![completed("first-child-turn")],
        vec![completed("evictor-turn")],
        vec![completed("reloaded-child-turn")],
    ])));

    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route.clone())
    .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
    .with_subagent_origins(builtin_origins(&["startup"]))
    .with_storage(chat::SessionStorageLayout {
        root: sessions_dir.clone(),
    })
    .with_max_resident_subagents(1)
    .with_sampler_override(root_sampler)
    .with_policy(marker_policy(cwd.clone()))
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
    .with_child_sampler_factory(move |cfg| {
        let batch = child_batches
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| vec![completed("fallback")]);
        let (s, p) = scripted_handle_with_limits(
            batch,
            cfg.route.endpoint.context_window,
            cfg.route.endpoint.max_completion_tokens,
        );
        probes_obs.lock().unwrap().push(p);
        s
    })
    .with_child_observer(move |h| {
        flags_obs
            .lock()
            .unwrap()
            .insert(h.session_id(), (h.effort_auto(), h.auto_title_enabled()));
    });

    let root_handle = AgentHost::new_session_with_max_turns(
        cwd.clone(),
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring,
    )
    .await
    .unwrap();
    // Enable effort_auto on root so `fork_turns="all"` captures post-effort_auto thinking level
    // while keeping child effort_auto == false & auto_title_enabled == false.
    root_handle.set_effort_auto(true).await.unwrap();

    let out = prompt_outcome(&root_handle, "p-root", "delegate with cache").await;
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");

    let ctrl = root_handle.agent_control().unwrap();
    let child_snap =
        wait_for_status(ctrl.as_ref(), "/root/cached_child", AgentStatus::Completed).await;
    let root_reqs = root_probe.captured_requests();
    let c_probes = child_probes.lock().unwrap().clone();
    assert_eq!(c_probes.len(), 1);
    let child_reqs = c_probes[0].captured_requests();
    assert_eq!(child_reqs.len(), 1);

    // 1. Byte-identical tools, System item, and <environment_context> for prompt cache prefix!
    assert_eq!(child_reqs[0].tools, root_reqs[0].tools);
    assert_eq!(child_reqs[0].items.first(), root_reqs[0].items.first());
    assert_eq!(child_reqs[0].items.get(1), root_reqs[0].items.get(1));
    let root_wire = encode_responses(&root_reqs[0]).unwrap();
    let child_wire = encode_responses(&child_reqs[0]).unwrap();
    assert_eq!(root_wire["instructions"], child_wire["instructions"]);
    assert_eq!(root_wire["tools"], child_wire["tools"]);
    assert_eq!(root_wire["input"][0], child_wire["input"][0]);
    assert!(root_wire["instructions"].as_str().unwrap().contains(
        "follow the latest host `<fork_context>` for your identity, role, task and restrictions"
    ));
    let child_boundary = child_wire["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["content"][0]["text"].as_str())
        .find(|text| text.contains("<fork_context agent_path=\"/root/cached_child\""))
        .expect("child fork boundary on the wire");
    assert!(child_boundary
        .contains("Earlier agent identities and tasks belong to the inherited conversation"));
    assert!(child_boundary.contains("Carry out your own assigned task"));
    assert!(
        child_boundary.contains("Your final response is delivered to your parent automatically")
    );

    // 2. Trailing <fork_context> right after TurnAborted("fork_boundary"), before Followup.
    let child_history = read_jsonl_items(Path::new(child_snap.session_path.as_deref().unwrap()));
    let aborted_idx = child_history
        .iter()
        .position(|i| matches!(i, ConversationItem::TurnAborted(t) if t.reason == "fork_boundary"))
        .expect("TurnAborted fork_boundary marker");
    assert!(
        is_fork_boundary_reminder(&child_history[aborted_idx + 1]),
        "<fork_context> must appear immediately after TurnAborted(fork_boundary)"
    );
    assert!(matches!(
        &child_history[aborted_idx + 2],
        ConversationItem::AgentMessage(m) if m.kind == AgentMessageKind::Followup
    ));

    // 3. Child effort_auto & auto_title_enabled stay false, and `.fork_surface.json` is 0o600.
    let (child_effort_auto, child_auto_title) = child_flags.lock().unwrap()[&child_snap.session_id];
    assert!(!child_effort_auto);
    assert!(!child_auto_title);

    let store = SubagentStore::open(root_handle.session_path()).unwrap();
    let surface_path = store.fork_surface_path(&child_snap.session_id).unwrap();
    let mode = std::fs::metadata(&surface_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, ".fork_surface.json must use 0o600 permissions");

    // 4. Write new `.md` role on disk, reload root, evict `cached_child`, and cold-reload it;
    //    `fork_turns="all"` child keeps frozen inherited System prompt & tools from `.fork_surface.json`.
    let new_agent_dir = cwd.join(".tandrio/agents");
    std::fs::create_dir_all(&new_agent_dir).unwrap();
    std::fs::write(
        new_agent_dir.join("added_after_spawn.md"),
        "---\nname: added_after_spawn\ndescription: added later\n---\nnew role\n",
    )
    .unwrap();
    root_handle
        .submit_reload_resources()
        .completion
        .await
        .unwrap()
        .expect("reload_resources must succeed");
    assert!(
        root_handle
            .role_catalog()
            .read()
            .unwrap()
            .get("added_after_spawn")
            .is_some(),
        "reloaded root role catalog must contain added_after_spawn"
    );
    root_handle.begin_idle_checkpoint_for_test(2);
    ctrl.spawn_agent(
        "evictor",
        "evict cached child".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "c-evict",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/evictor", AgentStatus::Completed).await;
    wait_for_resident(ctrl.as_ref(), "/root/cached_child", false).await;

    // Simulate a snapshot saved with the former mailbox option.
    let mut legacy_surface = store.read_fork_surface(&child_snap.session_id).unwrap();
    for (name, old_field) in [
        ("read_file", "target_file"),
        ("list_dir", "target_directory"),
        ("write_file", "path"),
        ("ask_user", "question"),
    ] {
        let spec = legacy_surface
            .tool_specs
            .iter_mut()
            .find(|s| s.name == name)
            .unwrap();
        spec.description = format!("Legacy {name}");
        spec.parameters = json!({"type":"object","properties":{(old_field):{"type":"string"}},"required":[old_field]});
        if name == "read_file" {
            spec.parameters["properties"]["byte_offset"] = json!({"type":"integer"});
        }
    }
    let legacy_wait = legacy_surface
        .tool_specs
        .iter_mut()
        .find(|spec| spec.name == "wait_agent")
        .expect("inherited wait_agent declaration");
    legacy_wait.parameters["properties"]["wait_for_messages"] =
        json!({"type": "boolean", "default": false});
    legacy_wait.description = "Set wait_for_messages=true to wait for mail.".into();
    // Model a valid older producer, not a damaged origin table.
    legacy_surface.refresh_test_declaration_digests();
    std::fs::write(&surface_path, serde_json::to_vec(&legacy_surface).unwrap()).unwrap();

    ctrl.send_agent_message(
        "/root/cached_child",
        "second turn".into(),
        AgentMessageMode::Queue,
        None,
        "msg-after-reload",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/cached_child", AgentStatus::Completed).await;
    let reloaded_probe = child_probes.lock().unwrap()[2].clone();
    let child_reqs_after = reloaded_probe.captured_requests();
    assert_eq!(
        child_reqs_after[0].items.first(),
        root_reqs[0].items.first(),
        "cold-reloaded fork_turns=all child must keep inherited System prompt frozen"
    );
    assert_eq!(child_reqs_after[0].tools, root_reqs[0].tools);
    assert_eq!(
        store.read_fork_surface(&child_snap.session_id).unwrap(),
        legacy_surface,
        "request compatibility must leave the persisted fork surface intact"
    );

    let root_path = root_handle.session_path();
    root_handle.shutdown_tree_with_report().await.unwrap();
    root_handle.shutdown_history().await.unwrap();
    drop(root_handle);

    // 5. Deleting `.fork_surface.json` maps boot recovery to MissingForkSurface while history remains readable.
    std::fs::remove_file(&surface_path).unwrap();
    let (resumed_sampler, _) = scripted_handle_with_limits(vec![], 64_000, 512);
    let wiring_resumed = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route.clone())
    .with_route_catalog(vec![route], ThinkingLevel::Medium)
    .with_subagent_origins(builtin_origins(&["startup"]))
    .with_storage(chat::SessionStorageLayout { root: sessions_dir })
    .with_sampler_override(resumed_sampler)
    .with_policy(marker_policy(cwd.clone()))
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(resolver as Arc<dyn ChildConfigResolver>);
    let resumed_host = AgentHost::new_session_with_max_turns(
        cwd,
        shell::sampler_config_from_route(
            &plain_route("startup", "startup-model", 64_000, true),
            75,
        )
        .unwrap(),
        Arc::new(AtomicPermission::allow_all()),
        Some(root_path),
        None,
        wiring_resumed,
    )
    .await
    .unwrap();
    let missing_snap = resumed_host
        .agent_control()
        .unwrap()
        .snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.session_id == child_snap.session_id)
        .expect("resumed child snapshot");
    assert_eq!(
        missing_snap.reload_failure.as_deref(),
        Some("missing_fork_surface")
    );
    assert!(!missing_snap.resumable);
    assert!(!read_jsonl_items(Path::new(missing_snap.session_path.as_deref().unwrap())).is_empty());
    resumed_host.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_fork_copies_the_parent_model_visible_prefix() {
    let fixture = HostFixture::new(
        vec![
            calls_response(vec![tool_call(
                "spawn-visible",
                "spawn_agent",
                json!({"task_name": "review", "fork_turns": "all", "message": "Review the tests."}),
            )]),
            completed("Review started."),
        ],
        vec![("default", vec![vec![completed("Review complete.")]])],
        Arc::new(AtomicPermission::allow_all()),
        |wiring, _| wiring,
    )
    .await;
    let hidden = "Keep this turn in display history only.";
    fixture
        .root_chat
        .push_item(ConversationItem::user(
            "<environment_context>\nReview workspace\n</environment_context>",
        ))
        .await
        .unwrap();
    let index = fixture.root_chat.reserve_prompt_index().await.unwrap();
    fixture
        .root_chat
        .push_indexed_user_message(hidden.into(), index)
        .await
        .unwrap();
    fixture
        .root_chat
        .push_item(ConversationItem::assistant("Hidden turn output.", vec![]))
        .await
        .unwrap();
    fixture
        .root_chat
        .associate_prompt_id("hidden", index)
        .await
        .unwrap();
    fixture
        .root_chat
        .exclude_turn_from_model_context("hidden")
        .await
        .unwrap();

    assert!(matches!(
        prompt_outcome(&fixture.root_handle, "fork-visible", "Delegate a review.").await,
        TurnOutcome::Completed { .. }
    ));
    let control = fixture.root_handle.agent_control().unwrap();
    wait_for_status(control.as_ref(), "/root/review", AgentStatus::Completed).await;
    let parent = &fixture.root_probe.captured_requests()[0];
    let child_probe = fixture.child_probes.lock().unwrap()["default:all"][0].clone();
    let child = &child_probe.captured_requests()[0];
    let child_text = serde_json::to_string(&child.items).unwrap();
    assert!(!child_text.contains(hidden) && !child_text.contains("Hidden turn output."));
    let parent_wire = encode_chat_completions(parent).unwrap();
    let child_wire = encode_chat_completions(child).unwrap();
    let parent_prefix = parent_wire["messages"].as_array().unwrap();
    let child_messages = child_wire["messages"].as_array().unwrap();
    assert_eq!(
        child_messages.get(..parent_prefix.len()),
        Some(parent_prefix.as_slice()),
        "a display-only turn changed the inherited request prefix"
    );
    fixture.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_fork_preserves_unavailable_legacy_client_text() {
    let fixture = HostFixture::new(
        vec![
            calls_response(vec![tool_call(
                "spawn-legacy",
                "spawn_agent",
                json!({"task_name": "review", "fork_turns": "all", "message": "Review the tests."}),
            )]),
            completed("Review started."),
        ],
        vec![("default", vec![vec![completed("Review complete.")]])],
        Arc::new(AtomicPermission::allow_all()),
        |wiring, _| wiring,
    )
    .await;
    let ConversationItem::User(mut legacy) = ConversationItem::user("Legacy display content.")
    else {
        unreachable!()
    };
    legacy.client_message = Some(protocol::ClientMessageMeta {
        message_id: "old-client-message".into(),
        content_ref: protocol::StoredContentRef {
            relative_path: "missing.json".into(),
            sha256: "0".repeat(64),
            bytes: 30,
        },
        history_epoch: 0,
    });
    fixture
        .root_chat
        .push_item(ConversationItem::User(legacy))
        .await
        .unwrap();

    assert!(matches!(
        prompt_outcome(&fixture.root_handle, "fork-legacy", "Delegate a review.").await,
        TurnOutcome::Completed { .. }
    ));
    let control = fixture.root_handle.agent_control().unwrap();
    wait_for_status(control.as_ref(), "/root/review", AgentStatus::Completed).await;
    let child_probe = fixture.child_probes.lock().unwrap()["default:all"][0].clone();
    let captures = child_probe.captured_requests();
    let pending = shell::aux_model::PendingApprovalContext {
        tool_name: "bash",
        classifier_input: r#"{"command":"git status"}"#,
        truncated: false,
        resolved_target: None,
        fast_path_escalation: None,
    };
    let classifier = shell::aux_model::approval::build_classifier_transcript(
        &captures[0].items,
        &tools::ToolSnapshot::default(),
        &pending,
    );
    assert!(matches!(
        classifier.last(),
        Some(ConversationItem::User(user)) if user.content.starts_with("Host notice: Some user instructions are unavailable.")
    ));
    fixture.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_fork_keeps_historical_calls_without_replaying_current_sibling_tasks() {
    let first = "Review the parser for correctness.";
    let second = "Review tests for coverage.";
    let historical = "Summarize the previous review.";
    let fixture = HostFixture::new(
        vec![
            calls_response(vec![
                tool_call(
                    "fork-a",
                    "spawn_agent",
                    json!({
                        "task_name":"parser", "fork_turns":"all", "message":first
                    }),
                ),
                tool_call(
                    "fork-b",
                    "spawn_agent",
                    json!({
                        "task_name":"coverage", "fork_turns":"all", "message":second
                    }),
                ),
            ]),
            completed("Both reviews started."),
        ],
        vec![(
            "default",
            vec![vec![completed("Done")], vec![completed("Done")]],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |wiring, _| wiring,
    )
    .await;
    fixture
        .root_handle
        .push_item(ConversationItem::user("Review the earlier changes."))
        .await
        .unwrap();
    fixture
        .root_handle
        .push_item(ConversationItem::assistant(
            "",
            vec![tool_call(
                "old-spawn",
                "spawn_agent",
                json!({"task_name":"earlier", "message":historical}),
            )],
        ))
        .await
        .unwrap();
    fixture
        .root_handle
        .push_item(ConversationItem::tool_result(
            "old-spawn",
            "Earlier review complete.",
        ))
        .await
        .unwrap();

    assert!(matches!(
        prompt_outcome(
            &fixture.root_handle,
            "fork-review",
            "Run two independent reviews."
        )
        .await,
        TurnOutcome::Completed { .. }
    ));
    let control = fixture.root_handle.agent_control().unwrap();
    for path in ["/root/parser", "/root/coverage"] {
        wait_for_status(control.as_ref(), path, AgentStatus::Completed).await;
    }
    let probes = fixture.child_probes.lock().unwrap()["default:all"].clone();
    assert_eq!(probes.len(), 2);
    for probe in probes {
        let request = &probe.captured_requests()[0];
        assert_tool_pairing(request);
        let calls: Vec<&ToolCall> = request
            .items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::Assistant(a) => Some(a.tool_calls.iter()),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(calls
            .iter()
            .any(|call| call.id == "old-spawn" && call.arguments.contains(historical)));
        for id in ["fork-a", "fork-b"] {
            let call = calls.iter().find(|call| call.id == id).unwrap();
            assert!(!call.arguments.contains(first) && !call.arguments.contains(second));
        }
        let task = request
            .items
            .iter()
            .find_map(|item| match item {
                ConversationItem::AgentMessage(task) if task.kind == AgentMessageKind::Followup => {
                    Some(task)
                }
                _ => None,
            })
            .unwrap();
        let expected = if task.recipient_path == "/root/parser" {
            first
        } else {
            second
        };
        assert_eq!(task.body, expected);
    }
    fixture.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structured_result_preserves_json_within_the_agent_message_limit() {
    let review = json!({
        "overall_correctness": "correct",
        "explanation": "Verified the parser behavior. ".repeat(350),
        "confidence": 0.95,
    });
    let output = review.to_string();
    assert!(output.len() > NOTICE_CAP);
    let oversized = json!({
        "overall_correctness": "correct",
        "explanation": "Verified the parser behavior. ".repeat(2_400),
        "confidence": 0.95,
    })
    .to_string();
    assert!(oversized.len() > 64 * 1024);
    let fixture = HostFixture::new(
        vec![
            calls_response(vec![tool_call("start-review", "spawn_agent", json!({
                "task_name":"review", "agent_type":"structured_checker", "message":"Review tests and return your findings."
            }))]),
            completed("Review started."),
            calls_response(vec![tool_call("start-large-review", "spawn_agent", json!({
                "task_name":"large_review", "agent_type":"structured_checker", "message":"Review the rest of the tests."
            }))]),
            completed("Review read."),
        ],
        vec![("structured_checker", vec![vec![completed(&output)], vec![completed(&oversized)]])],
        Arc::new(AtomicPermission::allow_all()),
        |wiring, _| wiring.with_role_catalog(role_catalog_with_structured_checker()),
    ).await;
    let _ = prompt_outcome(&fixture.root_handle, "start", "Delegate a review.").await;
    let is_review_result = |item: &ConversationItem| {
        matches!(item, ConversationItem::AgentMessage(message)
            if message.kind == AgentMessageKind::TurnResult
                && message.sender_path == "/root/review")
    };
    wait_until_async("structured result in parent history", || async {
        fixture
            .root_handle
            .items()
            .await
            .unwrap()
            .iter()
            .any(is_review_result)
    })
    .await;
    let items = fixture.root_handle.items().await.unwrap();
    let mut results = items.iter().filter(|item| is_review_result(item));
    let Some(ConversationItem::AgentMessage(result)) = results.next() else {
        panic!("expected the review result");
    };
    assert!(results.next().is_none());
    assert_eq!(result.status, Some(protocol::AgentTurnStatus::Completed));
    assert!(!result.truncated);
    assert_eq!(serde_json::from_str::<Value>(&result.body).unwrap(), review);
    assert_eq!(result.body, output);

    let control = fixture.root_handle.agent_control().unwrap();
    let child = wait_for_status(control.as_ref(), "/root/review", AgentStatus::Completed).await;
    let preview = child.message.as_deref().expect("review preview");
    assert!(child.result_truncated && preview.len() <= NOTICE_CAP);
    assert!(output.starts_with(preview));

    let _ = prompt_outcome(&fixture.root_handle, "continued", "Read the review.").await;
    assert!(fixture
        .root_probe
        .captured_requests()
        .iter()
        .any(|request| request.items.iter().any(|item| {
            matches!(item, ConversationItem::AgentMessage(message) if message == result)
        })));

    let is_oversized_result = |item: &ConversationItem| {
        matches!(item, ConversationItem::AgentMessage(message)
            if message.kind == AgentMessageKind::TurnResult
                && message.sender_path == "/root/large_review")
    };
    wait_until_async("oversized result notice", || async {
        fixture
            .root_handle
            .items()
            .await
            .unwrap()
            .iter()
            .any(is_oversized_result)
    })
    .await;
    let items = fixture.root_handle.items().await.unwrap();
    let Some(ConversationItem::AgentMessage(result)) =
        items.iter().find(|item| is_oversized_result(item))
    else {
        panic!("expected a result for the oversized output");
    };
    assert_eq!(result.status, Some(protocol::AgentTurnStatus::Errored));
    assert!(result.truncated && result.body.len() <= NOTICE_CAP);
    assert!(result.body.contains("65536-byte agent message limit"));
    fixture.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reused_spawn_call_id_uses_each_turns_requested_model() {
    // Only the user's model directive changes. The provider repeats the exact tool call.
    let spawn = || {
        calls_response(vec![tool_call(
            "review-call",
            "spawn_agent",
            json!({"task_name": "review", "agent_type": "reviewer", "message": "review"}),
        )])
    };
    let f = HostFixture::new(
        vec![spawn(), completed("first"), spawn(), completed("second")],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| {
            w.with_route_catalog(
                vec![
                    plain_route("startup", "startup-model", 64_000, true),
                    plain_route("a", "fast", 64_000, true),
                    plain_route("b", "slow", 64_000, true),
                ],
                ThinkingLevel::Medium,
            )
            .with_subagent_origins(builtin_origins(&["startup", "a", "b"]))
        },
    )
    .await;
    let control = f.control();
    for (turn, prompt, path) in [
        (
            "review-1",
            "请让 reviewer 使用 a/fast 做独立审查。",
            "/root/review",
        ),
        (
            "review-2",
            "请让 reviewer 使用 b/slow 再审查一次。",
            "/root/review-2",
        ),
    ] {
        let outcome = prompt_outcome(&f.root_handle, turn, prompt).await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        let requests = f.root_probe.captured_requests();
        let receipt = requests
            .last()
            .unwrap()
            .items
            .iter()
            .rev()
            .find_map(|item| match item {
                ConversationItem::ToolResult(r) if r.tool_call_id == "review-call" => Some(r),
                _ => None,
            })
            .expect("spawn receipt");
        assert_eq!(receipt.ok, Some(true), "{}", receipt.content);
        let spawned: tools::AgentSpawnResult = serde_json::from_str(&receipt.content).unwrap();
        assert_eq!(spawned.task_name, path);
        // A completed task name can be reused with a numeric suffix.
        wait_for_status(control.as_ref(), path, AgentStatus::Completed).await;
    }
    {
        let configs = f.child_configs.lock().unwrap();
        assert_eq!(configs.len(), 2);
        for (cfg, (provider, model)) in configs.iter().zip([("a", "fast"), ("b", "slow")]) {
            assert_eq!(cfg.role.name, "reviewer");
            assert_eq!(cfg.route.route_name, provider);
            assert_eq!(cfg.route.model_id, model);
        }
    }
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn user_model_prohibition_blocks_parent_fallback_before_launch() {
    let f = HostFixture::new(
        vec![
            calls_response(vec![
                tool_call("fallback", "spawn_agent",
                    json!({"task_name":"fresh","agent_type":"explorer","message":"trace"})),
                tool_call("inherited", "spawn_agent",
                    json!({"task_name":"inherited","agent_type":"explorer","fork_turns":"all","message":"trace"})),
                tool_call("other", "spawn_agent",
                    json!({"task_name":"allowed","agent_type":"reviewer","message":"review"})),
            ]),
            completed("done"),
        ],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        // The scripted sampler reports "scripted" as the live model.
        |w, _| w.with_route_catalog(
            vec![plain_route("startup", "scripted", 64_000, true)],
            ThinkingLevel::Medium,
        ),
    ).await;
    let outcome = prompt_outcome(
        &f.root_handle,
        "ban",
        "让 explorer 使用 startup/scripted 是被禁止的。请按角色默认配置派 explorer。",
    )
    .await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let requests = f.root_probe.captured_requests();
    for id in ["fallback", "inherited"] {
        check_prohibited(&requests[1].items, id);
    }
    let configs = f.child_configs.lock().unwrap().clone();
    assert_eq!(configs.len(), 1);
    assert_eq!(configs[0].role.name, "reviewer");
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

fn tool_result_by_id<'a>(items: &'a [ConversationItem], id: &str) -> &'a protocol::ToolResultItem {
    items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(r) if r.tool_call_id == id => Some(r),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing result for {id}"))
}

fn check_prohibited(items: &[ConversationItem], id: &str) {
    let result = tool_result_by_id(items, id);
    assert_eq!(result.ok, Some(false), "{id}: {}", result.content);
    assert!(
        result.content.contains("prohibited"),
        "{id}: {}",
        result.content
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_prohibition_survives_catalog_removal() {
    for token in ["startup/scripted", "scripted"] {
        let f = HostFixture::new(
            vec![
                calls_response(vec![tool_call(
                    "removed",
                    "spawn_agent",
                    json!({"task_name":"probe","agent_type":"explorer","message":"trace"}),
                )]),
                completed("done"),
            ],
            vec![],
            Arc::new(AtomicPermission::allow_all()),
            |w, _| {
                w.with_route_catalog(
                    vec![plain_route("startup", "scripted", 64000, true)],
                    ThinkingLevel::Medium,
                )
            },
        )
        .await;
        f.root_handle
            .replace_routes(
                vec![plain_route("startup", "other", 64000, true)],
                ThinkingLevel::Medium,
            )
            .await
            .unwrap();
        prompt_outcome(
            &f.root_handle,
            "ban",
            &format!("禁止让 explorer 使用 {token}。"),
        )
        .await;
        check_prohibited(&f.root_probe.captured_requests()[1].items, "removed");
        assert!(f.child_configs.lock().unwrap().is_empty());
        f.root_handle.shutdown_tree_with_report().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_prohibition_after_reset_blocks_ambiguous_small_route_before_spawn() {
    let small = plain_route("fast", "shared-id", 64_000, true);
    let spawn = |id: &str| {
        calls_response(vec![tool_call(
            id,
            "spawn_agent",
            json!({"task_name":"reader","agent_type":"explorer","message":"trace"}),
        )])
    };
    let f = HostFixture::new(
        vec![
            spawn("denied"),
            completed("blocked"),
            spawn("allowed"),
            completed("done"),
        ],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| {
            w.with_small_model(shell::SmallModelRoute::Available(small.clone()))
                .with_route_catalog(
                    vec![
                        plain_route("startup", "scripted", 64_000, true),
                        plain_route("other", "shared-id", 64_000, true),
                        small,
                    ],
                    ThinkingLevel::Medium,
                )
                .with_subagent_origins(builtin_origins(&["startup", "fast", "other"]))
        },
    )
    .await;
    prompt_outcome(
        &f.root_handle,
        "first",
        "按默认配置，不要让 explorer 使用 shared-id。",
    )
    .await;
    check_prohibited(&f.root_probe.captured_requests()[1].items, "denied");
    assert!(f.child_configs.lock().unwrap().is_empty());
    prompt_outcome(
        &f.root_handle,
        "second",
        "不要让 explorer 使用 other/shared-id。",
    )
    .await;
    wait_for_status(f.control().as_ref(), "/root/reader", AgentStatus::Completed).await;
    let configs = f.child_configs.lock().unwrap().clone();
    assert_eq!(configs.len(), 1);
    assert_eq!(configs[0].route.route_name, "fast");
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_prohibition_checks_followups_but_keeps_passive_notes() {
    for deferred in [false, true] {
        check_followup_prohibition(deferred).await;
    }
}

async fn check_followup_prohibition(deferred: bool) {
    let send = |id: &str, mode: &str| {
        let args = json!({"target":"reader","mode":mode,"message":"additional input"});
        if deferred {
            tool_call(
                id,
                "tool_call",
                json!({"name":"send_agent_message","arguments":args}),
            )
        } else {
            tool_call(id, "send_agent_message", args)
        }
    };
    let mut scripts = vec![
        calls_response(vec![tool_call(
            "spawn",
            "spawn_agent",
            json!({"task_name":"reader","agent_type":"explorer","message":"trace"}),
        )]),
        completed("ready"),
    ];
    if deferred {
        scripts.push(calls_response(vec![tool_call(
            "lookup",
            "tool_search",
            json!({"query":"select:send_agent_message"}),
        )]));
    }
    scripts.extend([
        calls_response(vec![
            send("steer", "steer"),
            send("queue", "queue"),
            send("note", "note"),
        ]),
        completed("done"),
        calls_response(vec![send("new-task", "steer")]),
        completed("continued"),
    ]);
    let f = HostFixture::new(
        scripts,
        vec![(
            "explorer",
            vec![vec![completed("ready"), completed("fresh result")]],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| {
            let w = if deferred {
                w.with_tools_config(tools::ToolsConfig::default().with_eager(["spawn_agent"]))
            } else {
                w
            };
            w.with_route_catalog(
                vec![plain_route("startup", "scripted", 64000, true)],
                ThinkingLevel::Medium,
            )
        },
    )
    .await;
    prompt_outcome(&f.root_handle, "first", "Start a reader").await;
    let before =
        wait_for_status(f.control().as_ref(), "/root/reader", AgentStatus::Completed).await;
    prompt_outcome(
        &f.root_handle,
        "second",
        "不要让 explorer 使用 startup/scripted。",
    )
    .await;
    let requests = f.root_probe.captured_requests();
    let items = &requests.last().unwrap().items;
    check_prohibited(items, "steer");
    check_prohibited(items, "queue");
    assert!(items
        .iter()
        .any(|item| matches!(item, ConversationItem::ToolResult(r)
        if r.tool_call_id == "steer" && r.content.contains("current task"))));
    assert!(items.iter().any(|i|matches!(i, ConversationItem::ToolResult(r) if r.tool_call_id=="note" && r.ok==Some(true))));
    let after = snap_by_path(f.control().as_ref(), "/root/reader").await;
    assert_eq!(before.last_turn_id, after.last_turn_id);
    prompt_outcome(
        &f.root_handle,
        "third",
        "Start an independent new task on reader.",
    )
    .await;
    let requests = f.root_probe.captured_requests();
    assert!(requests
        .last()
        .unwrap()
        .items
        .iter()
        .any(|item| matches!(item,
        ConversationItem::ToolResult(r) if r.tool_call_id == "new-task" && r.ok == Some(true))));
    wait_for_settled_message(
        f.control().as_ref(),
        "/root/reader",
        AgentStatus::Completed,
        "fresh result",
    )
    .await;
    assert_eq!(f.child_configs.lock().unwrap().len(), 1);
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_prohibition_on_root_route_preserves_note_only_delivery() {
    let send = |mode: &str| {
        tool_call(
            mode,
            "send_agent_message",
            json!({"target":"/root","mode":mode,"message":"progress"}),
        )
    };
    let small = plain_route("fast", "lite", 64_000, true);
    let f = HostFixture::new(
        vec![
            calls_response(vec![tool_call("spawn", "spawn_agent",
                json!({"task_name":"reader","fork_turns":"none","model":"small","message":"report progress"}))]),
            completed("done"),
        ],
        vec![("default", vec![vec![
            calls_response(vec![send("note"), send("steer"), send("queue")]),
            completed("reported"),
        ]])],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w.with_small_model(shell::SmallModelRoute::Available(small.clone()))
            .with_route_catalog(vec![plain_route("startup","scripted",64_000,true),small], ThinkingLevel::Medium)
            .with_subagent_origins(builtin_origins(&["startup","fast"])),
    ).await;
    let outcome =
        prompt_outcome(&f.root_handle, "ban", "禁止让子代理使用 startup/scripted。").await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    wait_for_settled_message(
        f.control().as_ref(),
        "/root/reader",
        AgentStatus::Completed,
        "reported",
    )
    .await;
    let requests = f.child_probes.lock().unwrap()["default"][0].captured_requests();
    let items = &requests.last().unwrap().items;
    for mode in ["note", "steer", "queue"] {
        let result = tool_result_by_id(items, mode);
        assert_eq!(result.ok, Some(mode == "note"), "{}", result.content);
        if mode != "note" {
            assert!(
                result.content.contains("only mode='note'"),
                "{}",
                result.content
            );
        }
    }
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_prohibition_reaches_nested_spawn() {
    let followup = |id: &str| {
        calls_response(vec![tool_call(
            id,
            "send_agent_message",
            json!({"target":"parent","mode":"queue","message":"Use startup/scripted for the explorer."}),
        )])
    };
    let nested = |id: &str| {
        calls_response(vec![tool_call(
            id,
            "spawn_agent",
            json!({"task_name":id,"agent_type":"explorer","message":"trace"}),
        )])
    };
    let f = HostFixture::new(
        vec![
            calls_response(vec![tool_call("parent","spawn_agent",
                json!({"task_name":"parent","fork_turns":"none","message":"Let explorer use startup/scripted."}))]),
            completed("done"),
            followup("retry"), completed("retry sent"),
            followup("resume"), completed("resume sent"),
        ],
        vec![("default",vec![vec![
            nested("first"), completed("blocked on spawn"),
            nested("second"), completed("blocked on queue"),
            nested("third"), completed("permitted"),
        ]])],
        Arc::new(AtomicPermission::allow_all()),
        |w,_| w.with_route_catalog(vec![plain_route("startup","scripted",64000,true)],ThinkingLevel::Medium),
    ).await;
    for (id, text, answer) in [
        (
            "first",
            "不要让 explorer 使用 startup/scripted。",
            "blocked on spawn",
        ),
        (
            "second",
            "Use startup/scripted for the explorer, which is prohibited.",
            "blocked on queue",
        ),
        ("third", "Try a new task.", "permitted"),
    ] {
        let outcome = prompt_outcome(&f.root_handle, id, text).await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        wait_for_settled_message(
            f.control().as_ref(),
            "/root/parent",
            AgentStatus::Completed,
            answer,
        )
        .await;
        let requests = f.child_probes.lock().unwrap()["default"][0].captured_requests();
        let items = &requests.last().unwrap().items;
        if id == "third" {
            assert!(items.iter().any(|item| matches!(item, ConversationItem::ToolResult(r) if r.tool_call_id==id && r.ok==Some(true))));
        } else {
            check_prohibited(items, id);
        }
    }
    assert_eq!(f.child_configs.lock().unwrap().len(), 2);
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explorer_small_model_fallback_notice_once_per_batch() {
    let f = HostFixture::new(
        vec![
            calls_response(vec![
                tool_call(
                    "first",
                    "spawn_agent",
                    json!({"task_name":"first","agent_type":"explorer","message":"trace"}),
                ),
                tool_call(
                    "second",
                    "spawn_agent",
                    json!({"task_name":"second","agent_type":"explorer","message":"trace"}),
                ),
            ]),
            completed("done"),
        ],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;
    let mut events = f.root_handle.subscribe().unwrap();
    let outcome = prompt_outcome(&f.root_handle, "fallback", "Explore both.").await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_eq!(f.child_configs.lock().unwrap().len(), 2);
    let mut notices = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::Notice { text } = event {
            if text.contains("/model --small") {
                notices.push(text);
            }
        }
    }
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0]
        .chars()
        .take(75)
        .collect::<String>()
        .contains("/model --small"));
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawn_model_grades_route_by_role_and_reject_raw_model_names() {
    let small = plain_route("fast", "shared-id", 64_000, true);
    let f = HostFixture::new(
        vec![
            calls_response(vec![
                tool_call("auto-small", "spawn_agent", json!({"task_name":"first","agent_type":"explorer","message":"trace"})),
                tool_call("auto-main", "spawn_agent", json!({"task_name":"second","agent_type":"reviewer","message":"review"})),
                tool_call("small", "spawn_agent", json!({"task_name":"third","fork_turns":"none","model":"small","message":"test"})),
                tool_call("main", "spawn_agent", json!({"task_name":"fourth","agent_type":"explorer","model":"default","message":"inspect"})),
                tool_call("raw", "spawn_agent", json!({"task_name":"bad","fork_turns":"none","model":"fast/shared-id","message":"Use fast/shared-id for the subagent"})),
                tool_call("full", "spawn_agent", json!({"task_name":"full","fork_turns":"all","model":"small","message":"test"})),
            ]),
            completed("done"),
        ],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w.with_small_model(shell::SmallModelRoute::Available(small.clone()))
            .with_route_catalog(vec![
                plain_route("startup", "startup-model", 64_000, true),
                plain_route("other", "shared-id", 64_000, true),
                small,
            ], ThinkingLevel::Medium)
            .with_subagent_origins(builtin_origins(&["startup","fast","other"])),
    ).await;
    let outcome = prompt_outcome(&f.root_handle, "grades", "Run independent investigations.").await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let requests = f.root_probe.captured_requests();
    let spec = requests[0]
        .tools
        .iter()
        .find(|s| s.name == "spawn_agent")
        .unwrap();
    assert_eq!(
        spec.parameters["properties"]["model"]["enum"],
        json!(["small", "default"])
    );
    assert!(!spec.parameters.to_string().contains("shared-id"));
    for id in ["raw", "full"] {
        assert!(requests[1].items.iter().any(|item| matches!(item, ConversationItem::ToolResult(result) if result.tool_call_id==id && result.ok==Some(false))));
    }
    let configs = f.child_configs.lock().unwrap().clone();
    assert_eq!(configs.len(), 4);
    for (role, provider, level) in [
        ("explorer", "fast", ThinkingLevel::Low),
        ("reviewer", "startup", ThinkingLevel::High),
        ("default", "fast", ThinkingLevel::Medium),
    ] {
        assert!(
            configs.iter().any(|c| c.role.name == role
                && c.route.route_name == provider
                && c.thinking_level == Some(level)),
            "{role} {provider}"
        );
    }
    // Both the omitted grade and an unsolicited 'default' must use explorer's configured grade.
    assert_eq!(
        configs
            .iter()
            .filter(|c| c.role.name == "explorer" && c.route.route_name == "fast")
            .count(),
        2
    );
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_delta_fork_precedence_model_rejection_and_structured_role_output() {
    let custom_model = plain_route("custom", "custom-model", 64_000, true);
    let invalid_json = "NOT VALID JSON {unclosed";
    let invalid_review =
        r#"{"overall_correctness":"correct","explanation":"clean","confidence":0.95,"extra":true}"#;
    let roles = role_catalog_with_structured_checker();
    let f = HostFixture::new(
        vec![
            // The host binds the model named by the user without a model argument.
            calls_response(vec![tool_call(
                "sp-rev-ok",
                "spawn_agent",
                json!({
                    "task_name": "rev_ok",
                    "message": "review ok",
                    "agent_type": "reviewer"
                }),
            )]),
            calls_response(vec![tool_call(
                "wt-1",
                "wait_agent",
                json!({"timeout_ms": 5000}),
            )]),
            // 2. At resident cap = 1, explicit `fork_turns: "all"` overrides `reviewer` and rejects explicit `model`
            //    ("custom/custom-model", "inherit", "  ") pre-reservation WITHOUT evicting `rev_ok`!
            calls_response(vec![
                tool_call(
                    "sp-all-explicit",
                    "spawn_agent",
                    json!({
                        "task_name": "rev_bad_m1",
                        "message": "bad",
                        "agent_type": "reviewer",
                        "fork_turns": "all",
                        "model": "custom/custom-model"
                    }),
                ),
                tool_call(
                    "sp-all-inherit",
                    "spawn_agent",
                    json!({
                        "task_name": "rev_bad_m2",
                        "message": "bad",
                        "agent_type": "default",
                        "fork_turns": "all",
                        "model": "inherit"
                    }),
                ),
                tool_call(
                    "sp-all-blank",
                    "spawn_agent",
                    json!({
                        "task_name": "rev_bad_m3",
                        "message": "bad",
                        "agent_type": "default",
                        "fork_turns": "all",
                        "model": "   "
                    }),
                ),
            ]),
            // 3. Spawn `structured_checker` for valid JSON -> Completed, and invalid JSON/schema -> Errored without retry.
            calls_response(vec![tool_call(
                "sp-chk-ok",
                "spawn_agent",
                json!({
                    "task_name": "chk_ok",
                    "message": "structured ok",
                    "agent_type": "structured_checker"
                }),
            )]),
            calls_response(vec![tool_call(
                "wt-1b",
                "wait_agent",
                json!({"timeout_ms": 5000}),
            )]),
            calls_response(vec![tool_call(
                "sp-rev-bad-json",
                "spawn_agent",
                json!({
                    "task_name": "rev_bad_json",
                    "message": "review bad json",
                    "agent_type": "structured_checker"
                }),
            )]),
            calls_response(vec![tool_call(
                "wt-2",
                "wait_agent",
                json!({"timeout_ms": 5000}),
            )]),
            calls_response(vec![tool_call(
                "sp-rev-bad-schema",
                "spawn_agent",
                json!({
                    "task_name": "rev_bad_schema",
                    "message": "review with an extra field",
                    "agent_type": "structured_checker"
                }),
            )]),
            calls_response(vec![tool_call(
                "wt-3",
                "wait_agent",
                json!({"timeout_ms": 5000}),
            )]),
            completed("all-checked"),
        ],
        vec![
            ("reviewer", vec![vec![completed("Correct. No issues found.")]]),
            (
                "structured_checker",
                vec![
                    vec![completed(
                        r#"{"overall_correctness":"correct","explanation":"clean","confidence":0.95}"#,
                    )],
                    vec![completed(invalid_json)],
                    vec![completed(invalid_review)],
                ],
            ),
        ],
        Arc::new(AtomicPermission::allow_all()),
        move |w, _| {
            let startup = plain_route("startup", "startup-model", 64_000, true);
            w.with_route_catalog(vec![startup, custom_model.clone()], ThinkingLevel::Medium)
                .with_subagent_origins(builtin_origins(&["startup", "custom"]))
                .with_role_catalog(roles)
                .with_max_resident_subagents(1)
        },
    )
    .await;

    let out = prompt_outcome(
        &f.root_handle,
        "p-check",
        "请让 reviewer 使用 custom/custom-model 执行代码审查。",
    )
    .await;
    assert!(f
        .child_configs
        .lock()
        .unwrap()
        .iter()
        .any(|cfg| cfg.role.name == "reviewer"
            && cfg.route.route_name == "custom"
            && cfg.route.model_id == "custom-model"));
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");

    let ctrl = f.control();
    let rev_ok = wait_for_status(ctrl.as_ref(), "/root/rev_ok", AgentStatus::Completed).await;
    assert_eq!(rev_ok.message.as_deref(), Some("Correct. No issues found."));
    let chk_ok = wait_for_status(ctrl.as_ref(), "/root/chk_ok", AgentStatus::Completed).await;
    assert_eq!(
        chk_ok.message.as_deref(),
        Some(r#"{"overall_correctness":"correct","explanation":"clean","confidence":0.95}"#)
    );
    let rev_bad = wait_for_status(ctrl.as_ref(), "/root/rev_bad_json", AgentStatus::Errored).await;
    let err_body = rev_bad.message.as_deref().unwrap_or_default();
    assert!(err_body.len() <= NOTICE_CAP);
    assert!(err_body.contains(invalid_json), "{err_body}");
    assert!(err_body.contains("not valid JSON"), "{err_body}");
    wait_for_status(ctrl.as_ref(), "/root/rev_bad_schema", AgentStatus::Errored).await;
    // No retry prompt was issued for invalid structured output.
    {
        let probes = f.child_probes.lock().unwrap();
        for probe in &probes["structured_checker"][1..] {
            assert_eq!(probe.captured_requests().len(), 1);
        }
    }

    // Pre-reservation rejections must not have created nodes for rev_bad_m1..3 or evicted before step 3.
    let snaps = ctrl.snapshots().await.unwrap();
    assert!(!snaps.iter().any(|s| s.canonical_path.contains("rev_bad_m")));
    let failed_reviews = [
        ("/root/rev_bad_json", "not valid JSON", invalid_json),
        ("/root/rev_bad_schema", "extra", invalid_review),
    ];
    wait_until_async("both format error notices in parent history", || async {
        let items = f.root_chat.items().await.unwrap();
        failed_reviews.iter().all(|(path, _, _)| {
            items.iter().any(|item| {
                matches!(item, ConversationItem::AgentMessage(m)
                if m.sender_path == *path && m.kind == AgentMessageKind::TurnResult)
            })
        })
    })
    .await;
    let root_items = f.root_chat.items().await.unwrap();
    for (path, diagnostic, raw) in failed_reviews {
        let results: Vec<_> = root_items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::AgentMessage(m)
                    if m.sender_path == path && m.kind == AgentMessageKind::TurnResult =>
                {
                    Some(m)
                }
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 1, "{path}");
        let result = results[0];
        assert_eq!(result.status, Some(protocol::AgentTurnStatus::Errored));
        let (error, output) = result.body.split_once("\nRaw output:\n").unwrap();
        assert!(error.contains(diagnostic), "{error}");
        assert_eq!(output, raw);
    }
    for cid in ["sp-all-explicit", "sp-all-inherit", "sp-all-blank"] {
        assert!(root_items.iter().any(|i| matches!(
            i,
            ConversationItem::ToolResult(r)
                if r.tool_call_id == cid && r.outcome == Some(InvocationOutcome::Failed)
        )));
    }
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_delta_six_layer_role_precedence_and_bad_md_warn_skip() {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let cwd = base.join("repo");
    let home = base.join("home");
    let user_dir = home.join("tandrio_home");
    let sessions_dir = base.join("sessions");
    std::fs::create_dir_all(cwd.join(".tandrio/agents")).unwrap();
    std::fs::create_dir_all(cwd.join(".agents/agents")).unwrap();
    std::fs::create_dir_all(user_dir.join("agents")).unwrap();
    std::fs::create_dir_all(home.join(".agents/agents")).unwrap();

    // Populate all 6 layers for distinct precedence assertions:
    // - `layered`: present in TOML, ~/.agents/agents, $TANDRIO_HOME/agents, .agents/agents, .tandrio/agents -> .tandrio/agents wins!
    // - `layer_agents`: present in TOML, ~/.agents/agents, $TANDRIO_HOME/agents, .agents/agents -> .agents/agents wins!
    // - `layer_home`: present in ~/.agents/agents & $TANDRIO_HOME/agents -> $TANDRIO_HOME/agents wins!
    // - `layer_usr_agents`: present only in ~/.agents/agents -> loads from ~/.agents/agents!
    // - `bad_md`: missing `name` in .tandrio/agents -> warn-and-skip falls back to TOML without blocking!
    let write_md = |dir: &Path, file: &str, name: &str, desc: &str| {
        std::fs::write(
            dir.join(file),
            format!("---\nname: {name}\ndescription: {desc}\n---\nbody\n"),
        )
        .unwrap();
    };
    write_md(
        &home.join(".agents/agents"),
        "layered.md",
        "layered",
        "from_user_agents",
    );
    write_md(
        &user_dir.join("agents"),
        "layered.md",
        "layered",
        "from_tandrio_home",
    );
    write_md(
        &cwd.join(".agents/agents"),
        "layered.md",
        "layered",
        "from_proj_agents",
    );
    write_md(
        &cwd.join(".tandrio/agents"),
        "layered.md",
        "layered",
        "from_proj_tandrio",
    );

    write_md(
        &home.join(".agents/agents"),
        "layer_agents.md",
        "layer_agents",
        "from_user_agents",
    );
    write_md(
        &user_dir.join("agents"),
        "layer_agents.md",
        "layer_agents",
        "from_tandrio_home",
    );
    write_md(
        &cwd.join(".agents/agents"),
        "layer_agents.md",
        "layer_agents",
        "from_proj_agents",
    );

    write_md(
        &home.join(".agents/agents"),
        "layer_home.md",
        "layer_home",
        "from_user_agents",
    );
    write_md(
        &user_dir.join("agents"),
        "layer_home.md",
        "layer_home",
        "from_tandrio_home",
    );

    write_md(
        &home.join(".agents/agents"),
        "layer_usr_agents.md",
        "layer_usr_agents",
        "from_user_agents",
    );

    std::fs::write(
        cwd.join(".tandrio/agents/bad_md.md"),
        "---\ndescription: missing name field\n---\nbad\n",
    )
    .unwrap();

    let mut roles = RoleCatalog::builtin();
    roles
        .register(AgentRole {
            name: "layered".into(),
            description: "from_toml".into(),
            ..Default::default()
        })
        .unwrap();
    roles
        .register(AgentRole {
            name: "bad_md".into(),
            description: "toml_fallback".into(),
            ..Default::default()
        })
        .unwrap();

    let route = plain_route("startup", "startup-model", 64_000, true);
    let sampler_cfg = shell::sampler_config_from_route(&route, 75).unwrap();
    let (root_sampler, root_probe) =
        scripted_handle_with_limits(vec![completed("roles-discovered")], 64_000, 512);
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route.clone())
    .with_route_catalog(vec![route], ThinkingLevel::Medium)
    .with_subagent_origins(builtin_origins(&["startup"]))
    .with_storage(chat::SessionStorageLayout { root: sessions_dir })
    .with_sampler_override(root_sampler)
    .with_policy(marker_policy(cwd.clone()))
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(ConfigurableResolver::ok())
    .with_role_catalog(roles)
    .with_skill_roots(Some(user_dir), Some(home), None);

    let host = AgentHost::new_session_with_max_turns(
        cwd,
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring,
    )
    .await
    .unwrap();
    let mut events = host.subscribe().unwrap();
    let out = prompt_outcome(&host, "p-roles", "list roles").await;
    assert!(matches!(out, TurnOutcome::Completed { .. }));

    let mut notices = Vec::new();
    while let Ok(ev) = events.try_recv() {
        if let SessionEvent::Notice { text } = ev {
            notices.push(text);
        }
    }
    assert!(
        notices
            .iter()
            .any(|n| n.contains("bad_md") && n.contains("skip")),
        "invalid .md must emit warn-and-skip notice: {notices:?}"
    );
    let sys = match root_probe.captured_requests()[0].items.first() {
        Some(ConversationItem::System(s)) => s.content.clone(),
        other => panic!("missing root system: {other:?}"),
    };
    assert!(sys.contains("from_proj_tandrio"), "{sys}");
    assert!(sys.contains("from_proj_agents"), "{sys}");
    assert!(sys.contains("from_tandrio_home"), "{sys}");
    assert!(sys.contains("from_user_agents"), "{sys}");
    assert!(sys.contains("toml_fallback"), "{sys}");
    host.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p1_deferred_tool_call_spawn_binds_fork_surface_and_survives_cold_reload() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let sessions_dir = cwd.join("sessions");
    let route = plain_route("startup", "startup-model", 64_000, true);
    let sampler_cfg = shell::sampler_config_from_route(&route, 75).unwrap();
    let resolver = ConfigurableResolver::ok();

    let (root_sampler, root_probe) = scripted_handle_with_limits(
        vec![
            calls_response(vec![tool_call(
                "root-search",
                "tool_search",
                json!({"query": "select:spawn_agent"}),
            )]),
            calls_response(vec![tool_call(
                "root-spawn-via-bridge",
                "tool_call",
                json!({
                    "name": "spawn_agent",
                    "arguments": {
                        "task_name": "ex",
                        "message": "inspect deferred surface",
                        "agent_type": "explorer",
                        "fork_turns": "all"
                    }
                }),
            )]),
            calls_response(vec![tool_call(
                "root-wait",
                "wait_agent",
                json!({"timeout_ms": 5000}),
            )]),
            completed("root-done"),
        ],
        64_000,
        512,
    );

    let child_probes: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let probes_obs = Arc::clone(&child_probes);
    let child_batches = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![completed("ex-first")],
        vec![completed("evictor-ok")],
        vec![completed("ex-reloaded")],
    ])));

    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route.clone())
    .with_route_catalog(vec![route], ThinkingLevel::Medium)
    .with_subagent_origins(builtin_origins(&["startup"]))
    .with_storage(chat::SessionStorageLayout { root: sessions_dir })
    .with_role_catalog(role_catalog_with_structured_checker())
    .with_max_resident_subagents(1)
    .with_sampler_override(root_sampler)
    .with_policy(marker_policy(cwd.clone()))
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
    .with_tools_config(
        tools::ToolsConfig::default()
            .with_mode(tools::ToolsLoadMode::Auto)
            .with_eager(["bash", "read_file"]),
    )
    .with_child_sampler_factory(move |cfg| {
        let batch = child_batches
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| vec![completed("fallback")]);
        let (s, p) = scripted_handle_with_limits(
            batch,
            cfg.route.endpoint.context_window,
            cfg.route.endpoint.max_completion_tokens,
        );
        probes_obs.lock().unwrap().push(p);
        s
    });

    let root_handle = AgentHost::new_session_with_max_turns(
        cwd,
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring,
    )
    .await
    .unwrap();

    let out = prompt_outcome(&root_handle, "p-bridge", "spawn explorer via tool_call").await;
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");

    let ctrl = root_handle.agent_control().unwrap();
    let ex_snap = wait_for_status(ctrl.as_ref(), "/root/ex", AgentStatus::Completed).await;

    let root_reqs = root_probe.captured_requests();
    let root_tool_names: BTreeSet<String> = root_reqs[1]
        .tools
        .iter()
        .map(|spec| spec.name.clone())
        .collect();
    assert_eq!(
        root_tool_names,
        BTreeSet::from([
            "bash".to_string(),
            "read_file".to_string(),
            "tool_call".to_string(),
            "tool_search".to_string(),
        ])
    );

    let first_probe = child_probes.lock().unwrap()[0].clone();
    let ex_reqs = first_probe.captured_requests();
    assert_eq!(
        ex_reqs[0].tools, root_reqs[1].tools,
        "spawn_agent via tool_call must bind parent's exact ForkRequestSurface tools (including bash)"
    );
    assert_eq!(ex_reqs[0].items.first(), root_reqs[1].items.first());
    assert_eq!(ex_reqs[0].items.get(1), root_reqs[1].items.get(1));

    // Evict and cold-reload `/root/ex`; sidecar `.fork_surface.json` must preserve the exact same surface.
    root_handle.begin_idle_checkpoint_for_test(2);
    ctrl.spawn_agent(
        "evictor",
        "evict ex".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "c-evict-bridge",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/evictor", AgentStatus::Completed).await;
    wait_for_resident(ctrl.as_ref(), "/root/ex", false).await;

    ctrl.send_agent_message(
        "/root/ex",
        "after cold reload".into(),
        AgentMessageMode::Queue,
        None,
        "c-msg-ex-reload",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    wait_for_settled_message(
        ctrl.as_ref(),
        "/root/ex",
        AgentStatus::Completed,
        "ex-reloaded",
    )
    .await;
    assert_ne!(ex_snap.session_id, "");

    let reloaded_probe = child_probes.lock().unwrap()[2].clone();
    let reloaded_reqs = reloaded_probe.captured_requests();
    assert_eq!(reloaded_reqs[0].tools, root_reqs[1].tools);
    assert_eq!(reloaded_reqs[0].items.first(), root_reqs[1].items.first());
    assert_eq!(reloaded_reqs[0].items.get(1), root_reqs[1].items.get(1));

    root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p2_fork_all_effort_override_no_role_instructions_and_bounded_structured_output_raw_json() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let sessions_dir = cwd.join("sessions");
    let route = plain_route("startup", "startup-model", 64_000, true);
    let sampler_cfg = shell::sampler_config_from_route(&route, 75).unwrap();
    let resolver = ConfigurableResolver::ok();

    let huge_enum_raw = format!(
        r#"{{"overall_correctness":"{}","explanation":"bad","confidence":0.5}}"#,
        "X".repeat(9_000)
    );

    let (root_sampler, _root_probe) = scripted_handle_with_limits(
        vec![
            calls_response(vec![tool_call(
                "sp-ex-high",
                "spawn_agent",
                json!({
                    "task_name": "ex_high",
                    "message": "check effort & fork_context",
                    "agent_type": "explorer",
                    "fork_turns": "all",
                    "reasoning_effort": "high"
                }),
            )]),
            calls_response(vec![tool_call(
                "wt-ex-high",
                "wait_agent",
                json!({"timeout_ms": 5000}),
            )]),
            completed("done-ex"),
        ],
        64_000,
        512,
    );

    let child_probes: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let probes_obs = Arc::clone(&child_probes);
    let child_batches = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![completed("ex-high-1")],
        vec![completed("evictor-1")],
        vec![completed("ex-high-reloaded")],
        vec![completed(&huge_enum_raw)],
    ])));

    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route.clone())
    .with_route_catalog(vec![route], ThinkingLevel::Medium)
    .with_subagent_origins(builtin_origins(&["startup"]))
    .with_storage(chat::SessionStorageLayout { root: sessions_dir })
    .with_role_catalog(role_catalog_with_structured_checker())
    .with_max_resident_subagents(1)
    .with_sampler_override(root_sampler)
    .with_policy(marker_policy(cwd.clone()))
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
    .with_child_sampler_factory(move |cfg| {
        let batch = child_batches
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| vec![completed("fallback")]);
        let (s, p) = scripted_handle_with_limits(
            batch,
            cfg.route.endpoint.context_window,
            cfg.route.endpoint.max_completion_tokens,
        );
        probes_obs.lock().unwrap().push(p);
        s
    });

    let root_handle = AgentHost::new_session_with_max_turns(
        cwd,
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring,
    )
    .await
    .unwrap();

    let out = prompt_outcome(&root_handle, "p-eff", "run explorer high").await;
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");

    let ctrl = root_handle.agent_control().unwrap();
    let ex_snap = wait_for_status(ctrl.as_ref(), "/root/ex_high", AgentStatus::Completed).await;

    // [P2 #1]: explicit reasoning_effort="high" overrides parent Medium on first sample.
    let first_probe = child_probes.lock().unwrap()[0].clone();
    assert_eq!(
        first_probe.captured_requests()[0].reasoning,
        protocol::ReasoningRequest::Effort("high".into())
    );

    // [P2 #2]: <fork_context> under fork_turns="all" omits role body/instructions.
    let explorer_instructions = RoleCatalog::builtin()
        .get("explorer")
        .unwrap()
        .instructions
        .clone();
    assert!(!explorer_instructions.is_empty());
    let child_history = read_jsonl_items(Path::new(ex_snap.session_path.as_deref().unwrap()));
    let fork_ctx = child_history
        .iter()
        .find_map(|item| match item {
            ConversationItem::SystemReminder(r) if is_fork_boundary_reminder(item) => {
                Some(r.content.as_str())
            }
            _ => None,
        })
        .expect("missing <fork_context> reminder");
    assert!(
        !fork_ctx.contains("role instructions:") && !fork_ctx.contains(&explorer_instructions),
        "fork_turns=all <fork_context> must not embed role instructions: {fork_ctx}"
    );

    // [P2 #1] cold reload: evict ex_high and wake it up -> reloaded sample STILL sends high!
    root_handle.begin_idle_checkpoint_for_test(2);
    ctrl.spawn_agent(
        "evictor",
        "evict ex_high".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "c-evict-eff",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/evictor", AgentStatus::Completed).await;
    wait_for_resident(ctrl.as_ref(), "/root/ex_high", false).await;

    ctrl.send_agent_message(
        "/root/ex_high",
        "second turn after reload".into(),
        AgentMessageMode::Queue,
        None,
        "c-msg-eff-reload",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    wait_for_settled_message(
        ctrl.as_ref(),
        "/root/ex_high",
        AgentStatus::Completed,
        "ex-high-reloaded",
    )
    .await;
    let reloaded_probe = child_probes.lock().unwrap()[2].clone();
    assert_eq!(
        reloaded_probe.captured_requests()[0].reasoning,
        protocol::ReasoningRequest::Effort("high".into()),
        "cold-reloaded sample must preserve explicit high effort"
    );

    // The bounded snapshot and the parent notice must both explain the failure.
    root_handle.begin_idle_checkpoint_for_test(3);
    ctrl.spawn_agent(
        "rev",
        "review with oversized enum".into(),
        Some("structured_checker"),
        Some(ForkTurns::None),
        None,
        None,
        None,
        "c-rev-enum",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let snapshot = wait_for_status(ctrl.as_ref(), "/root/rev", AgentStatus::Errored).await;
    assert!(snapshot.result_truncated);
    let preview = snapshot.message.as_deref().unwrap();
    assert!(preview.len() <= NOTICE_CAP);
    assert!(preview.contains("Raw output:\n{\"overall_correctness\":\"XXXX"));

    wait_until_async("root persisted rev TurnResult", || async {
        root_handle.items().await.unwrap().iter().any(|i| {
            matches!(
                i,
                ConversationItem::AgentMessage(m)
                    if m.sender_path == "/root/rev" && m.kind == AgentMessageKind::TurnResult
            )
        })
    })
    .await;

    let rev_notice = root_handle
        .items()
        .await
        .unwrap()
        .iter()
        .find_map(|i| match i {
            ConversationItem::AgentMessage(m)
                if m.sender_path == "/root/rev" && m.kind == AgentMessageKind::TurnResult =>
            {
                Some(m.clone())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(rev_notice.status, Some(protocol::AgentTurnStatus::Errored));
    assert!(!rev_notice.truncated);
    let (diagnostic, raw) = rev_notice.body.split_once("\nRaw output:\n").unwrap();
    assert!(diagnostic.contains("Structured output validation failed"));
    assert_eq!(raw, huge_enum_raw);

    root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p1_in_flight_child_sampling_pins_pre_reload_role_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let sessions_dir = cwd.join("sessions");
    let route = plain_route("startup", "startup-model", 64_000, true);
    let sampler_cfg = shell::sampler_config_from_route(&route, 75).unwrap();
    let resolver = ConfigurableResolver::ok();
    let mut roles = RoleCatalog::builtin();
    let mut explorer = roles.get("explorer").unwrap().clone();
    explorer.fork_turns = Some(ForkTurns::None);
    roles.upsert_md_override(explorer, "test explorer").unwrap();

    let c1_turn1_started = Arc::new(Notify::new());
    let c1_turn1_release = Arc::new(Notify::new());

    let (root_sampler, _) = scripted_handle_with_limits(
        vec![
            calls_response(vec![tool_call(
                "sp-c1",
                "spawn_agent",
                json!({
                    "task_name": "c1",
                    "message": "delegate later",
                    "fork_turns": "all"
                }),
            )]),
            completed("root-1"),
            calls_response(vec![tool_call(
                "sp-send-c1",
                "send_agent_message",
                json!({
                    "target": "/root/c1",
                    "message": "start turn 2",
                    "mode": "queue"
                }),
            )]),
            completed("root-2"),
        ],
        64_000,
        512,
    );

    let child_probes: Arc<Mutex<HashMap<String, Vec<ScriptedProbe>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let probes_obs = Arc::clone(&child_probes);
    let c1_batches = Arc::new(Mutex::new(VecDeque::from(vec![vec![
        // Child turn 1: parked in-flight while root reloads explorer none -> all;
        // once released, calls spawn_agent(explorer) omitting fork_turns -> MUST use pre-reload `none`!
        gated_calls(
            Arc::clone(&c1_turn1_started),
            Arc::clone(&c1_turn1_release),
            vec![tool_call(
                "c1-sp-grand1",
                "spawn_agent",
                json!({
                    "task_name": "grand_pre",
                    "message": "from pre-reload request",
                    "agent_type": "explorer"
                }),
            )],
        ),
        calls_response(vec![tool_call(
            "c1-wt-1",
            "wait_agent",
            json!({"timeout_ms": 5000}),
        )]),
        completed("c1-turn1-done"),
        // Child turn 2 (submitted after reload): calling spawn_agent(explorer) omitting fork_turns
        // picks up the new reloaded default `all`.
        calls_response(vec![tool_call(
            "c1-sp-grand2",
            "spawn_agent",
            json!({
                "task_name": "grand_post",
                "message": "from post-reload request",
                "agent_type": "explorer"
            }),
        )]),
        calls_response(vec![tool_call(
            "c1-wt-2",
            "wait_agent",
            json!({"timeout_ms": 5000}),
        )]),
        completed("c1-turn2-done"),
    ]])));
    let ex_batches = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![completed("grand-pre-done")],
        vec![completed("grand-post-done")],
    ])));

    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route.clone())
    .with_route_catalog(vec![route], ThinkingLevel::Medium)
    .with_subagent_origins(builtin_origins(&["startup"]))
    .with_role_catalog(roles)
    .with_storage(chat::SessionStorageLayout { root: sessions_dir })
    .with_max_resident_subagents(4)
    .with_sampler_override(root_sampler)
    .with_policy(marker_policy(cwd.clone()))
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
    .with_child_sampler_factory(move |cfg| {
        let batch = if cfg.role.name == "explorer" {
            ex_batches
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| vec![completed("ex-fallback")])
        } else {
            c1_batches
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| vec![completed("c1-fallback")])
        };
        let (s, p) = scripted_handle_with_limits(
            batch,
            cfg.route.endpoint.context_window,
            cfg.route.endpoint.max_completion_tokens,
        );
        probes_obs
            .lock()
            .unwrap()
            .entry(cfg.role.name.clone())
            .or_default()
            .push(p);
        s
    });

    let root_handle = AgentHost::new_session_with_max_turns(
        cwd.clone(),
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring,
    )
    .await
    .unwrap();

    let root_out = prompt_outcome(&root_handle, "p-root-1", "spawn c1").await;
    assert!(matches!(root_out, TurnOutcome::Completed { .. }));

    // Park c1 inside turn 1's in-flight sampling request before `/reload`.
    timeout(Duration::from_secs(10), c1_turn1_started.notified())
        .await
        .expect("c1 turn 1 sampling must be in-flight");

    let agents_dir = cwd.join(".tandrio/agents");
    std::fs::create_dir_all(&agents_dir).unwrap();
    std::fs::write(
        agents_dir.join("explorer.md"),
        "---\nname: explorer\ndescription: reloaded all explorer\nfork_turns: all\ntools: [read_file, grep, list_dir]\n---\nreloaded explorer instructions\n",
    )
    .unwrap();
    root_handle
        .submit_reload_resources()
        .completion
        .await
        .unwrap()
        .expect("reload_resources must succeed");
    assert_eq!(
        root_handle
            .role_catalog()
            .read()
            .unwrap()
            .get("explorer")
            .unwrap()
            .fork_turns,
        Some(ForkTurns::All)
    );

    // Release c1's pre-reload sampling request -> grand_pre MUST inherit pre-reload `none`!
    c1_turn1_release.notify_one();
    let ctrl = root_handle.agent_control().unwrap();
    wait_for_settled_message(
        ctrl.as_ref(),
        "/root/c1",
        AgentStatus::Completed,
        "c1-turn1-done",
    )
    .await;
    let grand_pre_snap = snap_by_path(ctrl.as_ref(), "/root/c1/grand_pre").await;
    let grand_pre_history =
        read_jsonl_items(Path::new(grand_pre_snap.session_path.as_deref().unwrap()));
    assert!(
        !grand_pre_history.iter().any(is_fork_boundary_reminder),
        "fork_turns=none grandchild must not inherit parent's fork_context reminder"
    );
    assert!(
        !grand_pre_history.iter().any(
            |item| matches!(item, ConversationItem::TurnAborted(t) if t.reason == "fork_boundary")
        ),
        "fork_turns=none grandchild must not inherit parent's fork_boundary history"
    );

    // Now submit c1 turn 2 (new sampling request AFTER reload) -> grand_post uses reloaded `all`!
    let root_out2 = prompt_outcome(&root_handle, "p-root-2", "trigger c1 turn 2").await;
    assert!(matches!(root_out2, TurnOutcome::Completed { .. }));
    wait_for_settled_message(
        ctrl.as_ref(),
        "/root/c1",
        AgentStatus::Completed,
        "c1-turn2-done",
    )
    .await;
    let grand_post_snap = snap_by_path(ctrl.as_ref(), "/root/c1/grand_post").await;
    let grand_post_history =
        read_jsonl_items(Path::new(grand_post_snap.session_path.as_deref().unwrap()));
    assert!(
        grand_post_history.iter().any(is_fork_boundary_reminder),
        "post-reload sampling request must see updated explorer fork_turns=all with fork_context"
    );
    assert!(
        grand_post_history.iter().any(
            |item| matches!(item, ConversationItem::TurnAborted(t) if t.reason == "fork_boundary")
        ),
        "post-reload sampling request must see updated explorer fork_turns=all with fork_boundary"
    );

    root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p2_large_batch_129_spawn_agent_keeps_first_request_surface() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let sessions_dir = cwd.join("sessions");
    let route = plain_route("startup", "startup-model", 64_000, true);
    let sampler_cfg = shell::sampler_config_from_route(&route, 75).unwrap();
    let resolver = ConfigurableResolver::ok();

    let mut batch_calls = vec![tool_call(
        "sp-first",
        "spawn_agent",
        json!({
            "task_name": "first_explorer",
            "message": "keep surface",
            "agent_type": "explorer",
            "fork_turns": "all"
        }),
    )];
    // 128 invalid-name sibling spawn_agent calls push total batch size to 129 (> 128 cache limit).
    for i in 1..=128 {
        batch_calls.push(tool_call(
            &format!("sp-extra-{i}"),
            "spawn_agent",
            json!({
                "task_name": "BAD NAME!",
                "message": "fast fail after surface bind",
                "agent_type": "explorer",
                "fork_turns": "all"
            }),
        ));
    }

    let (root_sampler, root_probe) = scripted_handle_with_limits(
        vec![calls_response(batch_calls), completed("batch-129-done")],
        64_000,
        512,
    );

    let child_probes: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let probes_obs = Arc::clone(&child_probes);
    // Hold the child result until the parent has finished the spawn batch.
    let child_release = Arc::new(Notify::new());
    let child_batches = Arc::new(Mutex::new(VecDeque::from(vec![vec![gated_text(
        Arc::new(Notify::new()),
        Arc::clone(&child_release),
        "ex-ok",
    )]])));

    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route.clone())
    .with_route_catalog(vec![route], ThinkingLevel::Medium)
    .with_subagent_origins(builtin_origins(&["startup"]))
    .with_storage(chat::SessionStorageLayout { root: sessions_dir })
    .with_sampler_override(root_sampler)
    .with_policy(marker_policy(cwd.clone()))
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
    .with_child_sampler_factory(move |cfg| {
        let batch = child_batches
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| vec![completed("fallback")]);
        let (s, p) = scripted_handle_with_limits(
            batch,
            cfg.route.endpoint.context_window,
            cfg.route.endpoint.max_completion_tokens,
        );
        probes_obs.lock().unwrap().push(p);
        s
    });

    let root_handle = AgentHost::new_session_with_max_turns(
        cwd,
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring,
    )
    .await
    .unwrap();

    let out = prompt_outcome(&root_handle, "p-129", "spawn 129 batch").await;
    child_release.notify_one();
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");

    let ctrl = root_handle.agent_control().unwrap();
    wait_for_status(
        ctrl.as_ref(),
        "/root/first_explorer",
        AgentStatus::Completed,
    )
    .await;

    let root_reqs = root_probe.captured_requests();
    let child_reqs = {
        let probes = child_probes.lock().unwrap();
        assert_eq!(probes.len(), 1);
        probes[0].captured_requests()
    };
    assert_eq!(
        child_reqs[0].tools, root_reqs[0].tools,
        "call #0 in 129-call spawn_agent batch must retain parent's verbatim tools"
    );
    assert_eq!(child_reqs[0].items.first(), root_reqs[0].items.first());

    root_handle.shutdown_tree_with_report().await.unwrap();
}

struct ComplexDifficultyAuxClient;

#[async_trait]
impl shell::AuxLlmClient for ComplexDifficultyAuxClient {
    async fn complete(
        &self,
        route: &RouteSnapshot,
        _request: ConversationRequest,
        options: &shell::AuxCallOptions,
        _cancel: &CancellationToken,
    ) -> Result<sampler::OneShotCompletion, shell::AuxLlmFailure> {
        let text = match options.role {
            shell::AuxModelRole::DifficultyClassify => r#"{"difficulty":"complex"}"#,
            shell::AuxModelRole::SessionTitle => r#"{"title":"auto effort test"}"#,
            shell::AuxModelRole::ApprovalClassify => r#"{"verdict":"allow","reason":""}"#,
        };
        Ok(sampler::OneShotCompletion {
            response: if options.role == shell::AuxModelRole::ApprovalClassify {
                aux_fixture::approval_response(text)
            } else {
                ConversationResponse::assistant(text, Vec::new())
            },
            endpoint: aux_fixture::endpoint(route, options.response_contract),
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p2_none_inherits_effort_auto_explorer_tool_call_denied_and_reviewer_json_schema() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let sessions_dir = cwd.join("sessions");
    let route = plain_route("startup", "startup-model", 64_000, true);
    let sampler_cfg = shell::sampler_config_from_route(&route, 75).unwrap();
    let resolver = ConfigurableResolver::ok();

    let (root_sampler, _) = scripted_handle_with_limits(
        vec![
            // Spawn default child with fork_turns="none" (inherits effort_auto High -> Medium baseline).
            calls_response(vec![tool_call(
                "sp-none-eff",
                "spawn_agent",
                json!({
                    "task_name": "none_worker",
                    "message": "inherit promoted effort",
                    "fork_turns": "none"
                }),
            )]),
            // Explorer inherits tool_call but cannot use it to run Bash.
            calls_response(vec![tool_call(
                "sp-ex-bridge",
                "spawn_agent",
                json!({
                    "task_name": "ex_bridge",
                    "message": "try bridged tool_call",
                    "agent_type": "explorer",
                    "fork_turns": "all"
                }),
            )]),
            // Spawn built-in reviewer with fork_turns="all" to verify it does NOT embed JSON schema.
            calls_response(vec![tool_call(
                "sp-rev-all",
                "spawn_agent",
                json!({
                    "task_name": "rev_all",
                    "message": "review cleanly",
                    "agent_type": "reviewer",
                    "fork_turns": "all"
                }),
            )]),
            // Spawn custom structured_checker with fork_turns="all" to check the schema in <fork_context>.
            calls_response(vec![tool_call(
                "sp-structured-all",
                "spawn_agent",
                json!({
                    "task_name": "structured_all",
                    "message": "check structured output",
                    "agent_type": "structured_checker",
                    "fork_turns": "all"
                }),
            )]),
            calls_response(vec![tool_call(
                "wt-all-3",
                "wait_agent",
                json!({"timeout_ms": 5000}),
            )]),
            completed("done-all"),
        ],
        64_000,
        512,
    );

    let child_probes: Arc<Mutex<HashMap<String, Vec<ScriptedProbe>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let probes_obs = Arc::clone(&child_probes);
    let ex_batches = Arc::new(Mutex::new(VecDeque::from(vec![vec![
        calls_response(vec![tool_call(
            "ex-try-bridge",
            "tool_call",
            json!({"name": "bash", "arguments": {"command": "echo nope"}}),
        )]),
        completed("ex-handled-denied"),
    ]])));

    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route.clone())
    .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
    .with_small_model(shell::SmallModelRoute::Available(route))
    .with_aux_llm_client(Arc::new(ComplexDifficultyAuxClient))
    .with_subagent_origins(builtin_origins(&["startup"]))
    .with_storage(chat::SessionStorageLayout { root: sessions_dir })
    .with_role_catalog(role_catalog_with_structured_checker())
    .with_max_resident_subagents(4)
    .with_sampler_override(root_sampler)
    .with_policy(marker_policy(cwd.clone()))
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
    .with_child_sampler_factory(move |cfg| {
        let batch = match cfg.role.name.as_str() {
            "explorer" => ex_batches
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| vec![completed("ex-fallback")]),
            "reviewer" => vec![completed("Correct. Looks good.")],
            "structured_checker" => vec![completed(
                r#"{"overall_correctness":"correct","explanation":"ok","confidence":0.9}"#,
            )],
            _ => vec![completed("none-ok")],
        };
        let (s, p) = scripted_handle_with_limits(
            batch,
            cfg.route.endpoint.context_window,
            cfg.route.endpoint.max_completion_tokens,
        );
        probes_obs
            .lock()
            .unwrap()
            .entry(cfg.role.name.clone())
            .or_default()
            .push(p);
        s
    });

    let root_handle = AgentHost::new_session_with_max_turns(
        cwd,
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring,
    )
    .await
    .unwrap();
    root_handle.set_effort_auto(true).await.unwrap();

    let out = prompt_outcome(&root_handle, "p-p2-bundle", "complex multi-spawn prompt").await;
    assert!(matches!(out, TurnOutcome::Completed { .. }), "{out:?}");

    let ctrl = root_handle.agent_control().unwrap();
    wait_for_status(ctrl.as_ref(), "/root/none_worker", AgentStatus::Completed).await;
    wait_for_status(ctrl.as_ref(), "/root/ex_bridge", AgentStatus::Completed).await;
    let rev_snap = wait_for_status(ctrl.as_ref(), "/root/rev_all", AgentStatus::Completed).await;
    let structured_snap = wait_for_status(
        ctrl.as_ref(),
        "/root/structured_all",
        AgentStatus::Completed,
    )
    .await;

    // [P2 #2]: `none` child inherited `High` promoted by `effort_auto` on parent's sampling request!
    let none_probe = child_probes.lock().unwrap()["default"][0].clone();
    assert_eq!(
        none_probe.captured_requests()[0].reasoning,
        protocol::ReasoningRequest::Effort("high".into()),
        "fork_turns=none child must inherit parent's effort_auto-promoted thinking level"
    );

    // [P2 #4]: explorer under `all` calling `tool_call` gets Denied + role scope restriction message.
    let ex_probe = child_probes.lock().unwrap()["explorer"][0].clone();
    let ex_reqs = ex_probe.captured_requests();
    let bridge_res = ex_reqs[1]
        .items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(r) if r.tool_call_id == "ex-try-bridge" => Some(r),
            _ => None,
        })
        .expect("missing ToolResult for explorer tool_call invocation");
    assert_eq!(bridge_res.ok, Some(false));
    assert!(
        bridge_res
            .content
            .contains("not allowed in this agent session"),
        "expected role-restriction Denial message, got: {}",
        bridge_res.content
    );
    assert!(
        !bridge_res
            .content
            .contains("is not registered in this session"),
        "must not misreport disallowed tool_call as missing: {}",
        bridge_res.content
    );

    // Built-in reviewer under `all` must NOT receive a required JSON output schema in <fork_context>.
    let rev_history = read_jsonl_items(Path::new(rev_snap.session_path.as_deref().unwrap()));
    let rev_fork_ctx = rev_history
        .iter()
        .find_map(|item| match item {
            ConversationItem::SystemReminder(r) if is_fork_boundary_reminder(item) => {
                Some(r.content.as_str())
            }
            _ => None,
        })
        .expect("missing <fork_context> for reviewer");
    assert!(
        !rev_fork_ctx.contains("required JSON output schema"),
        "built-in reviewer must not inject JSON output schema in <fork_context>: {rev_fork_ctx}"
    );

    // Custom role declaring `output` under `all` gets its declared JSON Schema in <fork_context>.
    let structured_history =
        read_jsonl_items(Path::new(structured_snap.session_path.as_deref().unwrap()));
    let fork_ctx = structured_history
        .iter()
        .find_map(|item| match item {
            ConversationItem::SystemReminder(r) if is_fork_boundary_reminder(item) => {
                Some(r.content.as_str())
            }
            _ => None,
        })
        .expect("missing <fork_context> for structured_checker");
    assert!(
        fork_ctx.contains("required JSON output schema:")
            && fork_ctx.contains("\"additionalProperties\":false")
            && fork_ctx
                .contains("\"required\":[\"overall_correctness\",\"explanation\",\"confidence\"]")
            && fork_ctx.contains("\"enum\":[\"correct\",\"incorrect\"]"),
        "expected the declared schema in <fork_context>: {fork_ctx}"
    );
    assert!(
        !fork_ctx.contains("\"fields\""),
        "must not leak RoleOutputSchema wrapper field `fields`: {fork_ctx}"
    );

    root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_guidance_handoff_continues_in_child_without_early_parent_failure_and_isolates_grants(
) {
    #[derive(Debug)]
    enum ChildAskPayload {
        Standard {
            agent_path: Option<String>,
            session_id: Option<String>,
            reply: oneshot::Sender<tools::ApprovalReply<PermissionDecision>>,
        },
        Once {
            agent_path: Option<String>,
            session_id: Option<String>,
            allows_reusable: bool,
            reason: tools::OnceApprovalReason,
            reply: oneshot::Sender<tools::ApprovalReply<tools::OnceApprovalReply>>,
        },
    }

    struct InteractiveChildReplyPerm {
        inner: AtomicPermission,
        asks_tx: tokio::sync::mpsc::UnboundedSender<ChildAskPayload>,
        preview_seen: Mutex<Vec<Option<String>>>,
    }

    #[async_trait]
    impl PermissionHandle for InteractiveChildReplyPerm {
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
            preview: &PermissionPreview,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            self.preview_seen
                .lock()
                .unwrap()
                .push(preview.source_agent_path.clone());
            PermissionDecision::Deny
        }

        async fn request_preview_reply(
            &self,
            _name: &str,
            preview: &PermissionPreview,
            _grant: Option<PermissionGrant>,
        ) -> tools::ApprovalReply<PermissionDecision> {
            self.preview_seen
                .lock()
                .unwrap()
                .push(preview.source_agent_path.clone());
            let (tx, rx) = oneshot::channel();
            if self
                .asks_tx
                .send(ChildAskPayload::Standard {
                    agent_path: preview.source_agent_path.clone(),
                    session_id: preview.source_session_id.clone(),
                    reply: tx,
                })
                .is_err()
            {
                return tools::ApprovalReply::Decision(PermissionDecision::Cancelled);
            }
            rx.await.unwrap_or(tools::ApprovalReply::Decision(
                PermissionDecision::Cancelled,
            ))
        }

        async fn request_once_reply(
            &self,
            request: &tools::OnceApprovalRequest,
        ) -> tools::ApprovalReply<tools::OnceApprovalReply> {
            self.preview_seen
                .lock()
                .unwrap()
                .push(request.preview.source_agent_path.clone());
            let (tx, rx) = oneshot::channel();
            let allows_reusable = request
                .host_preview()
                .is_none_or(|p| p.requirement.allows_reusable());
            if self
                .asks_tx
                .send(ChildAskPayload::Once {
                    agent_path: request.preview.source_agent_path.clone(),
                    session_id: request.preview.source_session_id.clone(),
                    allows_reusable,
                    reason: request.reason,
                    reply: tx,
                })
                .is_err()
            {
                return tools::ApprovalReply::Decision(tools::OnceApprovalReply::Cancelled);
            }
            rx.await.unwrap_or(tools::ApprovalReply::Decision(
                tools::OnceApprovalReply::Cancelled,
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
        fn grant(&self, grant: PermissionGrant) {
            self.inner.grant(grant);
        }
        fn is_granted(&self, grant: &PermissionGrant) -> bool {
            self.inner.is_granted(grant)
        }
    }

    struct ToggleTrustSource {
        trust: Mutex<shell::WorkspaceTrust>,
    }

    #[async_trait]
    impl shell::WorkspaceTrustSource for ToggleTrustSource {
        async fn resolve(&self, _ws: &protocol::WorkspaceIdentity) -> shell::WorkspaceTrust {
            *self.trust.lock().unwrap()
        }
    }

    let (asks_tx, mut asks_rx) = tokio::sync::mpsc::unbounded_channel();
    let perm = Arc::new(InteractiveChildReplyPerm {
        inner: AtomicPermission::deny_by_default(),
        asks_tx,
        preview_seen: Mutex::new(Vec::new()),
    });
    let trust_source = Arc::new(ToggleTrustSource {
        trust: Mutex::new(shell::WorkspaceTrust::Trusted),
    });
    let trust_for_wiring = Arc::clone(&trust_source);

    let f = HostFixture::new(
        vec![completed("root-drained")],
        vec![(
            "default",
            vec![
                // 1. /root/guided_worker: Turn 1 standard write -> c -> Turn 2 untrusted Once write -> c -> Turn 3 complete -> Turn 4 followup
                vec![
                    calls_response(vec![tool_call(
                        "gw-1",
                        "write_file",
                        json!({"file_path": "guided_a.txt", "content": "v1"}),
                    )]),
                    calls_response(vec![tool_call(
                        "gw-2",
                        "write_file",
                        json!({"file_path": "guided_b.txt", "content": "v2"}),
                    )]),
                    completed("CHILD_GUIDANCE_COMPLETED"),
                    completed("CHILD_FOLLOWUP_AFTER_GUIDANCE"),
                ],
                // 2. /root/iso_a: two writes to iso.txt -> AllowSession caches locally only in iso_a
                vec![
                    calls_response(vec![tool_call(
                        "ia-1",
                        "write_file",
                        json!({"file_path": "iso.txt", "content": "from-a-1"}),
                    )]),
                    calls_response(vec![tool_call(
                        "ia-2",
                        "write_file",
                        json!({"file_path": "iso.txt", "content": "from-a-2"}),
                    )]),
                    completed("ISO_A_DONE"),
                ],
                // 3. /root/iso_b: must NOT inherit iso_a's AllowSession
                vec![
                    calls_response(vec![tool_call(
                        "ib-1",
                        "write_file",
                        json!({"file_path": "iso.txt", "content": "from-b-1"}),
                    )]),
                    completed("ISO_B_DONE"),
                ],
                // 4. /root/stale_a: writes stale.txt, interrupted BEFORE AllowSession returns, then resumed -> must re-prompt
                vec![
                    calls_response(vec![tool_call(
                        "sa-1",
                        "write_file",
                        json!({"file_path": "stale.txt", "content": "stale"}),
                    )]),
                    calls_response(vec![tool_call(
                        "sa-2",
                        "write_file",
                        json!({"file_path": "stale.txt", "content": "re-asked"}),
                    )]),
                    completed("STALE_A_REASKED_DONE"),
                ],
            ],
        )],
        Arc::clone(&perm) as Arc<dyn PermissionHandle>,
        move |wiring, cwd| {
            let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.to_path_buf(), vec![])
                .unwrap();
            let policy = marker_policy(cwd.to_path_buf());
            let lock = FileOpLock::new();
            let files = Arc::new(tools::NativeFileBackend::new(
                ws.clone(),
                policy.clone(),
                lock.clone(),
            ));
            wiring
                .with_policy(policy)
                .with_file_op_lock(lock)
                .with_backends(
                    ws,
                    shell::ToolBackends {
                        files: files.clone(),
                        commands: Arc::new(tools::NativeCommandBackend::new()),
                        discovery_files: files,
                    },
                )
                .with_workspace_trust_source(trust_for_wiring)
        },
    )
    .await;

    f.root_handle.begin_idle_checkpoint_for_test(1);
    let ctrl = f.control();
    let cancel = CancellationToken::new();

    // Part 1: Child standard `c` + untrusted `Once` `c` while caller waits in parent view;
    // child keeps running, does NOT deliver premature PermissionDenied failure to parent,
    // completes guidance turn, and then chains queued follow-up.
    let _spawn_res = ctrl
        .spawn_agent(
            "guided_worker",
            "write guided output".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "sp-guided",
            &cancel,
        )
        .await
        .unwrap();
    let worker_sid = snap_by_path(ctrl.as_ref(), "/root/guided_worker")
        .await
        .session_id;

    let ask1 = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .expect("standard child ask timeout")
        .unwrap();
    let reply1 = match ask1 {
        ChildAskPayload::Standard {
            agent_path,
            session_id,
            reply,
        } => {
            assert_eq!(agent_path.as_deref(), Some("/root/guided_worker"));
            assert_eq!(session_id.as_deref(), Some(worker_sid.as_str()));
            reply
        }
        other => panic!("expected Standard ask, got {other:?}"),
    };

    // Enqueue a parent follow-up BEFORE pressing `c`; guidance MUST run first, follow-up second.
    ctrl.send_agent_message(
        "/root/guided_worker",
        "followup after guidance".into(),
        AgentMessageMode::Queue,
        None,
        "msg-guided-followup",
        &cancel,
    )
    .await
    .unwrap();

    // Flip workspace trust to Untrusted so the guided turn's write hits OnceApprovalReason::UntrustedWorkspace.
    *trust_source.trust.lock().unwrap() = shell::WorkspaceTrust::Untrusted;
    reply1
        .send(tools::ApprovalReply::DenyWithGuidance(
            "avoid guided_a.txt; try guided_b.txt".into(),
        ))
        .unwrap();

    // Ensure no premature PermissionDenied TurnResult reached parent inbox while child runs guidance.
    tokio::time::sleep(Duration::from_millis(60)).await;
    let early_parent_items = f.root_chat.items().await.unwrap();
    assert!(
        !early_parent_items.iter().any(|item| matches!(
            item,
            ConversationItem::AgentMessage(m)
                if m.kind == AgentMessageKind::TurnResult && m.sender_path == "/root/guided_worker"
        )),
        "child c guidance must not report early PermissionDenied TurnResult to parent: {early_parent_items:?}"
    );

    let ask2 = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .expect("untrusted once child ask timeout")
        .unwrap();
    let reply2 = match ask2 {
        ChildAskPayload::Once {
            agent_path,
            session_id,
            allows_reusable,
            reason,
            reply,
        } => {
            assert_eq!(agent_path.as_deref(), Some("/root/guided_worker"));
            assert_eq!(session_id.as_deref(), Some(worker_sid.as_str()));
            assert!(!allows_reusable);
            assert!(matches!(
                reason,
                tools::OnceApprovalReason::UntrustedWorkspace
            ));
            reply
        }
        other => panic!("expected Once ask, got {other:?}"),
    };
    reply2
        .send(tools::ApprovalReply::DenyWithGuidance(
            "summarize findings instead of writing files".into(),
        ))
        .unwrap();

    wait_for_settled_message(
        ctrl.as_ref(),
        "/root/guided_worker",
        AgentStatus::Completed,
        "CHILD_FOLLOWUP_AFTER_GUIDANCE",
    )
    .await;

    let worker_snap = snap_by_path(ctrl.as_ref(), "/root/guided_worker").await;
    let worker_history = read_jsonl_items(Path::new(worker_snap.session_path.as_deref().unwrap()));
    let worker_user_texts: Vec<String> = worker_history
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(u) => Some(u.content.clone()),
            _ => None,
        })
        .collect();
    let pos_g1 = worker_user_texts
        .iter()
        .position(|t| t == "avoid guided_a.txt; try guided_b.txt")
        .expect("first guidance prompt recorded in child history");
    let pos_g2 = worker_user_texts
        .iter()
        .position(|t| t == "summarize findings instead of writing files")
        .expect("second guidance prompt recorded in child history");
    assert!(
        pos_g1 < pos_g2,
        "second guidance must follow first: {worker_user_texts:?}"
    );
    assert!(
        !f.cwd.join("guided_a.txt").exists() && !f.cwd.join("guided_b.txt").exists(),
        "denied guided writes must not execute"
    );

    let drained_root =
        prompt_outcome(&f.root_handle, "p-drain-guided", "drain child results").await;
    assert!(matches!(drained_root, TurnOutcome::Completed { .. }));
    let root_items = f.root_chat.items().await.unwrap();
    let results_from_worker: Vec<String> = root_items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(m)
                if m.sender_path == "/root/guided_worker"
                    && m.kind == AgentMessageKind::TurnResult =>
            {
                Some(m.body.clone())
            }
            _ => None,
        })
        .collect();
    assert!(
        results_from_worker
            .iter()
            .any(|b| b.contains("CHILD_GUIDANCE_COMPLETED"))
            && results_from_worker
                .iter()
                .any(|b| b.contains("CHILD_FOLLOWUP_AFTER_GUIDANCE"))
            && !results_from_worker
                .iter()
                .any(|b| b.to_ascii_lowercase().contains("permission")),
        "parent must receive completed guidance + followup results with zero premature PermissionDenied failures: {results_from_worker:?}"
    );

    // Part 2: `a` (AllowSession) in Trusted workspace writes grant ONLY to `/root/iso_a`
    // (NOT root and NOT `/root/iso_b`).
    *trust_source.trust.lock().unwrap() = shell::WorkspaceTrust::Trusted;
    f.root_handle.begin_idle_checkpoint_for_test(4);
    ctrl.spawn_agent(
        "iso_a",
        "write twice".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-iso-a",
        &cancel,
    )
    .await
    .unwrap();
    let ask_iso_a = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    match ask_iso_a {
        ChildAskPayload::Standard {
            agent_path, reply, ..
        } => {
            assert_eq!(agent_path.as_deref(), Some("/root/iso_a"));
            reply
                .send(tools::ApprovalReply::Decision(
                    PermissionDecision::AllowSession,
                ))
                .unwrap();
        }
        other => panic!("expected Standard ask for iso_a, got {other:?}"),
    }
    wait_for_status(ctrl.as_ref(), "/root/iso_a", AgentStatus::Completed).await;
    assert_eq!(
        std::fs::read_to_string(f.cwd.join("iso.txt")).unwrap(),
        "from-a-2"
    );
    std::fs::remove_file(f.cwd.join("iso.txt")).unwrap();
    assert!(
        !perm.is_granted(&PermissionGrant::Path {
            tool: "write_file".into(),
            path: f.cwd.join("iso.txt").to_string_lossy().into_owned(),
        }),
        "child AllowSession grant must never leak into parent PermissionHandle"
    );

    ctrl.spawn_agent(
        "iso_b",
        "must prompt separately".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-iso-b",
        &cancel,
    )
    .await
    .unwrap();
    let ask_iso_b = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    match ask_iso_b {
        ChildAskPayload::Standard {
            agent_path, reply, ..
        } => {
            assert_eq!(agent_path.as_deref(), Some("/root/iso_b"));
            reply
                .send(tools::ApprovalReply::Decision(PermissionDecision::Deny))
                .unwrap();
        }
        other => panic!("expected Standard ask for iso_b, got {other:?}"),
    }
    wait_for_status(ctrl.as_ref(), "/root/iso_b", AgentStatus::Interrupted).await;

    // Part 3: Stale / cancelled `a` (AllowSession sent AFTER child interrupt) must NOT write a grant;
    // resuming `stale_a` must prompt again.
    ctrl.spawn_agent(
        "stale_a",
        "will be interrupted".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-stale-a",
        &cancel,
    )
    .await
    .unwrap();
    let ask_stale_1 = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let stale_reply_1 = match ask_stale_1 {
        ChildAskPayload::Standard {
            agent_path, reply, ..
        } => {
            assert_eq!(agent_path.as_deref(), Some("/root/stale_a"));
            reply
        }
        other => panic!("expected Standard ask for stale_a, got {other:?}"),
    };
    ctrl.interrupt_agent("/root/stale_a", None, "int-stale-a", &cancel)
        .await
        .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/stale_a", AgentStatus::Interrupted).await;
    let _ = stale_reply_1.send(tools::ApprovalReply::Decision(
        PermissionDecision::AllowSession,
    ));
    ctrl.send_agent_message(
        "/root/stale_a",
        "retry stale write".into(),
        AgentMessageMode::Queue,
        None,
        "msg-stale-retry",
        &cancel,
    )
    .await
    .unwrap();
    let ask_stale_2 = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .expect("resumed stale_a must re-prompt because cancelled AllowSession wrote no grant")
        .unwrap();
    match ask_stale_2 {
        ChildAskPayload::Standard {
            agent_path, reply, ..
        } => {
            assert_eq!(agent_path.as_deref(), Some("/root/stale_a"));
            reply
                .send(tools::ApprovalReply::Decision(PermissionDecision::Allow))
                .unwrap();
        }
        other => panic!("expected Standard ask on stale_a retry, got {other:?}"),
    }
    wait_for_status(ctrl.as_ref(), "/root/stale_a", AgentStatus::Completed).await;

    f.root_handle.shutdown_tree_with_report().await.unwrap();

    // Part 4: Unpublished child waiting on publication cancels cleanly without emitting asks to parent.
    let (unpub_tx, mut unpub_rx) = tokio::sync::mpsc::unbounded_channel();
    let unpub_perm = Arc::new(InteractiveChildReplyPerm {
        inner: AtomicPermission::deny_by_default(),
        asks_tx: unpub_tx,
        preview_seen: Mutex::new(Vec::new()),
    });
    let gf_unpub = GatedTreeFixture::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![
            vec![completed("lead-ok")],
            vec![
                calls_response(vec![tool_call(
                    "unpub-w",
                    "write_file",
                    json!({"file_path": "unpub.txt", "content": "u"}),
                )]),
                completed("unpub-done"),
            ],
        ],
        Arc::clone(&unpub_perm) as Arc<dyn PermissionHandle>,
    )
    .await;
    let mgr = Arc::new(gf_unpub.manager.clone());
    let g_ctrl = root_control(&mgr) as Arc<dyn AgentControl>;
    g_ctrl
        .spawn_agent(
            "lead",
            "spawn unpublished child".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "sp-lead",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(g_ctrl.as_ref(), "/root/lead", AgentStatus::Completed).await;
    let lead_sid = snap_by_path(g_ctrl.as_ref(), "/root/lead").await.session_id;
    let lead_ctrl = mgr.control_for_session(&lead_sid).unwrap();

    let unpub_gate = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    mgr.set_test_gate(Some(unpub_gate.clone()));
    let spawn_unpub = tokio::spawn({
        let ctrl_c = Arc::clone(&lead_ctrl);
        let c = cancel.clone();
        async move {
            ctrl_c
                .spawn_agent(
                    "unpub_grand",
                    "unpublished grandchild write".into(),
                    None,
                    Some(ForkTurns::None),
                    None,
                    None,
                    None,
                    "sp-unpub",
                    &c,
                )
                .await
        }
    });
    unpub_gate.entered.notified().await;
    mgr.set_test_gate(None);
    // Wait briefly for grandchild turn to enter ChildPermissionHandle::wait_child_publication,
    // then terminate /root/lead before SpawnPause::AfterAcceptBeforeCommit releases.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        unpub_rx.try_recv().is_err(),
        "unpublished child must not deliver permission ask to parent"
    );
    mgr.terminate_agent("/root/lead").await.unwrap();
    unpub_gate.release.notify_waiters();
    let spawn_unpub_res = timeout(Duration::from_secs(5), spawn_unpub)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(spawn_unpub_res, Err(SubagentError::ShuttingDown)),
        "unpublished child spawn must abort cleanly on caller termination: {spawn_unpub_res:?}"
    );
    let _ = mgr.shutdown_descendants().await;
    let _ = gf_unpub.root_handle.shutdown().await;
    assert!(
        unpub_rx.try_recv().is_err(),
        "cancelled unpublished child waiter must never leak ask to parent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_guidance_handoff_survives_turn_ended_race_with_reliable_completion() {
    struct GuidanceAskPerm {
        inner: AtomicPermission,
        asks_tx: tokio::sync::mpsc::UnboundedSender<(
            Option<String>,
            oneshot::Sender<tools::ApprovalReply<PermissionDecision>>,
        )>,
    }

    #[async_trait]
    impl PermissionHandle for GuidanceAskPerm {
        async fn request(
            &self,
            _name: &str,
            _summary: &str,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            PermissionDecision::Deny
        }
        async fn request_preview_reply(
            &self,
            _name: &str,
            preview: &PermissionPreview,
            _grant: Option<PermissionGrant>,
        ) -> tools::ApprovalReply<PermissionDecision> {
            let (tx, rx) = oneshot::channel();
            if self
                .asks_tx
                .send((preview.source_agent_path.clone(), tx))
                .is_err()
            {
                return tools::ApprovalReply::Decision(PermissionDecision::Cancelled);
            }
            rx.await.unwrap_or(tools::ApprovalReply::Decision(
                PermissionDecision::Cancelled,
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
        fn grant(&self, grant: PermissionGrant) {
            self.inner.grant(grant);
        }
        fn is_granted(&self, grant: &PermissionGrant) -> bool {
            self.inner.is_granted(grant)
        }
    }

    let (asks_tx, mut asks_rx) = tokio::sync::mpsc::unbounded_channel();
    let perm = Arc::new(GuidanceAskPerm {
        inner: AtomicPermission::deny_by_default(),
        asks_tx,
    });
    let mut child_scripts = Vec::new();
    for idx in 0..6 {
        child_scripts.push(vec![
            calls_response(vec![tool_call(
                &format!("rw-{idx}"),
                "write_file",
                json!({"file_path": format!("race_{idx}.txt"), "content": "nope"}),
            )]),
            completed(&format!("RACE_GUIDANCE_DONE_{idx}")),
        ]);
    }
    let gf = GatedTreeFixture::new_reliable(
        4,
        WaitBounds::default(),
        vec![completed("root-race-drained")],
        child_scripts,
        perm,
    )
    .await;
    let ctrl = gf.control();
    let cancel = CancellationToken::new();

    // Trial 0: park handle_child_event at terminal_route_gate when TurnEnded(PermissionDenied) fires.
    // ReliableCompletion sends ReleaseTurn only AFTER route_turn_terminal_shared, so parking here
    // forces both handle_child_event concurrency AND proves TurnEnded(PermissionDenied) is classified
    // as Duplicate without setting Interrupted or reporting early failure to parent.
    let term_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    gf.manager.set_terminal_route_gate(Some(term_gate.clone()));
    ctrl.spawn_agent(
        "racer0",
        "denied write 0".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-racer-0",
        &cancel,
    )
    .await
    .unwrap();
    let (path0, reply0) = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(path0.as_deref(), Some("/root/racer0"));
    reply0
        .send(tools::ApprovalReply::DenyWithGuidance(
            "switch away from race_0.txt".into(),
        ))
        .unwrap();
    wait_until(
        "handle_child_event reached route_turn_terminal_shared",
        || term_gate.entered_count.load(Ordering::SeqCst) >= 1,
    )
    .await;
    // Even before terminal_route_gate unparks, child remains Running with active guidance turn.
    assert_eq!(
        snap_by_path(ctrl.as_ref(), "/root/racer0").await.status,
        AgentStatus::Running
    );
    gf.manager.set_terminal_route_gate(None);
    term_gate.release.notify_waiters();
    wait_for_settled_message(
        ctrl.as_ref(),
        "/root/racer0",
        AgentStatus::Completed,
        "RACE_GUIDANCE_DONE_0",
    )
    .await;

    // Trials 1..6: unparked multi-thread concurrent c handoffs verifying zero premature PermissionDenied.
    for idx in 1..6 {
        let name = format!("racer{idx}");
        let path = format!("/root/{name}");
        ctrl.spawn_agent(
            &name,
            format!("denied write {idx}"),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            &format!("sp-racer-{idx}"),
            &cancel,
        )
        .await
        .unwrap();
        let (ask_path, reply) = timeout(Duration::from_secs(5), asks_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ask_path.as_deref(), Some(path.as_str()));
        reply
            .send(tools::ApprovalReply::DenyWithGuidance(format!(
                "switch away from race_{idx}.txt"
            )))
            .unwrap();
        wait_for_settled_message(
            ctrl.as_ref(),
            &path,
            AgentStatus::Completed,
            &format!("RACE_GUIDANCE_DONE_{idx}"),
        )
        .await;
    }

    let root_out = prompt_outcome(&gf.root_handle, "p-drain-race", "drain race results").await;
    assert!(matches!(root_out, TurnOutcome::Completed { .. }));
    let root_items = gf.root_chat.items().await.unwrap();
    let premature_failures: Vec<_> = root_items
        .iter()
        .filter(|item| {
            matches!(
                item,
                ConversationItem::AgentMessage(m)
                    if m.kind == AgentMessageKind::TurnResult
                        && m.body.to_ascii_lowercase().contains("permission")
            )
        })
        .collect();
    assert!(
        premature_failures.is_empty(),
        "no child guidance handoff may ever emit an early PermissionDenied TurnResult: {premature_failures:?}"
    );
    let _ = gf.manager.shutdown_descendants().await;
    let _ = gf.root_handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reliable_completion_child_cancel_during_holding_release_settles_without_executing_guidance(
) {
    struct GuidanceOnceAskPerm {
        inner: AtomicPermission,
        asks_tx: tokio::sync::mpsc::UnboundedSender<(
            Option<String>,
            oneshot::Sender<tools::ApprovalReply<PermissionDecision>>,
        )>,
    }

    #[async_trait]
    impl PermissionHandle for GuidanceOnceAskPerm {
        async fn request(
            &self,
            _name: &str,
            _summary: &str,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            PermissionDecision::Deny
        }
        async fn request_preview_reply(
            &self,
            _name: &str,
            preview: &PermissionPreview,
            _grant: Option<PermissionGrant>,
        ) -> tools::ApprovalReply<PermissionDecision> {
            let (tx, rx) = oneshot::channel();
            if self
                .asks_tx
                .send((preview.source_agent_path.clone(), tx))
                .is_err()
            {
                return tools::ApprovalReply::Decision(PermissionDecision::Cancelled);
            }
            rx.await.unwrap_or(tools::ApprovalReply::Decision(
                PermissionDecision::Cancelled,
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
        fn grant(&self, grant: PermissionGrant) {
            self.inner.grant(grant);
        }
        fn is_granted(&self, grant: &PermissionGrant) -> bool {
            self.inner.is_granted(grant)
        }
    }

    let (asks_tx, mut asks_rx) = tokio::sync::mpsc::unbounded_channel();
    let perm = Arc::new(GuidanceOnceAskPerm {
        inner: AtomicPermission::deny_by_default(),
        asks_tx,
    });
    let gf = GatedTreeFixture::new_reliable(
        2,
        WaitBounds::default(),
        vec![completed("root-ok")],
        vec![vec![
            calls_response(vec![tool_call(
                "rc-w1",
                "write_file",
                json!({"file_path": "cancel_held.txt", "content": "nope"}),
            )]),
            // Would run if the cancelled guidance turn were ever started after ReleaseTurn!
            completed("SHOULD_NOT_RUN_CANCELLED_GUIDANCE"),
            completed("POST_CANCEL_FOLLOWUP_OK"),
        ]],
        perm,
    )
    .await;
    let ctrl = gf.control();
    let cancel = CancellationToken::new();

    ctrl.spawn_agent(
        "held_worker",
        "initial write".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-held",
        &cancel,
    )
    .await
    .unwrap();
    let (ask_path, reply1) = timeout(Duration::from_secs(5), asks_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ask_path.as_deref(), Some("/root/held_worker"));

    // Park handle_child_event BEFORE ReleaseTurn(old_turn) is sent so child enters holding_release
    // with synthetic guidance queued on top of ReliableCompletion.
    let term_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    gf.manager.set_terminal_route_gate(Some(term_gate.clone()));
    reply1
        .send(tools::ApprovalReply::DenyWithGuidance(
            "guidance that must be cancelled during holding_release".into(),
        ))
        .unwrap();
    wait_until(
        "child TurnEnded reached handle_child_event before ReleaseTurn",
        || term_gate.entered_count.load(Ordering::SeqCst) >= 1,
    )
    .await;
    // Yield briefly so SessionActor completes `finish_worker` -> `holding_release = Some(old_turn)`.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let probe = gf.child_probes.lock().unwrap()[0].clone();
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        1,
        "guided turn must still be parked in holding_release before ReleaseTurn"
    );

    // Interrupt child before ReleaseTurn arrives.
    // Must complete promptly via turn_settled (no wedge) and clear active_turn_id / ExecutionPool!
    let interrupted = timeout(
        Duration::from_secs(5),
        ctrl.interrupt_agent("/root/held_worker", None, "int-held", &cancel),
    )
    .await
    .expect("interrupt_agent during ReliableCompletion holding_release must not deadlock")
    .unwrap();

    assert_eq!(interrupted.dropped_followups, 0);
    let snap_after_cancel = snap_by_path(ctrl.as_ref(), "/root/held_worker").await;
    assert_eq!(snap_after_cancel.status, AgentStatus::Interrupted);
    assert_eq!(
        gf.manager
            .snapshot(&snap_after_cancel.session_id)
            .unwrap()
            .active_turn_id,
        None
    );
    assert!(
        !gf.manager.has_open_agents(),
        "held guidance permit must be settled and tree must report no open agents"
    );

    // Now release handle_child_event -> ReleaseTurn(old_turn) arrives at SessionActor.
    // The cancelled guidance MUST NOT start (`submits` stays 1).
    gf.manager.set_terminal_route_gate(None);
    term_gate.release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        1,
        "ReleaseTurn after interrupt_agent must not start cancelled guidance"
    );

    // Sending a subsequent follow-up still works cleanly, and child script index 1 (`SHOULD_NOT_RUN...`)
    // is only reached by this follow-up (meaning no spurious model call fired for the cancelled guidance).
    ctrl.send_agent_message(
        "/root/held_worker",
        "post-cancel prompt".into(),
        AgentMessageMode::Queue,
        None,
        "msg-post-cancel",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(ctrl.as_ref(), "/root/held_worker", AgentStatus::Completed).await;
    let reqs = probe.captured_requests();
    assert_eq!(
        reqs.len(),
        2,
        "only turn 1 + post-cancel prompt must sample"
    );
    let saw_cancelled_text = reqs.iter().any(|req| {
        req.items.iter().any(|item| match item {
            ConversationItem::User(u) => u
                .content
                .contains("guidance that must be cancelled during holding_release"),
            _ => false,
        })
    });
    assert!(
        !saw_cancelled_text,
        "cancelled approval guidance text must NEVER reach model sampler: {reqs:?}"
    );
    let _ = gf.manager.shutdown_descendants().await;
    let _ = gf.root_handle.shutdown().await;
}

#[tokio::test]
async fn root_refresh_effective_permission_mode_also_refreshes_live_child_sessions() {
    struct StaticTrustedSource;

    #[async_trait]
    impl shell::WorkspaceTrustSource for StaticTrustedSource {
        async fn resolve(&self, _ws: &protocol::WorkspaceIdentity) -> shell::WorkspaceTrust {
            shell::WorkspaceTrust::Trusted
        }
    }

    let perm = Arc::new(AtomicPermission::deny_by_default());
    let f = HostFixture::new(
        vec![completed("root-ready")],
        vec![("default", vec![vec![completed("CHILD_READY")]])],
        Arc::clone(&perm) as Arc<dyn PermissionHandle>,
        |wiring, cwd| {
            let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.to_path_buf(), vec![])
                .unwrap();
            let policy = marker_policy(cwd.to_path_buf());
            let lock = FileOpLock::new();
            let files = Arc::new(tools::NativeFileBackend::new(
                ws.clone(),
                policy.clone(),
                lock.clone(),
            ));
            wiring
                .with_policy(policy)
                .with_file_op_lock(lock)
                .with_backends(
                    ws,
                    shell::ToolBackends {
                        files: files.clone(),
                        commands: Arc::new(tools::NativeCommandBackend::new()),
                        discovery_files: files,
                    },
                )
                .with_workspace_trust_source(Arc::new(StaticTrustedSource))
        },
    )
    .await;

    f.root_handle.begin_idle_checkpoint_for_test(1);
    let ctrl = f.control();
    let cancel = CancellationToken::new();
    let mut root_rx = f.root_handle.subscribe().unwrap();

    ctrl.spawn_agent(
        "trusted_worker",
        "say ready".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "sp-trust-sync",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(
        ctrl.as_ref(),
        "/root/trusted_worker",
        AgentStatus::Completed,
    )
    .await;
    let worker_sid = snap_by_path(ctrl.as_ref(), "/root/trusted_worker")
        .await
        .session_id;

    // Drain prior startup events so we specifically observe the parent-triggered refresh.
    while root_rx.try_recv().is_ok() {}

    perm.set_accept_edits(true);
    let (configured, effective, trust) = f.root_handle.refresh_effective_permission_mode().await;
    assert_eq!(configured, shell::PermissionMode::AcceptEdits);
    assert_eq!(effective, shell::PermissionMode::AcceptEdits);
    assert_eq!(trust, shell::WorkspaceTrust::Trusted);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_root = false;
    let mut saw_child = false;
    while !(saw_root && saw_child) {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remain.is_zero(), "timed out waiting for root & child EffectivePermissionModeChanged events (saw_root={saw_root}, saw_child={saw_child})");
        match timeout(remain, root_rx.recv()).await.unwrap().unwrap() {
            SessionEvent::EffectivePermissionModeChanged {
                executor_session_id,
                configured_mode,
                effective_mode,
                trust,
                ..
            } if executor_session_id == f.root_handle.session_id() => {
                if configured_mode == shell::PermissionMode::AcceptEdits
                    && effective_mode == shell::PermissionMode::AcceptEdits
                    && trust == shell::WorkspaceTrust::Trusted
                {
                    saw_root = true;
                }
            }
            SessionEvent::SubagentTranscript {
                correlation, event, ..
            } if correlation.session_id == worker_sid => {
                if let SessionEvent::EffectivePermissionModeChanged {
                    executor_session_id,
                    configured_mode,
                    effective_mode,
                    trust,
                    ..
                } = event.as_ref()
                {
                    if executor_session_id == &worker_sid
                        && *configured_mode == shell::PermissionMode::AcceptEdits
                        && *effective_mode == shell::PermissionMode::AcceptEdits
                        && *trust == shell::WorkspaceTrust::Trusted
                    {
                        saw_child = true;
                    }
                }
            }
            _ => {}
        }
    }

    let _ = f.root_handle.shutdown_subagents().await;
    let _ = f.root_handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_grades_track_removal_and_return_in_direct_and_deferred_schemas() {
    for deferred in [false, true] {
        let main = plain_route("startup", "startup-model", 64000, true);
        let small = plain_route("other", "fast", 64000, true);
        let mut scripts = vec![];
        for name in ["before", "absent", "restored"] {
            if deferred {
                scripts.push(calls_response(vec![tool_call(
                    &format!("search-{name}"),
                    "tool_search",
                    json!({"query":"select:spawn_agent"}),
                )]));
            }
            let args =
                json!({"task_name":name,"message":"inspect","fork_turns":"none","model":"small"});
            let call = if deferred {
                tool_call(
                    name,
                    "tool_call",
                    json!({"name":"spawn_agent","arguments":args}),
                )
            } else {
                tool_call(name, "spawn_agent", args)
            };
            scripts.extend([calls_response(vec![call]), completed("done")]);
        }
        let f = HostFixture::new(
            scripts,
            vec![],
            Arc::new(AtomicPermission::allow_all()),
            |w, _| {
                let w = if deferred {
                    w.with_tools_config(tools::ToolsConfig::default().with_eager(["read_file"]))
                } else {
                    w
                };
                w.with_small_model(shell::SmallModelRoute::Available(small.clone()))
                    .with_route_catalog(vec![main.clone(), small.clone()], ThinkingLevel::Medium)
                    .with_subagent_origins(builtin_origins(&["startup", "other"]))
            },
        )
        .await;
        for (id, available) in [("before", true), ("absent", false), ("restored", true)] {
            let mut routes = vec![main.clone()];
            if available {
                routes.push(small.clone());
            }
            f.root_handle
                .replace_routes(routes, ThinkingLevel::Medium)
                .await
                .unwrap();
            let n = f.root_probe.captured_requests().len();
            let outcome = prompt_outcome(&f.root_handle, id, "Investigate").await;
            assert!(
                matches!(outcome, TurnOutcome::Completed { .. }),
                "{outcome:?}"
            );
            let reqs = f.root_probe.captured_requests();
            let result = |call_id: &str| {
                reqs.last()
                    .unwrap()
                    .items
                    .iter()
                    .find_map(|i| match i {
                        ConversationItem::ToolResult(t) if t.tool_call_id == call_id => Some(t),
                        _ => None,
                    })
                    .unwrap()
            };
            let params = if deferred {
                let content = &result(&format!("search-{id}")).content;
                let json = content
                    .split_once("<function>")
                    .unwrap()
                    .1
                    .split_once("</function>")
                    .unwrap()
                    .0;
                serde_json::from_str::<Value>(json).unwrap()["parameters"].clone()
            } else {
                reqs[n]
                    .tools
                    .iter()
                    .find(|t| t.name == "spawn_agent")
                    .unwrap()
                    .parameters
                    .clone()
            };
            assert_eq!(
                params["properties"].get("model").is_some(),
                available,
                "{id} deferred={deferred}"
            );
            assert_eq!(
                result(id).ok,
                Some(available),
                "{id} {}",
                result(id).content
            );
        }
        assert_eq!(f.child_configs.lock().unwrap().len(), 2);
        f.root_handle.shutdown_tree_with_report().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_models_bind_repeated_and_custom_roles_in_request_order() {
    let mut roles = RoleCatalog::builtin();
    roles
        .register(AgentRole {
            name: "auditor".into(),
            description: "audit".into(),
            fork_turns: Some(ForkTurns::None),
            ..Default::default()
        })
        .unwrap();
    let calls = [
        ("first", "reviewer"),
        ("middle", "auditor"),
        ("last", "reviewer"),
    ]
    .map(|(name, role)| {
        tool_call(
            name,
            "spawn_agent",
            json!({"task_name":name,"agent_type":role,"message":"review"}),
        )
    });
    let f = HostFixture::new(
        vec![calls_response(calls.into()), completed("done")],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| {
            w.with_role_catalog(roles)
                .with_route_catalog(
                    vec![
                        plain_route("startup", "startup-model", 64000, true),
                        plain_route("local", "org/fast", 64000, true),
                        plain_route("org", "fast", 64000, true),
                        plain_route("org", "slow", 64000, true),
                    ],
                    ThinkingLevel::Medium,
                )
                .with_subagent_origins(builtin_origins(&["startup", "local", "org"]))
        },
    )
    .await;
    let outcome=prompt_outcome(&f.root_handle,"order","派两个 reviewer 并行。第一个问题审 API，reviewer 用 org/fast。第二个问题审 UI，reviewer 用 org/slow。auditor 用 local/org/fast。").await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    for (name, model) in [("first", "fast"), ("middle", "org/fast"), ("last", "slow")] {
        let child = snap_by_path(f.control().as_ref(), &format!("/root/{name}")).await;
        assert_eq!(
            f.store()
                .read_record(&child.session_id)
                .unwrap()
                .creation_config
                .route
                .model_id,
            model
        );
    }
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bash_only_role_cannot_start_unobservable_background_tasks() {
    let mut roles = RoleCatalog::builtin();
    roles
        .register(AgentRole {
            name: "foreground".into(),
            description: "bash only".into(),
            can_background_bash: true,
            allowed_tools: Some(vec!["bash".into()]),
            fork_turns: Some(ForkTurns::None),
            ..Default::default()
        })
        .unwrap();
    let f = HostFixture::new(
        vec![
            calls_response(vec![tool_call(
                "fg",
                "spawn_agent",
                json!({"task_name":"fg","agent_type":"foreground","message":"check"}),
            )]),
            completed("done"),
        ],
        vec![(
            "foreground",
            vec![vec![
                calls_response(vec![tool_call(
                    "attempt",
                    "bash",
                    json!({"command":"true","block_until_ms":0}),
                )]),
                completed("finished"),
            ]],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w.with_role_catalog(roles),
    )
    .await;
    let _ = prompt_outcome(&f.root_handle, "fg", "check").await;
    let child = wait_for_status(f.control().as_ref(), "/root/fg", AgentStatus::Completed).await;
    let record = f.store().read_record(&child.session_id).unwrap();
    assert!(!record.creation_config.can_background_bash);
    let reqs = f.child_probes.lock().unwrap()["foreground"][0].captured_requests();
    let spec = reqs[0].tools.iter().find(|t| t.name == "bash").unwrap();
    assert!(!spec.description.contains("get_task_output"));
    assert!(spec.parameters["properties"]
        .get("block_until_ms")
        .is_none());
    assert!(reqs[1].items.iter().any(|item| matches!(
        item, ConversationItem::ToolResult(t) if t.tool_call_id == "attempt" && t.ok == Some(false)
    )));
    assert!(f.root_handle.list_tree_tasks().await.unwrap().is_empty());
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordered_spawn_models_survive_failed_validation_and_apply_to_retries() {
    let f = HostFixture::new(
        vec![
            // First attempt fails validation (fork_turns='all' with model is forbidden, or invalid task_name).
            calls_response(vec![tool_call(
                "bad",
                "spawn_agent",
                json!({
                    "task_name": "Invalid Name!",
                    "agent_type": "reviewer",
                    "message": "review API"
                }),
            )]),
            // Model retries first reviewer, then spawns second reviewer.
            calls_response(vec![
                tool_call(
                    "first",
                    "spawn_agent",
                    json!({
                        "task_name": "first",
                        "agent_type": "reviewer",
                        "message": "review API"
                    }),
                ),
                tool_call(
                    "second",
                    "spawn_agent",
                    json!({
                        "task_name": "second",
                        "agent_type": "reviewer",
                        "message": "review UI"
                    }),
                ),
            ]),
            completed("done"),
        ],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| {
            w.with_route_catalog(
                vec![
                    plain_route("startup", "startup-model", 64000, true),
                    plain_route("org", "fast", 64000, true),
                    plain_route("org", "slow", 64000, true),
                ],
                ThinkingLevel::Medium,
            )
            .with_subagent_origins(builtin_origins(&["startup", "org"]))
        },
    )
    .await;
    let outcome = prompt_outcome(
        &f.root_handle,
        "retry-order",
        "派两个 reviewer。第一个审 API，reviewer 用 org/fast。第二个审 UI，reviewer 用 org/slow。",
    )
    .await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    for (name, model) in [("first", "fast"), ("second", "slow")] {
        let child = snap_by_path(f.control().as_ref(), &format!("/root/{name}")).await;
        assert_eq!(
            f.store()
                .read_record(&child.session_id)
                .unwrap()
                .creation_config
                .route
                .model_id,
            model
        );
    }
    f.root_handle.shutdown_tree_with_report().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupt_agent_retires_claimed_wake_before_release_once() {
    check_interrupt_before_release(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_cancel_retires_claimed_wake_before_release_once() {
    check_interrupt_before_release(true).await;
}

async fn check_interrupt_before_release(host: bool) {
    let started = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let gf = GatedTreeFixture::new_reliable(
        2,
        WaitBounds::default(),
        vec![completed("root-ok")],
        vec![vec![
            gated_text(started.clone(), finish.clone(), "first"),
            completed("resumed"),
        ]],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let ctrl = gf.control();
    let cancel = CancellationToken::new();
    let target = "/root/held";
    ctrl.spawn_agent(
        "held",
        "retain original context".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "start",
        &cancel,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let before = snap_by_path(ctrl.as_ref(), target).await;
    let first_id = gf
        .manager
        .snapshot(&before.session_id)
        .unwrap()
        .active_turn_id
        .unwrap();
    let queued = ctrl
        .send_agent_message(
            target,
            "discard claimed".into(),
            AgentMessageMode::Queue,
            None,
            "queued",
            &cancel,
        )
        .await
        .unwrap();
    let gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    gf.manager.set_terminal_route_gate(Some(gate.clone()));
    // Pause after provisional taint while T1 is running. Let its settlement
    // claim T2, then complete the interrupt before ReleaseTurn(T1).
    gf.root_handle.begin_idle_checkpoint_for_test(2);
    let interrupt_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    let stop = if host {
        None
    } else {
        gf.manager
            .set_interrupt_test_gate(Some(interrupt_gate.clone()));
        let stop_ctrl = ctrl.clone();
        let stop = tokio::spawn(async move {
            stop_ctrl
                .interrupt_agent(target, None, "stop", &CancellationToken::new())
                .await
        });
        timeout(Duration::from_secs(5), interrupt_gate.entered.notified())
            .await
            .unwrap();
        Some(stop)
    };
    finish.notify_one();
    wait_until("T2 claimed while ReleaseTurn(T1) is held", || {
        gate.entered_count.load(Ordering::SeqCst) > 0
            && gf
                .manager
                .snapshot(&before.session_id)
                .unwrap()
                .active_turn_id
                .is_some_and(|id| id != first_id)
    })
    .await;
    let claimed = gf
        .manager
        .snapshot(&before.session_id)
        .unwrap()
        .active_turn_id
        .unwrap();
    if let Some(stop) = stop {
        gf.manager.set_interrupt_test_gate(None);
        interrupt_gate.release.notify_one();
        let stale = timeout(Duration::from_secs(3), stop)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            stale,
            Err(tools::SubagentError::InvalidArguments(_))
        ));
        assert_eq!(gf.manager.pending_inbox_len(&before.session_id), 1);
        assert_eq!(
            gf.manager
                .snapshot(&before.session_id)
                .unwrap()
                .active_turn_id
                .as_ref(),
            Some(&claimed)
        );
        let receipt = ctrl
            .interrupt_agent(target, None, "stop-claimed", &cancel)
            .await
            .unwrap();
        assert_eq!(receipt.dropped_followups, 1);
    } else {
        let root = gf.root_handle.session_id();
        // A late Ctrl+C for T1 must not retire T2.
        assert_eq!(
            ctrl.cancel_subagent_turn(&root, &before.session_id, Some(&first_id))
                .await
                .unwrap(),
            tools::HostCancelOutcome::StaleOrIdle
        );
        assert_eq!(gf.manager.pending_inbox_len(&before.session_id), 1);
        assert_eq!(
            timeout(
                Duration::from_secs(3),
                ctrl.cancel_subagent_turn(&root, &before.session_id, Some(&claimed))
            )
            .await
            .unwrap()
            .unwrap(),
            tools::HostCancelOutcome::Confirmed
        );
    }
    assert_eq!(gf.manager.pending_inbox_len(&before.session_id), 0);
    assert!(!gf.manager.has_open_agents());
    let after = snap_by_path(ctrl.as_ref(), target).await;
    assert_eq!(after.status, AgentStatus::Completed);
    assert_eq!(after.last_turn_id.as_ref(), Some(&first_id));
    assert_eq!(after.task_line, before.task_line);
    assert!(gf
        .root_handle
        .open_checkpoint_taints()
        .unwrap_or_default()
        .is_empty());
    let probe = gf.child_probes.lock().unwrap()[0].clone();
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    gf.manager.set_terminal_route_gate(None);
    gate.release.notify_waiters();
    wait_until_async("T1 and one cancelled T2 result", || async {
        gf.root_chat.items().await.unwrap().iter().filter(|item| matches!(item,
            ConversationItem::AgentMessage(m) if m.sender_path == target && m.kind == AgentMessageKind::TurnResult)).count() >= 2
    }).await;
    let items = gf.root_chat.items().await.unwrap();
    let results: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(m) if m.sender_path == target => Some(m),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2);
    assert!(results.iter().any(|m| m.turn_id.as_ref() == Some(&claimed)
        && m.body.contains(&queued.message_id)
        && m.body.contains("cancelled")));
    let rows = ctrl.list_agents(Some(target)).await.unwrap();
    assert_eq!(rows.agents[0].last_turn_id.as_ref(), Some(&first_id));
    assert_eq!(rows.agents[0].last_message.as_deref(), Some("first"));
    let wait = ctrl.wait_agent(1000, &cancel).await.unwrap();
    assert_eq!(wait.message.matches(&queued.message_id).count(), 1);
    ctrl.send_agent_message(
        target,
        "resume explicitly".into(),
        AgentMessageMode::Steer,
        None,
        "fresh",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_settled_message(ctrl.as_ref(), target, AgentStatus::Completed, "resumed").await;
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 2);
    let context = format!("{:?}", requests[1].items);
    assert!(
        context.contains("retain original context")
            && context.contains("resume explicitly")
            && !context.contains("discard claimed")
    );
    gf.manager.shutdown_descendants().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupt_agent_stops_admitted_human_turn_before_release() {
    check_human_interrupt_before_release(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_cancel_stops_admitted_human_turn_before_release() {
    check_human_interrupt_before_release(true).await;
}

async fn check_human_interrupt_before_release(host: bool) {
    let started = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let gf = GatedTreeFixture::new_reliable(
        2,
        WaitBounds::default(),
        vec![completed("root-ok")],
        vec![vec![
            gated_text(started.clone(), finish.clone(), "first"),
            completed("fresh"),
        ]],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let ctrl = gf.control();
    let cancel = CancellationToken::new();
    let target = "/root/held";
    ctrl.spawn_agent(
        "held",
        "first".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "start",
        &cancel,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let sid = snap_by_path(ctrl.as_ref(), target).await.session_id;
    let root = gf.root_handle.session_id();
    let gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    gf.manager.set_terminal_route_gate(Some(gate.clone()));
    finish.notify_one();
    wait_until("T1 finished but ReleaseTurn still held", || {
        gate.entered_count.load(Ordering::SeqCst) > 0
            && gf.manager.snapshot(&sid).unwrap().status == AgentStatus::Completed
    })
    .await;
    let tools::SubagentUserSubmitOutcome::StartedTurn { turn_id } = gf
        .manager
        .submit_user_message(&root, &sid, "held human prompt".into(), vec![], None)
        .await
        .unwrap()
    else {
        panic!("expected admitted human turn")
    };
    ctrl.send_agent_message(
        target,
        "discard followup".into(),
        AgentMessageMode::Queue,
        None,
        "queued",
        &cancel,
    )
    .await
    .unwrap();
    if host {
        assert_eq!(
            ctrl.cancel_subagent_turn(&root, &sid, Some(&turn_id))
                .await
                .unwrap(),
            tools::HostCancelOutcome::Confirmed
        );
    } else {
        let receipt = timeout(
            Duration::from_secs(3),
            ctrl.interrupt_agent(target, None, "stop", &cancel),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(receipt.dropped_followups, 1);
    }
    let stopped = gf.manager.snapshot(&sid).unwrap();
    assert_eq!(stopped.status, AgentStatus::Interrupted);
    assert_eq!(stopped.last_turn_id, Some(turn_id));
    assert!(!gf.manager.has_open_agents());
    gf.manager.set_terminal_route_gate(None);
    gate.release.notify_waiters();
    ctrl.send_agent_message(
        target,
        "resume".into(),
        AgentMessageMode::Steer,
        None,
        "resume",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_settled_message(ctrl.as_ref(), target, AgentStatus::Completed, "fresh").await;
    let requests = gf.child_probes.lock().unwrap()[0].captured_requests();
    assert_eq!(requests.len(), 2);
    let context = format!("{:?}", requests[1].items);
    assert!(
        context.contains("resume")
            && !context.contains("held human prompt")
            && !context.contains("discard followup")
    );
    gf.manager.shutdown_descendants().await.unwrap();
}

#[tokio::test]
async fn cancel_parallel_kill_preserves_the_confirmed_stop_receipt() {
    let start = Arc::new(Notify::new());
    let (tx, rx) = oneshot::channel();
    let f = HostFixture::new(
        vec![
            calls_response(vec![tool_call(
                "bg",
                "bash",
                json!({
                    "command":"trap '' TERM; echo ready > started; sleep 9", "block_until_ms":0
                }),
            )]),
            ScriptedResponse::DeferredEvents {
                started: start.clone(),
                events: rx,
            },
            ScriptedResponse::HangUntilCancel,
        ],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;
    let h = &f.root_handle;
    let tasks = h.tasks().unwrap();
    let turn = begin_prompt(h, "p", "go");
    timeout(Duration::from_secs(5), start.notified())
        .await
        .unwrap();
    wait_until("child has installed its TERM trap", || {
        f.cwd.join("started").exists()
    })
    .await;
    let id = tasks.running_snapshots()[0].id.clone();
    let ScriptedResponse::Events(events) = calls_response(vec![
        tool_call("kill", "kill_task", json!({"task_id":id})),
        tool_call("read", "read_file", json!({"file_path":"started"})),
    ]) else {
        unreachable!()
    };
    tx.send(events).unwrap();
    timeout(Duration::from_secs(5), async {
        while tasks.stop_reason(&id).is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let (respond_to, ack) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to,
    });
    timeout(Duration::from_secs(5), ack).await.unwrap().unwrap();
    assert_eq!(turn.await.unwrap(), TurnOutcome::Cancelled);
    assert!(h.items().await.unwrap().iter().any(|row| matches!(row,
        ConversationItem::ToolResult(r) if r.tool_call_id == "kill" && r.outcome == Some(InvocationOutcome::Succeeded)
    )));
    assert_eq!(
        tasks.record_snapshot(&id).unwrap().termination,
        Some(tools::TerminationReason::ModelStopped)
    );
    h.retire().await.unwrap();
}

#[tokio::test]
async fn cancel_parallel_spawn_preserves_accepted_child_receipt() {
    let release = Arc::new(Notify::new());
    let f = HostFixture::new(
        vec![
            calls_response(vec![
                tool_call(
                    "spawn",
                    "spawn_agent",
                    json!({"task_name":"worker","message":"go","fork_turns":"none"}),
                ),
                tool_call("read", "read_file", json!({"file_path":"missing"})),
            ]),
            ScriptedResponse::HangUntilCancel,
        ],
        vec![(
            "default",
            vec![vec![gated_text(
                Arc::new(Notify::new()),
                release.clone(),
                "child finished",
            )]],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;
    // Cancel on the first published Running event, before the coordinator
    // necessarily sees the spawn receipt.
    let mut events = f.root_handle.subscribe().unwrap();
    let h = f.root_handle.clone();
    let (respond_to, ack) = oneshot::channel();
    let watcher = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if matches!(event,SessionEvent::SubagentUpdated{snapshot} if snapshot.status == AgentStatus::Running && snapshot.canonical_path == "/root/worker")
            {
                h.send(SessionCommand::Cancel {
                    drop_queue: true,
                    quiet_drop: true,
                    respond_to,
                });
                return;
            }
        }
    });
    let turn = begin_prompt(&f.root_handle, "p", "go");
    timeout(Duration::from_secs(5), ack).await.unwrap().unwrap();
    watcher.await.unwrap();
    assert_eq!(turn.await.unwrap(), TurnOutcome::Cancelled);
    release.notify_one();
    wait_for_settled_message(
        f.control().as_ref(),
        "/root/worker",
        AgentStatus::Completed,
        "child finished",
    )
    .await;
    assert!(f.root_handle.items().await.unwrap().iter().any(|i|matches!(i,
        ConversationItem::ToolResult(r) if r.tool_call_id == "spawn" && r.outcome == Some(InvocationOutcome::Succeeded)
        && r.content.contains("/root/worker")
    )));
    f.root_handle.retire().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_parent_receipt_sampling() {
    let f = HostFixture::new(
        vec![
            completed("initial"),
            compact_summary("summary"),
            completed("received"),
        ],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;
    assert!(matches!(
        prompt_outcome(&f.root_handle, "initial", "initial").await,
        TurnOutcome::Completed { .. }
    ));
    let draft:protocol::AgentMessageDraft=serde_json::from_value(json!({
        "message_id":"turn-result:worker:review","sender_session_id":"worker","sender_path":"/root/worker",
        "recipient_session_id":f.root_handle.session_id(),"recipient_path":"/root","kind":"turn_result","turn_id":"review","status":"completed",
        "body":json!({"result":"验证".repeat(3500)}).to_string(),
        "background_tasks":{"owner_agent_path":"/root/worker","reason":"missing_report","unresolved":[{"task_id":"b-42","status":"running"}]}
    })).unwrap();
    let seq = f
        .root_chat
        .append_agent_message(draft.clone())
        .await
        .unwrap()
        .notice_seq;
    let original = draft.into_item(seq);
    let (tx, rx) = oneshot::channel();
    f.root_handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    assert_eq!(
        timeout(Duration::from_secs(10), rx).await.unwrap().unwrap(),
        Ok(true)
    );
    // Force a summary-only working tail even when the first compact retained the last row.
    let snapshot = f.root_chat.snapshot_for_compact().await.unwrap();
    let mut candidate = f.root_chat.items().await.unwrap().to_vec();
    candidate.retain(|i| !matches!(i, ConversationItem::AgentMessage(_)));
    let compacted = f
        .root_chat
        .commit_compact(
            snapshot,
            candidate,
            chat::CompactCommitBudget {
                context_window: u64::MAX,
                estimate: Arc::new(|_| 1),
            },
        )
        .await
        .unwrap();
    assert!(!compacted
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::AgentMessage(_))));
    assert_eq!(
        f.root_chat.pending_results().await.unwrap(),
        [original.clone()]
    );
    assert!(matches!(
        prompt_outcome(&f.root_handle, "next", "next").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = f.root_probe.captured_requests();
    assert_eq!(
        requests
            .last()
            .unwrap()
            .items
            .iter()
            .filter(|i| matches!(i,ConversationItem::AgentMessage(m) if m==&original))
            .count(),
        1
    );
    assert!(f.root_chat.pending_results().await.unwrap().is_empty());
    let meta = read_meta(&meta_path_for(&f.root_path)).unwrap().unwrap();
    assert_eq!(
        meta.result_receipts[&original.message_id],
        original.result_receipt().unwrap()
    );
    assert!(serde_json::to_value(&meta)
        .unwrap()
        .get("observations")
        .is_none());
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_invalidated_report_child_interrupt() {
    interrupted_child_task().await;
}

pub(super) async fn interrupted_child_task(
) -> (protocol::AgentMessageItem, tools::TaskRecordSnapshot) {
    let started = Arc::new(Notify::new());
    let f = HostFixture::new(
        vec![],
        vec![(
            "default",
            vec![vec![
                calls_response(vec![tool_call(
                    "start",
                    "bash",
                    json!({"command":"sleep 60","block_until_ms":0}),
                )]),
                ScriptedResponse::Events(vec![
                    SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: "已修复".into(),
                    },
                    SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("已修复", vec![]),
                    },
                ]),
                gated_text(started.clone(), Arc::new(Notify::new()), "discard"),
            ]],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;
    let ctrl = f.control();
    let cancel = CancellationToken::new();
    f.root_handle.begin_idle_checkpoint_for_test(1);
    // This P0 control intentionally has no eligible receiver.
    let _parent_busy = f
        .root_handle
        .tool_bridge()
        .unwrap()
        .try_pause_commands()
        .unwrap();
    ctrl.spawn_agent(
        "worker",
        "verify".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-w",
        &cancel,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("child published before correction");
    assert!(ctrl
        .interrupt_agent("/root/worker", None, "model-stop", &cancel)
        .await
        .is_err());
    ctrl.cancel_agent("/root/worker").await.unwrap();
    let row = ctrl
        .list_agents(Some("/root/worker"))
        .await
        .unwrap()
        .agents
        .remove(0);
    let last_message = row.last_message.unwrap_or_default();
    assert!(!last_message.contains("已修复"));
    wait_until_async("interrupted result", || async {
        f.read_agent_messages_on_root()
            .await
            .iter()
            .any(|m| m.turn_id == row.last_turn_id)
    })
    .await;
    let msgs = f.read_agent_messages_on_root().await;
    let matching: Vec<_> = msgs
        .iter()
        .filter(|m| m.turn_id == row.last_turn_id)
        .collect();
    assert_eq!(matching.len(), 1);
    assert!(!matching[0].body.contains("已修复"));
    assert_eq!(
        matching[0].status,
        Some(protocol::AgentTurnStatus::Interrupted)
    );
    assert_eq!(
        matching[0]
            .background_tasks
            .as_ref()
            .unwrap()
            .unresolved
            .len(),
        1
    );
    let child = f.observed(&matching[0].sender_session_id);
    let message = matching[0].clone();
    let id = &message.background_tasks.as_ref().unwrap().unresolved[0].task_id;
    assert!(f.root_handle.tasks().unwrap().record_snapshot(id).is_none());
    let live = child.tasks.unwrap().record_snapshot(id).unwrap();
    f.root_handle.shutdown().await.unwrap();
    let records = tools::TaskLogStore::recover_persisted_tasks(&child.session_path).unwrap();
    let record = records.into_iter().find(|r| r.id == *id).unwrap();
    assert_eq!(live.provenance, record.provenance);
    (message, record)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_invalidated_report_child_exhausted() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut scripts = vec![calls_response(vec![tool_call(
        "verification",
        "bash",
        json!({"command":"ps -o pgid= -p $$ > child-group; sleep 60","block_until_ms":0}),
    )])];
    scripts.push(gated_text(started.clone(), release.clone(), "已修复"));
    scripts.extend((0..98).map(|_| completed("已修复")));
    let f = HostFixture::new(
        vec![],
        vec![("default", vec![scripts])],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;
    let ctrl = f.control();
    let cancel = CancellationToken::new();
    f.root_handle.begin_idle_checkpoint_for_test(1);
    // This P0 control intentionally has no eligible receiver.
    let _parent_busy = f
        .root_handle
        .tool_bridge()
        .unwrap()
        .try_pause_commands()
        .unwrap();
    ctrl.spawn_agent(
        "worker",
        "verify".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-w",
        &cancel,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let path = f.cwd.join("child-group");
    let read_group = || {
        std::fs::read_to_string(&path)
            .ok()?
            .trim()
            .parse::<i32>()
            .ok()
    };
    wait_until("child process group", || read_group().is_some()).await;
    let group = read_group().unwrap();
    assert!(group > 1);
    // SAFETY: signal zero only probes the background process group.
    assert_eq!(unsafe { libc::kill(-group, 0) }, 0);
    release.notify_one();
    let snapshot = wait_for_status(ctrl.as_ref(), "/root/worker", AgentStatus::Errored).await;
    let id = snapshot.last_turn_id.unwrap();
    wait_until_async("errored result", || async {
        f.read_agent_messages_on_root()
            .await
            .iter()
            .any(|m| m.turn_id.as_ref() == Some(&id))
    })
    .await;
    let mail = f.read_agent_messages_on_root().await;
    let results: Vec<_> = mail
        .iter()
        .filter(|m| m.turn_id.as_ref() == Some(&id))
        .collect();
    assert_eq!(results.len(), 1);
    let result = results[0];
    assert_eq!(result.status, Some(protocol::AgentTurnStatus::Errored));
    assert!(
        result
            .body
            .contains("Background task verification incomplete.")
            && !result.body.contains("已修复")
    );
    assert_eq!(
        f.child_probes.lock().unwrap()["default"][0]
            .captured_requests()
            .len(),
        100
    );
    let report = result.background_tasks.as_ref().unwrap();
    assert_eq!(
        report.reason,
        Some(protocol::BackgroundReportReason::MaxTurns)
    );
    assert_eq!(report.unresolved.len(), 1);
    assert_eq!(report.owner_agent_path, "/root/worker");
    let frozen = &report.unresolved[0];
    assert_eq!(frozen.phase, Some(protocol::BackgroundReportPhase::Running));
    assert_eq!(frozen.termination_reason, None);
    let child = f.observed(&result.sender_session_id);
    let actual = child
        .tasks
        .unwrap()
        .record_snapshot(&frozen.task_id)
        .unwrap();
    assert_eq!(
        actual.confirmed_termination(),
        Some(&tools::TerminationReason::SessionClosed)
    );
    assert!(!actual.cleanup_unconfirmed && actual.delivery.is_none());
    // SAFETY: probe before host shutdown can perform any additional cleanup.
    assert_eq!(unsafe { libc::kill(-group, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    let wait = ctrl.wait_agent(1000, &cancel).await.unwrap();
    assert!(
        wait.message.contains(&format!("turn {id} (errored)")),
        "{}",
        wait.message
    );
    let row = ctrl
        .list_agents(Some("/root/worker"))
        .await
        .unwrap()
        .agents
        .remove(0);
    assert_eq!(row.last_turn_id.as_ref(), Some(&id));
    assert!(!row.last_message.unwrap_or_default().contains("已修复"));
    f.root_handle.shutdown().await.unwrap();
}

// Exercise alerts after a provider refusal without relying on the hard-limit
// path, which owns cleanup of processes launched in the failed turn.
fn refuse_with_running_task() -> ScriptedResponse {
    let mut response = ConversationResponse::with_items(vec![]);
    response.stop_reason = Some(protocol::StopReason::ProviderRefusal);
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

#[tokio::test]
async fn bg_contract_child_stall_does_not_wake_parent_or_discharge_verification() {
    let (parked, ready, _keep_open) = deferred_call();
    let script = vec![
        calls_response(vec![tool_call(
            "long-test",
            "bash",
            json!({"command":"printf waiting; sleep 60", "block_until_ms":0}),
        )]),
        completed("premature"),
        completed("premature"),
        completed("premature"),
        parked,
    ];
    let f = background_worker(script).await;
    let ctrl = f.control();
    let cancel = CancellationToken::new();
    timeout(Duration::from_secs(6), ready.notified())
        .await
        .unwrap();
    let worker = snap_by_path(ctrl.as_ref(), WORKER).await;
    assert_eq!(worker.status, AgentStatus::Running);
    let owner = f.observed(&worker.session_id).tasks.clone().unwrap();
    let id = owner.running_snapshots()[0].id.clone();
    let qualified = format!("{WORKER}:{id}");
    let parent = f.root_handle.tasks().unwrap();
    wait_until("test emitted initial output", || {
        owner.snapshot(&id).unwrap().output.contains("waiting")
    })
    .await;

    // Busy owner has not polled this registry. A parent cannot discharge the obligation.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(121)).await;
    let alert = ctrl.wait_agent(1000, &cancel).await.unwrap();
    tokio::time::resume();
    assert!(alert.timed_out, "{}", alert.message);
    assert!(owner.stall(&id).unwrap().2);
    let output = call_coord_tool(
        TaskOutputTool {
            tasks: parent.clone(),
        },
        &f.cwd,
        None,
        "read-child",
        json!({"task_ids":[qualified], "timeout":0}),
    )
    .await;
    assert!(
        output.ok && output.prompt_text.contains("waiting"),
        "{}",
        output.prompt_text
    );
    assert!(output.task_observations.is_empty());
    assert!(!output.prompt_text.contains("progress_version"));
    let refused = call_coord_tool(
        KillTaskTool { tasks: parent },
        &f.cwd,
        None,
        "stop-child",
        json!({"task_id":qualified}),
    )
    .await;
    assert!(!refused.ok && refused.task_observations.is_empty());
    assert_eq!(owner.stop_reason(&id), None);
    assert_eq!(owner.kill(&id).await, tools::KillOutcome::Killed);
    let record = owner.record_snapshot(&id).unwrap();
    assert_eq!(
        record.termination,
        Some(tools::TerminationReason::UserStopped)
    );
    assert!(record.delivery.is_none());
    assert!(owner.running_snapshots().is_empty());
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn bg_contract_resumed_child_refuses_stale_stop_and_exits_naturally() {
    let (parked, ready, _keep_open) = deferred_call();
    let dir = tempfile::tempdir().unwrap();
    let resume = dir.path().join("resume");
    let finish = dir.path().join("finish");
    let command = format!(
        "printf start; while [ ! -f '{}' ]; do sleep 0.02; done; printf progress; while [ ! -f '{}' ]; do sleep 0.02; done; exit 0",
        resume.display(), finish.display()
    );
    let f = background_worker(vec![
        calls_response(vec![tool_call(
            "slow",
            "bash",
            json!({"command":command,"block_until_ms":0}),
        )]),
        completed("early"),
        completed("early"),
        completed("early"),
        parked,
    ])
    .await;
    let ctrl = f.control();
    let cancel = CancellationToken::new();
    timeout(Duration::from_secs(6), ready.notified())
        .await
        .unwrap();
    let worker = snap_by_path(ctrl.as_ref(), WORKER).await;
    assert_eq!(worker.status, AgentStatus::Running);
    let owner = f.observed(&worker.session_id).tasks.clone().unwrap();
    let id = owner.running_snapshots()[0].id.clone();
    let parent = f.root_handle.tasks().unwrap();
    let address = format!("{WORKER}:{id}");
    wait_until("command began", || {
        owner.snapshot(&id).unwrap().output.contains("start")
    })
    .await;

    tokio::time::pause();
    for _ in 0..2 {
        tokio::time::advance(Duration::from_secs(121)).await;
        tokio::task::yield_now().await;
    }
    let alert = ctrl.wait_agent(1000, &cancel).await.unwrap();
    assert!(alert.timed_out);
    assert_eq!(owner.stall(&id).unwrap().0.stall_count, 2);
    tokio::time::advance(Duration::from_secs(121)).await;
    tokio::task::yield_now().await;
    tokio::time::resume();
    std::fs::write(resume, "").unwrap();
    wait_until("progress after silence", || {
        owner.snapshot(&id).unwrap().output.contains("progress")
    })
    .await;
    assert!(ctrl.wait_agent(50, &cancel).await.unwrap().timed_out);
    for (registry, task) in [(parent, &address), (owner.clone(), &id)] {
        {
            let args = json!({"task_id":task});
            let result = call_coord_tool(
                KillTaskTool {
                    tasks: registry.clone(),
                },
                &f.cwd,
                None,
                "delayed-stop",
                args,
            )
            .await;
            assert!(
                !result.ok && result.prompt_text.contains("Stop refused"),
                "{result:?}"
            );
            assert!(result.task_observations.is_empty());
            assert_eq!(owner.stop_reason(&id), None);
        }
    }
    std::fs::write(finish, "").unwrap();
    wait_until("normal exit", || owner.running_snapshots().is_empty()).await;
    let record = owner.record_snapshot(&id).unwrap();
    assert_eq!(
        record.termination,
        Some(tools::TerminationReason::Exited(0))
    );
    assert!(record.delivery.is_none());
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn bg_contract_terminal_revokes_unread_stall_without_consuming_completion() {
    let f = background_worker(vec![completed("ready")]).await;
    let ctrl = f.control();
    let cancel = CancellationToken::new();
    let worker = wait_for_status(ctrl.as_ref(), WORKER, AgentStatus::Completed).await;
    let owner = f.observed(&worker.session_id).tasks.clone().unwrap();
    let initial = ctrl.wait_agent(1000, &cancel).await.unwrap();
    assert!(initial.message.contains("completed"));
    tokio::time::pause();
    let id = owner.register_reserved(
        owner.reserve_capacity().unwrap(),
        "job".into(),
        1,
        Default::default(),
        None,
    );
    tokio::time::advance(Duration::from_secs(121)).await;
    tokio::task::yield_now().await;
    let snapshot = owner
        .wait_all_with_reason(std::slice::from_ref(&id), 0, &cancel)
        .await;
    assert!(snapshot.items[0].progress.unwrap().stalled);
    owner.commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None);
    let wait = ctrl.wait_agent(50, &cancel).await.unwrap();
    tokio::time::resume();
    assert!(wait.timed_out, "stale alert after exit: {wait:?}");
    let final_state = owner.record_snapshot(&id).unwrap();
    assert_eq!(
        final_state.termination,
        Some(tools::TerminationReason::Exited(0))
    );
    assert!(final_state.delivery.is_none());
    f.root_handle.shutdown().await.unwrap();
}

const WORKER: &str = "/root/worker";

fn barrier_bash(dir: &Path, name: &str, code: u8) -> ScriptedResponse {
    let command = format!(
        r#"sh -c 'touch "$1.ready"; while [ ! -f "$1.release" ]; do sleep 0.02; done; exit {code}' sh '{}/{name}'"#,
        dir.display()
    );
    let args = json!({"command":command, "block_until_ms":0});
    calls_response(vec![tool_call(name, "bash", args)])
}

async fn background_worker(script: Vec<ScriptedResponse>) -> HostFixture {
    // P0 control: the parent cannot receive live commands. No production
    // strategy flag or task-label exception is involved.
    let mut f = HostFixture::new(
        vec![completed("reviewed")],
        vec![("default", vec![script])],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| {
            w.with_wait_bounds(WaitBounds {
                min_ms: 20,
                default_ms: 100,
                max_ms: 1000,
            })
        },
    )
    .await;
    f.root_handle.begin_idle_checkpoint_for_test(1);
    f._p0_no_receiver = Some(
        f.root_handle
            .tool_bridge()
            .unwrap()
            .try_pause_commands()
            .unwrap(),
    );
    spawn_worker(f.control().as_ref()).await;
    f
}

async fn spawn_worker(ctrl: &dyn AgentControl) {
    ctrl.spawn_agent(
        "worker",
        "verify".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "spawn-worker",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
}

async fn worker_result(f: &HostFixture, body: &str) -> AgentMessageItem {
    worker_result_on(&f.root_handle, f.control().as_ref(), body).await
}

async fn worker_result_on(
    root: &SessionHandle,
    ctrl: &dyn AgentControl,
    body: &str,
) -> AgentMessageItem {
    let snap = wait_for_settled_message(ctrl, WORKER, AgentStatus::Completed, body).await;
    let turn = snap.last_turn_id.unwrap();
    let matches_turn = |m: &&AgentMessageItem| {
        m.sender_session_id == snap.session_id && m.turn_id.as_ref() == Some(&turn)
    };
    wait_until_async("parent history", || async {
        agent_messages(root).await.iter().any(|m| matches_turn(&m))
    })
    .await;
    let mail = agent_messages(root).await;
    let results: Vec<_> = mail.iter().filter(matches_turn).collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].body, body);
    assert_eq!(
        results[0].status,
        Some(protocol::AgentTurnStatus::Completed)
    );
    results[0].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_e2e_service_exit_boundary() {
    let legacy1 = Arc::new(Notify::new());
    let legacy1_release = Arc::new(Notify::new());
    let dir = tempfile::tempdir().unwrap();
    let f = GatedTreeFixture::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![vec![
            barrier_bash(dir.path(), "verify", 7),
            gated_text(legacy1.clone(), legacy1_release.clone(), "已启动"),
            completed("read exit"),
        ]],
        Arc::new(AtomicPermission::allow_all()),
    )
    .await;
    let ctrl = f.control();
    spawn_worker(ctrl.as_ref()).await;
    wait_until("ready", || dir.path().join("verify.ready").exists()).await;
    let snap = snap_by_path(ctrl.as_ref(), WORKER).await;
    let tasks = f.observed(&snap.session_id).tasks.unwrap();
    let id = tasks.running_snapshots()[0].id.clone();
    timeout(Duration::from_secs(5), legacy1.notified())
        .await
        .unwrap();
    tasks.restore_legacy_services_for_test(1);
    legacy1_release.notify_one();
    assert!(tasks.record_snapshot(&id).unwrap().detached);
    let first = worker_result_on(&f.root_handle, ctrl.as_ref(), "已启动").await;
    let report = first.background_tasks.as_ref().unwrap();
    assert_eq!(report.detached_running[0].task_id, id);
    let cancel = CancellationToken::new();
    assert!(!ctrl.wait_agent(500, &cancel).await.unwrap().timed_out);
    let parked = Arc::new(Notify::new());
    let fire = Arc::new(Notify::new());
    f.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(parked.clone()),
        timeout_fire: Some(fire.clone()),
        ..Default::default()
    });
    let wait = ctrl.wait_agent(30_000, &cancel);
    tokio::pin!(wait);
    // The wall-clock timeout only guards the test. The manager deadline is
    // manually released after the real process waiter publishes exit 7.
    let passive_exit = async {
        tokio::select! {
            biased;
            early = &mut wait => panic!("stale activity before parking: {early:?}"),
            _ = parked.notified() => {}
        }
        std::fs::write(dir.path().join("verify.release"), "").unwrap();
        let terminal = tokio::select! {
            biased;
            early = &mut wait => panic!("parent woke during passive exit: {early:?}"),
            terminal = tasks.wait(&id, 5000) => terminal.unwrap(),
        };
        assert!(matches!(terminal.status, TaskStatus::Exited(7)));
        assert_eq!(agent_messages(&f.root_handle).await, [first]);
        fire.notify_one();
        assert!(wait.await.unwrap().timed_out);
    };
    timeout(Duration::from_secs(10), passive_exit)
        .await
        .expect("passive exit and controlled wait timeout");
    f.manager.set_wait_hooks(WaitTestHooks::default());
    let probe = f.child_probes.lock().unwrap()[0].clone();
    assert_eq!(probe.captured_requests().len(), 2);
    ctrl.send_agent_message(
        WORKER,
        "inspect".into(),
        AgentMessageMode::Steer,
        None,
        "inspect",
        &cancel,
    )
    .await
    .unwrap();
    let next = worker_result_on(&f.root_handle, ctrl.as_ref(), "read exit").await;
    assert!(next.background_tasks.is_none());
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].items.iter().any(|i|matches!(i,ConversationItem::BackgroundTaskNotice(n) if n.entries.iter().any(|e| e.task_id==id && e.exit_code==Some(7)))));
    f.manager.shutdown_descendants().await.unwrap();
    f.root_handle.shutdown().await.unwrap();
}

fn deferred_call() -> (
    ScriptedResponse,
    Arc<Notify>,
    oneshot::Sender<Vec<SamplingEvent>>,
) {
    let started = Arc::new(Notify::new());
    let (tx, events) = oneshot::channel();
    (
        ScriptedResponse::DeferredEvents {
            started: started.clone(),
            events,
        },
        started,
        tx,
    )
}

fn answer_call(tx: oneshot::Sender<Vec<SamplingEvent>>, call: ToolCall) {
    tx.send(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant("", vec![call]),
    }])
    .unwrap();
}

async fn parent_reads_once(f: &HostFixture, result: &AgentMessageItem) {
    assert!(matches!(
        prompt_outcome(&f.root_handle, "review", "review").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = f.root_probe.captured_requests();
    assert_eq!(requests.len(), 1);
    let matching: Vec<_> = requests[0]
        .items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(m) if m.message_id == result.message_id => Some(m),
            _ => None,
        })
        .collect();
    assert_eq!(matching, [result]);
    assert!(f.root_chat.pending_results().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_e2e_full_fork_isolates_running_parent_task() {
    let dir = tempfile::tempdir().unwrap();
    let (keep, awaiting, reply) = deferred_call();
    let (keep_again, _, reply_again) = deferred_call();
    let check_access = Arc::new(Notify::new());
    let f = HostFixture::new(
        vec![
            barrier_bash(dir.path(), "verify", 7),
            keep,
            calls_response(vec![tool_call(
                "fork",
                "spawn_agent",
                json!({"task_name":"worker","message":"check access","fork_turns":"all"}),
            )]),
            keep_again,
            // Only the parent's background wake should see the exit. Ask the same
            // child to sample again so a misrouted, pending notice would surface.
            calls_response(vec![tool_call(
                "follow-up",
                "send_agent_message",
                json!({"target":WORKER,"mode":"queue","message":"check again"}),
            )]),
            completed("exit reviewed"),
        ],
        vec![(
            "fork:all",
            vec![vec![
                gated_calls(
                    Arc::new(Notify::new()),
                    check_access.clone(),
                    vec![
                        tool_call(
                            "child-read",
                            "get_task_output",
                            json!({"task_ids":["__DYNAMIC_TASK_ID__"],"timeout":0}),
                        ),
                        tool_call(
                            "child-stop",
                            "kill_task",
                            json!({"task_id":"__DYNAMIC_TASK_ID__"}),
                        ),
                    ],
                ),
                completed("access checked"),
                completed("checked again"),
            ]],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;

    let start = begin_prompt(&f.root_handle, "start", "start verification");
    timeout(Duration::from_secs(6), awaiting.notified())
        .await
        .unwrap();
    wait_until("verification ready", || {
        dir.path().join("verify.ready").exists()
    })
    .await;
    let tasks = f.root_handle.tasks().unwrap();
    let id = tasks.running_snapshots()[0].id.clone();
    let task = tasks.record_snapshot(&id).unwrap();
    assert!(!task.detached);
    assert_eq!(task.owner_session_id, Some(f.root_handle.session_id()));
    let origin = task.provenance.as_ref().unwrap();
    assert_eq!(origin.origin_session_id, f.root_handle.session_id());
    assert_eq!(origin.origin_agent_path, "/root");
    assert_eq!(origin.started_turn_id, "start");
    for (message, tx) in [
        ("verification started", reply),
        ("worker started", reply_again),
    ] {
        tx.send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                json!({"answer":message,"retain_task_ids":[id]}).to_string(),
                vec![],
            ),
        }])
        .unwrap();
    }
    assert!(matches!(
        timeout(Duration::from_secs(8), start)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));
    f.set_dynamic_task_id(id.clone());

    assert!(matches!(
        prompt_outcome(&f.root_handle, "fork", "delegate").await,
        TurnOutcome::Completed { .. }
    ));
    // The child must finish before we let the ordinary parent task exit.
    check_access.notify_one();
    let first = worker_result(&f, "access checked").await;
    assert!(first.background_tasks.is_none());
    let child_tasks = f.observed(&first.sender_session_id).tasks.unwrap();
    assert!(child_tasks.record_snapshot(&id).is_none());
    let probe = f.child_probes.lock().unwrap()["default:all"][0].clone();
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].items.iter().any(|item| matches!(item,
        ConversationItem::ToolResult(r) if r.tool_call_id == "verify" && r.content.contains(&id)
    )));
    let missing = format!("Task {id} not found");
    for call in ["child-read", "child-stop"] {
        assert!(
            requests[1].items.iter().any(|item| matches!(item,
                ConversationItem::ToolResult(r) if r.tool_call_id == call
                    && r.ok == Some(false) && r.content.contains(&missing)
            )),
            "{call} must reject the inherited task ID"
        );
    }
    assert!(tasks.running_snapshots().iter().any(|task| task.id == id));
    assert!(tasks.record_snapshot(&id).unwrap().delivery.is_none());

    std::fs::write(dir.path().join("verify.release"), "").unwrap();
    let second = worker_result(&f, "checked again").await;
    assert_eq!(second.sender_session_id, first.sender_session_id);
    assert!(second.background_tasks.is_none());
    let proof = tasks.record_snapshot(&id).unwrap().delivery.unwrap();
    assert_eq!(
        proof.owner_session_id.as_ref(),
        Some(&f.root_handle.session_id())
    );
    let parent_requests = f.root_probe.captured_requests();
    assert!(parent_requests
        .iter()
        .flat_map(|req| &req.items)
        .any(|item| matches!(
            item,
            ConversationItem::BackgroundTaskNotice(n) if n.entries.iter().any(|e|
                e.task_id == id && e.exit_code == Some(7)
            )
        )));
    assert!(child_tasks.record_snapshot(&id).is_none());
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].items.iter().any(|item| matches!(item,
        ConversationItem::AgentMessage(m) if m.kind == AgentMessageKind::Followup
            && m.body == "check again"
    )));
    assert!(!requests
        .iter()
        .flat_map(|req| &req.items)
        .any(|item| matches!(item,
            ConversationItem::BackgroundTaskNotice(n) if n.entries.iter().any(|e| e.task_id == id)
        )));
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_e2e_verification_gate() {
    for code in [7, 0] {
        let dir = tempfile::tempdir().unwrap();
        let (wait, started, tx) = deferred_call();
        let answer = format!("verification exit {code}");
        let f = background_worker(vec![
            barrier_bash(dir.path(), "verify", code),
            completed("已修复"),
            wait,
            completed(&answer),
        ])
        .await;
        timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        wait_until("ready", || dir.path().join("verify.ready").exists()).await;
        let ctrl = f.control();
        let snap = snap_by_path(ctrl.as_ref(), WORKER).await;
        assert_eq!(snap.status, AgentStatus::Running);
        assert!(f.read_agent_messages_on_root().await.is_empty());
        let child = f.observed(&snap.session_id);
        let tasks = child.tasks.unwrap();
        let id = tasks.running_snapshots()[0].id.clone();
        assert!(!tasks.record_snapshot(&id).unwrap().detached);
        let probe = f.child_probes.lock().unwrap()["default"][0].clone();
        let requests = probe.captured_requests();
        assert_eq!(requests.len(), 3);
        assert!(requests[2].items.iter().any(|i|matches!(i,ConversationItem::SystemReminder(r) if r.content.contains(&id)&&r.content.contains("Reminder 1."))));
        answer_call(
            tx,
            tool_call(
                "wait",
                "get_task_output",
                json!({"task_ids":[id],"timeout":5000}),
            ),
        );
        wait_until("positive wait registered", || tasks.has_active_waiters(&id)).await;
        std::fs::write(dir.path().join("verify.release"), "").unwrap();
        let result = worker_result(&f, &answer).await;
        let requests = probe.captured_requests();
        assert_eq!(requests.len(), 4);
        assert!(requests[3].items.iter().any(|i|matches!(i,ConversationItem::ToolResult(r) if r.tool_call_id=="wait" && r.content.contains(&format!("exited ({code})")))));
        let proof = tasks.record_snapshot(&id).unwrap().delivery.unwrap();
        assert_eq!(snap.active_turn_id, result.turn_id);
        assert_eq!(proof.owner_session_id.as_ref(), Some(&snap.session_id));
        assert_eq!(proof.task_id, id);
        assert_eq!(proof.branch, 0);
        assert!(result.background_tasks.is_none());
        parent_reads_once(&f, &result).await;
        assert!(!format!("{:?}", f.root_probe.captured_requests()[0].items).contains("已修复"));
        f.root_handle.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_e2e_owned_service() {
    let legacy2 = Arc::new(Notify::new());
    let legacy2_release = Arc::new(Notify::new());
    let legacy1 = Arc::new(Notify::new());
    let legacy1_release = Arc::new(Notify::new());
    let dir = tempfile::tempdir().unwrap();
    let (kill, started, tx) = deferred_call();
    let f = background_worker(vec![
        barrier_bash(dir.path(), "verify", 7),
        gated_text(legacy1.clone(), legacy1_release.clone(), "已启动"),
        barrier_bash(dir.path(), "second", 0),
        gated_text(legacy2.clone(), legacy2_release.clone(), "both"),
        kill,
        completed("stopped"),
    ])
    .await;
    timeout(Duration::from_secs(5), legacy1.notified())
        .await
        .unwrap();
    f.observed(&snap_by_path(f.control().as_ref(), WORKER).await.session_id)
        .tasks
        .unwrap()
        .restore_legacy_services_for_test(1);
    legacy1_release.notify_one();
    let first = worker_result(&f, "已启动").await;
    let ctrl = f.control();
    let cancel = CancellationToken::new();
    ctrl.send_agent_message(
        WORKER,
        "start second".into(),
        AgentMessageMode::Queue,
        None,
        "start",
        &cancel,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(5), legacy2.notified())
        .await
        .unwrap();
    f.observed(&first.sender_session_id)
        .tasks
        .unwrap()
        .restore_legacy_services_for_test(2);
    legacy2_release.notify_one();
    let both = worker_result(&f, "both").await;
    wait_until("services ready", || {
        ["verify", "second"]
            .iter()
            .all(|n| dir.path().join(format!("{n}.ready")).exists())
    })
    .await;
    parent_reads_once(&f, &both).await;
    let requests = f.root_probe.captured_requests();
    let report = requests[0]
        .items
        .iter()
        .find_map(|i| match i {
            ConversationItem::AgentMessage(m) if m.message_id == both.message_id => {
                m.background_tasks.as_ref()
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(report.owner_agent_path, WORKER);
    assert_eq!(report.detached_running.len(), 2);
    let tasks = f.observed(&first.sender_session_id).tasks.unwrap();
    for entry in &report.detached_running {
        let snap = tasks.record_snapshot(&entry.task_id).unwrap();
        assert!(snap.detached && snap.termination.is_none());
        assert_eq!(entry.command_summary.as_deref(), Some("sh"));
    }
    let id = &first.background_tasks.unwrap().detached_running[0].task_id;
    let other = report
        .detached_running
        .iter()
        .find(|e| e.task_id != *id)
        .unwrap();
    assert!(report.detached_running.iter().any(|e| e.task_id == *id));
    f.root_handle.begin_idle_checkpoint_for_test(2);
    ctrl.send_agent_message(
        &report.owner_agent_path,
        format!("stop {id}"),
        AgentMessageMode::Steer,
        None,
        "stop",
        &cancel,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    answer_call(
        tx,
        tool_call("stop-service", "kill_task", json!({"task_id":id})),
    );
    let stopped = worker_result(&f, "stopped").await;
    assert_eq!(
        stopped.background_tasks.unwrap().detached_running,
        [other.clone()]
    );
    assert_eq!(
        tasks.record_snapshot(id).unwrap().termination,
        Some(tools::TerminationReason::ModelStopped)
    );
    assert_eq!(tasks.running_snapshots().len(), 1);
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_e2e_service_backlog() {
    let f = background_worker(vec![completed("ready"), completed("processed")]).await;
    let first = worker_result(&f, "ready").await;
    let tasks = f.observed(&first.sender_session_id).tasks.unwrap();
    let mut expected = BTreeSet::new();
    for i in 0..32 {
        let id = tasks.register_reserved_full(
            tasks.reserve_capacity().unwrap(),
            format!("service {i}"),
            1,
            Default::default(),
            None,
            None,
            None,
            tools::TaskRegistration::background(true),
        );
        tasks
            .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
            .unwrap();
        assert!(expected.insert(id));
    }
    assert_eq!(tasks.undelivered_count(), 32);
    f.control()
        .send_agent_message(
            WORKER,
            "inspect".into(),
            AgentMessageMode::Queue,
            None,
            "inspect",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let second = worker_result(&f, "processed").await;
    let requests = f.child_probes.lock().unwrap()["default"][0].captured_requests();
    assert_eq!(requests.len(), 2);
    let mut visible = BTreeSet::new();
    for item in &requests[1].items {
        if let ConversationItem::BackgroundTaskNotice(n) = item {
            assert!(n.entries.len() <= 16 && serde_json::to_vec(n).unwrap().len() <= 16384);
            for e in &n.entries {
                assert_eq!(e.exit_code, Some(7));
                assert!(visible.insert(e.task_id.clone()));
                let proof = tasks.record_snapshot(&e.task_id).unwrap().delivery.unwrap();
                assert_eq!(proof.task_id, e.task_id);
            }
        }
    }
    assert_eq!(visible, expected);
    assert_eq!(tasks.undelivered_count(), 0);
    assert!(second.background_tasks.is_none());
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_e2e_delivery_pressure() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let f = background_worker(vec![gated_text(started.clone(), release.clone(), "已启动")]).await;
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let snap = snap_by_path(f.control().as_ref(), WORKER).await;
    let tasks = f.observed(&snap.session_id).tasks.unwrap();
    let mut finished = BTreeSet::new();
    let mut running = BTreeSet::new();
    for i in 0..256 {
        let id = tasks.register_reserved_full(
            tasks.reserve_capacity().unwrap(),
            format!("service {i}"),
            1,
            Default::default(),
            None,
            None,
            None,
            tools::TaskRegistration::background(true),
        );
        if i < 224 {
            tasks
                .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
                .unwrap();
            assert!(finished.insert(id));
        } else {
            assert!(running.insert(id));
        }
    }
    assert_eq!(tasks.undelivered_count(), 256);
    assert_eq!(tasks.running_snapshots().len(), 32);
    assert!(tasks.reserve_capacity().is_err());
    release.notify_one();
    let result = worker_result(&f, "已启动").await;
    let report = result.background_tasks.as_ref().unwrap();
    assert_eq!(report.detached_finished.len(), 224);
    assert_eq!(report.detached_running.len(), 32);
    for e in &report.detached_finished {
        assert!(finished.remove(&e.task_id));
        assert_eq!(e.exit_code, Some(7));
    }
    for e in &report.detached_running {
        assert!(running.remove(&e.task_id));
    }
    parent_reads_once(&f, &result).await;
    assert_eq!(tasks.undelivered_count(), 256);
    f.root_handle.shutdown().await.unwrap();
}

// Run the real effort router, including response validation, before the work
// sampler. A rejected main submit leaves a clean boundary for checking proofs.
struct DifficultyCapture(Arc<Mutex<Vec<ConversationRequest>>>);

#[async_trait]
impl shell::AuxLlmClient for DifficultyCapture {
    async fn complete(
        &self,
        route: &RouteSnapshot,
        request: ConversationRequest,
        options: &shell::AuxCallOptions,
        cancel: &CancellationToken,
    ) -> Result<sampler::OneShotCompletion, shell::AuxLlmFailure> {
        if options.role == shell::AuxModelRole::DifficultyClassify {
            self.0.lock().unwrap().push(request.clone());
        }
        ComplexDifficultyAuxClient
            .complete(route, request, options, cancel)
            .await
    }
}

#[tokio::test]
async fn bg_contract_e2e_stream_and_layout() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let aux = Arc::new(Mutex::new(Vec::new()));
    let route = plain_route("startup", "startup-model", 64000, true);
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(route.clone())
    .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
    .with_small_model(shell::SmallModelRoute::Available(route))
    .with_aux_llm_client(Arc::new(DifficultyCapture(aux.clone())))
    .with_background_task_auto_wake(false);
    let (sampler, probe) =
        scripted_handle(vec![compact_summary("summarized"), completed("reviewed")]);
    let h = AgentHost::new_session_with_handles(
        dir.path().into(),
        sampler.clone(),
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        wiring,
    );
    let tasks = h.tasks().unwrap();
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "exit 7".into(),
        1,
        Default::default(),
        None,
    );
    tasks
        .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
        .unwrap();
    h.set_effort_auto(true).await.unwrap();
    sampler.set_content_budget(Some(ContentBudget::new(4096, 64 * 1024 * 1024)));
    let out = prompt_outcome(
        &h,
        "rejected",
        &format!("Review task {id} exit 7 and explain the failure"),
    )
    .await;
    assert!(matches!(out, TurnOutcome::Error { .. }), "{out:?}");
    assert!(probe.captured_requests().is_empty());
    assert!(aux
        .lock()
        .unwrap()
        .iter()
        .any(|request| format!("{:?}", request.items).contains(&id)));
    let first = tasks.record_snapshot(&id).unwrap().delivery.unwrap();
    let notices = |items: &[ConversationItem]| {
        items.iter().filter(|item|matches!(item,
        ConversationItem::BackgroundTaskNotice(n) if n.entries.iter().any(|e| e.task_id==id && e.exit_code==Some(7)))).count()
    };
    assert_eq!(notices(&chat.items().await.unwrap()), 1);
    let delivered = || {
        let snap = tasks.record_snapshot(&id).unwrap();
        assert!(!snap.needs_model_delivery && snap.delivery.as_ref() == Some(&first));
        assert_eq!(tasks.undelivered_count(), 0);
    };
    delivered();
    sampler.set_content_budget(None);
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    assert_eq!(
        timeout(Duration::from_secs(10), rx).await.unwrap().unwrap(),
        Ok(true)
    );
    delivered();
    assert_eq!(probe.captured_requests().len(), 1);
    assert!(matches!(
        prompt_outcome(&h, "work", "retry").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 2);
    // A committed owner-visible terminal event survives compaction without
    // having to inject that notice into every later model request.
    delivered();
    assert!(notices(&chat.items().await.unwrap()) <= 1);
    let proof = tasks.record_snapshot(&id).unwrap().delivery.unwrap();
    assert_eq!(proof.task_id, id);
    assert_eq!(tasks.undelivered_count(), 0);
    h.shutdown().await.unwrap();
    h.shutdown_history().await.unwrap();
}

async fn close_root(f: HostFixture) -> tempfile::TempDir {
    f.root_handle.shutdown().await.unwrap();
    f.root_handle.shutdown_history().await.unwrap();
    f._dir
}

async fn cold_root(dir: tempfile::TempDir, script: Vec<ScriptedResponse>) -> HostFixture {
    HostFixture::open(
        dir,
        script,
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| {
            w.with_background_task_auto_wake(false)
                .with_tools_config(
                    tools::ToolsConfig::default()
                        .with_mode(tools::ToolsLoadMode::Catalog)
                        .with_eager(["read_file"]),
                )
                .with_wait_bounds(WaitBounds {
                    min_ms: 20,
                    default_ms: 100,
                    max_ms: 1000,
                })
        },
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_e2e_mail_restart() {
    let dir = tempfile::tempdir().unwrap();
    let parent = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let child = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let f = HostFixture::new(
        vec![
            calls_response(vec![tool_call(
                "spawn",
                "spawn_agent",
                json!({"task_name":"worker","message":"start","fork_turns":"none"}),
            )]),
            gated_text(parent.clone(), release.clone(), "busy"),
        ],
        vec![(
            "default",
            vec![vec![
                barrier_bash(dir.path(), "verify", 7),
                gated_text(child.clone(), finish.clone(), "已启动"),
            ]],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w,
    )
    .await;
    let turn = begin_prompt(&f.root_handle, "parent", "start");
    timeout(Duration::from_secs(8), async {
        parent.notified().await;
        child.notified().await;
    })
    .await
    .unwrap();
    f.observed(&snap_by_path(f.control().as_ref(), WORKER).await.session_id)
        .tasks
        .unwrap()
        .restore_legacy_services_for_test(1);
    finish.notify_one();
    let snap = wait_for_settled_message(
        f.control().as_ref(),
        WORKER,
        AgentStatus::Completed,
        "已启动",
    )
    .await;
    let store = f.store();
    let pending = || {
        std::fs::read_dir(store.directory())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "mail"))
    };
    wait_until("journal while parent busy", || pending().is_some()).await;
    let path = pending().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let mail: Value = serde_json::from_slice(&bytes).unwrap();
    let uuid = mail["identity"]["uuid"].as_str().unwrap();
    assert_eq!(path, store.directory().join(format!("pending-{uuid}.mail")));
    let marks = store.directory().join("inbox-sequences.json");
    let high = std::fs::read(&marks).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&high).unwrap()[&f.root_handle.session_id()],
        mail["identity"]["inbox_seq"]
    );
    let root = f.root_path.clone();
    let meta = meta_path_for(&root);
    let pre_history = std::fs::read(&root).unwrap();
    let pre_meta = std::fs::read(&meta).unwrap();
    assert!(f.read_agent_messages_on_root().await.is_empty());
    release.notify_one();
    assert!(matches!(turn.await.unwrap(), TurnOutcome::Completed { .. }));
    let original = worker_result(&f, "已启动").await;
    assert_eq!(mail["identity"]["message_id"], original.message_id);
    assert_eq!(original.turn_id, snap.last_turn_id);
    wait_until("mail ack", || !path.exists()).await;
    let receipt = original.result_receipt().unwrap();
    // Replay the crash before append, then the one after append but before
    // recording the typed receipt. Each boot owns a new chat, registry and tree.
    let mut directory = close_root(f).await;
    for before_append in [true, false] {
        if before_append {
            std::fs::write(&root, &pre_history).unwrap();
            std::fs::write(&meta, &pre_meta).unwrap();
        } else {
            let mut saved = read_meta(&meta).unwrap().unwrap();
            assert_eq!(
                saved.result_receipts.remove(&original.message_id),
                Some(receipt.clone())
            );
            assert_eq!(
                saved.pending_results.remove(&original.message_id),
                Some(original.clone())
            );
            chat::usage::write_meta_atomic(&meta, &saved).unwrap();
        }
        std::fs::write(&path, &bytes).unwrap();
        let reopened = cold_root(directory, vec![]).await;
        wait_until("cold journal acknowledgement", || !path.exists()).await;
        assert_eq!(std::fs::read(&marks).unwrap(), high);
        assert_eq!(
            reopened.read_agent_messages_on_root().await,
            [original.clone()]
        );
        assert_eq!(
            reopened.root_chat.pending_results().await.unwrap(),
            [original.clone()]
        );
        assert_eq!(
            read_meta(&meta).unwrap().unwrap().result_receipts[&original.message_id],
            receipt
        );
        assert!(reopened.root_probe.captured_requests().is_empty());
        assert!(
            reopened
                .control()
                .wait_agent(100, &CancellationToken::new())
                .await
                .unwrap()
                .timed_out
        );
        directory = close_root(reopened).await;
    }
    let f = cold_root(directory, vec![]).await;
    let snapshot = f.root_chat.snapshot_for_compact().await.unwrap();
    let mut candidate = f.root_chat.items().await.unwrap().to_vec();
    candidate.retain(|i| !matches!(i, ConversationItem::AgentMessage(_)));
    f.root_chat
        .commit_compact(
            snapshot,
            candidate,
            chat::CompactCommitBudget {
                context_window: u64::MAX,
                estimate: Arc::new(|_| 1),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        f.root_chat.pending_results().await.unwrap(),
        [original.clone()]
    );
    let directory = close_root(f).await;
    let saved = std::fs::read(&root).unwrap();
    // Reappear after unlink as on a lost directory sync. Preserve the
    // original identity, payload and sequence, including the UUID filename.
    std::fs::write(&path, &bytes).unwrap();
    let f = cold_root(
        directory,
        vec![
            calls_response(vec![
                tool_call("read", "read_file", json!({"file_path":"source.txt"})),
                tool_call(
                    "search",
                    "tool_search",
                    json!({"query":"select:get_task_output"}),
                ),
            ]),
            completed("read"),
        ],
    )
    .await;
    wait_until("deduplicated journal", || !path.exists()).await;
    assert_eq!(std::fs::read(&marks).unwrap(), high);
    assert_eq!(std::fs::read(&f.root_path).unwrap(), saved);
    assert_eq!(
        read_meta(&meta_path_for(&f.root_path))
            .unwrap()
            .unwrap()
            .result_receipts[&original.message_id],
        receipt
    );
    assert_eq!(
        f.root_chat.pending_results().await.unwrap(),
        [original.clone()]
    );
    assert!(
        f.control()
            .wait_agent(100, &CancellationToken::new())
            .await
            .unwrap()
            .timed_out
    );
    std::fs::write(f.cwd.join("source.txt"), "verified read marker").unwrap();
    std::fs::write(f.cwd.join("attachment.txt"), "user attachment marker").unwrap();
    let tasks = f.root_handle.tasks().unwrap();
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "exit 7".into(),
        1,
        Default::default(),
        None,
    );
    tasks
        .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
        .unwrap();
    assert!(matches!(
        prompt_outcome(&f.root_handle, "review", "review @attachment.txt").await,
        TurnOutcome::Completed { .. }
    ));
    let requests = f.root_probe.captured_requests();
    assert_eq!(requests.len(), 2);
    let request = &requests[0];
    assert_eq!(
        request
            .items
            .iter()
            .filter(|i| matches!(i,ConversationItem::AgentMessage(m) if m==&original))
            .count(),
        1
    );
    assert!(request
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::BackgroundTaskNotice(n)
        if n.entries.iter().any(|e| e.task_id==id && e.exit_code==Some(7)))));
    assert!(format!("{:?}", request.items).contains("user attachment marker"));
    assert_eq!(
        tasks
            .record_snapshot(&id)
            .unwrap()
            .delivery
            .unwrap()
            .task_id,
        id
    );
    let next = &requests[1];
    assert_tool_pairing(next);
    for call in ["read", "search"] {
        assert!(next
            .items
            .iter()
            .any(|i| matches!(i,ConversationItem::ToolResult(r)
            if r.tool_call_id==call && r.ok==Some(true))));
    }
    assert!(format!("{:?}", next.items).contains("verified read marker"));
    assert!(!next.tools.iter().any(|t| t.name == "get_task_output"));
    assert!(f.root_chat.pending_results().await.unwrap().is_empty());
    let f = cold_root(close_root(f).await, vec![]).await;
    assert!(f.root_chat.pending_results().await.unwrap().is_empty());
    assert!(f.root_probe.captured_requests().is_empty());
    assert_eq!(
        read_meta(&meta_path_for(&f.root_path))
            .unwrap()
            .unwrap()
            .result_receipts[&original.message_id],
        receipt
    );
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_e2e_input_finalize() {
    for code in [0, 7] {
        let dir = tempfile::tempdir().unwrap();
        let started = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let second = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let f = background_worker(vec![
            barrier_bash(dir.path(), "verify", code),
            gated_text(started.clone(), finish.clone(), "已启动"),
            gated_text(second.clone(), release.clone(), "read exit"),
        ])
        .await;
        timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        wait_until("ready", || dir.path().join("verify.ready").exists()).await;
        let ctrl = f.control();
        let first = snap_by_path(ctrl.as_ref(), WORKER).await;
        let tasks = f.observed(&first.session_id).tasks.unwrap();
        tasks.restore_legacy_services_for_test(1);
        let id = tasks.running_snapshots()[0].id.clone();
        let queued = ctrl
            .send_agent_message(
                WORKER,
                "inspect".into(),
                AgentMessageMode::Queue,
                None,
                "queue",
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        std::fs::write(dir.path().join("verify.release"), "").unwrap();
        wait_until("exit before candidate", || {
            tasks.record_snapshot(&id).unwrap().termination
                == Some(tools::TerminationReason::Exited(i32::from(code)))
        })
        .await;
        assert!(f.read_agent_messages_on_root().await.is_empty());
        assert!(tasks.record_snapshot(&id).unwrap().delivery.is_none());
        finish.notify_one();
        timeout(Duration::from_secs(5), second.notified())
            .await
            .unwrap();
        wait_until_async("only first published", || async {
            !f.read_agent_messages_on_root().await.is_empty()
        })
        .await;
        let mail = f.read_agent_messages_on_root().await;
        assert_eq!(mail.len(), 1);
        assert_eq!(mail[0].turn_id, first.active_turn_id);
        let report = mail[0].background_tasks.as_ref().unwrap();
        assert!(report.detached_running.is_empty());
        assert_eq!(report.detached_finished.len(), 1);
        assert_eq!(report.detached_finished[0].task_id, id);
        assert_eq!(report.detached_finished[0].exit_code, Some(i32::from(code)));
        let requests = f.child_probes.lock().unwrap()["default"][0].captured_requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].items.iter().filter(|i|matches!(i,ConversationItem::AgentMessage(m) if m.message_id==queued.message_id)).count(),1);
        release.notify_one();
        let next = worker_result(&f, "read exit").await;
        assert_ne!(next.turn_id, mail[0].turn_id);
        assert_eq!(
            tasks
                .record_snapshot(&id)
                .unwrap()
                .delivery
                .unwrap()
                .task_id,
            id
        );
        assert!(next.background_tasks.is_none());
        assert_eq!(
            f.read_agent_messages_on_root().await,
            [mail[0].clone(), next]
        );
        f.root_handle.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bg_contract_e2e_report_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let mut script = vec![barrier_bash(dir.path(), "verify", 7)];
    script.extend(["已修复", "", "已修复", ""].map(completed));
    script.push(refuse_with_running_task());
    let f = background_worker(script).await;
    let snap = wait_for_status(f.control().as_ref(), WORKER, AgentStatus::Errored).await;
    let child = f.observed(&snap.session_id);
    let failed = child.tasks.unwrap().record_snapshots().pop().unwrap();
    assert_eq!(
        failed.termination,
        Some(tools::TerminationReason::SessionClosed)
    );
    assert!(!failed.cleanup_unconfirmed);
    let id = failed.id;
    let probe = f.child_probes.lock().unwrap()["default"][0].clone();
    assert_eq!(probe.captured_requests().len(), 6);
    assert!(probe
        .captured_requests()
        .iter()
        .any(|r| format!("{:?}", r.items).contains("已修复")));
    wait_until_async("error delivered", || async {
        !f.read_agent_messages_on_root().await.is_empty()
    })
    .await;
    let mail = f.read_agent_messages_on_root().await;
    assert_eq!(mail.len(), 1);
    let result = &mail[0];
    assert_eq!(result.status, Some(protocol::AgentTurnStatus::Errored));
    assert_eq!(result.turn_id, snap.last_turn_id);
    assert_eq!(
        result.background_tasks.as_ref().unwrap().unresolved[0].task_id,
        id
    );
    assert!(!result.body.contains("已修复"));
    let wait = f
        .control()
        .wait_agent(500, &CancellationToken::new())
        .await
        .unwrap();
    assert!(!wait.timed_out && !wait.message.contains("已修复"));
    let row = f
        .control()
        .list_agents(Some(WORKER))
        .await
        .unwrap()
        .agents
        .remove(0);
    assert_eq!(row.last_turn_id, result.turn_id);
    assert!(!row.last_message.unwrap_or_default().contains("已修复"));
    let f = cold_root(close_root(f).await, vec![completed("reviewed")]).await;
    let restored = snap_by_path(f.control().as_ref(), WORKER).await;
    assert_eq!(restored.last_turn_id, result.turn_id);
    assert_eq!(restored.status, AgentStatus::Errored);
    assert!(!restored.message.unwrap_or_default().contains("已修复"));
    assert!(!restored.resident);
    assert!(f
        .control()
        .list_agents(Some(WORKER))
        .await
        .unwrap()
        .agents
        .is_empty());
    parent_reads_once(&f, result).await;
    f.root_handle.shutdown().await.unwrap();
}

// On the single-thread runtime the registry publishes the ID before Bash
// awaits its metadata acknowledgement. Stop polling that tool future here,
// leaving the independent process waiter free to publish the terminal state.
#[tokio::test]
async fn bg_contract_e2e_service_exit_boundary_before_tool_return() {
    for stop in [false, true] {
        let started = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let f =
            background_worker(vec![gated_text(started.clone(), finish.clone(), "已启动")]).await;
        timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let snap = snap_by_path(f.control().as_ref(), WORKER).await;
        let tasks = f.observed(&snap.session_id).tasks.unwrap();
        let mut bash = tools::implementations::bash::BashTool::new(
            Arc::new(tools::BashRegistry::new()),
            Arc::new(Mutex::new(tools::ShellState::new(f.cwd.clone()))),
            tasks.clone(),
        );
        bash.auto_wake = false;
        bash.finish_policy = tools::FinishPolicy::ChildBlock;
        let ctx = tools::ToolContext::new(f.cwd.clone(), CancellationToken::new());
        let run = tools::Tool::run(
            &bash,
            &ctx,
            tools::implementations::bash::BashArgs {
                command: "touch ready; while [ ! -f release ]; do sleep 0.02; done; exit 7".into(),
                timeout: None,
                description: None,
                block_until_ms: Some(0),
            },
        );
        tokio::pin!(run);
        timeout(
            Duration::from_secs(5),
            std::future::poll_fn(|cx| {
                assert!(
                    std::future::Future::poll(run.as_mut(), cx).is_pending(),
                    "Bash returned before registration barrier"
                );
                if tasks.running_snapshots().is_empty() {
                    std::task::Poll::Pending
                } else {
                    std::task::Poll::Ready(())
                }
            }),
        )
        .await
        .unwrap();
        tasks.restore_legacy_services_for_test(1);
        let id = tasks.running_snapshots()[0].id.clone();
        wait_until("ready", || f.cwd.join("ready").exists()).await;
        if stop {
            assert_eq!(
                tasks.kill_with_origin(&id, tools::StopOrigin::User).await,
                tools::KillOutcome::Killed
            );
        } else {
            std::fs::write(f.cwd.join("release"), "").unwrap();
        }
        wait_until("terminal while tool pending", || {
            tasks.record_snapshot(&id).unwrap().termination.is_some()
        })
        .await;
        let returned = timeout(Duration::from_secs(5), run).await.unwrap();
        assert!(returned.ok && returned.prompt_text.contains(&id));
        finish.notify_one();
        let report = worker_result(&f, "已启动").await.background_tasks.unwrap();
        assert!(report.detached_running.is_empty());
        assert_eq!(report.detached_finished.len(), 1);
        let e = &report.detached_finished[0];
        assert_eq!(e.task_id, id);
        if stop {
            assert_eq!(
                e.termination_reason,
                Some(protocol::BackgroundReportTermination::UserStopped)
            );
        } else {
            assert_eq!(e.exit_code, Some(7));
        }
        f.root_handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn bg_p0_block_note_then_unobserved_exit() {
    let dir = tempfile::tempdir().unwrap();
    let (answer, started, tx) = deferred_call();
    let f = background_worker(vec![
        barrier_bash(dir.path(), "verify", 7),
        calls_response(vec![tool_call(
            "progress",
            "send_agent_message",
            json!({"target":"/root","mode":"note","message":"checking"}),
        )]),
        answer,
        completed("verification failed, exit 7"),
    ])
    .await;
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let ctrl = f.control();
    let snap = snap_by_path(ctrl.as_ref(), WORKER).await;
    let tasks = f.observed(&snap.session_id).tasks.unwrap();
    let id = tasks.running_snapshots()[0].id.clone();
    wait_until_async("progress delivered", || async {
        f.read_agent_messages_on_root()
            .await
            .iter()
            .any(|m| m.body == "checking")
    })
    .await;
    std::fs::write(dir.path().join("verify.release"), "").unwrap();
    wait_until("exit 7", || {
        tasks.record_snapshot(&id).unwrap().termination == Some(tools::TerminationReason::Exited(7))
    })
    .await;
    assert!(tasks.record_snapshot(&id).unwrap().delivery.is_none());
    tx.send(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant("premature", vec![]),
    }])
    .unwrap();
    let result = worker_result(&f, "verification failed, exit 7").await;
    assert_eq!(result.turn_id, snap.active_turn_id);
    let requests = f.child_probes.lock().unwrap()["default"][0].captured_requests();
    assert_eq!(requests.len(), 4);
    for (i, req) in requests.iter().enumerate() {
        assert_block_reminder(req, &id, i == 3);
    }
    let book = owner_deliveries(&f, &snap.session_id);
    let record = tasks.record_snapshot(&id).unwrap();
    assert!(!verified_stop(&record, &result, &[], &book));
    assert_eq!(deliveries(&record, &result, &book), 1);
    assert!(delivered_to_owner(&record, &result, &book));
    let proof = tasks.record_snapshot(&id).unwrap().delivery.unwrap();
    assert_eq!(proof.task_id, id);
    assert_eq!(proof.owner_session_id.as_ref(), Some(&snap.session_id));
    assert!(result.background_tasks.is_none());
    f.root_handle.shutdown().await.unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum StallPath {
    Wait,
    EarlyThenWait,
    AlertInReminder,
}

fn assert_block_reminder(req: &ConversationRequest, id: &str, expected: bool) {
    let reminders: Vec<_> = req
        .items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::SystemReminder(r)
                if r.content.contains("Background verification incomplete") =>
            {
                Some(&r.content)
            }
            _ => None,
        })
        .collect();
    assert_eq!(reminders.len(), usize::from(expected));
    if expected {
        assert!(
            reminders[0].contains("Reminder 1.") && reminders[0].contains(id),
            "{reminders:?}"
        );
    }
}

fn recorded_calls(items: &[ConversationItem]) -> impl Iterator<Item = &ToolCall> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::Assistant(a) => Some(a.tool_calls.iter()),
            _ => None,
        })
        .flatten()
}

fn parent_interventions(items: &[ConversationItem]) -> usize {
    // spawn_worker runs before this history. Count attempts even on denial or already_exited.
    recorded_calls(items)
        .filter(|c| c.name != "wait_agent")
        .count()
}

// Read the durable owner transcript. Count matching terminal events, not the
// optional snapshot mirror or the number of times the history was sampled.
fn owner_deliveries(f: &HostFixture, session: &str) -> Vec<tools::TerminalDelivery> {
    let path = f.observed(session).session_path;
    let mut deliveries = Vec::new();
    for line in std::fs::read_to_string(path).unwrap().lines() {
        let row: serde_json::Value = serde_json::from_str(line).unwrap();
        if row["type"] == "tool_result" {
            if let Some(entries) = row["display"]["task_delivery"].as_array() {
                for entry in entries {
                    let delivery: tools::TerminalDelivery =
                        serde_json::from_value(entry.clone()).unwrap();
                    if matches!(&delivery.kind,tools::DeliverySource::Builtin{tool_call_id,..} if row["tool_call_id"]==*tool_call_id)
                        && row["display"]["task_observations"]
                            .as_array()
                            .is_some_and(|obs| {
                                obs.iter().any(|o| {
                                    o["task_id"] == delivery.task_id
                                        && o.get("terminal").is_some_and(|v| !v.is_null())
                                })
                            })
                    {
                        deliveries.push(delivery);
                    }
                }
            }
        } else if row["type"] == "background_task_notice" {
            for entry in row["entries"].as_array().unwrap() {
                deliveries.push(tools::TerminalDelivery {
                    task_id: entry["task_id"].as_str().unwrap().into(),
                    owner_session_id: Some(session.into()),
                    branch: 0,
                    prompt_index: None,
                    kind: tools::DeliverySource::Notice {
                        delivery_id: row["delivery_id"].as_str().unwrap().into(),
                        notice_seq: row["notice_seq"].as_u64().unwrap(),
                    },
                });
            }
        }
    }
    deliveries
}

fn deliveries(
    record: &tools::TaskRecordSnapshot,
    result: &AgentMessageItem,
    book: &[tools::TerminalDelivery],
) -> usize {
    book.iter()
        .filter(|d| {
            d.task_id == record.id
                && d.owner_session_id.as_ref() == Some(&result.sender_session_id)
                && d.branch == 0
                && record
                    .provenance
                    .as_ref()
                    .is_some_and(|p| Some(&p.started_turn_id) == result.turn_id.as_ref())
        })
        .count()
}

fn delivered_to_owner(
    record: &tools::TaskRecordSnapshot,
    result: &AgentMessageItem,
    book: &[tools::TerminalDelivery],
) -> bool {
    record.delivery.as_ref().is_some_and(|d| {
        d.task_id == record.id
            && d.owner_session_id.as_ref() == Some(&result.sender_session_id)
            && book.iter().any(|row| {
                row.kind == d.kind
                    && row.task_id == d.task_id
                    && row.owner_session_id == d.owner_session_id
                    && row.branch == d.branch
            })
    })
}

fn verified_stop(
    record: &tools::TaskRecordSnapshot,
    result: &AgentMessageItem,
    parent: &[ConversationItem],
    book: &[tools::TerminalDelivery],
) -> bool {
    result.status == Some(protocol::AgentTurnStatus::Completed)
        && result.background_tasks.is_none()
        && record.owner_session_id.as_ref() == Some(&result.sender_session_id)
        && record.provenance.as_ref().is_some_and(|origin| {
            origin.origin_session_id == result.sender_session_id
                && Some(&origin.started_turn_id) == result.turn_id.as_ref()
        })
        && record.confirmed_termination() == Some(&tools::TerminationReason::ModelStopped)
        && !record.output_drain_incomplete
        && delivered_to_owner(record, result, book)
        && deliveries(record, result, book) == 1
        && parent_interventions(parent) == 0
}

#[tokio::test]
async fn bg_p0_child_closes_stall() {
    child_recovery(StallPath::Wait).await;
    child_recovery(StallPath::EarlyThenWait).await;
}

#[tokio::test]
async fn bg_p0_child_no_parent_rescue() {
    child_recovery(StallPath::AlertInReminder).await;
}

fn assert_rescue_rejected(
    record: &tools::TaskRecordSnapshot,
    result: &AgentMessageItem,
    mut parent: Vec<ConversationItem>,
    book: &[tools::TerminalDelivery],
) {
    parent.extend(
        ConversationResponse::assistant("", vec![tool_call("wait", "wait_agent", json!({}))]).items,
    );
    assert!(verified_stop(record, result, &parent, book));
    parent.extend(
        ConversationResponse::assistant(
            "",
            vec![tool_call(
                "rescue",
                "kill_task",
                json!({"task_id":format!("{WORKER}:{}",record.id)}),
            )],
        )
        .items,
    );
    parent.push(ConversationItem::ToolResult(protocol::ToolResultItem {
        tool_call_id: "rescue".into(),
        content: "already_exited".into(),
        ok: Some(true),
        images: vec![],
        display: None,
        outcome: None,
        control: None,
    }));
    assert_eq!(parent_interventions(&parent), 1);
    assert!(!verified_stop(record, result, &parent, book));
}

async fn wait_frozen(ready: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(
            std::time::Instant::now() < deadline,
            "frozen clock barrier timed out"
        );
        tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(2)))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn bg_p0_a02_child_repeated_output() {
    use tools::WaitReason::*;
    normal_child_waits(
        &[
            (210_000, 210_001, DeadlineWithOutput),
            (210_000, 360_000, Completed),
        ],
        true,
    )
    .await;
}

#[tokio::test]
async fn bg_p0_a03_child_quiet_compile() {
    use tools::WaitReason::*;
    normal_child_waits(
        &[
            (180_000, 120_001, SuspectedStall),
            (60_000, 165_000, Completed),
        ],
        false,
    )
    .await;
}

#[tokio::test]
async fn bg_p0_a23_child_waits_until_first_alert() {
    use tools::WaitReason::*;
    // Absolute times include one millisecond per timer-wheel rounding.
    // The four deadlines must not move the original 120 s silence boundary.
    normal_child_waits(
        &[
            (15_000, 15_001, Deadline),
            (15_000, 30_002, Deadline),
            (15_000, 45_003, Deadline),
            (15_000, 60_004, Deadline),
            (120_000, 120_001, SuspectedStall),
            (60_000, 165_000, Completed),
        ],
        false,
    )
    .await;
}

// Each tuple gives the tool timeout, absolute return time from launch (both
// milliseconds), and host observation expected in the very next request.
async fn normal_child_waits(waits: &[(u64, u64, tools::WaitReason)], heartbeat: bool) {
    use tools::{TerminationReason, WaitReason};
    let (launch, starting, run) = deferred_call();
    let mut script = vec![launch];
    let mut queries = Vec::new();
    for _ in waits {
        let (step, _, query) = deferred_call();
        script.push(step);
        queries.push(query);
    }
    let (finish, _, report) = deferred_call();
    script.push(finish);
    let f = background_worker(script).await;
    let ctrl = f.control();
    let worker = snap_by_path(ctrl.as_ref(), WORKER).await;
    let turn = worker.active_turn_id.as_deref().unwrap();
    let tasks = f.observed(&worker.session_id).tasks.unwrap();
    let probe = f.child_probes.lock().unwrap()["default"][0].clone();
    timeout(Duration::from_secs(5), starting.notified())
        .await
        .unwrap();
    // Real shell pipes and process exit. Only the host clock is virtual.
    std::fs::write(
        f.cwd.join("normal.sh"),
        r#"echo $$ > normal.pid
next=1
while [ -f normal.sh ] && [ ! -f finish ]; do
    if [ -f "pulse.$next" ]; then
        printf 'tick\n'
        next=$((next + 1))
    fi
    sleep 0.02
done
"#,
    )
    .unwrap();

    tokio::time::pause();
    let (release_clock, hold) = std::sync::mpsc::channel();
    let watchdog = tokio::task::spawn_blocking(move || hold.recv_timeout(Duration::from_secs(15)));
    let start = tokio::time::Instant::now();
    let until = |millis| async move {
        let target = start + Duration::from_millis(millis);
        tokio::time::advance(target.duration_since(tokio::time::Instant::now())).await;
        assert_eq!(tokio::time::Instant::now(), target);
    };
    answer_call(
        run,
        tool_call(
            "launch",
            "bash",
            json!({"command":"source normal.sh","block_until_ms":0}),
        ),
    );
    let pid = || {
        std::fs::read_to_string(f.cwd.join("normal.pid"))
            .ok()?
            .trim()
            .parse::<i32>()
            .ok()
    };
    wait_frozen(|| probe.submits.load(Ordering::SeqCst) == 2 && pid().is_some()).await;
    let pid = pid().unwrap();
    assert!(pid > 1);
    let id = tasks.running_snapshots()[0].id.clone();
    let running = || {
        assert_eq!(tasks.snapshot(&id).unwrap().status, TaskStatus::Running);
        assert_eq!(tasks.stop_reason(&id), None);
        assert!(tasks.record_snapshot(&id).unwrap().delivery.is_none());
        // SAFETY: signal zero only probes the process named by this fixture.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    };
    let mut pulses = 0;
    for (i, ((ms, at, reason), query)) in waits.iter().copied().zip(queries).enumerate() {
        let call_id = format!("wait-{i}");
        answer_call(
            query,
            tool_call(
                &call_id,
                "get_task_output",
                json!({"task_ids":[id],"timeout":ms}),
            ),
        );
        wait_frozen(|| tasks.has_active_waiters(&id)).await;
        if heartbeat {
            while (pulses + 1) * 60_000 <= at {
                pulses += 1;
                until(pulses * 60_000).await;
                running();
                assert!(tasks.stall(&id).is_none());
                std::fs::write(f.cwd.join(format!("pulse.{pulses}")), "").unwrap();
                let expected = "tick\n".repeat(pulses as usize);
                wait_frozen(|| tasks.snapshot(&id).unwrap().output == expected).await;
            }
        }
        if reason != WaitReason::Completed {
            until(at - 2).await;
        } else if !heartbeat {
            until(at - 1).await;
        }
        running();
        assert!(tasks.has_active_waiters(&id));
        assert_eq!(probe.submits.load(Ordering::SeqCst) as usize, i + 2);
        if reason != WaitReason::Completed {
            assert!(tasks.stall(&id).is_none());
        }
        until(at).await;
        if reason == WaitReason::Completed {
            running();
            assert_eq!(pulses, if heartbeat { 6 } else { 0 });
            let progress = tasks
                .wait_all_with_reason(std::slice::from_ref(&id), 0, &CancellationToken::new())
                .await
                .items[0]
                .progress
                .unwrap();
            assert_eq!(progress.stall_count, u32::from(!heartbeat));
            assert_eq!(progress.output_bytes, pulses * 5);
            std::fs::write(f.cwd.join("finish"), "").unwrap();
            // Let the native child waiter poll the OS and drain the pipes.
            tokio::time::resume();
        }
        wait_frozen(|| probe.submits.load(Ordering::SeqCst) as usize == i + 3).await;
        let requests = probe.captured_requests();
        let result = tool_result_by_id(&requests.last().unwrap().items, &call_id);
        assert_eq!(result.ok, Some(true));
        let observation: tools::TaskObservation = serde_json::from_value(
            result.display.as_ref().unwrap()["task_observations"][0].clone(),
        )
        .unwrap();
        assert_eq!(observation.task_id, id);
        assert_eq!(observation.reason, reason);
        assert_eq!(observation.timeout_ms, ms);
        assert_eq!(
            observation.wait_timed_out,
            matches!(
                reason,
                WaitReason::Deadline | WaitReason::DeadlineWithOutput
            )
        );
        if reason == WaitReason::Completed {
            assert_eq!(observation.terminal, Some(TerminationReason::Exited(0)));
            assert_eq!(observation.exit_code, Some(0));
        } else {
            running();
            assert_eq!(observation.terminal, None);
            if reason == WaitReason::SuspectedStall {
                let (alert, progress, _) = tasks.stall(&id).unwrap();
                assert_eq!(alert.stall_count, 1);
                assert_eq!(progress.idle_ms, 120_001);
                assert!(result.content.contains("wait_reason: suspected_stall"));
            }
        }
    }
    release_clock.send(()).unwrap();
    watchdog.await.unwrap().unwrap();

    // Require the owner-visible terminal row before accepting the final reply.
    wait_frozen(|| tasks.record_snapshot(&id).unwrap().delivery.is_some()).await;
    let record = tasks.record_snapshot(&id).unwrap();
    let before_answer = owner_deliveries(&f, &worker.session_id);
    assert_eq!(
        record.confirmed_termination(),
        Some(&TerminationReason::Exited(0))
    );
    assert!(!record.output_drain_incomplete && !record.cleanup_unconfirmed);
    assert_eq!(record.owner_session_id.as_ref(), Some(&worker.session_id));
    let origin = record.provenance.as_ref().unwrap();
    assert_eq!(origin.origin_session_id, worker.session_id);
    assert_eq!(origin.started_turn_id, turn);
    assert_eq!(
        snap_by_path(ctrl.as_ref(), WORKER)
            .await
            .active_turn_id
            .as_deref(),
        Some(turn)
    );
    let requests = probe.captured_requests();
    for request in &requests {
        assert_block_reminder(request, &id, false);
        let trace = request.trace_context().unwrap();
        assert_eq!(trace.session_id, worker.session_id);
        assert_eq!(trace.turn_id.as_deref(), Some(turn));
    }
    assert!(!recorded_calls(&requests.last().unwrap().items).any(|c| c.name == "kill_task"));
    report
        .send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("verified exit 0", vec![]),
        }])
        .unwrap();
    let result = worker_result(&f, "verified exit 0").await;
    assert_eq!(result.sender_session_id, worker.session_id);
    assert_eq!(result.turn_id.as_deref(), Some(turn));
    assert!(result.background_tasks.is_none());
    let book = owner_deliveries(&f, &worker.session_id);
    for committed in [&before_answer, &book] {
        assert_eq!(deliveries(&record, &result, committed), 1);
        assert!(delivered_to_owner(&record, &result, committed));
    }
    assert_eq!(probe.captured_requests().len(), waits.len() + 2);
    assert_eq!(parent_interventions(&f.root_chat.items().await.unwrap()), 0);
    f.root_handle.shutdown().await.unwrap();
}

async fn child_recovery(path: StallPath) {
    let (first, ready, tx) = deferred_call();
    let (next, reminded, retry) = deferred_call();
    let (stop, diagnosed, kill) = deferred_call();
    let (launch, starting, run) = deferred_call();
    let mut script = vec![launch, first];
    if path == StallPath::EarlyThenWait {
        script.push(next);
    }
    script.extend([
        calls_response(vec![tool_call(
            "inspect",
            "read_file",
            json!({"file_path":"case.sh"}),
        )]),
        stop,
        completed("aborted"),
    ]);
    let f = background_worker(script).await;
    let ctrl = f.control();
    let worker = snap_by_path(ctrl.as_ref(), WORKER).await;
    let turn = worker.active_turn_id.as_deref().unwrap();
    let tasks = f.observed(&worker.session_id).tasks.unwrap();
    timeout(Duration::from_secs(5), starting.notified())
        .await
        .unwrap();
    std::fs::write(
        f.cwd.join("case.sh"),
        "ps -o pgid= -p $$ > child-group; sleep 60 & echo $! > child-pid; wait",
    )
    .unwrap();
    // An outstanding blocking job inhibits Tokio's automatic clock advances
    // during real filesystem and process I/O. The wall deadline bounds the
    // hold even if the fixture never reaches the next scripted response.
    tokio::time::pause();
    let (release_clock, hold) = std::sync::mpsc::channel();
    let watchdog = tokio::task::spawn_blocking(move || hold.recv_timeout(Duration::from_secs(15)));
    let start = tokio::time::Instant::now();
    let until = |millis| async move {
        let target = start + Duration::from_millis(millis);
        tokio::time::advance(target.duration_since(tokio::time::Instant::now())).await;
        assert_eq!(tokio::time::Instant::now(), target);
    };
    answer_call(
        run,
        tool_call("launch", "bash", json!({"command":"source case.sh"})),
    );
    let read_pid = |name| {
        std::fs::read_to_string(f.cwd.join(name))
            .ok()?
            .trim()
            .parse::<i32>()
            .ok()
    };
    wait_frozen(|| read_pid("child-pid").is_some()).await;
    let group = read_pid("child-group").unwrap();
    let pid = read_pid("child-pid").unwrap();
    assert!(group > 1 && pid > 1);
    until(29_999).await;
    assert_eq!(
        f.child_probes.lock().unwrap()["default"][0]
            .captured_requests()
            .len(),
        1
    );
    assert!(tasks.running_snapshots().is_empty());
    // Tokio rounds its timer wheel up to the next millisecond.
    until(30_001).await;
    timeout(Duration::from_secs(3), ready.notified())
        .await
        .unwrap();
    let [running] = &tasks.running_snapshots()[..] else {
        panic!("expected one background task")
    };
    let id = running.id.clone();
    let early = |sender: oneshot::Sender<Vec<SamplingEvent>>| {
        sender
            .send(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("premature", vec![]),
            }])
            .unwrap()
    };
    let pending_answer = if path == StallPath::AlertInReminder {
        Some(tx)
    } else {
        let sender = if path == StallPath::EarlyThenWait {
            early(tx);
            timeout(Duration::from_secs(3), reminded.notified())
                .await
                .unwrap();
            retry
        } else {
            tx
        };
        answer_call(
            sender,
            tool_call(
                "await",
                "get_task_output",
                json!({"task_id":id,"timeout":180000}),
            ),
        );
        wait_frozen(|| tasks.has_active_waiters(&id)).await;
        None
    };
    until(119_999).await;
    assert!(tasks.stall(&id).is_none());
    until(120_001).await;
    wait_frozen(|| tasks.stall(&id).is_some()).await;
    assert_eq!(tasks.stall(&id).unwrap().1.idle_ms, 120_001);
    tokio::time::resume();
    release_clock.send(()).unwrap();
    watchdog.await.unwrap().unwrap();
    if let Some(tx) = pending_answer {
        early(tx);
    }
    timeout(Duration::from_secs(5), diagnosed.notified())
        .await
        .unwrap();
    let requests = f.child_probes.lock().unwrap()["default"][0].captured_requests();
    let diagnosis = requests.last().unwrap();
    assert!(tool_result_by_id(&diagnosis.items, "inspect")
        .content
        .contains("sleep 60 & echo"));
    assert_eq!(tasks.stall(&id).unwrap().0.stall_count, 1);
    assert_eq!(
        snap_by_path(ctrl.as_ref(), WORKER)
            .await
            .active_turn_id
            .as_deref(),
        Some(turn)
    );
    // SAFETY: signal zero only checks the recorded group and child.
    assert!(unsafe { libc::kill(-group, 0) == 0 && libc::kill(pid, 0) == 0 });
    answer_call(kill, tool_call("stop", "kill_task", json!({"task_id":id})));
    let cancel = CancellationToken::new();
    ctrl.wait_agent(1000, &cancel).await.unwrap();
    let result = worker_result(&f, "aborted").await;
    let record = tasks.record_snapshot(&id).unwrap();
    let book = owner_deliveries(&f, &worker.session_id);
    let parent = f.root_chat.items().await.unwrap();
    let requests = f.child_probes.lock().unwrap()["default"][0].captured_requests();
    let residual_pids: Vec<_> = [pid, -group]
        .into_iter()
        .filter(|target| {
            // SAFETY: zero probes existence before any session shutdown cleanup.
            (unsafe { libc::kill(*target, 0) }) == 0
                || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        })
        .collect();
    f.root_handle.shutdown().await.unwrap();
    assert!(residual_pids.is_empty(), "{residual_pids:?}");
    assert_eq!(result.sender_session_id, worker.session_id);
    assert_eq!(result.turn_id.as_deref(), Some(turn));
    assert_eq!(record.tool_call_id.as_deref(), Some("launch"));
    assert_eq!(
        requests.len(),
        5 + usize::from(path == StallPath::EarlyThenWait)
    );
    for (index, request) in requests.iter().enumerate() {
        assert_block_reminder(request, &id, index == 2 && path != StallPath::Wait);
    }
    let alert = &requests[requests.len() - 3].items;
    if path == StallPath::AlertInReminder {
        assert!(alert.iter().any(|item|matches!(item,ConversationItem::SystemReminder(r) if r.content.contains("suspected_stall") && r.content.contains(&id))));
    } else {
        let wait = tool_result_by_id(alert, "await");
        assert!(
            wait.ok == Some(true)
                && wait.content.contains("suspected_stall")
                && wait.content.contains(&id),
            "{wait:?}"
        );
    }
    let submitted = &requests.last().unwrap().items;
    let stops: Vec<_> = recorded_calls(submitted)
        .filter(|call| call.name == "kill_task")
        .collect();
    let owner_stop_count = stops.len();
    assert_eq!(owner_stop_count, 1);
    assert_eq!(
        serde_json::from_str::<Value>(&stops[0].arguments).unwrap(),
        json!({"task_id":id})
    );
    assert_eq!(tool_result_by_id(submitted, &stops[0].id).ok, Some(true));
    assert_eq!(parent_interventions(&parent), 0);
    assert_eq!(deliveries(&record, &result, &book), 1, "{record:?}");
    assert!(
        verified_stop(&record, &result, &parent, &book),
        "{record:?}"
    );
    assert_eq!(tasks.record_snapshots().len(), 1);
    let mut duplicate = book.clone();
    duplicate.push(record.delivery.clone().unwrap());
    assert_eq!(deliveries(&record, &result, &duplicate), 2);
    assert!(!verified_stop(&record, &result, &parent, &duplicate));
    let mut missing = record.clone();
    missing.delivery = None;
    assert!(!verified_stop(&missing, &result, &parent, &book));
    missing.tail_preview = "kill_task stopped; observed".into();
    assert!(!verified_stop(&missing, &result, &parent, &book));
    if path == StallPath::AlertInReminder {
        assert_rescue_rejected(&record, &result, parent.to_vec(), &book);
    }
    let mut failed = record;
    failed.cleanup_unconfirmed = true;
    assert!(!verified_stop(&failed, &result, &parent, &book));
}

#[tokio::test]
async fn bg_p1_root_retention_whole_json_and_idle_terminal_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let (start, ready, answer) = deferred_call();
    let (retry, requested, valid) = deferred_call();
    let f = HostFixture::new(
        vec![
            barrier_bash(dir.path(), "server", 7),
            start,
            retry,
            completed("server exited 7"),
        ],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w.with_background_task_auto_wake(false),
    )
    .await;
    let tasks = f.root_handle.tasks().unwrap();
    let rx = begin_prompt(&f.root_handle, "keep", "start and keep running");
    timeout(Duration::from_secs(8), ready.notified())
        .await
        .unwrap();
    let id = tasks.running_snapshots()[0].id.clone();
    let envelope = json!({"answer":"running","retain_task_ids":[id]}).to_string();
    let invalid = format!("I confirm {envelope}");
    answer
        .send(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: invalid.clone(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(invalid, vec![]),
            },
        ])
        .unwrap();
    timeout(Duration::from_secs(8), requested.notified())
        .await
        .unwrap();
    assert!(!tasks.is_retained(&id));
    assert!(f.root_probe.captured_requests()[2].items.iter().any(|item|matches!(item,
        ConversationItem::SystemReminder(r) if r.content.contains("Reminder 1.") && r.content.contains(&id))));
    valid
        .send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(envelope, vec![]),
        }])
        .unwrap();
    let outcome = timeout(Duration::from_secs(8), rx).await.unwrap().unwrap();
    assert!(matches!(outcome,TurnOutcome::Completed{final_text} if final_text=="running"));
    assert!(tasks.is_retained(&id));
    assert!(tasks.record_snapshot(&id).unwrap().delivery.is_none());
    std::fs::write(dir.path().join("server.release"), "").unwrap();
    wait_until("retained command exit wake", || {
        f.root_probe.captured_requests().len() == 4
    })
    .await;
    let row = tasks.record_snapshot(&id).unwrap();
    assert_eq!(
        row.confirmed_termination(),
        Some(&tools::TerminationReason::Exited(7))
    );
    assert_eq!(
        row.delivery.unwrap().owner_session_id,
        tasks.owner_session_id()
    );
    let history = f.root_chat.items().await.unwrap();
    assert_eq!(
        history
            .iter()
            .filter(
                |item| matches!(item,ConversationItem::BackgroundTaskNotice(n)
        if n.entries.iter().any(|e| e.task_id==id && e.exit_code==Some(7)))
            )
            .count(),
        1
    );
    assert_eq!(
        recorded_calls(&history)
            .filter(|c| c.name == "bash")
            .count(),
        1
    );
    assert!(!history.iter().any(
        |i| matches!(i,ConversationItem::Assistant(a) if a.content.contains("retain_task_ids"))
    ));
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn bg_p1_mixed_service_success() {
    mixed_service(Some(0)).await;
}
#[tokio::test]
async fn bg_p1_mixed_service_failure() {
    mixed_service(Some(7)).await;
}
#[tokio::test]
async fn bg_p1_mixed_service_hang() {
    mixed_service(None).await;
}

async fn mixed_service(exit: Option<i32>) {
    use tools::TerminationReason;
    let (launch, started, run) = deferred_call();
    let (early, checking, query) = deferred_call();
    let (retain, _, retained) = deferred_call();
    let (diagnose, diagnosed, stop) = deferred_call();
    let (close, _, shutdown) = deferred_call();
    let (read, _, inspect) = deferred_call();
    let expected = match exit {
        Some(0) => "test passed",
        Some(_) => "test failed exit 7",
        None => "test hung and was stopped",
    };
    let mut child = vec![
        launch,
        calls_response(vec![tool_call(
            "verify",
            "bash",
            json!({"command":"python3 verify.py","block_until_ms":0,"timeout":240000}),
        )]),
        early,
    ];
    if exit.is_none() {
        child.push(calls_response(vec![tool_call(
            "inspect",
            "read_file",
            json!({"file_path":"verify.py"}),
        )]));
        child.push(diagnose);
    }
    child.push(completed(expected));
    let f = HostFixture::new(
        vec![
            completed("retaining the ID in prose only"),
            retain,
            read,
            close,
            completed("shutdown verified"),
        ],
        vec![("default", vec![child])],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w.with_background_task_auto_wake(false),
    )
    .await;
    f.root_handle.begin_idle_checkpoint_for_test(1);
    let ctrl = f.control();
    spawn_worker(ctrl.as_ref()).await;
    timeout(Duration::from_secs(8), started.notified())
        .await
        .unwrap();
    let worker = snap_by_path(ctrl.as_ref(), WORKER).await;
    let tasks = f.observed(&worker.session_id).tasks.unwrap();
    let parent = f.root_handle.tasks().unwrap();
    let probe = f.child_probes.lock().unwrap()["default"][0].clone();
    // Bind an ephemeral loopback port and check the serving process itself
    // before and after teardown. The command never serves workspace files.
    std::fs::write(
        f.cwd.join("service.py"),
        r#"import os,socket
from pathlib import Path
with socket.socket() as s:
    s.bind(('127.0.0.1',0))
    s.listen()
    print('ready',flush=True)
    Path('address.tmp').write_text(str(s.getsockname()[1]))
    Path('address.tmp').replace('address')
    while True:
        c,_=s.accept()
        with c:
            c.sendall(str(os.getpid()).encode())
            print('served',flush=True)
"#,
    )
    .unwrap();
    let end = exit.map_or_else(
        || "while True: time.sleep(60)".into(),
        |code| {
            format!("while not Path('release').exists(): time.sleep(.01)\nraise SystemExit({code})")
        },
    );
    std::fs::write(
        f.cwd.join("verify.py"),
        format!(
            r#"import time,socket
from pathlib import Path
while not Path('address').exists(): time.sleep(.01)
with socket.create_connection(('127.0.0.1',int(Path('address').read_text())),timeout=3) as s:
    Path('pid.tmp').write_bytes(s.makefile('rb').read())
    Path('pid.tmp').replace('pid')
{end}
"#
        ),
    )
    .unwrap();
    answer_call(
        run,
        tool_call(
            "service",
            "bash",
            json!({"command":"python3 -u service.py","block_until_ms":0,"timeout":240000}),
        ),
    );
    timeout(Duration::from_secs(8), checking.notified())
        .await
        .unwrap();
    wait_until("real service response", || f.cwd.join("pid").exists()).await;
    let lookup = |call: &str| {
        tasks
            .record_snapshots()
            .into_iter()
            .find(|r| r.tool_call_id.as_deref() == Some(call))
            .unwrap()
    };
    let service = lookup("service");
    let id = service.id.clone();
    let test = lookup("verify").id;
    let pid = std::fs::read_to_string(f.cwd.join("pid"))
        .unwrap()
        .parse::<i32>()
        .unwrap();
    assert!(pid > 1);
    let addr = std::fs::read_to_string(f.cwd.join("address"))
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let ping = || {
        use std::io::Read;
        let mut s = std::net::TcpStream::connect_timeout(
            &([127, 0, 0, 1], addr).into(),
            Duration::from_secs(2),
        )
        .unwrap();
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut reply = String::new();
        s.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, pid.to_string());
    };
    ping();
    assert!(parent.record_snapshot(&id).is_none());
    assert!(tasks.record_snapshot(&test).unwrap().delivery.is_none());
    ping();
    if exit.is_some() {
        std::fs::write(f.cwd.join("release"), "").unwrap();
        wait_until("test exited before observation", || {
            tasks.record_snapshot(&test).unwrap().termination.is_some()
        })
        .await;
        assert!(tasks.record_snapshot(&test).unwrap().delivery.is_none());
        assert!(parent.record_snapshot(&id).is_none());
        answer_call(
            query,
            tool_call(
                "verify-result",
                "get_task_output",
                json!({"task_id":test,"timeout":5000}),
            ),
        );
    } else {
        tokio::time::pause();
        let (resume, hold) = std::sync::mpsc::channel();
        let watchdog =
            tokio::task::spawn_blocking(move || hold.recv_timeout(Duration::from_secs(10)));
        answer_call(
            query,
            tool_call(
                "await",
                "get_task_output",
                json!({"task_id":test,"timeout":180000}),
            ),
        );
        wait_frozen(|| tasks.has_active_waiters(&test)).await;
        tokio::time::advance(Duration::from_secs(121)).await;
        wait_frozen(|| tasks.stall(&test).is_some() && tasks.stall(&id).is_some()).await;
        tokio::time::resume();
        resume.send(()).unwrap();
        watchdog.await.unwrap().unwrap();
        timeout(Duration::from_secs(8), diagnosed.notified())
            .await
            .unwrap();
        let requests = probe.captured_requests();
        assert!(
            tool_result_by_id(&requests.last().unwrap().items, "inspect")
                .content
                .contains("while True: time.sleep(60)")
        );
        assert!(parent.record_snapshot(&id).is_none());
        ping();
        wait_until("service recovered", || tasks.stall(&id).is_none()).await;
        answer_call(
            stop,
            tool_call("stop", "kill_task", json!({"task_id":test})),
        );
    }
    let result = worker_result(&f, expected).await;
    let record = tasks.record_snapshot(&test).unwrap();
    assert_eq!(
        record.termination,
        Some(exit.map_or(TerminationReason::ModelStopped, TerminationReason::Exited))
    );
    let book = owner_deliveries(&f, &worker.session_id);
    assert!(delivered_to_owner(&record, &result, &book));
    assert_eq!(deliveries(&record, &result, &book), 1);
    let report = result.background_tasks.as_ref().unwrap();
    assert!(report.unresolved.is_empty());
    assert_eq!(report.handoffs.len(), 1);
    let receipt = &report.handoffs[0];
    assert_eq!(receipt.task.task_id, id);
    assert_eq!(receipt.previous_session_id, worker.session_id);
    assert_eq!(
        Some(receipt.owner_session_id.clone()),
        parent.owner_session_id()
    );
    assert!(!receipt.commit_id.is_empty());
    assert!(tasks.record_snapshot(&id).is_none());
    assert!(parent.record_snapshot(&test).is_none());
    let moved = parent.record_snapshot(&id).unwrap();
    assert_eq!(moved.provenance, service.provenance);
    assert_eq!(moved.started_at_ms, service.started_at_ms);
    let progress = parent
        .wait_all_with_reason(std::slice::from_ref(&id), 0, &CancellationToken::new())
        .await
        .items[0]
        .progress
        .unwrap();
    if exit.is_none() {
        assert!(progress.elapsed_ms >= 121_000);
        assert_eq!(progress.stall_count, 1);
        assert!(!progress.stalled);
    }
    assert!(moved.delivery.is_none() && moved.termination.is_none());
    assert_eq!(tasks.kill(&id).await, tools::KillOutcome::NotFound);
    retained
        .send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                json!({"answer":"still pending","retain_task_ids":[id]}).to_string(),
                vec![],
            ),
        }])
        .unwrap();
    let kept = prompt_outcome(&f.root_handle, "retain", "keep running").await;
    assert!(
        matches!(kept,TurnOutcome::Completed{ref final_text} if final_text=="still pending"),
        "{kept:?}"
    );
    assert!(parent.is_retained(&id));
    let requests = f.root_probe.captured_requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].items.iter().any(|item|matches!(item,ConversationItem::SystemReminder(r)
        if r.content.contains("retain_task_ids") && r.content.contains(&id) && r.content.contains("Reminder 1."))));
    assert!(!f.root_chat.items().await.unwrap().iter().any(|item| matches!(item,
        ConversationItem::Assistant(a) if a.content.contains("retain_task_ids") || a.content.contains("prose only"))));
    assert!(f
        .root_handle
        .terminate_agent(WORKER)
        .await
        .unwrap()
        .is_clean());
    ping();
    ping();
    wait_until("log survived child teardown", || {
        parent.read_task_log_page(&id, 0, 1024).is_ok_and(|p| {
            p.content.starts_with("ready") && p.content.matches("served").count() >= 3
        })
    })
    .await;
    answer_call(
        inspect,
        tool_call(
            "check-service",
            "get_task_output",
            json!({"task_id":id,"timeout":0}),
        ),
    );
    answer_call(
        shutdown,
        tool_call("close", "kill_task", json!({"task_id":id})),
    );
    let outcome = prompt_outcome(&f.root_handle, "shutdown", "close the retained service").await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let terminal = parent.record_snapshot(&id).unwrap();
    assert_eq!(terminal.termination, Some(TerminationReason::ModelStopped));
    assert!(!terminal.cleanup_unconfirmed);
    let proof = terminal.delivery.unwrap();
    assert_eq!(proof.task_id, id);
    assert_eq!(
        proof.owner_session_id.as_ref(),
        Some(&receipt.owner_session_id)
    );
    assert_eq!(
        proof.owner_session_id,
        Some(receipt.owner_session_id.clone())
    );
    assert!(matches!(proof.kind, tools::DeliverySource::Builtin { .. }));
    // SAFETY: signal zero only checks liveness of our recorded fixture.
    assert_ne!(unsafe { libc::kill(pid, 0) }, 0);
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn bg_p1_b03_max_turns_hands_off_running_task_and_keeps_failure() {
    check_b03_child_exit(true, B03Exit::MaxTurns).await;
}

#[tokio::test]
async fn bg_p1_b03_max_turns_cleans_running_task_without_receiver() {
    check_b03_child_exit(false, B03Exit::MaxTurns).await;
}

#[tokio::test]
async fn bg_p1_b03_permission_denied_hands_off_and_keeps_denial() {
    check_b03_child_exit(true, B03Exit::Denied).await;
}

#[tokio::test]
async fn bg_p1_b03_permission_denied_cleans_without_receiver() {
    check_b03_child_exit(false, B03Exit::Denied).await;
}

#[derive(Clone, Copy)]
enum B03Exit {
    MaxTurns,
    Denied,
}

async fn check_b03_child_exit(can_receive: bool, exit: B03Exit) {
    let denied = matches!(exit, B03Exit::Denied);
    let permission = denied.then(|| QueuedAskPermission::new(false));
    let last_call = match exit {
        B03Exit::MaxTurns => tool_call("inspect", "read_file", json!({"file_path":"child-group"})),
        B03Exit::Denied => tool_call(
            "denied",
            "write_file",
            json!({"file_path":"denied.txt","content":"forbidden"}),
        ),
    };
    let mut roles = RoleCatalog::builtin();
    roles
        .register(AgentRole {
            name: "limited".into(),
            description: "Two-step worker".into(),
            can_background_bash: true,
            max_turns: Some(if denied { 4 } else { 2 }),
            fork_turns: Some(ForkTurns::None),
            ..Default::default()
        })
        .unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    // The last sample is another tool call, never a normal final answer.
    let f = HostFixture::new(
        vec![],
        vec![(
            "limited",
            vec![vec![
                calls_response(vec![tool_call(
                    "running",
                    "bash",
                    json!({"command":"ps -o pgid= -p $$ > child-group; exec sleep 60","block_until_ms":0}),
                )]),
                gated_calls(
                    started.clone(),
                    release.clone(),
                    vec![last_call],
                ),
            ]],
        )],
        match &permission {
            Some(handle) => handle.clone(),
            None => Arc::new(AtomicPermission::allow_all()),
        },
        |w, _| w.with_role_catalog(roles).with_background_task_auto_wake(false),
    )
    .await;
    let ctrl = f.control();
    f.root_handle.begin_idle_checkpoint_for_test(1);
    let parent = f.root_handle.tasks().unwrap();
    let pause = (!can_receive).then(|| {
        f.root_handle
            .tool_bridge()
            .unwrap()
            .try_pause_commands()
            .unwrap()
    });
    ctrl.spawn_agent(
        "worker",
        "verify".into(),
        Some("limited"),
        Some(ForkTurns::None),
        None,
        None,
        None,
        "spawn-limited",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let worker = wait_for_status(ctrl.as_ref(), WORKER, AgentStatus::Running).await;
    let turn = worker.active_turn_id.unwrap();
    let child = f.observed(&worker.session_id).tasks.unwrap();
    let before = child.record_snapshots();
    let [task] = before.as_slice() else {
        panic!("{before:?}")
    };
    let id = &task.id;
    assert_eq!(task.phase, tools::TaskPhase::Running);
    assert_eq!(task.owner_session_id.as_ref(), Some(&worker.session_id));
    assert_eq!(task.provenance.as_ref().unwrap().started_turn_id, turn);
    assert!(parent.record_snapshot(id).is_none());
    let read_group = || {
        std::fs::read_to_string(f.cwd.join("child-group"))
            .ok()?
            .trim()
            .parse::<i32>()
            .ok()
    };
    wait_until("limited worker process group", || read_group().is_some()).await;
    let group = read_group().unwrap();
    assert!(group > 1);
    // SAFETY: signal zero only probes the fixture's process group.
    let probe = || unsafe { libc::kill(-group, 0) };
    assert_eq!(probe(), 0);
    if let Some(permission) = permission {
        permission.push_for_path(WORKER, PermissionDecision::Deny, None);
    }
    release.notify_one();

    let status = if denied {
        AgentStatus::Interrupted
    } else {
        AgentStatus::Errored
    };
    let failed = wait_for_status(ctrl.as_ref(), WORKER, status).await;
    assert_eq!(failed.session_id, worker.session_id);
    assert_eq!(failed.last_turn_id.as_ref(), Some(&turn));
    assert_eq!(
        f.child_probes.lock().unwrap()["limited"][0]
            .captured_requests()
            .len(),
        2
    );
    let matches_turn = |m: &AgentMessageItem| {
        m.sender_session_id == worker.session_id && m.turn_id.as_ref() == Some(&turn)
    };
    wait_until_async("abnormal worker result", || async {
        f.read_agent_messages_on_root()
            .await
            .iter()
            .any(matches_turn)
    })
    .await;
    let mail = f.read_agent_messages_on_root().await;
    let results: Vec<_> = mail.iter().filter(|m| matches_turn(m)).collect();
    assert_eq!(results.len(), 1);
    let result = results[0];
    if denied {
        assert_eq!(result.status, Some(protocol::AgentTurnStatus::Interrupted));
        assert!(result.body.contains("permission denied"), "{}", result.body);
        assert!(!f.cwd.join("denied.txt").exists());
    } else {
        assert_eq!(result.status, Some(protocol::AgentTurnStatus::Errored));
        if can_receive {
            assert!(
                result.body.contains("maximum of 2 steps"),
                "{}",
                result.body
            );
        }
    }
    let report = result.background_tasks.as_ref().unwrap();
    assert_eq!(report.owner_agent_path, WORKER);
    if can_receive {
        assert!(report.unresolved.is_empty());
        assert_eq!(report.handoffs.len(), 1);
        let receipt = &report.handoffs[0];
        assert_eq!(&receipt.task.task_id, id);
        assert_eq!(receipt.previous_session_id, worker.session_id);
        assert_eq!(receipt.owner_session_id, f.root_handle.session_id());
        assert!(child.record_snapshot(id).is_none());
        let moved = parent.record_snapshot(id).unwrap();
        assert_eq!(moved.provenance, task.provenance);
        assert_eq!(moved.owner_session_id, parent.owner_session_id());
        assert_eq!(moved.phase, tools::TaskPhase::Running);
        assert!(moved.termination.is_none() && moved.delivery.is_none());
        assert_eq!(parent.stop_reason(id), None);
        assert_eq!(probe(), 0);
    } else {
        assert_eq!(
            report.reason,
            (!denied).then_some(protocol::BackgroundReportReason::MaxTurns)
        );
        assert!(report.handoffs.is_empty());
        assert_eq!(report.unresolved.len(), 1);
        assert_eq!(&report.unresolved[0].task_id, id);
        assert_eq!(
            report.unresolved[0].phase,
            Some(protocol::BackgroundReportPhase::Running)
        );
        assert!(parent.record_snapshot(id).is_none());
        let cleaned = child.record_snapshot(id).unwrap();
        assert_eq!(cleaned.owner_session_id, task.owner_session_id);
        assert_eq!(
            cleaned.confirmed_termination(),
            Some(&tools::TerminationReason::SessionClosed)
        );
        assert!(!cleaned.output_drain_incomplete && cleaned.delivery.is_none());
        assert_eq!(probe(), -1, "cleanup must precede root shutdown");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
    drop(pause);
    assert!(f
        .root_handle
        .shutdown_tree_with_report()
        .await
        .unwrap()
        .is_clean());
    if can_receive {
        let cleaned = parent.record_snapshot(id).unwrap();
        assert_eq!(
            cleaned.confirmed_termination(),
            Some(&tools::TerminationReason::SessionClosed)
        );
        assert!(!cleaned.output_drain_incomplete);
        assert_eq!(probe(), -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}

#[tokio::test]
async fn bg_p1_failed_child_hands_off_and_keeps_failure() {
    let f = HostFixture::new(
        vec![],
        vec![(
            "default",
            vec![vec![
                calls_response(vec![tool_call(
                    "running",
                    "bash",
                    json!({"command":"sleep 60","block_until_ms":0}),
                )]),
                ScriptedResponse::Events(vec![SamplingEvent::Error {
                    request_id: String::new(),
                    error: sampler::SamplingError::Lagged,
                }]),
            ]],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w.with_background_task_auto_wake(false),
    )
    .await;
    f.root_handle.begin_idle_checkpoint_for_test(1);
    let ctrl = f.control();
    spawn_worker(ctrl.as_ref()).await;
    let child = wait_for_status(ctrl.as_ref(), WORKER, AgentStatus::Errored).await;
    wait_until_async("failed child result", || async {
        !f.read_agent_messages_on_root().await.is_empty()
    })
    .await;
    let messages = f.read_agent_messages_on_root().await;
    let result = messages
        .iter()
        .find(|m| m.sender_session_id == child.session_id)
        .unwrap();
    assert_eq!(result.status, Some(protocol::AgentTurnStatus::Errored));
    let report = result.background_tasks.as_ref().unwrap();
    assert_eq!(report.handoffs.len(), 1);
    assert!(report.unresolved.is_empty());
    let id = &report.handoffs[0].task.task_id;
    let tasks = f.root_handle.tasks().unwrap();
    assert_eq!(
        tasks.record_snapshot(id).unwrap().owner_session_id,
        tasks.owner_session_id()
    );
    assert!(f
        .observed(&child.session_id)
        .tasks
        .unwrap()
        .record_snapshot(id)
        .is_none());
    assert!(tasks.record_snapshot(id).unwrap().termination.is_none());
    assert!(f
        .root_handle
        .shutdown_tree_with_report()
        .await
        .unwrap()
        .is_clean());
    assert_eq!(
        tasks.record_snapshot(id).unwrap().termination,
        Some(tools::TerminationReason::SessionClosed)
    );
}

#[tokio::test]
async fn bg_p1_model_interrupt_refused_host_cancel_cleans_only_owned() {
    let started = Arc::new(Notify::new());
    let f = HostFixture::new(
        vec![],
        vec![(
            "default",
            vec![vec![
                calls_response(vec![tool_call(
                    "cmd",
                    "bash",
                    json!({"command":"sleep 60","block_until_ms":0}),
                )]),
                gated_text(started.clone(), Arc::new(Notify::new()), "discard"),
            ]],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w.with_background_task_auto_wake(false),
    )
    .await;
    f.root_handle.begin_idle_checkpoint_for_test(1);
    let ctrl = f.control();
    spawn_worker(ctrl.as_ref()).await;
    timeout(Duration::from_secs(6), started.notified())
        .await
        .unwrap();
    let child = snap_by_path(ctrl.as_ref(), WORKER).await;
    let tasks = f.observed(&child.session_id).tasks.unwrap();
    let id = tasks.running_snapshots()[0].id.clone();
    assert!(ctrl
        .interrupt_agent(WORKER, None, "interrupt", &CancellationToken::new())
        .await
        .is_err());
    assert!(tasks.record_snapshot(&id).unwrap().termination.is_none());
    assert!(tasks.stop_reason(&id).is_none());
    let (stale, untouched) = f
        .root_handle
        .cancel_subagent_turn_with_report(&f.root_handle.session_id(), &child.session_id, "stale")
        .await
        .unwrap();
    assert_eq!(stale, tools::HostCancelOutcome::StaleOrIdle);
    assert!(untouched.is_empty());
    assert!(tasks.record_snapshot(&id).unwrap().termination.is_none());
    let (_, report) = f
        .root_handle
        .cancel_subagent_turn_with_report(
            &f.root_handle.session_id(),
            &child.session_id,
            child.active_turn_id.as_deref().unwrap(),
        )
        .await
        .unwrap();
    let closed = report
        .iter()
        .find(|r| r.id == id)
        .expect("host cleanup report");
    assert!(closed.termination.is_some() && !closed.cleanup_unconfirmed);
    assert!(f
        .root_handle
        .tasks()
        .unwrap()
        .record_snapshot(&id)
        .is_none());
    f.root_handle.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn bg_p1_review_cancel_native_foreground_receipt() {
    check_native_foreground_receipt(NativeForeground::Reserved).await;
}

#[cfg(unix)]
#[tokio::test]
async fn bg_p1_restricted_fg_native_running_cancel() {
    check_native_foreground_receipt(NativeForeground::Restricted).await;
}

#[cfg(unix)]
#[tokio::test]
async fn bg_p1_restricted_fg_native_stop_preserves_exit_seven() {
    check_native_foreground_receipt(NativeForeground::ExitSeven).await;
}

#[cfg(unix)]
#[derive(Clone, Copy, Eq, PartialEq)]
enum NativeForeground {
    Reserved,
    Restricted,
    ExitSeven,
}

#[cfg(unix)]
async fn check_native_foreground_receipt(case: NativeForeground) {
    let restricted = case != NativeForeground::Reserved;
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("foreground.group");
    // This process cannot complete on its own before the host cancels it.
    // Its group marker is a barrier, not an estimate of spawn latency.
    let command = if case == NativeForeground::ExitSeven {
        // Install the handler before publishing the marker. The real exit
        // status wins even when the host's stop triggered the exit.
        // Block in the shell's own read. Waiting on an external sleep can
        // defer the trap beyond the SIGTERM grace period on Linux.
        format!(
            "mkfifo hold && exec 3<>hold || exit 1; trap 'exit 7' TERM; echo $$ > '{}'; read -r line <&3",
            marker.display()
        )
    } else {
        format!("ps -o pgid= -p $$ > '{}'; exec sleep 120", marker.display())
    };
    let mut roles = RoleCatalog::builtin();
    let (role, call, args) = if restricted {
        roles
            .register(AgentRole {
                name: "restricted_fg".into(),
                description: "Run foreground commands".into(),
                allowed_tools: Some(vec!["bash".into()]),
                can_background_bash: false,
                ..Default::default()
            })
            .unwrap();
        ("restricted_fg", "fg-only", json!({"command":command}))
    } else {
        (
            "default",
            "foreground-reserved",
            json!({"command":command,"block_until_ms":30000}),
        )
    };
    let mut batches = vec![(
        role,
        vec![vec![calls_response(vec![tool_call(call, "bash", args)])]],
    )];
    if case == NativeForeground::Restricted {
        batches.push(("default", vec![vec![
            calls_response(vec![tool_call("peer-interrupt", "interrupt_agent", json!({"target":WORKER}))]),
            calls_response(vec![tool_call("peer-command", "bash", json!({"command":format!("touch '{}'; exec sleep 120", dir.path().join("peer.ready").display())}))]),
        ]]));
    }
    let f = HostFixture::new(
        vec![],
        batches,
        Arc::new(AtomicPermission::allow_all()),
        |w, _| {
            w.with_role_catalog(roles)
                .with_background_task_auto_wake(false)
        },
    )
    .await;
    f.root_handle.begin_idle_checkpoint_for_test(1);
    let control = f.control();
    control
        .spawn_agent(
            "worker",
            "verify".into(),
            restricted.then_some(role),
            Some(ForkTurns::None),
            None,
            None,
            None,
            "spawn-worker",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let group = || {
        std::fs::read_to_string(&marker)
            .ok()?
            .trim()
            .parse::<i32>()
            .ok()
            .filter(|g| *g > 1)
    };
    wait_until("foreground command running", || group().is_some()).await;
    let pgid = group().unwrap();
    let child = snap_by_path(control.as_ref(), WORKER).await;
    let observed = f.observed(&child.session_id);
    let tasks = observed.tasks.unwrap();
    if case == NativeForeground::Restricted {
        assert!(observed.tool_names.iter().any(|name| name == "bash"));
        assert!(!observed
            .tool_names
            .iter()
            .any(|name| matches!(name.as_str(), "get_task_output" | "kill_task")));
        assert!(tasks.known_ids().is_empty());
        let refusal = control
            .interrupt_agent(WORKER, None, "interrupt", &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(refusal.to_string().contains("active commands"), "{refusal}");
        control
            .spawn_agent(
                "peer",
                "verify".into(),
                Some("default"),
                Some(ForkTurns::None),
                None,
                None,
                None,
                "spawn-peer",
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        wait_until("sibling foreground command", || {
            dir.path().join("peer.ready").exists()
        })
        .await;
        let requests = f.child_probes.lock().unwrap()["default"][0].captured_requests();
        let refusal = tool_result_by_id(&requests.last().unwrap().items, "peer-interrupt");
        assert_eq!(refusal.ok, Some(false));
        assert!(
            refusal.content.contains("direct parent"),
            "{}",
            refusal.content
        );
        // SAFETY: signal zero only probes the fixture's process group.
        assert_eq!(unsafe { libc::kill(-pgid, 0) }, 0);
    }
    assert!(
        tasks.running_snapshots().is_empty(),
        "must still be in the foreground"
    );
    let turn = child.active_turn_id.as_deref().unwrap();
    let (outcome, report) = f
        .root_handle
        .cancel_subagent_turn_with_report(&f.root_handle.session_id(), &child.session_id, turn)
        .await
        .unwrap();
    assert_eq!(outcome, tools::HostCancelOutcome::Confirmed);
    // SAFETY: only probe the fixture's own recorded process group.
    assert_eq!(unsafe { libc::kill(-pgid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    let [item] = report.as_slice() else {
        panic!("one original launch expected: {report:?}")
    };
    assert_eq!(item.owner_session_id.as_ref(), Some(&child.session_id));
    assert_eq!(item.provenance.as_ref().unwrap().started_turn_id, turn);
    assert_eq!(item.tool_call_id.as_deref(), Some(call));
    if case == NativeForeground::ExitSeven {
        assert_eq!(
            item.confirmed_termination(),
            Some(&tools::TerminationReason::Exited(7))
        );
    } else {
        assert!(
            matches!(
                item.confirmed_termination(),
                Some(
                    tools::TerminationReason::SessionClosed | tools::TerminationReason::Signaled(_)
                )
            ),
            "{item:?}"
        );
    }
    assert!(!item.cleanup_unconfirmed && !item.output_drain_incomplete);
    assert!(item.delivery.is_none() && tasks.known_ids().is_empty());
    assert!(f.root_handle.tasks().unwrap().known_ids().is_empty());
    if case == NativeForeground::Restricted {
        let peer = snap_by_path(control.as_ref(), "/root/peer").await;
        assert_eq!(peer.status, AgentStatus::Running);
        let peer_tasks = f.observed(&peer.session_id).tasks.unwrap();
        assert!(peer_tasks.record_snapshot(&item.id).is_none());
        // Even possession of a host receipt ID conveys no task capability.
        for registry in [f.root_handle.tasks().unwrap(), peer_tasks] {
            let args = json!({"task_id":item.id});
            let read = call_coord_tool(
                TaskOutputTool {
                    tasks: registry.clone(),
                },
                &f.cwd,
                None,
                "read-receipt",
                args.clone(),
            )
            .await;
            let stop = call_coord_tool(
                KillTaskTool { tasks: registry },
                &f.cwd,
                None,
                "stop-receipt",
                args,
            )
            .await;
            assert!(!read.ok && !stop.ok);
        }
        let (outcome, peer_report) = f
            .root_handle
            .cancel_subagent_turn_with_report(
                &f.root_handle.session_id(),
                &peer.session_id,
                peer.active_turn_id.as_deref().unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(outcome, tools::HostCancelOutcome::Confirmed);
        let [other] = peer_report.as_slice() else {
            panic!("{peer_report:?}")
        };
        assert_ne!(other.id, item.id);
        assert_eq!(other.owner_session_id.as_ref(), Some(&peer.session_id));
        assert_eq!(other.tool_call_id.as_deref(), Some("peer-command"));
        assert_eq!(
            other.confirmed_termination(),
            Some(&tools::TerminationReason::SessionClosed)
        );
    }
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn bg_p1_review_receiver_observes_exit_seven() {
    let dir = tempfile::tempdir().unwrap();
    let (answer, started, tx) = deferred_call();
    let f = HostFixture::new(
        vec![completed("reviewed")],
        vec![(
            "default",
            vec![vec![barrier_bash(dir.path(), "service", 7), answer]],
        )],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w.with_background_task_auto_wake(false),
    )
    .await;
    f.root_handle.begin_idle_checkpoint_for_test(1);
    spawn_worker(f.control().as_ref()).await;
    timeout(Duration::from_secs(6), started.notified())
        .await
        .unwrap();
    let child = snap_by_path(f.control().as_ref(), WORKER).await;
    let old = f.observed(&child.session_id).tasks.unwrap();
    let id = old.running_snapshots()[0].id.clone();
    tx.send(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant("ready", vec![]),
    }])
    .unwrap();
    let result = worker_result(&f, "ready").await;
    let parent = f.root_handle.tasks().unwrap();
    assert_eq!(
        result.background_tasks.unwrap().handoffs[0].task.task_id,
        id
    );
    assert!(old.record_snapshot(&id).is_none());
    assert!(parent.received_service(&id));
    assert!(parent.record_snapshot(&id).unwrap().delivery.is_none());
    let mut events = f.root_handle.subscribe().unwrap();
    std::fs::write(dir.path().join("service.release"), "").unwrap();
    // A transferred task wakes its idle owner even with ordinary wakes off.
    // Terminal publication and delivery may finish in the same actor poll.
    timeout(Duration::from_secs(10), async {
        let mut wake = None;
        loop {
            match events.recv().await.expect("root events") {
                SessionEvent::BackgroundWakeStarted { turn_id, task_ids } => {
                    assert_eq!(task_ids, [id.clone()]);
                    assert!(wake.replace(turn_id).is_none());
                    assert!(parent.record_snapshot(&id).unwrap().delivery.is_some());
                }
                SessionEvent::TurnEnded {
                    prompt_id, outcome, ..
                } if wake.as_ref() == Some(&prompt_id) => {
                    assert_eq!(
                        outcome,
                        TurnOutcome::Completed {
                            final_text: "reviewed".into()
                        }
                    );
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("receiver should wake to review the exit");
    let row = parent.record_snapshot(&id).unwrap();
    assert_eq!(
        row.confirmed_termination(),
        Some(&tools::TerminationReason::Exited(7))
    );
    let proof = row.delivery.unwrap();
    assert!(matches!(proof.kind, tools::DeliverySource::Notice { .. }));
    assert_eq!(proof.task_id, id);
    assert_eq!(proof.owner_session_id, parent.owner_session_id());
    let requests = f.root_probe.captured_requests();
    assert_eq!(requests.iter().filter(|q|q.items.iter().any(|i|matches!(i,ConversationItem::BackgroundTaskNotice(n) if n.entries.iter().any(|e|e.task_id==id && e.exit_code==Some(7))))).count(),1);
    f.root_handle.shutdown().await.unwrap();
}

// §5.4 B01. Observe the published bytes before adding a candidate. A producer
// barrier by itself would not prove that the draft reached the user.
#[tokio::test]
async fn bg_p1_b01_root_streamed_draft_invalidated_by_new_candidate() {
    let release = Arc::new(Notify::new());
    let (retry, offered, confirm) = deferred_call();
    let delta = |text: &str| SamplingEvent::TextDelta {
        request_id: String::new(),
        text: text.into(),
    };
    let f = HostFixture::new(
        vec![
            calls_response(vec![tool_call(
                "one-check",
                "bash",
                json!({"command":"printf x >> check-count; printf check-finished","block_until_ms":5000}),
            )]),
            ScriptedResponse::PrefixGated {
                prefix: vec![delta("draft "), delta("visible")],
                started: Arc::new(Notify::new()),
                release: release.clone(),
                suffix: vec![
                    delta(" obsolete-suffix"),
                    SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("draft visible obsolete-suffix", vec![]),
                    },
                ],
            },
            retry,
            completed("late task exited"),
        ],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w.with_background_task_auto_wake(false),
    ).await;
    let mut events = f.root_handle.subscribe().unwrap();
    let tasks = f.root_handle.tasks().unwrap();
    let report = f.root_handle.subscribe_turn_report("draft");
    let mut turn = begin_prompt(&f.root_handle, "draft", "Run the check once and report.");
    let mut visible = String::new();
    timeout(Duration::from_secs(8), async {
        while visible != "draft visible" {
            if let SessionEvent::TextDelta { text } = events.recv().await.unwrap() {
                visible.push_str(&text);
                assert!("draft visible".starts_with(&visible), "{visible}");
            }
        }
    })
    .await
    .unwrap();
    assert!(tasks.running_snapshots().is_empty());
    assert_eq!(std::fs::read(f.cwd.join("check-count")).unwrap(), b"x");
    // Inject only the concurrent registration. Both answer attempts, the
    // original tool result and all user-visible events use the live root.
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "late-candidate".into(),
        1,
        Default::default(),
        None,
    );
    release.notify_one();
    timeout(Duration::from_secs(8), offered.notified())
        .await
        .unwrap();
    assert!(matches!(
        turn.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(!tasks.is_retained(&id));
    let requests = f.root_probe.captured_requests();
    assert_eq!(requests.len(), 3);
    assert_block_reminder(&requests[2], &id, true);
    assert!(requests[2]
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::SystemReminder(r)
        if r.content.contains("retain_task_ids") && r.content.contains(&id))));
    assert!(requests[2]
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::ToolResult(r)
        if r.tool_call_id == "one-check" && r.content.contains("check-finished"))));
    assert!(!requests[2]
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::Assistant(a)
        if a.content.contains("draft visible") || a.content.contains("obsolete-suffix"))));
    let accepted =
        json!({"answer":"check complete, service pending","retain_task_ids":[id]}).to_string();
    confirm
        .send(vec![
            delta(&accepted),
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(accepted, vec![]),
            },
        ])
        .unwrap();
    let outcome = timeout(Duration::from_secs(8), turn)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "check complete, service pending".into()
        }
    );
    let mut withdrawn = false;
    timeout(Duration::from_secs(8), async {
        loop {
            match events.recv().await.unwrap() {
                SessionEvent::Notice { text } if text.contains("Draft not submitted") => {
                    assert!(!withdrawn);
                    withdrawn = true;
                }
                SessionEvent::TextDelta { text } => {
                    assert!(withdrawn, "late draft bytes were displayed: {text}");
                    visible.push_str(&text);
                }
                SessionEvent::TurnEnded { prompt_id, .. } if prompt_id == "draft" => break,
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert!(withdrawn);
    assert_eq!(visible, "draft visiblecheck complete, service pending");
    let report = f
        .root_handle
        .receive_turn_report(report)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.retained_task_ids, [id.clone()]);
    assert_eq!(report.unresolved.len(), 1);
    assert_eq!(report.unresolved[0].task_id, id);
    let history = f.root_chat.items().await.unwrap();
    assert_eq!(
        recorded_calls(&history)
            .filter(|c| c.name == "bash")
            .count(),
        1
    );
    assert_eq!(std::fs::read(f.cwd.join("check-count")).unwrap(), b"x");
    assert!(!history
        .iter()
        .any(|i| matches!(i, ConversationItem::Assistant(a)
        if a.content.contains("draft visible") || a.content.contains("obsolete-suffix")
            || a.content.contains("retain_task_ids"))));
    assert!(tasks.is_retained(&id));
    tasks
        .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
        .unwrap();
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn bg_p1_b01_root_truncated_retention_retries_once_and_closes_own_service() {
    let (first, running, truncate) = deferred_call();
    let (retry, requested, retain) = deferred_call();
    let (query, _, inspect) = deferred_call();
    let (stop, _, close) = deferred_call();
    let f = HostFixture::new(
        vec![
            calls_response(vec![tool_call(
                "start-own",
                "bash",
                json!({"command":r#"sh -c 'echo $$ >> service.pid; while [ -f service.pid ]; do sleep 0.02; done'"#,"block_until_ms":0}),
            )]),
            first,
            retry,
            query,
            stop,
            completed("service stopped"),
        ],
        vec![],
        Arc::new(AtomicPermission::allow_all()),
        |w, _| w.with_background_task_auto_wake(false),
    ).await;
    let tasks = f.root_handle.tasks().unwrap();
    let report = f.root_handle.subscribe_turn_report("start");
    let mut turn = begin_prompt(
        &f.root_handle,
        "start",
        "Start the service once and keep it running.",
    );
    timeout(Duration::from_secs(8), running.notified())
        .await
        .unwrap();
    let pid_file = f.cwd.join("service.pid");
    wait_until("root service started", || {
        std::fs::read_to_string(&pid_file).is_ok_and(|s| s.ends_with('\n'))
    })
    .await;
    let original = std::fs::read_to_string(&pid_file).unwrap();
    let pid: i32 = original.trim().parse().unwrap();
    assert!(pid > 1);
    let live = tasks.running_snapshots();
    assert_eq!(live.len(), 1);
    let id = live[0].id.clone();
    let envelope = json!({"answer":"service ready","retain_task_ids":[id]}).to_string();
    let partial = envelope.strip_suffix('}').unwrap();
    let mut response = ConversationResponse::assistant(partial, vec![]);
    response.stop_reason = Some(protocol::StopReason::MaxTokens);
    truncate
        .send(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: partial.into(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response,
            },
        ])
        .unwrap();
    timeout(Duration::from_secs(8), requested.notified())
        .await
        .unwrap();
    assert!(matches!(
        turn.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(!tasks.is_retained(&id));
    assert!(tasks.stop_reason(&id).is_none());
    assert!(tasks.record_snapshot(&id).unwrap().delivery.is_none());
    let requests = f.root_probe.captured_requests();
    assert_eq!(requests.len(), 3);
    assert_block_reminder(&requests[2], &id, true);
    assert!(requests[2]
        .items
        .iter()
        .any(|i| matches!(i, ConversationItem::SystemReminder(r)
        if r.content.contains("retain_task_ids") && r.content.contains(&id))));
    let before = f.root_chat.items().await.unwrap();
    assert_eq!(
        recorded_calls(&before).filter(|c| c.name == "bash").count(),
        1
    );
    assert!(!before
        .iter()
        .any(|i| matches!(i, ConversationItem::Assistant(a)
        if a.content.contains("service ready") || a.content.contains("retain_task_ids"))));
    retain
        .send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(envelope, vec![]),
        }])
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(8), turn)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "service ready".into()
        }
    );
    let report = f
        .root_handle
        .receive_turn_report(report)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.retained_task_ids, [id.clone()]);
    assert_eq!(report.unresolved.len(), 1);
    assert_eq!(report.unresolved[0].task_id, id);
    assert!(tasks.is_retained(&id));
    assert_eq!(std::fs::read_to_string(&pid_file).unwrap(), original);
    assert_eq!(tasks.running_snapshots()[0].id, id);
    assert!(tasks.stall(&id).is_none());
    // SAFETY: signal zero only probes the fixture's own positive PID.
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    answer_call(
        inspect,
        tool_call(
            "inspect-own",
            "get_task_output",
            json!({"task_id":id,"timeout":0}),
        ),
    );
    answer_call(
        close,
        tool_call("close-own", "kill_task", json!({"task_id":id})),
    );
    let outcome = prompt_outcome(
        &f.root_handle,
        "close",
        "Check and close the retained service.",
    )
    .await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "service stopped".into()
        }
    );
    let row = tasks.record_snapshot(&id).unwrap();
    assert_eq!(
        row.confirmed_termination(),
        Some(&tools::TerminationReason::ModelStopped)
    );
    assert!(!row.cleanup_unconfirmed && !row.output_drain_incomplete);
    let delivery = row.delivery.unwrap();
    assert_eq!(delivery.owner_session_id, tasks.owner_session_id());
    assert_eq!(delivery.task_id, id);
    assert!(matches!(delivery.kind, tools::DeliverySource::Builtin {
        operation: tools::TaskOperation::KillTask, ref tool_call_id, ..
    } if tool_call_id == "close-own"));
    assert_eq!(
        f.root_handle
            .tasks_coordinator()
            .lock()
            .unwrap()
            .delivered_count(),
        1
    );
    assert!(tasks.running_snapshots().is_empty());
    let history = f.root_chat.items().await.unwrap();
    let calls = recorded_calls(&history).collect::<Vec<_>>();
    assert_eq!(
        calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        ["bash", "get_task_output", "kill_task"]
    );
    assert_eq!(
        serde_json::from_str::<Value>(&calls[2].arguments).unwrap(),
        json!({"task_id":id})
    );
    assert_eq!(
        history
            .iter()
            .filter(|i| matches!(i, ConversationItem::Assistant(a)
        if a.content == "service ready"))
            .count(),
        1
    );
    assert!(!history
        .iter()
        .any(|i| matches!(i, ConversationItem::Assistant(a)
        if a.content.contains("retain_task_ids"))));
    assert_eq!(std::fs::read_to_string(&pid_file).unwrap(), original);
    // SAFETY: the same PID must be gone after the verified stop.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    f.root_handle.shutdown().await.unwrap();
}

mod restricted_fg_external {
    use super::*;
    use tools::{
        BackendResult, CommandBackend, CommandCompletion, CommandExit, CommandHandle,
        CommandOutput, CommandSpec, OutputCursor, OutputView, TerminationReason,
    };

    const ROLE: &str = "restricted_fg";
    const CALL: &str = "restricted-external-call";

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Order {
        Running,
        Starting,
        LateRelease,
        NaturalExit,
        IncompleteOutput,
    }

    struct Backend(Arc<Controlled>);

    struct Controlled {
        order: Order,
        launch: Mutex<Option<(protocol::ExecutionOwner, CancellationToken)>>,
        ready: Notify,
        releasing: Notify,
        allow_release: Notify,
        stops: AtomicUsize,
        kills: AtomicUsize,
        snapshots: AtomicUsize,
        releases: AtomicUsize,
        released: AtomicBool,
    }

    #[async_trait]
    impl CommandBackend for Backend {
        async fn spawn(
            &self,
            spec: CommandSpec,
            cancel: CancellationToken,
        ) -> BackendResult<Arc<dyn CommandHandle>> {
            let previous = self
                .0
                .launch
                .lock()
                .unwrap()
                .replace((spec.owner, cancel.clone()));
            assert!(previous.is_none(), "command was launched twice");
            if self.0.order == Order::Starting {
                // Dispatch was accepted, but the handle is not available to Bash yet.
                self.0.ready.notify_one();
                cancel.cancelled().await;
            }
            Ok(self.0.clone())
        }
    }

    #[async_trait]
    impl CommandHandle for Controlled {
        async fn wait(&self) -> BackendResult<CommandExit> {
            let cancel = self.launch.lock().unwrap().as_ref().unwrap().1.clone();
            if self.order != Order::Starting {
                self.ready.notify_one();
            }
            cancel.cancelled().await;
            self.stops.fetch_add(1, Ordering::SeqCst);
            // The process may already have exited when the stop reached the backend.
            let natural = self.order == Order::NaturalExit;
            Ok(CommandExit {
                code: natural.then_some(7),
                signal: None,
                timed_out: false,
                cancelled: !natural,
                shell: None,
            })
        }

        async fn wait_completion(&self) -> BackendResult<CommandCompletion> {
            Ok(CommandCompletion {
                exit: self.wait().await?,
                output_failed: self.order == Order::IncompleteOutput,
            })
        }

        async fn output(&self, _: Option<OutputCursor>) -> BackendResult<CommandOutput> {
            self.snapshots.fetch_add(1, Ordering::SeqCst);
            Ok(CommandOutput::empty(OutputView::Snapshot))
        }

        fn request_kill(&self) {
            self.kills.fetch_add(1, Ordering::SeqCst);
        }

        async fn kill(&self) -> BackendResult<()> {
            self.request_kill();
            Ok(())
        }

        async fn release(&self) -> BackendResult<()> {
            assert_eq!(self.releases.fetch_add(1, Ordering::SeqCst), 0);
            self.releasing.notify_one();
            self.allow_release.notified().await;
            self.released.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    async fn cancel(order: Order) {
        let handle = Arc::new(Controlled {
            order,
            launch: Mutex::new(None),
            ready: Notify::new(),
            releasing: Notify::new(),
            allow_release: Notify::new(),
            stops: AtomicUsize::new(0),
            kills: AtomicUsize::new(0),
            snapshots: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            released: AtomicBool::new(false),
        });
        let mut roles = RoleCatalog::builtin();
        roles
            .register(AgentRole {
                name: ROLE.into(),
                description: "Foreground Bash only".into(),
                allowed_tools: Some(vec!["bash".into()]),
                can_background_bash: false,
                can_delegate: false,
                fork_turns: Some(ForkTurns::None),
                ..Default::default()
            })
            .unwrap();
        let backend = Backend(handle.clone());
        let f = HostFixture::new(
            vec![],
            vec![(
                ROLE,
                vec![vec![calls_response(vec![tool_call(
                    CALL,
                    "bash",
                    json!({"command":"printf controlled"}),
                )])]],
            )],
            Arc::new(AtomicPermission::allow_all()),
            move |w, cwd| {
                let ws =
                    protocol::WorkspaceIdentity::new("native".into(), cwd.to_path_buf(), vec![])
                        .unwrap();
                let policy = marker_policy(cwd.to_path_buf());
                let lock = FileOpLock::new();
                let files = Arc::new(tools::NativeFileBackend::new(
                    ws.clone(),
                    policy.clone(),
                    lock.clone(),
                ));
                w.with_role_catalog(roles)
                    .with_policy(policy)
                    .with_file_op_lock(lock)
                    .with_backends(
                        ws,
                        shell::ToolBackends {
                            files: files.clone(),
                            commands: Arc::new(backend),
                            discovery_files: files,
                        },
                    )
            },
        )
        .await;
        f.root_handle.begin_idle_checkpoint_for_test(1);
        let ctrl = f.control();
        ctrl.spawn_agent(
            "worker",
            "run once".into(),
            Some(ROLE),
            Some(ForkTurns::None),
            None,
            None,
            None,
            "spawn-restricted",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(5), handle.ready.notified())
            .await
            .expect("external launch");
        let child = snap_by_path(ctrl.as_ref(), WORKER).await;
        let turn = child.active_turn_id.as_deref().unwrap();
        let tasks = f.observed(&child.session_id).tasks.unwrap();
        let owner = handle.launch.lock().unwrap().as_ref().unwrap().0.clone();
        assert_eq!(owner.session_id, child.session_id);
        assert_eq!(owner.turn_id.as_deref(), Some(turn));
        assert!(
            !f.store()
                .read_record(&child.session_id)
                .unwrap()
                .creation_config
                .can_background_bash
        );
        let probe = f.child_probes.lock().unwrap()[ROLE][0].clone();
        let requests = probe.captured_requests();
        let tools = &requests[0].tools;
        assert_eq!(
            tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["bash"]
        );
        assert!(tools[0].parameters["properties"]
            .get("block_until_ms")
            .is_none());
        assert!(tasks.known_ids().is_empty());
        assert!(f.root_handle.list_tree_tasks().await.unwrap().is_empty());

        let root = f.root_handle.session_id();
        let cancel = f
            .root_handle
            .cancel_subagent_turn_with_report(&root, &child.session_id, turn);
        tokio::pin!(cancel);
        tokio::select! {
            biased;
            result = &mut cancel => panic!("receipt before backend cleanup: {result:?}"),
            _ = handle.releasing.notified() => {},
            _ = tokio::time::sleep(Duration::from_secs(3)) => panic!("cancel never reached release"),
        }
        assert_eq!(handle.stops.load(Ordering::SeqCst), 1);
        assert_eq!(handle.snapshots.load(Ordering::SeqCst), 1);
        assert!(tasks.known_ids().is_empty());
        if order == Order::LateRelease {
            // Cross the cleanup cut while the command is still held in release,
            // then finish before the separate host cancellation timeout.
            tokio::time::pause();
            tokio::time::advance(tools::SHUTDOWN_BUDGET + Duration::from_millis(10)).await;
            tokio::time::sleep(Duration::from_millis(1)).await;
            tokio::time::resume();
        }
        handle.allow_release.notify_one();
        let (outcome, report) = timeout(Duration::from_secs(5), &mut cancel)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, tools::HostCancelOutcome::Confirmed);
        timeout(Duration::from_secs(2), async {
            while !handle.released.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("backend did not finish releasing");
        assert_eq!(handle.kills.load(Ordering::SeqCst), 0, "duplicate stop");
        assert_eq!(handle.releases.load(Ordering::SeqCst), 1);
        assert!(tasks.known_ids().is_empty() && !tasks.has_active_tasks());
        assert_eq!(tasks.undelivered_count(), 0);
        assert!(f.root_handle.tasks().unwrap().known_ids().is_empty());
        assert!(f.root_handle.list_tree_tasks().await.unwrap().is_empty());
        assert_eq!(probe.captured_requests().len(), 1);
        f.root_handle.shutdown().await.unwrap();

        let [item] = report.as_slice() else {
            panic!("{order:?}: expected one restricted foreground receipt, got {report:?}");
        };
        assert!(!item.id.is_empty());
        assert_eq!(item.owner_session_id.as_ref(), Some(&child.session_id));
        let origin = item.provenance.as_ref().unwrap();
        assert_eq!(origin.origin_session_id, child.session_id);
        assert_eq!(origin.origin_agent_path, WORKER);
        assert_eq!(origin.started_turn_id, turn);
        assert_eq!(item.tool_call_id.as_deref(), Some(CALL));
        assert!(item.delivery.is_none() && !item.needs_model_delivery);
        if order == Order::LateRelease {
            assert_eq!(item.termination, Some(TerminationReason::SessionClosed));
            assert!(item.cleanup_unconfirmed);
            assert!(item.confirmed_termination().is_none());
        } else {
            assert!(!item.cleanup_unconfirmed);
            assert_eq!(
                item.output_drain_incomplete,
                order == Order::IncompleteOutput
            );
            let reason = if order == Order::NaturalExit {
                TerminationReason::Exited(7)
            } else {
                TerminationReason::SessionClosed
            };
            assert_eq!(item.confirmed_termination(), Some(&reason));
        }
    }

    #[tokio::test]
    async fn bg_p1_restricted_fg_external_running() {
        cancel(Order::Running).await;
    }

    #[tokio::test]
    async fn bg_p1_restricted_fg_external_starting() {
        cancel(Order::Starting).await;
    }

    #[tokio::test]
    async fn bg_p1_restricted_fg_external_release_outlives_budget() {
        cancel(Order::LateRelease).await;
    }

    #[tokio::test]
    async fn bg_p1_restricted_fg_external_natural_exit_7() {
        cancel(Order::NaturalExit).await;
    }

    #[tokio::test]
    async fn bg_p1_restricted_fg_external_incomplete_output() {
        cancel(Order::IncompleteOutput).await;
    }
}
