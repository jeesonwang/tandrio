use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent::RoleCatalog;
use async_trait::async_trait;
use chat::ChatStateHandle;
use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationResponse, InvocationOutcome,
    InvocationPhase, ProviderScope, ThinkingLevel, ToolCall, ToolSpec, WorkspaceIdentity,
};
use sampler::{scripted_handle, EndpointUpdate, SamplingEvent, ScriptedResponse};
use shell::session::tool_calls::{
    call_is_automatic_for_test, execute_tool_calls, preflight_automatic_only_for_test, ToolBatch,
};
use shell::slash_commands::{parse_input, ParsedInput, SlashCommand, BUILTIN_SLASH_NAMES};
use shell::{
    AgentHost, ChildConfigResolver, ChildPermissionHandle, ChildSessionConfig, ExtensionOps,
    FollowUpRoute, PersistedChildConfig, ReloadConfigError, RouteSnapshot, SessionCommand,
    SessionConfigChange, SessionEvent, SessionWiring, SubagentBoot, TurnCtx, TurnOutcome,
};
use skills::SkillsConfig;
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::permission::approval_scope;
use tools::{
    AgentControl, AgentInterruptResult, AgentListResult, AgentMessageMode, AgentSendResult,
    AgentSnapshot, AgentSpawnResult, AgentWaitResult, AtomicPermission, BackendError,
    BackendOperationContext, BackendResult, BashEnforcement, DirectoryEntry, ErasedTool,
    FileBackend, FileIntent, FileOpLock, ForkTurns, KillOutcome, NativeCommandBackend,
    PathIdentity, PermissionDecision, PermissionGrant, PermissionHandle, PermissionPolicy,
    PermissionPreview, PermissionRule, RegistrationAccess, RuleAction, RuleTool, SessionPolicy,
    SubagentError, TaskLogPage, TaskRecordSnapshot, TextRevision, TextSnapshot, ToolBridge,
    ToolContext, ToolOrigin, ToolRunResult, TreeCleanupReport, WaitBounds, WriteGuarantee,
    WritePrecondition, WriteReceipt,
};

struct RecordingPermission {
    inner: AtomicPermission,
    decisions: Mutex<VecDeque<PermissionDecision>>,
    remembered: Mutex<BTreeMap<String, PermissionDecision>>,
    previews: Mutex<Vec<(String, PermissionPreview)>>,
}

impl RecordingPermission {
    fn new(decisions: impl IntoIterator<Item = PermissionDecision>) -> Self {
        Self {
            inner: AtomicPermission::deny_by_default(),
            decisions: Mutex::new(decisions.into_iter().collect()),
            remembered: Mutex::new(BTreeMap::new()),
            previews: Mutex::new(Vec::new()),
        }
    }

    fn with_auto_approve(self, on: bool) -> Self {
        self.inner.set_auto_approve(on);
        self
    }

    fn set_remembered(&self, key: impl Into<String>, decision: PermissionDecision) {
        self.remembered.lock().unwrap().insert(key.into(), decision);
    }

    fn asked_tools(&self) -> Vec<String> {
        self.previews
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn clear_previews(&self) {
        self.previews.lock().unwrap().clear();
    }
}

#[async_trait]
impl PermissionHandle for RecordingPermission {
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
        name: &str,
        preview: &PermissionPreview,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.previews
            .lock()
            .unwrap()
            .push((name.to_string(), preview.clone()));
        self.decisions
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(PermissionDecision::Deny)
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
        self.inner.grant(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.inner.is_granted(grant)
    }

    fn remembered_decision(
        &self,
        scope: &tools::permission::ApprovalScope,
    ) -> Option<PermissionDecision> {
        let map = self.remembered.lock().unwrap();
        map.get(&scope.tool)
            .copied()
            .or_else(|| map.get("*").copied())
    }
}

struct NoopAgentControl;

#[async_trait]
impl AgentControl for NoopAgentControl {
    async fn spawn_agent(
        &self,
        task_name: &str,
        _message: String,
        _agent_type: Option<&str>,
        _fork_turns: Option<ForkTurns>,
        _model: Option<&str>,
        _reasoning_effort: Option<&str>,
        _caller_turn_id: Option<&str>,
        _caller_call_id: &str,
        _cancel: &CancellationToken,
    ) -> Result<AgentSpawnResult, SubagentError> {
        Ok(AgentSpawnResult {
            task_name: task_name.to_string(),
        })
    }

    async fn send_agent_message(
        &self,
        _target: &str,
        _message: String,
        _mode: AgentMessageMode,
        _caller_turn_id: Option<&str>,
        _caller_call_id: &str,
        _cancel: &CancellationToken,
    ) -> Result<AgentSendResult, SubagentError> {
        Ok(AgentSendResult {
            accepted: true,
            message_id: "msg-1".into(),
        })
    }

    async fn interrupt_agent(
        &self,
        _target: &str,
        _caller_turn_id: Option<&str>,
        _caller_call_id: &str,
        _cancel: &CancellationToken,
    ) -> Result<AgentInterruptResult, SubagentError> {
        Ok(AgentInterruptResult {
            dropped_followups: 0,
            previous_status: tools::AgentStatus::Running,
        })
    }

    async fn list_agents(
        &self,
        _path_prefix: Option<&str>,
    ) -> Result<AgentListResult, SubagentError> {
        Ok(AgentListResult::default())
    }

    async fn wait_agent(
        &self,
        _timeout_ms: u64,
        _cancel: &CancellationToken,
    ) -> Result<AgentWaitResult, SubagentError> {
        Ok(AgentWaitResult {
            message: String::new(),
            timed_out: false,
        })
    }

    async fn terminate_agent(
        &self,
        _target_path: &str,
    ) -> Result<TreeCleanupReport, SubagentError> {
        Ok(TreeCleanupReport::default())
    }

    async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError> {
        Ok(TreeCleanupReport::default())
    }

    async fn snapshots(&self) -> Result<Vec<AgentSnapshot>, SubagentError> {
        Ok(Vec::new())
    }

    fn has_open_agents(&self) -> bool {
        false
    }

    fn read_transcript(&self, _target_path: &str) -> Result<Vec<ConversationItem>, SubagentError> {
        Err(SubagentError::NotFound)
    }

    async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError> {
        Ok(Vec::new())
    }

    async fn read_tree_task_log_page(
        &self,
        _owner_session_id: Option<&str>,
        _task_id: &str,
        _offset: u64,
        _length: usize,
    ) -> Result<TaskLogPage, SubagentError> {
        Err(SubagentError::NotFound)
    }

    async fn kill_tree_task(
        &self,
        _owner_session_id: Option<&str>,
        _task_id: &str,
    ) -> Result<KillOutcome, SubagentError> {
        Ok(KillOutcome::NotFound)
    }
}

struct DummyMcpTool {
    id: String,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ErasedTool for DummyMcpTool {
    fn id(&self) -> &str {
        &self.id
    }

    fn definition(&self) -> ToolSpec {
        ToolSpec {
            name: self.id.clone(),
            description: "dummy mcp".into(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }

    async fn call(&self, _: ToolContext, args: serde_json::Value) -> ToolRunResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolRunResult::new(true, args.to_string(), "mcp")
    }
}

struct RemoteMemBackend {
    namespace: String,
    files: Mutex<BTreeMap<PathBuf, String>>,
    resolve_for_create_calls: AtomicUsize,
    resolve_write_calls: AtomicUsize,
    fail_resolve: AtomicBool,
}

impl RemoteMemBackend {
    fn new(namespace: &str) -> Arc<Self> {
        Arc::new(Self {
            namespace: namespace.to_string(),
            files: Mutex::new(BTreeMap::new()),
            resolve_for_create_calls: AtomicUsize::new(0),
            resolve_write_calls: AtomicUsize::new(0),
            fail_resolve: AtomicBool::new(false),
        })
    }

    fn insert(&self, path: impl Into<PathBuf>, text: impl Into<String>) {
        self.files.lock().unwrap().insert(path.into(), text.into());
    }

    fn normalize_path(path: &Path) -> PathBuf {
        protocol::workspace::normalize_lexically(path)
    }
}

#[async_trait]
impl FileBackend for RemoteMemBackend {
    fn authority(&self) -> String {
        "acp".to_string()
    }

    fn supports_conditional_create(&self) -> bool {
        true
    }

    async fn resolve_for_create(
        &self,
        path: &Path,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        self.resolve_for_create_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_resolve.load(Ordering::SeqCst) {
            return Err(BackendError::io("remote resolve unavailable"));
        }
        let logical = Self::normalize_path(path);
        Ok(PathIdentity {
            authority: self.authority(),
            namespace: self.namespace.clone(),
            verified: logical.display().to_string(),
            logical_path: logical,
        })
    }

    async fn is_absent_for_write(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<bool> {
        Ok(!self.files.lock().unwrap().contains_key(&path.logical_path))
    }

    async fn resolve(
        &self,
        path: &Path,
        intent: FileIntent,
        op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        if intent == FileIntent::Write {
            self.resolve_write_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_resolve.load(Ordering::SeqCst) {
                return Err(BackendError::io("remote resolve unavailable"));
            }
        }
        let logical = Self::normalize_path(path);
        Ok(PathIdentity {
            authority: self.authority(),
            namespace: self.namespace.clone(),
            verified: logical.display().to_string(),
            logical_path: logical,
        })
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot> {
        Ok(match self.files.lock().unwrap().get(&path.logical_path) {
            Some(text) => TextSnapshot::Present {
                text: text.clone(),
                revision: TextRevision {
                    token: "rev-1".into(),
                },
            },
            None => TextSnapshot::Missing,
        })
    }

    async fn write_text(
        &self,
        path: &PathIdentity,
        text: &str,
        precondition: WritePrecondition,
        _op: &BackendOperationContext,
    ) -> BackendResult<WriteReceipt> {
        let mut guard = self.files.lock().unwrap();
        if precondition == WritePrecondition::CreateIfAbsent
            && guard.contains_key(&path.logical_path)
        {
            return Err(BackendError::conflict("already exists"));
        }
        guard.insert(path.logical_path.clone(), text.to_string());
        Ok(WriteReceipt {
            operation_id: "op-1".into(),
            after: Some(TextSnapshot::Present {
                text: text.to_string(),
                revision: TextRevision {
                    token: "rev-2".into(),
                },
            }),
            after_invalid: false,
            guarantee: WriteGuarantee::BestEffort,
        })
    }

    async fn read_binary(
        &self,
        _path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        Err(BackendError::unsupported("binary"))
    }

    async fn list_dir(
        &self,
        _path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        Ok(Vec::new())
    }

    async fn read_image(
        &self,
        _path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Option<Vec<u8>>> {
        Ok(None)
    }
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

fn session_policy(rules: Vec<PermissionRule>, writable_roots: Vec<PathBuf>) -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(&rules).unwrap(),
        writable_roots,
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

#[allow(clippy::too_many_arguments)]
async fn make_turn_ctx(
    cwd: PathBuf,
    permission: Arc<dyn PermissionHandle>,
    policy: SessionPolicy,
    bridge: Arc<ToolBridge>,
    repo_root: Option<PathBuf>,
    tandrio_home: Option<PathBuf>,
    protected_skill_roots: Vec<PathBuf>,
    workspace: Option<WorkspaceIdentity>,
) -> (
    TurnCtx,
    ChatStateHandle,
    shell::SessionEventReceiver,
    tempfile::TempDir,
) {
    let session_dir = tempfile::tempdir().unwrap();
    let session_path = session_dir.path().join("session.jsonl");
    let chat = ChatStateHandle::spawn(session_path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let (events, rx) = shell::session_event_channel();
    *bridge.shell_state().lock().expect("shell cwd") = tools::ShellState::new(cwd.clone());
    let ctx = TurnCtx {
        sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
        sampler,
        current_request_id: Arc::new(Mutex::new(None)),
        chat: chat.clone(),
        bridge,
        permission,
        cwd,
        workspace,
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        policy,
        events,
        max_turns: None,
        rewind: Arc::new(shell::RewindState::new(session_path)),
        compact: shell::CompactPolicy::new(),
        extensions: ExtensionOps::disabled(),
        cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
        test_hooks: Default::default(),
        accepts_images: true,
        routes: Vec::new(),
        default_thinking_level: ThinkingLevel::Medium,
        route_name: String::new(),
        reasoning: false,
        thinking_level: TurnCtx::idle_thinking_level(),
        thinking_map: BTreeMap::new(),
        sampling_blocked: false,
        startup_route: None,
        live_route: None,
        steer_note: shell::INTERJECTION_NOTE,
        resume_queue_after_cancel: false,
        changes: None,
        executor_session_id: "exec-1".into(),
        change_turn: TurnCtx::idle_change_turn(),
        background_task_auto_wake: false,
        finish_policy: tools::FinishPolicy::HeadlessBlock,
        tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
        inbox_drainer: None,
        turn_key: None,
        current_turn_id: TurnCtx::idle_current_turn_id(),
        live_root_policy: None,
        caller_taint: None,
        event_correlation: None,
        tandrio_home,
        protected_skill_roots,
        repo_root,
        auto_title_enabled: true,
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
    (ctx, chat, rx, session_dir)
}

fn tool_outcomes(items: &[ConversationItem]) -> Vec<(String, Option<InvocationOutcome>, String)> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(r) => {
                Some((r.tool_call_id.clone(), r.outcome, r.content.clone()))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn policy_precedence_deny_ask_allow_default_and_forced_ask_beats_remembered_allow() {
    for auto_mode in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(cwd.join("ask_read.txt"), "secret-read").unwrap();

        let policy = session_policy(
            vec![
                PermissionRule {
                    action: RuleAction::Deny,
                    tool: RuleTool::Edit,
                    pattern: Some("blocked.txt".into()),
                },
                PermissionRule {
                    action: RuleAction::Ask,
                    tool: RuleTool::Edit,
                    pattern: Some("ask_write.txt".into()),
                },
                PermissionRule {
                    action: RuleAction::Ask,
                    tool: RuleTool::Read,
                    pattern: Some("ask_read.txt".into()),
                },
                PermissionRule {
                    action: RuleAction::Allow,
                    tool: RuleTool::Bash,
                    pattern: Some("echo allowed".into()),
                },
            ],
            vec![],
        );

        let perm = Arc::new(
            RecordingPermission::new([PermissionDecision::Allow, PermissionDecision::Deny])
                .with_auto_approve(auto_mode),
        );
        perm.set_remembered("write_file", PermissionDecision::Allow);
        let grant_target = tools::normalize_path(cwd.join("ask_write.txt"));
        perm.grant(PermissionGrant::Path {
            tool: "write_file".into(),
            path: grant_target.to_string_lossy().into_owned(),
        });
        let scope = approval_scope(
            "exec-1",
            &cwd,
            Some("exec-1"),
            "write_file",
            PermissionGrant::Path {
                tool: "write_file".into(),
                path: grant_target.to_string_lossy().into_owned(),
            },
        );
        assert_eq!(
            perm.remembered_decision(&scope),
            Some(PermissionDecision::Allow)
        );

        let bridge = Arc::new(ToolBridge::mvp());
        let (ctx, chat, _rx, _session_dir) = make_turn_ctx(
            cwd.clone(),
            perm.clone(),
            policy,
            bridge,
            None,
            None,
            Vec::new(),
            None,
        )
        .await;
        let snap = ctx.bridge.snapshot();

        let batch = execute_tool_calls(
            vec![
                tool_call(
                    "deny-1",
                    "write_file",
                    r#"{"file_path":"blocked.txt","content":"x"}"#,
                ),
                tool_call(
                    "ask-write-1",
                    "write_file",
                    r#"{"file_path":"ask_write.txt","content":"ok"}"#,
                ),
                tool_call("ask-read-1", "read_file", r#"{"file_path":"ask_read.txt"}"#),
                tool_call("allow-bash-1", "bash", r#"{"command":"echo allowed"}"#),
            ],
            &ctx,
            &CancellationToken::new(),
            &snap,
        )
        .await;
        assert!(matches!(
            batch,
            ToolBatch::Stop(TurnOutcome::PermissionDenied)
        ));
        assert!(!cwd.join("blocked.txt").exists());
        assert_eq!(
            std::fs::read_to_string(cwd.join("ask_write.txt")).unwrap(),
            "ok"
        );
        assert_eq!(
            perm.asked_tools(),
            vec!["write_file".to_string(), "read_file".to_string()],
            "auto_mode={auto_mode}: static Ask must prompt even when remembered_allow and grant exist, while Deny & Allow do not prompt"
        );

        let items = chat.items().await.unwrap();
        let outcomes = tool_outcomes(&items);
        assert_eq!(
            outcomes[0].1,
            Some(InvocationOutcome::Denied),
            "static Deny must deny"
        );
        assert_eq!(
            outcomes[1].1,
            Some(InvocationOutcome::Succeeded),
            "forced Ask allowed on prompt must execute"
        );
        assert_eq!(
            outcomes[2].1,
            Some(InvocationOutcome::Denied),
            "forced Ask denied on prompt must deny"
        );
        assert_eq!(
            outcomes[3].1,
            Some(InvocationOutcome::Skipped),
            "subsequent call skipped after rejection"
        );

        // Also run static Allow alone to verify 0 prompts when Allow precedes no rejection.
        perm.clear_previews();
        let allow_batch = execute_tool_calls(
            vec![tool_call(
                "allow-bash-2",
                "bash",
                r#"{"command":"echo allowed"}"#,
            )],
            &ctx,
            &CancellationToken::new(),
            &snap,
        )
        .await;
        assert!(matches!(allow_batch, ToolBatch::Continue));
        assert!(perm.asked_tools().is_empty());
    }
}

#[tokio::test]
async fn transitional_auto_allows_layer1_layer2_and_asks_layer3_including_mcp_bash_and_agents() {
    let tmp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let repo = base.join("repo");
    let cwd = repo.join("sub");
    let extra_root = base.join("extra-writable");
    let tandrio_home = base.join("tandrio-home");
    let home = base.join("home");
    std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
    std::fs::create_dir_all(cwd.join("src")).unwrap();
    std::fs::create_dir_all(&extra_root).unwrap();
    std::fs::create_dir_all(&tandrio_home).unwrap();
    std::fs::create_dir_all(home.join(".agents/skills/review")).unwrap();
    std::fs::write(
        home.join(".agents/skills/review/SKILL.md"),
        "---\nname: review\ndescription: test\n---\nbody\n",
    )
    .unwrap();
    std::fs::write(cwd.join("src/existing.rs"), "fn old() {}\n").unwrap();

    let catalog = skills::discover(
        &skills::DiscoveryRoots {
            cwd: cwd.clone(),
            git_root: None,
            user_dir: None,
            home: Some(home.clone()),
            config_dir: None,
        },
        &SkillsConfig::default(),
    )
    .unwrap();
    let mut bridge = ToolBridge::mvp();
    bridge.register_skill_loader(Arc::new(catalog));
    bridge.register_agents(Arc::new(NoopAgentControl), WaitBounds::default());
    let mcp_calls = Arc::new(AtomicUsize::new(0));
    bridge
        .replace_mcp_tools(
            1,
            vec![tools::RegisteredTool {
                tool: Arc::new(DummyMcpTool {
                    id: "docs__search".into(),
                    calls: Arc::clone(&mcp_calls),
                }),
                origin: ToolOrigin::Mcp {
                    server: "docs".into(),
                    tool: "search".into(),
                    config_fingerprint: "fp-1".into(),
                },
                access: RegistrationAccess::Mcp,
            }],
        )
        .unwrap();
    let bridge = Arc::new(bridge);

    let perm = Arc::new(RecordingPermission::new([]).with_auto_approve(true));
    let policy = session_policy(vec![], vec![repo.clone(), extra_root.clone()]);
    let (ctx, _chat, _rx, _session_dir) = make_turn_ctx(
        cwd.clone(),
        perm.clone(),
        policy,
        bridge,
        Some(repo.clone()),
        Some(tandrio_home.clone()),
        vec![home.join(".agents/skills")],
        None,
    )
    .await;
    let snap = ctx.bridge.snapshot();

    // Layer 1 (in-repo write_file + read_file + edit_file) and Layer 2 (read_file + todo_write) execute with 0 prompts.
    let ok_batch = execute_tool_calls(
        vec![
            tool_call(
                "w-new",
                "write_file",
                r#"{"file_path":"src/new.rs","content":"fn created() {}\n"}"#,
            ),
            tool_call("r-1", "read_file", r#"{"file_path":"src/existing.rs"}"#),
            tool_call(
                "todo-1",
                "todo_write",
                r#"{"todos":[{"id":"t1","content":"check","status":"pending"}]}"#,
            ),
        ],
        &ctx,
        &CancellationToken::new(),
        &snap,
    )
    .await;
    assert!(matches!(ok_batch, ToolBatch::Continue));
    assert!(perm.asked_tools().is_empty());
    assert_eq!(
        std::fs::read_to_string(cwd.join("src/new.rs")).unwrap(),
        "fn created() {}\n"
    );

    let edit_batch = execute_tool_calls(
        vec![tool_call(
            "e-1",
            "edit_file",
            r#"{"file_path":"src/existing.rs","old_string":"old","new_string":"new"}"#,
        )],
        &ctx,
        &CancellationToken::new(),
        &snap,
    )
    .await;
    assert!(matches!(edit_batch, ToolBatch::Continue));
    assert!(perm.asked_tools().is_empty());
    assert_eq!(
        std::fs::read_to_string(cwd.join("src/existing.rs")).unwrap(),
        "fn new() {}\n"
    );

    assert!(
        call_is_automatic_for_test(
            &tool_call("ls-auto", "load_skill", r#"{"name":"review"}"#),
            &ctx,
            &snap,
        )
        .unwrap(),
        "load_skill (ToolOrigin::SkillLoader) must pass Layer 2 under AUTO"
    );

    // Layer 3 & protected/outside-repo edits must trigger request_preview (Ask) in transitional phase.
    let layer3_cases = vec![
        ("bash", tool_call("b1", "bash", r#"{"command":"echo hi"}"#)),
        (
            "write_file",
            tool_call(
                "p1",
                "write_file",
                r#"{"file_path":".tandrio/config.toml","content":"x=1"}"#,
            ),
        ),
        (
            "write_file",
            tool_call(
                "p2",
                "write_file",
                r#"{"file_path":".agents/skills/x/SKILL.md","content":"x"}"#,
            ),
        ),
        (
            "write_file",
            tool_call(
                "p3",
                "write_file",
                &serde_json::json!({
                    "file_path": repo.join(".git/hooks/x"),
                    "content": "echo pwn"
                })
                .to_string(),
            ),
        ),
        (
            "write_file",
            tool_call(
                "ext1",
                "write_file",
                &serde_json::json!({
                    "file_path": extra_root.join("outside.txt"),
                    "content": "ext"
                })
                .to_string(),
            ),
        ),
        (
            "spawn_agent",
            tool_call(
                "sa1",
                "spawn_agent",
                r#"{"task_name":"w1","message":"do task"}"#,
            ),
        ),
        (
            "send_agent_message",
            tool_call(
                "sm1",
                "send_agent_message",
                r#"{"target":"/root/w1","message":"hi","mode":"queue"}"#,
            ),
        ),
        ("docs__search", tool_call("mcp1", "docs__search", r#"{}"#)),
    ];

    for (expected_tool, call) in layer3_cases {
        let call_id = call.id.clone();
        perm.clear_previews();
        let batch = execute_tool_calls(vec![call], &ctx, &CancellationToken::new(), &snap).await;
        assert!(
            matches!(batch, ToolBatch::Stop(TurnOutcome::PermissionDenied)),
            "{expected_tool} (id={call_id}) must stop on transitional Ask (denied by RecordingPermission)"
        );
        assert_eq!(
            perm.asked_tools(),
            vec![expected_tool.to_string()],
            "{expected_tool} (id={call_id}) must trigger request_preview"
        );
    }
    assert_eq!(mcp_calls.load(Ordering::SeqCst), 0);

    // Remote edits: resolve_for_create / resolve feeds VerifiedEditTarget::Remote in preflight_one.
    let remote_root = PathBuf::from("/remote/repo");
    let remote_backend = RemoteMemBackend::new("remote-ns");
    remote_backend.insert(remote_root.join("src/existing.rs"), "fn r_old() {}\n");
    let remote_ws =
        WorkspaceIdentity::new("remote-ns".into(), remote_root.clone(), vec![]).unwrap();
    let remote_bridge = Arc::new(ToolBridge::mvp_with(
        Some(remote_backend.clone()),
        Arc::new(NativeCommandBackend::new()),
        FileOpLock::new(),
    ));
    let remote_perm = Arc::new(RecordingPermission::new([]).with_auto_approve(true));
    let remote_policy = SessionPolicy {
        policy: PermissionPolicy::default().with_workspace_path_mode(true),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let (remote_ctx, _rc, _rrx, _session_dir) = make_turn_ctx(
        remote_root.clone(),
        remote_perm.clone(),
        remote_policy,
        remote_bridge,
        None,
        None,
        Vec::new(),
        Some(remote_ws),
    )
    .await;
    let remote_snap = remote_ctx.bridge.snapshot();

    // New remote file uses resolve_for_create and passes Layer 1 without prompt.
    let remote_create = execute_tool_calls(
        vec![tool_call(
            "rw1",
            "write_file",
            r#"{"file_path":"src/new.rs","content":"fn remote_new() {}\n"}"#,
        )],
        &remote_ctx,
        &CancellationToken::new(),
        &remote_snap,
    )
    .await;
    assert!(matches!(remote_create, ToolBatch::Continue));
    assert!(remote_perm.asked_tools().is_empty());
    assert!(
        remote_backend
            .resolve_for_create_calls
            .load(Ordering::SeqCst)
            >= 1,
        "remote create must call resolve_for_create"
    );

    // Existing remote file uses resolve(..., FileIntent::Write, ...) and passes Layer 1 without prompt.
    // Direct dispatch has no intervening sampling request. Seed the complete
    // version that a prior response saw before checking AUTO classification.
    remote_ctx
        .bridge
        .file_reads()
        .apply(&tools::FileReadEvidence::Write {
            key: tools::track_key(
                &remote_root,
                remote_ctx.workspace.as_ref(),
                tools::FileReadPathMode::Logical,
                &remote_root.join("src/existing.rs"),
            ),
            digest: tools::file_read_digest("fn r_old() {}\n"),
            total_lines: 1,
        });
    let remote_overwrite = execute_tool_calls(
        vec![
            tool_call("rr1", "read_file", r#"{"file_path":"src/existing.rs"}"#),
            tool_call(
                "rw2",
                "write_file",
                r#"{"file_path":"src/existing.rs","content":"fn r_new() {}\n"}"#,
            ),
        ],
        &remote_ctx,
        &CancellationToken::new(),
        &remote_snap,
    )
    .await;
    assert!(matches!(remote_overwrite, ToolBatch::Continue));
    assert!(remote_perm.asked_tools().is_empty());
    assert!(
        remote_backend.resolve_write_calls.load(Ordering::SeqCst) >= 1,
        "remote overwrite must call resolve(..., FileIntent::Write, ...)"
    );

    // Remote protected path escalates to Ask.
    let remote_protected = execute_tool_calls(
        vec![tool_call(
            "rw-prot",
            "write_file",
            r#"{"file_path":".git/hooks/pre-commit","content":"bad"}"#,
        )],
        &remote_ctx,
        &CancellationToken::new(),
        &remote_snap,
    )
    .await;
    assert!(matches!(
        remote_protected,
        ToolBatch::Stop(TurnOutcome::PermissionDenied)
    ));
    assert_eq!(remote_perm.asked_tools(), vec!["write_file".to_string()]);
}

struct TestChildResolver;

#[async_trait]
impl ChildConfigResolver for TestChildResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        let route = RouteSnapshot {
            route_name: saved.route.provider_id.clone(),
            model_id: saved.route.model_id.clone(),
            endpoint: EndpointUpdate {
                base_url: saved.route.base_url.clone(),
                api_key: None,
                api_backend: saved.route.api_backend,
                auth_scheme: saved.route.auth_scheme,
                headers: Vec::new(),
                header_values: Default::default(),
                command_cwd: None,
                query_params: Vec::new(),
                model: saved.route.model_id.clone(),
                context_window: saved.route.context_window,
                max_completion_tokens: saved.route.max_completion_tokens,
                context_window_overridden: saved.route.context_window_overridden,
                max_completion_tokens_overridden: saved.route.max_completion_tokens_overridden,
                parallel_tool_calls: saved.route.parallel_tool_calls,
                parallel_tool_calls_overridden: false,
                model_discovery: saved.route.model_discovery,
                models_url: None,
                models_inherit_request_config: false,
                prompt_cache: Default::default(),
                prompt_cache_overrides: Default::default(),
                include_stream_options: saved.route.include_stream_options,
                accepts_images: saved.route.accepts_images,
            },
            parallel_tool_calls: saved.route.parallel_tool_calls,
            reasoning: saved.route.reasoning,
            startup_thinking: saved.route.thinking_level,
            thinking_map: saved.route.thinking_map.clone(),
        };
        Ok(ChildSessionConfig {
            cwd: saved.cwd.clone(),
            prompt_profile: saved.definition.to_prompt_profile().unwrap(),
            route: route.clone(),
            routes: vec![route],
            thinking_level: saved.route.thinking_level,
            policy: saved.policy.to_policy().unwrap(),
            mcp_servers: BTreeMap::new(),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn layer3_never_passes_automatic_only_fence_and_child_inherits_auto() {
    // 0. SlashCommand::Permissions & BUILTIN_SLASH_NAMES checks.
    assert!(matches!(
        parse_input("/permissions auto"),
        ParsedInput::Slash(SlashCommand::Permissions {
            mode: Some(shell::PermissionMode::Auto)
        })
    ));
    assert!(BUILTIN_SLASH_NAMES.contains(&"permissions"));
    assert!(!BUILTIN_SLASH_NAMES.contains(&"auto"));

    // 1. Verify CallAdmission::automatic == false and automatic_only == true returns
    //    changed_automatic_permission for spawn_agent, send_agent_message, remote edits,
    //    and escalated local edits.
    let tmp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let repo = base.join("repo");
    let extra_root = base.join("extra");
    let tandrio_home = base.join("tandrio-home");
    let home = base.join("home");
    let config_dir = base.join("config-dir");
    std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
    std::fs::create_dir_all(&extra_root).unwrap();
    std::fs::create_dir_all(&tandrio_home).unwrap();
    std::fs::create_dir_all(home.join(".agents/skills")).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let mut bridge = ToolBridge::mvp();
    bridge.register_skill_loader(Arc::new(skills::SkillCatalog::default()));
    bridge.register_agents(Arc::new(NoopAgentControl), WaitBounds::default());
    let bridge = Arc::new(bridge);

    let perm = Arc::new(RecordingPermission::new([]).with_auto_approve(true));
    let policy = session_policy(vec![], vec![repo.clone(), extra_root.clone()]);
    let (ctx, _c, _rx, _session_dir) = make_turn_ctx(
        repo.clone(),
        perm.clone(),
        policy,
        bridge,
        Some(repo.clone()),
        Some(tandrio_home.clone()),
        vec![home.join(".agents/skills")],
        None,
    )
    .await;
    let snap = ctx.bridge.snapshot();

    let local_layer3_calls = [
        tool_call(
            "sa1",
            "spawn_agent",
            r#"{"task_name":"worker","message":"check"}"#,
        ),
        tool_call(
            "sm1",
            "send_agent_message",
            r#"{"target":"/root/worker","message":"hi","mode":"queue"}"#,
        ),
        tool_call(
            "esc-tandrio",
            "write_file",
            r#"{"file_path":".tandrio/config.toml","content":"x=1"}"#,
        ),
        tool_call(
            "esc-git",
            "write_file",
            r#"{"file_path":".git/hooks/pre-commit","content":"x"}"#,
        ),
        tool_call(
            "esc-outside",
            "write_file",
            &serde_json::json!({
                "file_path": extra_root.join("note.txt"),
                "content": "x"
            })
            .to_string(),
        ),
    ];

    for call in &local_layer3_calls {
        assert!(
            !call_is_automatic_for_test(call, &ctx, &snap).unwrap(),
            "{} must return CallAdmission::automatic == false under AUTO",
            call.name
        );
        let fence_err =
            preflight_automatic_only_for_test(call, &ctx, &CancellationToken::new(), &snap)
                .await
                .expect_err("automatic_only = true must fence Layer 3 call");
        assert_eq!(fence_err.0, InvocationOutcome::Denied);
        assert!(
            fence_err.1.contains("permission changed"),
            "expected changed_automatic_permission message, got: {}",
            fence_err.1
        );
    }

    // Remote edit pending verification also never passes automatic_only = true.
    let remote_root = PathBuf::from("/remote/repo");
    let remote_backend = RemoteMemBackend::new("remote-ns");
    let remote_ws =
        WorkspaceIdentity::new("remote-ns".into(), remote_root.clone(), vec![]).unwrap();
    let remote_bridge = Arc::new(ToolBridge::mvp_with(
        Some(remote_backend),
        Arc::new(NativeCommandBackend::new()),
        FileOpLock::new(),
    ));
    let remote_policy = SessionPolicy {
        policy: PermissionPolicy::default().with_workspace_path_mode(true),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let (remote_ctx, _rc, _rrx, _session_dir) = make_turn_ctx(
        remote_root.clone(),
        perm.clone(),
        remote_policy,
        remote_bridge,
        None,
        None,
        Vec::new(),
        Some(remote_ws),
    )
    .await;
    let remote_snap = remote_ctx.bridge.snapshot();
    let remote_edit = tool_call(
        "remote-edit-1",
        "write_file",
        r#"{"file_path":"src/lib.rs","content":"pub fn ok() {}"}"#,
    );
    assert!(
        !call_is_automatic_for_test(&remote_edit, &remote_ctx, &remote_snap).unwrap(),
        "remote edit pending verification must return CallAdmission::automatic == false"
    );
    let remote_fence = preflight_automatic_only_for_test(
        &remote_edit,
        &remote_ctx,
        &CancellationToken::new(),
        &remote_snap,
    )
    .await
    .expect_err("remote edit must fail automatic_only = true fence");
    assert_eq!(remote_fence.0, InvocationOutcome::Denied);
    assert!(remote_fence.1.contains("permission changed"));

    // 2. ChildPermissionHandle delegates auto_approve live and set_auto_approve is a no-op.
    let root_perm = Arc::new(AtomicPermission::deny_by_default());
    let child_perm = ChildPermissionHandle::new(
        root_perm.clone(),
        "/root/child".into(),
        "child-sess".into(),
        None,
    );
    assert!(!child_perm.auto_approve());
    root_perm.set_auto_approve(true);
    assert!(child_perm.auto_approve());
    child_perm.set_auto_approve(false);
    assert!(root_perm.auto_approve());
    assert!(child_perm.auto_approve());
    root_perm.set_auto_approve(false);
    assert!(!child_perm.auto_approve());
    child_perm.set_auto_approve(true);
    assert!(!root_perm.auto_approve());
    assert!(!child_perm.auto_approve());

    // 3. Real root session with AgentPermissionMode::Auto + skills/home/repo spawns a child;
    //    verify root & child TurnCtx fields (tandrio_home, protected_skill_roots, repo_root, auto_title_enabled).
    let root_path = base.join("root.jsonl");
    let chat = ChatStateHandle::spawn(root_path.clone(), "sys".into())
        .await
        .unwrap();
    let observed_child = Arc::new(Mutex::new(
        None::<(
            bool,
            Option<PathBuf>,
            Option<PathBuf>,
            Vec<PathBuf>,
            Arc<dyn PermissionHandle>,
        )>,
    ));
    let obs_slot = Arc::clone(&observed_child);
    let boot = SubagentBoot::load(root_path, &TestChildResolver)
        .await
        .unwrap();
    let route = RouteSnapshot {
        route_name: "test".into(),
        model_id: "gpt-5".into(),
        endpoint: EndpointUpdate {
            base_url: "https://example.invalid/v1".into(),
            api_key: None,
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: "gpt-5".into(),
            context_window: 64_000,
            max_completion_tokens: 1_024,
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
        thinking_map: BTreeMap::new(),
    };

    let skills_cfg = SkillsConfig {
        enabled: true,
        paths: vec!["~/extra-user-skills".into(), "relative-skills".into()],
        ignore: Vec::new(),
        disabled: Vec::new(),
    };
    let wiring = SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ))
    .with_permission_mode(shell::PermissionMode::Auto)
    .with_active_route(route.clone())
    .with_route_catalog(vec![route], ThinkingLevel::Medium)
    .with_skills(skills_cfg)
    .with_skill_roots(
        Some(tandrio_home.clone()),
        Some(home.clone()),
        Some(config_dir.clone()),
    )
    .with_child_config_resolver(Arc::new(TestChildResolver))
    .with_prepared_subagent_boot(boot)
    .with_role_catalog(RoleCatalog::builtin())
    .with_child_sampler_factory(|_| {
        scripted_handle(vec![ScriptedResponse::Events(vec![
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("child-done", vec![]),
            },
        ])])
        .0
    })
    .with_child_observer(move |child| {
        *obs_slot.lock().unwrap() = Some((
            child.auto_title_enabled(),
            child.tandrio_home().map(Path::to_path_buf),
            child.repo_root().map(Path::to_path_buf),
            child.protected_skill_roots().to_vec(),
            child.permission(),
        ));
    });

    let host_perm = Arc::new(AtomicPermission::deny_by_default());
    let (root_sampler, _) = scripted_handle(vec![]);
    let root_handle = AgentHost::new_session_with_handles(
        repo.clone(),
        root_sampler,
        chat,
        host_perm.clone(),
        wiring,
    );
    assert!(host_perm.auto_approve());
    assert!(root_handle.auto_title_enabled());
    assert_eq!(root_handle.tandrio_home(), Some(tandrio_home.as_path()));
    assert_eq!(root_handle.repo_root(), Some(repo.as_path()));
    let expected_roots = vec![
        home.join(".agents/skills"),
        home.join("extra-user-skills"),
        config_dir.join("relative-skills"),
    ];
    for expected in &expected_roots {
        assert!(
            root_handle.protected_skill_roots().contains(expected),
            "root missing protected root {expected:?} in {:?}",
            root_handle.protected_skill_roots()
        );
    }

    root_handle.begin_idle_checkpoint_for_test(1);
    let ctrl = root_handle.agent_control().expect("agent control");
    ctrl.spawn_agent(
        "worker",
        "say hi".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        None,
        "spawn-1",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let (
        child_auto_title,
        child_tandrio_home,
        child_repo_root,
        child_protected_roots,
        child_perm_handle,
    ) = observed_child
        .lock()
        .unwrap()
        .take()
        .expect("observed child handle");
    assert!(!child_auto_title);
    assert_eq!(child_tandrio_home.as_ref(), Some(&tandrio_home));
    assert_eq!(child_repo_root.as_deref(), Some(repo.as_path()));
    for expected in &expected_roots {
        assert!(
            child_protected_roots.contains(expected),
            "child missing protected root {expected:?} in {child_protected_roots:?}"
        );
    }
    assert!(child_perm_handle.auto_approve());
    child_perm_handle.set_auto_approve(false);
    assert!(host_perm.auto_approve());
    assert!(child_perm_handle.auto_approve());

    root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_auto_mode_restores_across_session_restart_and_in_turn_commit() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let session_path = cwd.join("session.jsonl");
    let chat = ChatStateHandle::spawn(session_path.clone(), "sys".into())
        .await
        .unwrap();

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("done", vec![]),
        }],
    }]);

    let perm = Arc::new(AtomicPermission::deny_by_default());
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        perm.clone(),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );

    // Trigger a running turn so SubmitConfig(PermissionMode::Auto) takes the in-turn commit_permission_config path.
    let (prompt_tx, prompt_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p-in-turn".into(),
        text: "working".into(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        respond_to: prompt_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn entered sampling");

    let (cfg_tx, cfg_rx) = oneshot::channel();
    handle.send(SessionCommand::SubmitConfig {
        change: SessionConfigChange::PermissionMode(shell::PermissionMode::Auto),
        cancel: CancellationToken::new(),
        respond_to: cfg_tx,
    });
    let committed = timeout(Duration::from_secs(2), cfg_rx)
        .await
        .expect("in-turn permission commit reply")
        .unwrap()
        .unwrap();
    assert_eq!(committed.mode, shell::PermissionMode::Auto);
    assert!(perm.auto_approve());

    release.notify_one();
    assert!(matches!(
        timeout(Duration::from_secs(2), prompt_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed { .. }
    ));

    handle.shutdown().await.unwrap();
    handle.shutdown_history().await.unwrap();
    drop(handle);

    // Reopen persisted session and verify SessionActor::run restores auto_approve() == true from sidecar.
    let reloaded_chat = ChatStateHandle::load(session_path, "sys".into())
        .await
        .unwrap();
    let (reloaded_sampler, _) = scripted_handle(vec![]);
    let fresh_perm = Arc::new(AtomicPermission::deny_by_default());
    let resumed = AgentHost::new_session_with_handles(
        cwd,
        reloaded_sampler,
        reloaded_chat,
        fresh_perm.clone(),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "gpt-5",
        )),
    );
    let restored = resumed.config_snapshot().await.unwrap();
    assert_eq!(restored.mode, shell::PermissionMode::Auto);
    assert!(fresh_perm.auto_approve());
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn reordered_auto_edit_recheck_refuses_when_auto_approve_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/a"), "old").unwrap();

    let perm = Arc::new(RecordingPermission::new([]).with_auto_approve(true));
    let bridge = Arc::new(ToolBridge::mvp());
    let (ctx, chat, mut events, _session_dir) = make_turn_ctx(
        root.clone(),
        perm.clone(),
        session_policy(vec![], vec![]),
        bridge,
        None,
        None,
        Vec::new(),
        None,
    )
    .await;
    let snap = ctx.bridge.snapshot();

    // Hold src/a so call 1 (write_file src/a) is blocked behind call 0 (read_file src/a),
    // allowing call 2 (write_file other) to reorder with automatic_only = true.
    // Also hold "other" on file_op_lock so call 2 blocks inside execute_prepared right before L2869!
    let gate_a = ctx
        .bridge
        .file_op_lock()
        .wait_for_path(root.join("src/a").to_str().unwrap())
        .await;
    let gate_other = ctx
        .bridge
        .file_op_lock()
        .wait_for_path(root.join("other").to_str().unwrap())
        .await;

    let calls = vec![
        tool_call("c0-read", "read_file", r#"{"file_path":"src/a"}"#),
        tool_call(
            "c1-edit-a",
            "write_file",
            r#"{"file_path":"src/a","content":"new-a"}"#,
        ),
        tool_call(
            "c2-other",
            "write_file",
            r#"{"file_path":"other","content":"new-other"}"#,
        ),
    ];

    let cancel = CancellationToken::new();
    let job = {
        let ctx = ctx.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { execute_tool_calls(calls, &ctx, &cancel, &snap).await })
    };

    // Wait until reordered c2-other has passed preflight_one and entered execute_prepared (WaitingForExecution).
    timeout(Duration::from_secs(5), async {
        let mut c2_call_id = None;
        while let Some(ev) = events.recv().await {
            match ev {
                SessionEvent::ToolCallPrepared {
                    call_id, summary, ..
                } if summary.contains("other") => {
                    c2_call_id = Some(call_id);
                }
                SessionEvent::ToolPhaseChanged {
                    call_id,
                    phase: InvocationPhase::WaitingForExecution,
                } if c2_call_id.as_deref() == Some(call_id.as_str()) => {
                    return;
                }
                _ => {}
            }
        }
        panic!("c2-other never reached WaitingForExecution");
    })
    .await
    .unwrap();

    // Disable auto_approve while c2-other waits inside execute_prepared, then release locks.
    perm.set_auto_approve(false);
    drop(gate_other);
    drop(gate_a);

    let batch = timeout(Duration::from_secs(5), job).await.unwrap().unwrap();
    assert!(matches!(batch, ToolBatch::Continue));
    assert!(!root.join("other").exists());
    assert_eq!(std::fs::read_to_string(root.join("src/a")).unwrap(), "old");
    assert!(perm.asked_tools().is_empty());

    let items = chat.items().await.unwrap();
    let outcomes = tool_outcomes(&items);
    let other = outcomes
        .iter()
        .find(|(id, _, _)| id == "c2-other")
        .expect("c2-other result");
    assert_eq!(other.1, Some(InvocationOutcome::Denied));
    assert!(
        other
            .2
            .contains("permission changed while this edit was waiting"),
        "expected recheck refusal, got: {}",
        other.2
    );
}
