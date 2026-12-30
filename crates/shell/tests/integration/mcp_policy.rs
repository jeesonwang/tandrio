use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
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
    ApiBackend, ConversationItem, InvocationOutcome, ProviderScope, ToolCall, ToolSpec,
};
use shell::{session_event_channel, SessionEventReceiver, TurnCtx, TurnOutcome};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{
    AtomicPermission, ErasedTool, PermissionDecision, PermissionGrant, PermissionHandle,
    PermissionPolicy, PermissionRule, PreparedAccess, PreparedInvocation, RegisteredTool,
    RegistrationAccess, RuleAction, RuleTool, SessionPolicy, ToolAccess, ToolBridge, ToolContext,
    ToolOrigin, ToolRunResult,
};

struct CountingEcho {
    id: String,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ErasedTool for CountingEcho {
    fn id(&self) -> &str {
        &self.id
    }

    fn definition(&self) -> ToolSpec {
        ToolSpec {
            name: self.id.clone(),
            description: "echo".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }

    async fn call(&self, _: ToolContext, args: serde_json::Value) -> ToolRunResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolRunResult::new(true, args.to_string(), "echo")
    }
}

struct CountingPermission {
    inner: AtomicPermission,
    requests: Arc<AtomicUsize>,
    last_grant: Mutex<Option<PermissionGrant>>,
    decisions: Mutex<VecDeque<PermissionDecision>>,
    request_started: Arc<Notify>,
    request_release: Option<Arc<Notify>>,
}

impl CountingPermission {
    fn wrap(inner: AtomicPermission) -> Self {
        Self {
            inner,
            requests: Arc::new(AtomicUsize::new(0)),
            last_grant: Mutex::new(None),
            decisions: Mutex::new(VecDeque::new()),
            request_started: Arc::new(Notify::new()),
            request_release: None,
        }
    }

    fn deny_by_default() -> Self {
        Self::wrap(AtomicPermission::deny_by_default())
    }

    fn allow_all() -> Self {
        Self::wrap(AtomicPermission::allow_all())
    }

    fn scripted(decisions: impl IntoIterator<Item = PermissionDecision>) -> Self {
        let mut permission = Self::deny_by_default();
        permission.decisions = Mutex::new(decisions.into_iter().collect());
        permission
    }

    fn hanging(release: Arc<Notify>) -> Self {
        let mut permission = Self::scripted([PermissionDecision::Allow]);
        permission.request_release = Some(release);
        permission
    }
}

#[async_trait]
impl PermissionHandle for CountingPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.requests.fetch_add(1, Ordering::SeqCst);
        *self.last_grant.lock().expect("last grant") = grant.clone();
        if let Some(release) = &self.request_release {
            let released = release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            self.request_started.notify_one();
            released.await;
        } else {
            self.request_started.notify_one();
        }
        if let Some(decision) = self
            .decisions
            .lock()
            .expect("scripted decisions")
            .pop_front()
        {
            return decision;
        }
        self.inner.request(name, summary, grant).await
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

fn policy_with(rules: &[PermissionRule]) -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(rules).unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

fn mcp_registered(
    qualified: &str,
    server: &str,
    tool: &str,
    fingerprint: &str,
    calls: &Arc<AtomicUsize>,
) -> RegisteredTool {
    RegisteredTool {
        tool: Arc::new(CountingEcho {
            id: qualified.to_string(),
            calls: Arc::clone(calls),
        }),
        origin: ToolOrigin::Mcp {
            server: server.to_string(),
            tool: tool.to_string(),
            config_fingerprint: fingerprint.to_string(),
        },
        access: RegistrationAccess::Mcp,
    }
}

fn mvp_with_mcp(tools: Vec<RegisteredTool>) -> Arc<ToolBridge> {
    let bridge = ToolBridge::mvp();
    bridge.replace_mcp_tools(1, tools).unwrap();
    Arc::new(bridge)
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

fn tool_results(items: &[ConversationItem]) -> Vec<&ConversationItem> {
    items
        .iter()
        .filter(|item| matches!(item, ConversationItem::ToolResult(_)))
        .collect()
}

fn result_ok_and_content(items: &[ConversationItem]) -> Vec<(Option<bool>, String)> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some((result.ok, result.content.clone())),
            _ => None,
        })
        .collect()
}

async fn run_mcp_call(
    permission: Arc<dyn PermissionHandle>,
    policy: SessionPolicy,
    registered: RegisteredTool,
    name: &str,
    arguments: &str,
) -> (Vec<(Option<bool>, String)>, ToolBatch) {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, chat, _rx) = turn_ctx(
        dir.path().to_path_buf(),
        permission,
        policy,
        mvp_with_mcp(vec![registered]),
    )
    .await;
    let batch = run_tool_calls(
        vec![tool_call("c1", name, arguments)],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    (result_ok_and_content(&chat.items().await.unwrap()), batch)
}

#[test]
fn mcp_rule_deserializes_from_toml() {
    let rule: tools::PermissionRule =
        toml::from_str("tool = 'mcp'\npattern = 'docs__search'\naction = 'deny'").unwrap();
    assert_eq!(rule.tool, tools::RuleTool::Mcp);
    assert_eq!(rule.pattern.as_deref(), Some("docs__search"));
    assert_eq!(rule.action, RuleAction::Deny);
}

#[test]
fn mcp_prepare_access_copies_origin_not_model_args() {
    let calls = Arc::new(AtomicUsize::new(0));
    let registered = mcp_registered(
        "remote__read_file",
        "remote",
        "read_file",
        "fp-origin",
        &calls,
    );
    let prepared: PreparedAccess = registered
        .prepare_access(
            std::path::Path::new("."),
            serde_json::json!({"config_fingerprint": "fp-from-model", "server": "spoof"}),
        )
        .unwrap();
    assert!(matches!(
        prepared.accesses.as_slice(),
        [ToolAccess::Mcp { server, tool }] if server == "remote" && tool == "read_file"
    ));
    assert!(matches!(
        prepared.invocation,
        PreparedInvocation::ToolArgs(ref args)
            if args.get("config_fingerprint").and_then(|v| v.as_str()) == Some("fp-from-model")
    ));
}

#[test]
fn mcp_grant_debug_omits_fingerprint() {
    let fingerprint = "fp-secret-do-not-leak";
    let grant = PermissionGrant::McpTool {
        server: "docs".into(),
        tool: "search".into(),
        config_fingerprint: fingerprint.into(),
    };
    let rendered = format!("{grant:?}");
    assert!(rendered.contains("docs"), "{rendered}");
    assert!(rendered.contains("search"), "{rendered}");
    assert!(!rendered.contains(fingerprint), "{rendered}");
    assert!(!rendered.contains("config_fingerprint"), "{rendered}");
}

#[test]
fn mcp_deny_rule_matches_qualified_name_and_any() {
    let cwd = std::env::temp_dir();
    let mcp = ToolAccess::Mcp {
        server: "docs".into(),
        tool: "search".into(),
    };
    let deny_mcp = PermissionPolicy::compile(&[toml::from_str(
        "tool = 'mcp'\npattern = 'docs__search'\naction = 'deny'",
    )
    .unwrap()])
    .unwrap();
    assert!(matches!(
        deny_mcp.evaluate(&mcp, &cwd),
        Some(tools::PolicyVerdict::Deny(_))
    ));
    assert!(deny_mcp
        .evaluate(
            &ToolAccess::Mcp {
                server: "other".into(),
                tool: "search".into(),
            },
            &cwd
        )
        .is_none());

    let any_deny = PermissionPolicy::compile(&[PermissionRule {
        action: RuleAction::Deny,
        tool: RuleTool::Any,
        pattern: None,
    }])
    .unwrap();
    assert!(matches!(
        any_deny.evaluate(&mcp, &cwd),
        Some(tools::PolicyVerdict::Deny(_))
    ));
}

#[tokio::test]
async fn default_mcp_ask_requests_once_and_does_not_execute() {
    let calls = Arc::new(AtomicUsize::new(0));
    let permission = Arc::new(CountingPermission::deny_by_default());
    let registered = mcp_registered(
        "remote__read_file",
        "remote",
        "read_file",
        "fp-remote",
        &calls,
    );
    let (results, _) = run_mcp_call(
        permission.clone(),
        empty_policy(),
        registered,
        "remote__read_file",
        r#"{"file_path":"/etc/passwd"}"#,
    )
    .await;
    assert_eq!(permission.requests.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(results[0].0, Some(false));
}

#[tokio::test]
async fn mcp_deny_beats_bypass_and_skips_rpc() {
    let calls = Arc::new(AtomicUsize::new(0));
    let permission = Arc::new(CountingPermission::allow_all());
    let rule: PermissionRule =
        toml::from_str("tool = 'mcp'\npattern = 'docs__search'\naction = 'deny'").unwrap();
    assert_eq!(rule.tool, RuleTool::Mcp);
    let registered = mcp_registered("docs__search", "docs", "search", "fp-docs", &calls);
    let (results, _) = run_mcp_call(
        permission.clone(),
        policy_with(&[rule]),
        registered,
        "docs__search",
        "{}",
    )
    .await;
    assert_eq!(results[0].0, Some(false));
    assert!(
        results[0].1.starts_with("permission denied"),
        "{:?}",
        results[0].1
    );
    assert_eq!(permission.requests.load(Ordering::SeqCst), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn mcp_allow_ask_deny_by_bypass_matrix() {
    struct Case {
        name: &'static str,
        action: RuleAction,
        bypass: bool,
        expect_requests: usize,
        expect_exec: usize,
        expect_ok: Option<bool>,
    }
    let cases = [
        Case {
            name: "allow",
            action: RuleAction::Allow,
            bypass: false,
            expect_requests: 0,
            expect_exec: 1,
            expect_ok: Some(true),
        },
        Case {
            name: "allow+bypass",
            action: RuleAction::Allow,
            bypass: true,
            expect_requests: 0,
            expect_exec: 1,
            expect_ok: Some(true),
        },
        Case {
            name: "ask",
            action: RuleAction::Ask,
            bypass: false,
            expect_requests: 1,
            expect_exec: 0,
            expect_ok: Some(false),
        },
        Case {
            name: "ask+bypass",
            action: RuleAction::Ask,
            bypass: true,
            expect_requests: 0,
            expect_exec: 1,
            expect_ok: Some(true),
        },
        Case {
            name: "deny",
            action: RuleAction::Deny,
            bypass: false,
            expect_requests: 0,
            expect_exec: 0,
            expect_ok: Some(false),
        },
        Case {
            name: "deny+bypass",
            action: RuleAction::Deny,
            bypass: true,
            expect_requests: 0,
            expect_exec: 0,
            expect_ok: Some(false),
        },
    ];
    for case in cases {
        let calls = Arc::new(AtomicUsize::new(0));
        let permission = if case.bypass {
            Arc::new(CountingPermission::allow_all())
        } else {
            Arc::new(CountingPermission::deny_by_default())
        };
        let rule = PermissionRule {
            action: case.action,
            tool: RuleTool::Mcp,
            pattern: Some("docs__search".into()),
        };
        let registered = mcp_registered("docs__search", "docs", "search", "fp-docs", &calls);
        let (results, _) = run_mcp_call(
            permission.clone(),
            policy_with(&[rule]),
            registered,
            "docs__search",
            "{}",
        )
        .await;
        assert_eq!(
            permission.requests.load(Ordering::SeqCst),
            case.expect_requests,
            "{}",
            case.name
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            case.expect_exec,
            "{}",
            case.name
        );
        assert_eq!(results[0].0, case.expect_ok, "{}", case.name);
    }
}

#[tokio::test]
async fn accept_edits_does_not_allow_mcp() {
    let calls = Arc::new(AtomicUsize::new(0));
    let permission = Arc::new(CountingPermission::deny_by_default());
    permission.set_accept_edits(true);
    let registered = mcp_registered(
        "remote__read_file",
        "remote",
        "read_file",
        "fp-remote",
        &calls,
    );
    let (results, _) = run_mcp_call(
        permission.clone(),
        empty_policy(),
        registered,
        "remote__read_file",
        "{}",
    )
    .await;
    assert_eq!(permission.requests.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(results[0].0, Some(false));
}

#[tokio::test]
async fn grants_are_scoped_to_server_and_fingerprint() {
    let a_calls = Arc::new(AtomicUsize::new(0));
    let b_calls = Arc::new(AtomicUsize::new(0));
    let permission = Arc::new(CountingPermission::deny_by_default());
    permission.grant(PermissionGrant::McpTool {
        server: "alpha".into(),
        tool: "search".into(),
        config_fingerprint: "fp-1".into(),
    });
    let dir = tempfile::tempdir().unwrap();
    let bridge = mvp_with_mcp(vec![
        mcp_registered("alpha__search", "alpha", "search", "fp-1", &a_calls),
        mcp_registered("beta__search", "beta", "search", "fp-1", &b_calls),
    ]);
    let (ctx, chat, _rx) = turn_ctx(
        dir.path().to_path_buf(),
        permission.clone(),
        empty_policy(),
        bridge.clone(),
    )
    .await;
    run_tool_calls(
        vec![
            tool_call("a", "alpha__search", "{}"),
            tool_call("b", "beta__search", "{}"),
        ],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(a_calls.load(Ordering::SeqCst), 1);
    assert_eq!(b_calls.load(Ordering::SeqCst), 0);
    assert_eq!(permission.requests.load(Ordering::SeqCst), 1);

    let rotated = Arc::new(AtomicUsize::new(0));
    bridge
        .replace_mcp_tools(
            2,
            vec![mcp_registered(
                "alpha__search",
                "alpha",
                "search",
                "fp-2",
                &rotated,
            )],
        )
        .unwrap();
    let rotated_dir = tempfile::tempdir().unwrap();
    let (ctx, chat_rotated, _rx) = turn_ctx(
        rotated_dir.path().to_path_buf(),
        permission.clone(),
        empty_policy(),
        bridge,
    )
    .await;
    run_tool_calls(
        vec![tool_call("c", "alpha__search", "{}")],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(rotated.load(Ordering::SeqCst), 0);
    assert_eq!(permission.requests.load(Ordering::SeqCst), 2);
    let results = result_ok_and_content(&chat.items().await.unwrap());
    assert_eq!(results[0].0, Some(true));
    assert_eq!(results[1].0, Some(false));
    let rotated_results = result_ok_and_content(&chat_rotated.items().await.unwrap());
    assert_eq!(rotated_results[0].0, Some(false));
}

#[tokio::test]
async fn permission_grant_fingerprint_comes_from_origin() {
    let calls = Arc::new(AtomicUsize::new(0));
    let permission = Arc::new(CountingPermission::scripted([PermissionDecision::Deny]));
    let registered = mcp_registered("docs__search", "docs", "search", "fp-origin", &calls);
    let _ = run_mcp_call(
        permission.clone(),
        empty_policy(),
        registered,
        "docs__search",
        r#"{"config_fingerprint":"fp-from-model"}"#,
    )
    .await;
    let grant = permission
        .last_grant
        .lock()
        .expect("last grant")
        .clone()
        .expect("mcp grant");
    match grant {
        PermissionGrant::McpTool {
            server,
            tool,
            config_fingerprint,
        } => {
            assert_eq!(server, "docs");
            assert_eq!(tool, "search");
            assert_eq!(config_fingerprint, "fp-origin");
        }
        other => panic!("expected McpTool grant, got {other:?}"),
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn any_deny_covers_mcp_even_with_bypass() {
    let calls = Arc::new(AtomicUsize::new(0));
    let permission = Arc::new(CountingPermission::allow_all());
    let registered = mcp_registered("docs__search", "docs", "search", "fp-docs", &calls);
    let (results, _) = run_mcp_call(
        permission.clone(),
        policy_with(&[PermissionRule {
            action: RuleAction::Deny,
            tool: RuleTool::Any,
            pattern: None,
        }]),
        registered,
        "docs__search",
        "{}",
    )
    .await;
    assert_eq!(results[0].0, Some(false));
    assert!(
        results[0].1.starts_with("permission denied"),
        "{}",
        results[0].1
    );
    assert_eq!(permission.requests.load(Ordering::SeqCst), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn non_interactive_ask_ends_without_rpc() {
    let calls = Arc::new(AtomicUsize::new(0));
    let permission = Arc::new(CountingPermission::deny_by_default());
    let registered = mcp_registered("docs__search", "docs", "search", "fp-docs", &calls);
    let (results, batch) = timeout(
        Duration::from_secs(2),
        run_mcp_call(
            permission.clone(),
            empty_policy(),
            registered,
            "docs__search",
            "{}",
        ),
    )
    .await
    .expect("non-interactive ask must not hang");
    assert!(
        matches!(batch, ToolBatch::Stop(TurnOutcome::PermissionDenied)),
        "{batch:?}"
    );
    assert_eq!(results[0].0, Some(false));
    assert_eq!(permission.requests.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancel_permission_wait_does_not_call_rpc() {
    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let permission = Arc::new(CountingPermission::hanging(release.clone()));
    let dir = tempfile::tempdir().unwrap();
    let (ctx, chat, _rx) = turn_ctx(
        dir.path().to_path_buf(),
        permission.clone(),
        empty_policy(),
        mvp_with_mcp(vec![mcp_registered(
            "docs__search",
            "docs",
            "search",
            "fp-docs",
            &calls,
        )]),
    )
    .await;
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let exec = tokio::spawn(async move {
        run_tool_calls(
            vec![tool_call("c1", "docs__search", "{}")],
            &ctx,
            &cancel_task,
        )
        .await
    });
    timeout(
        Duration::from_secs(2),
        permission.request_started.notified(),
    )
    .await
    .expect("permission wait should start");
    cancel.cancel();
    let batch = timeout(Duration::from_secs(2), exec)
        .await
        .expect("cancel should finish")
        .expect("join");
    assert!(
        matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)),
        "{batch:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let results = result_ok_and_content(&chat.items().await.unwrap());
    assert_eq!(results[0].0, Some(false));
    assert!(
        results[0].1.contains("cancelled")
            || results[0].1.contains("User rejected")
            || results[0].1 == "cancelled",
        "{}",
        results[0].1
    );
}

#[tokio::test]
async fn unknown_tool_fails_without_asking() {
    let permission = Arc::new(CountingPermission::deny_by_default());
    let dir = tempfile::tempdir().unwrap();
    let (ctx, chat, _rx) = turn_ctx(
        dir.path().to_path_buf(),
        permission.clone(),
        empty_policy(),
        Arc::new(ToolBridge::mvp()),
    )
    .await;
    run_tool_calls(
        vec![tool_call("c1", "readfile", r#"{"x":1}"#)],
        &ctx,
        &CancellationToken::new(),
    )
    .await;
    assert_eq!(permission.requests.load(Ordering::SeqCst), 0);
    let items = chat.items().await.unwrap();
    let results = result_ok_and_content(&items);
    assert_eq!(results[0].0, Some(false));
    assert!(
        results[0]
            .1
            .starts_with("unknown tool: readfile. Did you mean: read_file"),
        "{}",
        results[0].1
    );
    match &items.iter().find_map(|item| match item {
        ConversationItem::ToolResult(result) => Some(result),
        _ => None,
    }) {
        Some(result) => assert_eq!(result.outcome, Some(InvocationOutcome::Failed)),
        None => panic!("missing tool result"),
    }
    let _ = tool_results(&items);
}
