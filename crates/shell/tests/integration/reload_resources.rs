use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent::{AgentRole, RoleCatalog, RoleSource, RoleSourceKind};
use async_trait::async_trait;
use chat::ChatStateHandle;
use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationResponse, ProviderScope, ThinkingLevel,
    TokenUsage, ToolCall, UsageCompleteness, WorkspaceIdentity,
};
use sampler::{scripted_handle, EndpointUpdate, SamplingEvent, ScriptedResponse};
use shell::slash_commands::{parse_input, ParsedInput, SlashCommand, BUILTIN_COMMANDS};
use shell::{
    AgentHost, ChildConfigResolver, ChildSessionConfig, FollowUpRoute, PersistedChildConfig,
    ReloadConfigError, RewindReport, RouteSnapshot, SessionCommand, SessionEvent,
    SessionEventReceiver, SessionHandle, SessionWiring, ToolBackends, TurnOutcome,
};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tools::{
    AtomicPermission, BackendError, BackendOperationContext, DirectoryEntry, DirectoryEntryKind,
    FileBackend, FileIntent, NativeCommandBackend, PathIdentity, SessionPolicy, TextRevision,
    TextSnapshot, WriteGuarantee, WritePrecondition, WriteReceipt,
};

fn normalize(path: &Path) -> PathBuf {
    protocol::workspace::normalize_lexically(path)
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn sampler_config() -> sampler::SamplerConfig {
    sampler::SamplerConfig {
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
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        generation: 0,
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
    }
}

fn route_snapshot() -> RouteSnapshot {
    RouteSnapshot {
        route_name: "test".into(),
        model_id: "gpt-5".into(),
        parallel_tool_calls: None,
        endpoint: EndpointUpdate {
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
        reasoning: false,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
    }
}

struct TestChildConfigResolver;

#[async_trait]
impl ChildConfigResolver for TestChildConfigResolver {
    async fn resolve(
        &self,
        _saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        Err(ReloadConfigError::EphemeralConfig)
    }
}

fn test_wiring(root: &Path) -> SessionWiring {
    let route = route_snapshot();
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ))
    .with_storage(chat::SessionStorageLayout {
        root: root.join("storage"),
    })
    .with_child_config_resolver(Arc::new(TestChildConfigResolver))
    .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
    .with_active_route(route)
    .with_policy(SessionPolicy::default())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_subagent_tree_releases_the_root_tool_bridge() {
    let root = tempfile::tempdir().unwrap();
    let handle = AgentHost::new_session(
        root.path().to_path_buf(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(root.path())
            .with_subagents(true)
            .with_sampler_override(scripted_handle(vec![]).0),
    )
    .await
    .unwrap();
    let bridge = Arc::downgrade(&handle.tool_bridge().unwrap());
    let control = Arc::downgrade(&handle.agent_control().expect("subagents enabled"));
    handle.shutdown().await.unwrap();
    handle.shutdown_history().await.unwrap();
    drop(handle);
    timeout(Duration::from_secs(2), async {
        while bridge.strong_count() != 0 || control.strong_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("closed session retained its tool bridge or agent control");
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn completed_with_usage(text: &str, input_tokens: u64, output_tokens: u64) -> ScriptedResponse {
    let mut response = ConversationResponse::assistant(text, vec![]);
    response.usage = Some(TokenUsage {
        input_tokens: Some(input_tokens),
        output_tokens: Some(output_tokens),
        total_tokens: Some(input_tokens + output_tokens),
        cached_input_tokens: None,
        cache_creation_input_tokens: None,
        reasoning_tokens: None,
        input_tokens_synthesized: false,
        completeness: UsageCompleteness::Complete,
    });
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(content, tool_calls),
    }])
}

async fn run_prompt(h: &SessionHandle, id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: id.into(),
        text: text.into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(10), rx)
        .await
        .expect("prompt timed out")
        .unwrap()
}

async fn reload_resources(h: &SessionHandle) -> Result<String, String> {
    let submitted = h.submit_reload_resources();
    timeout(Duration::from_secs(10), submitted.completion)
        .await
        .expect("reload_resources timed out")
        .unwrap()
}

async fn reload_skills_only(h: &SessionHandle) -> Result<(), String> {
    let submitted = h.submit_skills_reload();
    timeout(Duration::from_secs(10), submitted.completion)
        .await
        .expect("skills reload timed out")
        .unwrap()
}

async fn compact_session(h: &SessionHandle) -> Result<bool, String> {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(10), rx)
        .await
        .expect("compact timed out")
        .unwrap()
}

async fn rewind_session(h: &SessionHandle, target: Option<u64>) -> RewindReport {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    timeout(Duration::from_secs(10), rx)
        .await
        .expect("rewind timed out")
        .unwrap()
}

async fn system_text(h: &SessionHandle) -> String {
    let items = h.items().await.unwrap();
    match &items[0] {
        ConversationItem::System(s) => s.content.clone(),
        other => panic!("expected System[0], got {other:?}"),
    }
}

async fn reminder_texts(h: &SessionHandle) -> Vec<String> {
    h.items()
        .await
        .unwrap()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::SystemReminder(r) => Some(r.content.clone()),
            _ => None,
        })
        .collect()
}

async fn wait_for_event<F>(events: &mut SessionEventReceiver, mut pred: F)
where
    F: FnMut(&SessionEvent) -> bool,
{
    timeout(Duration::from_secs(10), async {
        loop {
            let ev = events.recv().await.expect("session event channel closed");
            if pred(&ev) {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for expected session event");
}

struct MockDiscovery {
    authority: String,
    files: Mutex<BTreeMap<PathBuf, String>>,
    revisions: Mutex<BTreeMap<PathBuf, u64>>,
    fail_paths_once: Mutex<HashSet<PathBuf>>,
    fail_paths_sticky: Mutex<HashSet<PathBuf>>,
}

impl MockDiscovery {
    fn new(authority: &str) -> Arc<Self> {
        Arc::new(Self {
            authority: authority.into(),
            files: Mutex::new(BTreeMap::new()),
            revisions: Mutex::new(BTreeMap::new()),
            fail_paths_once: Mutex::new(HashSet::new()),
            fail_paths_sticky: Mutex::new(HashSet::new()),
        })
    }

    fn insert(&self, path: PathBuf, text: &str) {
        let key = normalize(&path);
        self.files.lock().unwrap().insert(key.clone(), text.into());
        let mut revs = self.revisions.lock().unwrap();
        let rev = revs.entry(key).or_insert(0);
        *rev += 1;
    }

    fn fail_once(&self, path: PathBuf) {
        self.fail_paths_once
            .lock()
            .unwrap()
            .insert(normalize(&path));
    }

    fn set_sticky_fail(&self, path: PathBuf, enable: bool) {
        let key = normalize(&path);
        let mut guard = self.fail_paths_sticky.lock().unwrap();
        if enable {
            guard.insert(key);
        } else {
            guard.remove(&key);
        }
    }

    fn rev(&self, path: &Path) -> u64 {
        self.revisions
            .lock()
            .unwrap()
            .get(&normalize(path))
            .copied()
            .unwrap_or(0)
    }
}

#[async_trait]
impl FileBackend for MockDiscovery {
    fn authority(&self) -> String {
        self.authority.clone()
    }

    async fn resolve(
        &self,
        path: &Path,
        _intent: FileIntent,
        op: &BackendOperationContext,
    ) -> Result<PathIdentity, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let logical = normalize(path);
        Ok(PathIdentity {
            authority: self.authority.clone(),
            namespace: self.authority.clone(),
            logical_path: logical.clone(),
            verified: logical.to_string_lossy().into_owned(),
        })
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> Result<TextSnapshot, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let key = normalize(&path.logical_path);
        if self.fail_paths_once.lock().unwrap().remove(&key)
            || self.fail_paths_sticky.lock().unwrap().contains(&key)
        {
            return Err(BackendError::io("simulated read failure"));
        }
        match self.files.lock().unwrap().get(&key).cloned() {
            Some(text) => Ok(TextSnapshot::Present {
                text,
                revision: TextRevision {
                    token: format!("rev-{}", self.rev(&key)),
                },
            }),
            None => Ok(TextSnapshot::Missing),
        }
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> Result<Vec<u8>, BackendError> {
        match self.read_text(path, op).await? {
            TextSnapshot::Present { text, .. } => Ok(text.into_bytes()),
            TextSnapshot::Missing => Err(BackendError::not_found("not found")),
        }
    }

    async fn list_dir(
        &self,
        path: &PathIdentity,
        op: &BackendOperationContext,
    ) -> Result<Vec<DirectoryEntry>, BackendError> {
        if op.cancel.is_cancelled() {
            return Err(BackendError::cancelled());
        }
        let dir = normalize(&path.logical_path);
        let mut names: BTreeMap<String, DirectoryEntryKind> = BTreeMap::new();
        for stored in self.files.lock().unwrap().keys() {
            let Ok(rest) = stored.strip_prefix(&dir) else {
                continue;
            };
            let mut parts = rest.components();
            let Some(std::path::Component::Normal(name)) = parts.next() else {
                continue;
            };
            let kind = if parts.next().is_some() {
                DirectoryEntryKind::Directory
            } else {
                DirectoryEntryKind::File
            };
            names
                .entry(name.to_string_lossy().into_owned())
                .or_insert(kind);
        }
        Ok(names
            .into_iter()
            .map(|(name, kind)| DirectoryEntry {
                path: dir.join(name),
                kind,
            })
            .collect())
    }

    async fn write_text(
        &self,
        path: &PathIdentity,
        text: &str,
        _precondition: WritePrecondition,
        _op: &BackendOperationContext,
    ) -> Result<WriteReceipt, BackendError> {
        let key = normalize(&path.logical_path);
        self.insert(key.clone(), text);
        let rev = self.rev(&key);
        Ok(WriteReceipt {
            after_invalid: false,
            operation_id: format!("wrote-{rev}"),
            after: Some(TextSnapshot::Present {
                text: text.into(),
                revision: TextRevision {
                    token: format!("rev-{rev}"),
                },
            }),
            guarantee: WriteGuarantee::BestEffort,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_candidates_keep_local_scope_with_and_without_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let user = root.join("user");
    let repo = root.join("repo");
    let cwd = repo.join("pkg");
    write(&user.join("AGENTS.md"), "LOCAL-USER-RULE");
    write(&repo.join("AGENTS.md"), "LOCAL-REPO-RULE");
    write(&cwd.join("AGENTS.md"), "LOCAL-CWD-RULE");
    write(&root.join("AGENTS.md"), "LOCAL-OUTSIDE-RULE");

    for with_git in [false, true] {
        if with_git {
            fs::create_dir(repo.join(".git")).unwrap();
        }
        let (sampler, _) = scripted_handle(vec![]);
        let handle = AgentHost::new_session(
            cwd.clone(),
            sampler_config(),
            Arc::new(AtomicPermission::allow_all()),
            None,
            test_wiring(&root)
                .with_skill_roots(Some(user.clone()), Some(root.clone()), None)
                .with_sampler_override(sampler),
        )
        .await
        .unwrap();
        let text = system_text(&handle).await;
        let user_at = text.find("LOCAL-USER-RULE").unwrap();
        let cwd_at = text.find("LOCAL-CWD-RULE").unwrap();
        assert!(user_at < cwd_at, "{text}");
        let repo_at = text.find("LOCAL-REPO-RULE");
        let mut expected =
            std::collections::HashSet::from([user.join("AGENTS.md"), cwd.join("AGENTS.md")]);
        if with_git {
            assert!(
                repo_at.is_some_and(|at| user_at < at && at < cwd_at),
                "{text}"
            );
            expected.insert(repo.join("AGENTS.md"));
        } else {
            assert!(repo_at.is_none(), "{text}");
        }
        assert!(!text.contains("LOCAL-OUTSIDE-RULE"), "{text}");
        let bridge = handle.tool_bridge().unwrap();
        assert_eq!(bridge.initial_agents_md_paths(), Some(expected));
        assert_eq!(bridge.agents_md_git_root(), with_git.then(|| repo.clone()));
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_agents_md_noop_when_unchanged_and_updates_system_on_edit() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(&ws.join("AGENTS.md"), "INITIAL-RULE-V1\n");
    write(&ws.join("main.rs"), "fn main() {}\n");

    let (sampler, _probe) = scripted_handle(vec![completed_text("compact summary")]);
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_skill_roots(
                Some(root.join("u-skills")),
                None,
                Some(root.join("c-skills")),
            )
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    let summary_noop = reload_resources(&handle).await.unwrap();
    assert!(
        summary_noop.to_lowercase().contains("nothing changed"),
        "expected noop summary, got: {summary_noop}"
    );
    let initial_paths = handle.tool_bridge().unwrap().initial_agents_md_paths();
    assert_eq!(initial_paths, Some(HashSet::from([ws.join("AGENTS.md")])));
    assert!(system_text(&handle).await.contains("INITIAL-RULE-V1"));

    write(&ws.join("AGENTS.md"), "UPDATED-RULE-V2\n");
    let summary_updated = reload_resources(&handle).await.unwrap();
    assert!(
        summary_updated.contains("AGENTS.md"),
        "expected AGENTS.md in reload summary, got: {summary_updated}"
    );
    let updated_sys = system_text(&handle).await;
    assert!(updated_sys.contains("UPDATED-RULE-V2"));
    assert!(!updated_sys.contains("INITIAL-RULE-V1"));
    assert_eq!(
        handle.tool_bridge().unwrap().initial_agents_md_paths(),
        Some(HashSet::from([ws.join("AGENTS.md")]))
    );

    // Compact must not emit a duplicate AGENTS.md reminder for startup seed.
    let _ = compact_session(&handle).await;
    let reminders = reminder_texts(&handle).await;
    assert!(
        !reminders.iter().any(|r| r.contains("AGENTS.md")),
        "startup AGENTS.md should not be reminded after reload+compact: {reminders:?}"
    );
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_agents_md_replaces_startup_seed_when_inlined_file_degrades_to_path_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    let agents_path = ws.join("AGENTS.md");
    write(&agents_path, "INLINE-SMALL-RULE\n");
    write(&ws.join("note.txt"), "hello\n");

    let (sampler, _probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "r1",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, ws.join("note.txt").display()),
            )],
        ),
        completed_text("done"),
        completed_text(&format!(
            "<summary>compacted: {}</summary>",
            sampler::scripted::summary_body(600)
        )),
    ]);
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_skill_roots(
                Some(root.join("u-skills")),
                None,
                Some(root.join("c-skills")),
            )
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    assert!(system_text(&handle).await.contains("INLINE-SMALL-RULE"));

    // Grow > 32 KiB -> degrades to path-only reference in System[0]
    let big = format!("{}OVERSIZED-TAIL\n", "A".repeat(40 * 1024));
    write(&agents_path, &big);
    reload_resources(&handle).await.unwrap();

    let degraded_sys = system_text(&handle).await;
    assert!(!degraded_sys.contains("INLINE-SMALL-RULE"));
    assert!(!degraded_sys.contains("OVERSIZED-TAIL"));
    assert!(degraded_sys.contains("AGENTS.md"));
    assert_eq!(
        handle.tool_bridge().unwrap().initial_agents_md_paths(),
        Some(HashSet::from([agents_path.clone()]))
    );

    // Shrink back below 32 KiB -> re-inlined into System[0]
    write(&agents_path, "RESTORED-SMALL-RULE\n");
    reload_resources(&handle).await.unwrap();
    let restored_sys = system_text(&handle).await;
    assert!(restored_sys.contains("RESTORED-SMALL-RULE"));

    assert_eq!(
        run_prompt(&handle, "p1", "read note").await,
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );
    assert!(compact_session(&handle).await.unwrap());
    let reminders = reminder_texts(&handle).await;
    assert!(
        !reminders.iter().any(|r| r.contains("AGENTS.md")),
        "startup AGENTS.md must never be treated as newly discovered subdir reminder: {reminders:?}"
    );
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_command_returns_busy_during_active_turn() {
    assert!(
        BUILTIN_COMMANDS
            .iter()
            .any(|(name, _, _)| *name == "reload"),
        "/reload must be listed in BUILTIN_COMMANDS"
    );
    assert!(matches!(
        parse_input("/reload"),
        ParsedInput::Slash(SlashCommand::Reload)
    ));

    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(&ws.join("AGENTS.md"), "BUSY-RULE-V1\n");

    let (sampler, _probe) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_skill_roots(
                Some(root.join("u-skills")),
                None,
                Some(root.join("c-skills")),
            )
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();
    let mut events = handle.subscribe().unwrap();

    let (turn_tx, turn_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p1".into(),
        text: "hang".into(),
        route: FollowUpRoute::Queue,
        respond_to: turn_tx,
        image_spans: Vec::new(),
    });
    wait_for_event(&mut events, |e| {
        matches!(e, SessionEvent::PromptStarted { .. })
    })
    .await;

    let busy_err = reload_resources(&handle).await.unwrap_err();
    assert!(
        busy_err.to_lowercase().contains("busy")
            || busy_err.contains("operation is already running"),
        "expected busy error during active turn, got: {busy_err}"
    );

    let (cancel_tx, cancel_rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    let _ = cancel_rx.await;
    assert_eq!(
        timeout(Duration::from_secs(10), turn_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Cancelled
    );

    // Idle reload succeeds after turn cancels.
    write(&ws.join("AGENTS.md"), "BUSY-RULE-V2\n");
    assert!(reload_resources(&handle).await.is_ok());
    assert!(system_text(&handle).await.contains("BUSY-RULE-V2"));
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_command_reloads_agents_md_skills_and_roles_together_while_keeping_skills_reload_subcommand(
) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(&ws.join("AGENTS.md"), "MULTI-AGENTS-V1\n");
    write(
        &ws.join(".tandrio/skills/alpha-skill/SKILL.md"),
        "---\nname: alpha-skill\ndescription: alpha v1\n---\nALPHA-BODY\n",
    );
    write(
        &ws.join(".tandrio/agents/md_old.md"),
        "---\nname: md_old\ndescription: Old MD role\n---\nOld MD instructions\n",
    );

    // Layer-4 custom role from config.toml must be preserved across /reload.
    let mut cfg_roles = RoleCatalog::builtin();
    cfg_roles
        .upsert_custom(AgentRole {
            name: "cfg_custom".into(),
            description: "Config custom role".into(),
            instructions: "CFG-CUSTOM-BODY".into(),
            allowed_tools: None,
            disallowed_tools: Default::default(),
            default_model: None,
            default_reasoning_effort: None,
            can_delegate: true,
            can_background_bash: false,
            max_turns: None,
            prompt_mode: None,
            ..Default::default()
        })
        .unwrap();

    let (sampler, _probe) = scripted_handle(vec![
        completed_with_usage("turn1", 100, 20),
        completed_with_calls(
            "",
            vec![
                tool_call(
                    "c-spawn",
                    "spawn_agent",
                    r#"{"task_name":"w1","message":"say hi","agent_type":"md_new"}"#,
                ),
                tool_call("c-skill", "load_skill", r#"{"name":"beta-skill"}"#),
            ],
        ),
        completed_text("all reloaded tools worked"),
    ]);
    let child_sampler =
        |_cfg: &ChildSessionConfig| scripted_handle(vec![completed_text("child ok")]).0;
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_subagents(true)
            .with_role_catalog(cfg_roles)
            .with_skill_roots(
                Some(root.join("u-skills")),
                None,
                Some(root.join("c-skills")),
            )
            .with_sampler_override(sampler)
            .with_child_sampler_factory(child_sampler),
    )
    .await
    .unwrap();
    let mut events = handle.subscribe().unwrap();

    // Populate authoritative token ledger in Turn 1.
    assert_eq!(
        run_prompt(&handle, "p1", "turn1").await,
        TurnOutcome::Completed {
            final_text: "turn1".into()
        }
    );
    let epoch_before = handle.history_epoch().await.unwrap();
    while events.try_recv().is_ok() {}

    // Modify AGENTS.md (make much longer so token usage changes), add beta-skill, replace .md role.
    write(
        &ws.join("AGENTS.md"),
        &format!("MULTI-AGENTS-V2\n{}", "EXTRA-CONTEXT ".repeat(120)),
    );
    write(
        &ws.join(".tandrio/skills/beta-skill/SKILL.md"),
        "---\nname: beta-skill\ndescription: beta v1\n---\nBETA-BODY\n",
    );
    write(
        &ws.join(".tandrio/agents/md_new.md"),
        "---\nname: md_new\ndescription: New MD role\n---\nNew MD instructions\n",
    );

    let summary = reload_resources(&handle).await.unwrap();
    assert!(summary.contains("AGENTS.md"), "{summary}");
    assert!(summary.contains("skills"), "{summary}");
    assert!(summary.contains("roles"), "{summary}");

    // history_epoch must NOT bump on UpdateSystemPrompt!
    assert_eq!(handle.history_epoch().await.unwrap(), epoch_before);

    // CommandsChanged and Usage events emitted.
    let mut saw_commands = false;
    let mut saw_usage = None;
    while let Ok(ev) = events.try_recv() {
        match ev {
            SessionEvent::CommandsChanged { commands } => {
                if commands.iter().any(|c| c.name == "beta-skill") {
                    saw_commands = true;
                }
            }
            SessionEvent::Usage { used_tokens, .. } => {
                saw_usage = Some(used_tokens);
            }
            _ => {}
        }
    }
    assert!(saw_commands, "CommandsChanged must announce beta-skill");
    assert!(
        saw_usage.is_some_and(|u| u > 120),
        "Usage event should reflect increased System[0] tokens, got {saw_usage:?}"
    );

    let sys = system_text(&handle).await;
    assert!(sys.contains("MULTI-AGENTS-V2"));
    assert!(sys.contains("md_new"));
    assert!(sys.contains("cfg_custom"));
    {
        let catalog = handle.role_catalog();
        let roles = catalog.read().unwrap();
        assert!(roles.get("md_new").is_some());
        assert!(roles.get("cfg_custom").is_some());
    }

    // Spawn md_new role & load beta-skill live in Turn 2!
    let outcome = run_prompt(&handle, "p2", "use new role and skill").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "all reloaded tools worked".into()
        }
    );

    // /skills reload subcommand remains independently functional.
    write(
        &ws.join(".tandrio/skills/beta-skill/SKILL.md"),
        "---\nname: beta-skill\ndescription: beta v2 subcommand\n---\nBETA-BODY\n",
    );
    reload_skills_only(&handle).await.unwrap();
    assert!(handle
        .skills_status()
        .iter()
        .any(|s| s.name == "beta-skill" && s.description == "beta v2 subcommand"));
    let _ = handle.shutdown().await;

    // Also verify disabled subagents scene: role_catalog still updates while System[0] omits Available roles.
    let ws_disabled = root.join("ws-disabled");
    fs::create_dir_all(ws_disabled.join(".git")).unwrap();
    write(&ws_disabled.join("AGENTS.md"), "NO-SUBAGENTS\n");
    let (s2, _) = scripted_handle(vec![]);
    let h_disabled = AgentHost::new_session(
        ws_disabled.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_subagents(false)
            .with_skill_roots(
                Some(root.join("u-skills")),
                None,
                Some(root.join("c-skills")),
            )
            .with_sampler_override(s2),
    )
    .await
    .unwrap();
    write(
        &ws_disabled.join(".tandrio/agents/hidden_role.md"),
        "---\nname: hidden_role\ndescription: Hidden\n---\nHidden body\n",
    );
    reload_resources(&h_disabled).await.unwrap();
    assert!(h_disabled
        .role_catalog()
        .read()
        .unwrap()
        .get("hidden_role")
        .is_some());
    assert!(!system_text(&h_disabled).await.contains("hidden_role"));
    let _ = h_disabled.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_write_failure_rolls_back_roles_and_system_together() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(&ws.join("AGENTS.md"), "ATOMIC-AGENTS-V1\n");
    write(
        &ws.join(".tandrio/agents/alpha_role.md"),
        "---\nname: alpha_role\ndescription: Alpha role\n---\nAlpha\n",
    );

    let (sampler, probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "s1",
                "spawn_agent",
                r#"{"task_name":"w1","message":"hello","agent_type":"beta_role"}"#,
            )],
        ),
        completed_text("after failed spawn"),
        completed_text("still alive after recovery"),
    ]);
    let child_sampler =
        |_cfg: &ChildSessionConfig| scripted_handle(vec![completed_text("child")]).0;
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_subagents(true)
            .with_skill_roots(
                Some(root.join("u-skills")),
                None,
                Some(root.join("c-skills")),
            )
            .with_sampler_override(sampler)
            .with_child_sampler_factory(child_sampler),
    )
    .await
    .unwrap();

    // Inject uncommitted persistence failure by making session dir read-only.
    let session_dir = handle.session_path().parent().unwrap().to_path_buf();
    write(&ws.join("AGENTS.md"), "ATOMIC-AGENTS-V2\n");
    write(
        &ws.join(".tandrio/agents/beta_role.md"),
        "---\nname: beta_role\ndescription: Beta role\n---\nBeta\n",
    );
    fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o555)).unwrap();

    let err = reload_resources(&handle).await.unwrap_err();
    // Both System[0] and role_catalog MUST stay on V1 (no split brain)!
    assert!(
        !err.is_empty(),
        "read-only session directory must fail System[0] write"
    );
    let sys_after_fail = system_text(&handle).await;
    assert!(sys_after_fail.contains("ATOMIC-AGENTS-V1"));
    assert!(!sys_after_fail.contains("ATOMIC-AGENTS-V2"));
    assert!(!sys_after_fail.contains("beta_role"));
    {
        let catalog = handle.role_catalog();
        let roles = catalog.read().unwrap();
        assert!(roles.get("alpha_role").is_some());
        assert!(roles.get("beta_role").is_none());
    }

    // Restore permissions FIRST so subsequent turn prompt append isn't blocked,
    // wait — test spawn_agent BEFORE retrying /reload to confirm beta_role is still unknown!
    fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let outcome1 = run_prompt(&handle, "p1", "try beta_role before retry").await;
    assert_eq!(
        outcome1,
        TurnOutcome::Completed {
            final_text: "after failed spawn".into()
        }
    );
    // Step 2 request sent back the tool error mentioning unknown role beta_role!
    let saw_unknown_role = {
        let reqs = probe.requests.lock().unwrap();
        reqs.iter().any(|req| {
            req.items.iter().any(|item| match item {
                ConversationItem::ToolResult(tr) => {
                    tr.ok == Some(false) && tr.content.to_lowercase().contains("unknown")
                }
                _ => false,
            })
        })
    };
    assert!(
        saw_unknown_role,
        "beta_role must remain unknown after rollback"
    );

    // Retry /reload now succeeds without *failed poisoning!
    assert!(reload_resources(&handle).await.is_ok());
    let sys_recovered = system_text(&handle).await;
    assert!(sys_recovered.contains("ATOMIC-AGENTS-V2"));
    assert!(sys_recovered.contains("beta_role"));
    assert!(handle
        .role_catalog()
        .read()
        .unwrap()
        .get("beta_role")
        .is_some());
    assert_eq!(
        run_prompt(&handle, "p2", "post recovery turn").await,
        TurnOutcome::Completed {
            final_text: "still alive after recovery".into()
        }
    );
    let _ = handle.shutdown().await;

    // Also verify ChatPersistence::Injected handles UpdateSystemPrompt in-memory cleanly.
    let (sink, _rx) = tokio::io::duplex(4096);
    let injected =
        ChatStateHandle::spawn_with_writer(root.join("injected.jsonl"), sink, "INJECTED-V1".into())
            .await
            .unwrap();
    assert!(injected
        .update_system_prompt("INJECTED-V2".into())
        .await
        .unwrap());
    let items = injected.items().await.unwrap();
    match &items[0] {
        ConversationItem::System(s) => assert_eq!(s.content, "INJECTED-V2"),
        other => panic!("expected System[0], got {other:?}"),
    }
    let _ = injected.shutdown_history().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_edit_startup_agents_md_refreshes_on_next_turn_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    let agents_path = ws.join("AGENTS.md");
    write(&agents_path, "BOUNDARY-BEFORE-EDIT\n");

    let (sampler, probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "r0",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, agents_path.display()),
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call(
                "w1",
                "write_file",
                &format!(
                    r#"{{"file_path":"{}","content":"BOUNDARY-AFTER-EDIT\n"}}"#,
                    agents_path.display()
                ),
            )],
        ),
        completed_text("turn1 complete"),
        completed_text("turn2 complete"),
    ]);
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_skill_roots(
                Some(root.join("u-skills")),
                None,
                Some(root.join("c-skills")),
            )
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    assert_eq!(
        run_prompt(&handle, "p1", "edit agents").await,
        TurnOutcome::Completed {
            final_text: "turn1 complete".into()
        }
    );
    {
        let reqs = probe.requests.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert_eq!(
            reqs[0].items[0], reqs[1].items[0],
            "System[0] must stay byte-identical mid-turn"
        );
        assert_eq!(
            reqs[1].items[0], reqs[2].items[0],
            "System[0] must stay byte-identical mid-turn"
        );
    }

    assert_eq!(
        run_prompt(&handle, "p2", "next user turn").await,
        TurnOutcome::Completed {
            final_text: "turn2 complete".into()
        }
    );
    {
        let reqs = probe.requests.lock().unwrap();
        assert_eq!(reqs.len(), 4);
        let sys2 = match &reqs[3].items[0] {
            ConversationItem::System(s) => &s.content,
            other => panic!("expected System, got {other:?}"),
        };
        assert!(sys2.contains("BOUNDARY-AFTER-EDIT"));
        assert!(!sys2.contains("BOUNDARY-BEFORE-EDIT"));
    }
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_edit_startup_agents_md_retains_dirty_flag_and_retries_after_partial_read_failure() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo = PathBuf::from("/remote/repo");
    let ws = repo.join("pkg");

    let backend = MockDiscovery::new("container");
    backend.insert(repo.join(".git/HEAD"), "ref: refs/heads/main\n");
    backend.insert(repo.join("AGENTS.md"), "ANCESTOR-AGENTS-KEEP\n");
    backend.insert(ws.join("AGENTS.md"), "CWD-AGENTS-V1\n");

    let (sampler, _probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "r0",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, ws.join("AGENTS.md").display()),
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call(
                "w1",
                "write_file",
                &format!(
                    r#"{{"file_path":"{}","content":"CWD-AGENTS-V2\n"}}"#,
                    ws.join("AGENTS.md").display()
                ),
            )],
        ),
        completed_text("edited"),
        completed_text("turn2 during read error"),
        completed_text("turn3 after recovery"),
    ]);
    let workspace =
        WorkspaceIdentity::new("container".into(), ws.clone(), vec![repo.clone()]).unwrap();
    let handle = AgentHost::new_session_in_workspace(
        workspace,
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        test_wiring(&root)
            .with_backends(
                WorkspaceIdentity::new("container".into(), ws.clone(), vec![repo.clone()]).unwrap(),
                ToolBackends {
                    files: Arc::clone(&backend) as Arc<dyn FileBackend>,
                    commands: Arc::new(NativeCommandBackend::default()),
                    discovery_files: Arc::clone(&backend) as Arc<dyn FileBackend>,
                },
            )
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    let sys_init = system_text(&handle).await;
    assert!(sys_init.contains("ANCESTOR-AGENTS-KEEP"));
    assert!(sys_init.contains("CWD-AGENTS-V1"));

    assert_eq!(
        run_prompt(&handle, "p1", "edit cwd agents").await,
        TurnOutcome::Completed {
            final_text: "edited".into()
        }
    );

    // Fail the SECOND AGENTS.md read (ws/AGENTS.md) once on Turn 2 boundary!
    backend.fail_once(ws.join("AGENTS.md"));
    assert_eq!(
        run_prompt(&handle, "p2", "retry fails").await,
        TurnOutcome::Completed {
            final_text: "turn2 during read error".into()
        }
    );
    // Old snapshot MUST keep BOTH ancestor and V1 untouched!
    let sys_after_partial = system_text(&handle).await;
    assert!(sys_after_partial.contains("ANCESTOR-AGENTS-KEEP"));
    assert!(sys_after_partial.contains("CWD-AGENTS-V1"));
    assert!(!sys_after_partial.contains("CWD-AGENTS-V2"));

    // Next turn succeeds and refreshes both without dropping ancestor!
    assert_eq!(
        run_prompt(&handle, "p3", "succeeds now").await,
        TurnOutcome::Completed {
            final_text: "turn3 after recovery".into()
        }
    );
    let sys_recovered = system_text(&handle).await;
    assert!(sys_recovered.contains("ANCESTOR-AGENTS-KEEP"));
    assert!(sys_recovered.contains("CWD-AGENTS-V2"));
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_write_skill_md_sets_skills_dirty_refreshes_on_idle_and_allows_direct_slash_invocation(
) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    let skill_path = ws.join(".tandrio/skills/fresh-skill/SKILL.md");

    let (sampler, probe) = scripted_handle(vec![
        // Turn 1: create SKILL.md, then immediately try load_skill mid-turn -> must stay frozen!
        completed_with_calls(
            "",
            vec![tool_call(
                "w1",
                "write_file",
                &format!(
                    r#"{{"file_path":"{}","content":"---\nname: fresh-skill\ndescription: fresh skill\n---\nFRESH-BODY-V1\n"}}"#,
                    skill_path.display()
                ),
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call("l1", "load_skill", r#"{"name":"fresh-skill"}"#)],
        ),
        completed_text("turn1 done"),
        // Turn 2 (no MCP server): load_skill works after idle refresh.
        completed_with_calls(
            "",
            vec![tool_call("l2", "load_skill", r#"{"name":"fresh-skill"}"#)],
        ),
        completed_text("loaded v1"),
    ]);
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_skill_roots(
                Some(root.join("u-skills")),
                None,
                Some(root.join("c-skills")),
            )
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();
    let mut events = handle.subscribe().unwrap();

    assert_eq!(
        run_prompt(&handle, "p1", "write skill").await,
        TurnOutcome::Completed {
            final_text: "turn1 done".into()
        }
    );

    // Mid-turn load_skill failed while Turn 1 stayed frozen.
    {
        let reqs = probe.requests.lock().unwrap();
        let mid_turn_err = reqs[2].items.iter().any(|item| match item {
            ConversationItem::ToolResult(tr) => tr.tool_call_id == "l1" && tr.ok == Some(false),
            _ => false,
        });
        assert!(
            mid_turn_err,
            "mid-turn load_skill must stay frozen during Turn 1"
        );
    }

    // Idle refresh publishes CommandsChanged and clears skills_dirty.
    wait_for_event(&mut events, |ev| match ev {
        SessionEvent::CommandsChanged { commands } => {
            commands.iter().any(|c| c.name == "fresh-skill")
        }
        _ => false,
    })
    .await;
    assert!(!handle.skills_dirty());
    assert!(handle
        .skills_status()
        .iter()
        .any(|s| s.name == "fresh-skill"));

    // Turn 2 with NO MCP servers still publishes/uses fresh skill!
    assert_eq!(
        run_prompt(&handle, "p2", "load fresh skill").await,
        TurnOutcome::Completed {
            final_text: "loaded v1".into()
        }
    );
    {
        let reqs = probe.requests.lock().unwrap();
        let last_items = &reqs.last().unwrap().items;
        let saw_v1 = last_items.iter().any(|item| match item {
            ConversationItem::ToolResult(tr) => {
                tr.ok != Some(false) && tr.content.contains("FRESH-BODY-V1")
            }
            _ => false,
        });
        assert!(
            saw_v1,
            "Turn 2 load_skill must load FRESH-BODY-V1, reqs.last()={last_items:?}"
        );
    }

    // Second half: Turn 1 writes SKILL.md v2, queues Turn 2 while running, re-edits to v3 in same turn ->
    // prepare_turn resolves latest v3 without stale overwrite!
    let _ = handle.shutdown().await;

    let ws2 = root.join("ws2");
    fs::create_dir_all(ws2.join(".git")).unwrap();
    let q_skill = ws2.join(".tandrio/skills/queued-skill/SKILL.md");
    let step2_started = Arc::new(Notify::new());
    let release_step2 = Arc::new(Notify::new());
    // Also exercise queued Turn 2 + Turn 1 re-edit (need read_file before overwriting queued-skill).
    let (s2, probe2) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "w2",
                "write_file",
                &format!(
                    r#"{{"file_path":"{}","content":"---\nname: queued-skill\ndescription: queued\n---\nQUEUED-V2\n"}}"#,
                    q_skill.display()
                ),
            )],
        ),
        ScriptedResponse::Gated {
            started: Arc::clone(&step2_started),
            release: Arc::clone(&release_step2),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![tool_call(
                        "rq",
                        "read_file",
                        &format!(r#"{{"file_path":"{}"}}"#, q_skill.display()),
                    )],
                ),
            }],
        },
        completed_with_calls(
            "",
            vec![tool_call(
                "w3",
                "write_file",
                &format!(
                    r#"{{"file_path":"{}","content":"---\nname: queued-skill\ndescription: queued\n---\nQUEUED-V3\n"}}"#,
                    q_skill.display()
                ),
            )],
        ),
        completed_text("turn1 updated twice"),
        completed_with_calls(
            "",
            vec![tool_call("l3", "load_skill", r#"{"name":"queued-skill"}"#)],
        ),
        completed_text("loaded v3"),
    ]);
    let h2 = AgentHost::new_session(
        ws2.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_skill_roots(
                Some(root.join("u-skills2")),
                None,
                Some(root.join("c-skills2")),
            )
            .with_sampler_override(s2),
    )
    .await
    .unwrap();

    let (t1_tx, t1_rx) = oneshot::channel();
    h2.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "t1".into(),
        text: "write twice".into(),
        route: FollowUpRoute::Queue,
        respond_to: t1_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(5), step2_started.notified())
        .await
        .unwrap();

    // Queue Turn 2 BEFORE Turn 1 ends!
    let (q_tx, q_rx) = oneshot::channel();
    h2.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "t2".into(),
        text: "use queued skill".into(),
        route: FollowUpRoute::Queue,
        respond_to: q_tx,
        image_spans: Vec::new(),
    });
    release_step2.notify_one();

    assert_eq!(
        timeout(Duration::from_secs(10), t1_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "turn1 updated twice".into()
        }
    );
    assert_eq!(
        timeout(Duration::from_secs(10), q_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "loaded v3".into()
        }
    );
    let saw_v3 = probe2.requests.lock().unwrap().iter().any(|req| {
        req.items.iter().any(|item| match item {
            ConversationItem::ToolResult(tr) => {
                tr.tool_call_id == "l3" && tr.content.contains("QUEUED-V3")
            }
            _ => false,
        })
    });
    assert!(saw_v3, "queued Turn 2 must prepare latest QUEUED-V3");
    let _ = h2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_write_skill_md_retains_dirty_flag_and_retries_after_partial_read_failure() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = PathBuf::from("/remote/ws");

    let backend = MockDiscovery::new("container");
    backend.insert(ws.join(".git/HEAD"), "ref: refs/heads/main\n");
    let skill_a = ws.join(".tandrio/skills/skill-a/SKILL.md");
    let skill_b = ws.join(".tandrio/skills/skill-b/SKILL.md");
    backend.insert(
        skill_a.clone(),
        "---\nname: skill-a\ndescription: alpha ok\n---\nALPHA\n",
    );
    backend.insert(
        skill_b.clone(),
        "---\nname: skill-b\ndescription: beta v1\n---\nBETA-V1\n",
    );

    let gate_started = Arc::new(Notify::new());
    let gate_release = Arc::new(Notify::new());
    let (sampler, _probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "r0",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, skill_b.display()),
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call(
                "w1",
                "write_file",
                &format!(
                    r#"{{"file_path":"{}","content":"---\nname: skill-b\ndescription: beta v2\n---\nBETA-V2\n"}}"#,
                    skill_b.display()
                ),
            )],
        ),
        ScriptedResponse::Gated {
            started: Arc::clone(&gate_started),
            release: Arc::clone(&gate_release),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("wrote skill-b", vec![]),
            }],
        },
        completed_text("turn2 during skill read fail"),
        completed_text("turn3 after recovery"),
    ]);
    let workspace = WorkspaceIdentity::new("container".into(), ws.clone(), vec![]).unwrap();
    let handle = AgentHost::new_session_in_workspace(
        workspace,
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        test_wiring(&root)
            .with_backends(
                WorkspaceIdentity::new("container".into(), ws.clone(), vec![]).unwrap(),
                ToolBackends {
                    files: Arc::clone(&backend) as Arc<dyn FileBackend>,
                    commands: Arc::new(NativeCommandBackend::default()),
                    discovery_files: Arc::clone(&backend) as Arc<dyn FileBackend>,
                },
            )
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();
    let mut events = handle.subscribe().unwrap();

    assert_eq!(handle.skills_status().len(), 2);

    // Run Turn 1 and arm sticky failure on skill-b ONLY after write_file succeeded!
    let (p1_tx, p1_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p1".into(),
        text: "edit skill-b".into(),
        route: FollowUpRoute::Queue,
        respond_to: p1_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(5), gate_started.notified())
        .await
        .unwrap();
    backend.set_sticky_fail(skill_b.clone(), true);
    gate_release.notify_one();
    assert_eq!(
        timeout(Duration::from_secs(10), p1_rx)
            .await
            .unwrap()
            .unwrap(),
        TurnOutcome::Completed {
            final_text: "wrote skill-b".into()
        }
    );

    // Give idle scan task time to finish and fail -> old catalog with BOTH skill-a & beta v1 must stay!
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        handle.skills_dirty(),
        "partial scan failure must keep skills_dirty = true"
    );
    assert_eq!(handle.skills_status().len(), 2);
    assert!(handle
        .skills_status()
        .iter()
        .any(|s| s.name == "skill-b" && s.description == "beta v1"));
    assert!(
        handle
            .preview_fresh_skills(&tokio_util::sync::CancellationToken::new())
            .await
            .is_err(),
        "preview_fresh_skills must error on SkillDiagnosticKind::Io"
    );

    // Turn 2 while still failing also preserves old catalog & skills_dirty.
    assert_eq!(
        run_prompt(&handle, "p2", "still failing").await,
        TurnOutcome::Completed {
            final_text: "turn2 during skill read fail".into()
        }
    );
    assert!(handle.skills_dirty());
    assert!(handle
        .skills_status()
        .iter()
        .any(|s| s.name == "skill-b" && s.description == "beta v1"));

    // Clear sticky error -> Turn 3 prepare_turn automatically retries, publishes beta v2, clears skills_dirty!
    backend.set_sticky_fail(skill_b, false);
    assert_eq!(
        run_prompt(&handle, "p3", "recovered").await,
        TurnOutcome::Completed {
            final_text: "turn3 after recovery".into()
        }
    );
    assert!(!handle.skills_dirty());
    assert!(handle
        .skills_status()
        .iter()
        .any(|s| s.name == "skill-b" && s.description == "beta v2"));
    wait_for_event(&mut events, |ev| {
        matches!(ev, SessionEvent::CommandsChanged { .. })
    })
    .await;
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewind_after_agents_or_skill_edit_restores_system_and_skill_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();

    let agents_path = ws.join("AGENTS.md");
    let sub_agents_path = ws.join("sub/AGENTS.md");
    let sub_file_path = ws.join("sub/code.rs");
    let init_skill = ws.join(".tandrio/skills/init-skill/SKILL.md");
    let added_skill = ws.join(".tandrio/skills/added-skill/SKILL.md");
    let init_role = ws.join(".tandrio/agents/init_role.md");
    let added_role = ws.join(".tandrio/agents/added_role.md");

    write(&agents_path, "INIT-ROOT-AGENTS\n");
    write(&sub_agents_path, "SUB-AGENTS-MARKER\n");
    write(&sub_file_path, "pub fn x() {}\n");
    write(
        &init_skill,
        "---\nname: init-skill\ndescription: init\n---\nINIT-SKILL-BODY\n",
    );
    write(
        &init_role,
        "---\nname: init_role\ndescription: Init role\n---\nInit role body\n",
    );

    let (sampler, probe) = scripted_handle(vec![
        // Turn 1: read existing AGENTS.md first, then edit AGENTS.md, write added-skill & added-role, read sub/code.rs
        completed_with_calls(
            "",
            vec![tool_call(
                "r0",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, agents_path.display()),
            )],
        ),
        completed_with_calls(
            "",
            vec![
                tool_call(
                    "w1",
                    "write_file",
                    &format!(
                        r#"{{"file_path":"{}","content":"EDITED-ROOT-AGENTS\n"}}"#,
                        agents_path.display()
                    ),
                ),
                tool_call(
                    "w2",
                    "write_file",
                    &format!(
                        r#"{{"file_path":"{}","content":"---\nname: added-skill\ndescription: added\n---\nADDED\n"}}"#,
                        added_skill.display()
                    ),
                ),
                tool_call(
                    "w3",
                    "write_file",
                    &format!(
                        r#"{{"file_path":"{}","content":"---\nname: added_role\ndescription: Added\n---\nAdded\n"}}"#,
                        added_role.display()
                    ),
                ),
                tool_call(
                    "r1",
                    "read_file",
                    &format!(r#"{{"file_path":"{}"}}"#, sub_file_path.display()),
                ),
            ],
        ),
        completed_text("turn1 edited all"),
        // Turn 2: observes refreshed state
        completed_text("turn2 sees edits"),
        // Post-rewind compact + post-rewind read_file(sub/code.rs)
        completed_with_calls(
            "",
            vec![tool_call(
                "r2",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, sub_file_path.display()),
            )],
        ),
        completed_text("post-rewind turn ok"),
    ]);

    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_subagents(true)
            .with_skill_roots(
                Some(root.join("u-skills")),
                None,
                Some(root.join("c-skills")),
            )
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();
    let mut events = handle.subscribe().unwrap();

    assert_eq!(
        run_prompt(&handle, "p1", "turn one edits").await,
        TurnOutcome::Completed {
            final_text: "turn1 edited all".into()
        }
    );
    // Explicit /reload loads added_role while Turn 2 refreshes AGENTS.md + skills.
    assert!(reload_resources(&handle).await.is_ok());
    assert_eq!(
        run_prompt(&handle, "p2", "turn two sees refreshed").await,
        TurnOutcome::Completed {
            final_text: "turn2 sees edits".into()
        }
    );
    assert!(system_text(&handle).await.contains("EDITED-ROOT-AGENTS"));
    assert!(handle
        .skills_status()
        .iter()
        .any(|s| s.name == "added-skill"));
    assert!(handle
        .role_catalog()
        .read()
        .unwrap()
        .get("added_role")
        .is_some());

    // Simulate reverting disk workspace to initial state before /rewind
    write(&agents_path, "INIT-ROOT-AGENTS\n");
    fs::remove_dir_all(added_skill.parent().unwrap()).unwrap();
    fs::remove_file(&added_role).unwrap();
    while events.try_recv().is_ok() {}

    let report = rewind_session(&handle, Some(1)).await;
    assert_eq!(report.message, "rewound");

    // Immediately upon /rewind returning: System[0], RoleCatalog, SkillCatalog, CommandsChanged restored!
    let restored_sys = system_text(&handle).await;
    assert!(restored_sys.contains("INIT-ROOT-AGENTS"));
    assert!(!restored_sys.contains("EDITED-ROOT-AGENTS"));
    assert!(!restored_sys.contains("added_role"));
    {
        let catalog = handle.role_catalog();
        let roles = catalog.read().unwrap();
        assert!(roles.get("init_role").is_some());
        assert!(roles.get("added_role").is_none());
    }
    assert!(!handle
        .skills_status()
        .iter()
        .any(|s| s.name == "added-skill"));
    assert!(handle
        .skills_status()
        .iter()
        .any(|s| s.name == "init-skill"));

    let mut saw_commands_changed = false;
    while let Ok(ev) = events.try_recv() {
        if let SessionEvent::CommandsChanged { commands } = ev {
            assert!(!commands.iter().any(|c| c.name == "added-skill"));
            assert!(commands.iter().any(|c| c.name == "init-skill"));
            saw_commands_changed = true;
        }
    }
    assert!(saw_commands_changed, "rewind must emit CommandsChanged");

    // Immediate SnapshotForFork and /compact (zero items beyond System[0]) inherit restored initial System[0]!
    let (fork_tx, fork_rx) = oneshot::channel();
    handle.send(SessionCommand::SnapshotForFork {
        respond_to: fork_tx,
    });
    let fork_snap = timeout(Duration::from_secs(5), fork_rx)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match &fork_snap.items[0] {
        ConversationItem::System(s) => assert!(s.content.contains("INIT-ROOT-AGENTS")),
        other => panic!("expected System, got {other:?}"),
    }
    assert!(!compact_session(&handle).await.unwrap()); // empty conversation is noop

    // Reading sub/code.rs after rewind re-discovers sub/AGENTS.md!
    assert_eq!(
        run_prompt(&handle, "p3", "read sub file again").await,
        TurnOutcome::Completed {
            final_text: "post-rewind turn ok".into()
        }
    );
    let saw_sub_reminder = {
        let reqs = probe.requests.lock().unwrap();
        reqs.last().unwrap().items.iter().any(|item| {
            matches!(item, ConversationItem::SystemReminder(r) if r.content.contains("sub/AGENTS.md") || r.content.contains("AGENTS.md"))
        })
    };
    assert!(
        saw_sub_reminder,
        "AgentsMdTracker must allow re-discovering sub/AGENTS.md after rewind"
    );
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_resources_role_only_edit_reports_only_roles_changed_and_skips_missing_remote_dirs()
{
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = PathBuf::from("/remote/ws");

    let backend = MockDiscovery::new("container");
    backend.insert(ws.join(".git/HEAD"), "ref: refs/heads/main\n");
    backend.insert(ws.join("AGENTS.md"), "REMOTE-AGENTS-UNCHANGED\n");
    backend.insert(
        ws.join(".tandrio/agents/init_role.md"),
        "---\nname: init_role\ndescription: Init role\n---\nInit\n",
    );
    // Intentionally omit `.agents/skills` and `.agents/agents` so they return NotFound.

    let (sampler, _probe) = scripted_handle(vec![completed_text("ok")]);
    let workspace = WorkspaceIdentity::new("container".into(), ws.clone(), vec![]).unwrap();
    let handle = AgentHost::new_session_in_workspace(
        workspace,
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        test_wiring(&root)
            .with_backends(
                WorkspaceIdentity::new("container".into(), ws.clone(), vec![]).unwrap(),
                ToolBackends {
                    files: Arc::clone(&backend) as Arc<dyn FileBackend>,
                    commands: Arc::new(NativeCommandBackend::default()),
                    discovery_files: Arc::clone(&backend) as Arc<dyn FileBackend>,
                },
            )
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    backend.insert(
        ws.join(".tandrio/agents/added_role.md"),
        "---\nname: added_role\ndescription: Added role\n---\nAdded\n",
    );
    let report = reload_resources(&handle).await.unwrap();
    assert!(report.contains("roles ("), "unexpected report: {report}");
    assert!(
        !report.contains("AGENTS.md"),
        "role-only reload must not report AGENTS.md changed: {report}"
    );
    let sys = system_text(&handle).await;
    assert!(sys.contains("REMOTE-AGENTS-UNCHANGED"));
    assert!(sys.contains("added_role"));
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_resources_keeps_published_roles_after_partial_local_scan_failure() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws");
    let role_path = ws.join(".tandrio/agents/helper.md");
    write(
        &role_path,
        "---\nname: helper\ndescription: Before reload\n---\nRun.\n",
    );
    let (sampler, _probe) = scripted_handle(vec![completed_text("ok")]);
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_skill_roots(None, None, None)
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    let catalog = handle.role_catalog();
    let description = || {
        catalog
            .read()
            .unwrap()
            .get("helper")
            .unwrap()
            .description
            .clone()
    };
    assert_eq!(description(), "Before reload");
    write(
        &role_path,
        "---\nname: helper\ndescription: After reload\n---\nRun.\n",
    );
    let broken_role_dir = ws.join(".agents/agents");
    write(
        &broken_role_dir,
        "regular file where a directory is expected",
    );

    let error = reload_resources(&handle).await.unwrap_err();
    assert!(error.contains("failed to read agent directory"), "{error}");
    assert_eq!(description(), "Before reload");

    fs::remove_file(broken_role_dir).unwrap();
    let report = reload_resources(&handle).await.unwrap();
    assert!(report.contains("roles ("), "{report}");
    assert_eq!(description(), "After reload");
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_resources_discovers_parent_roles_after_git_init() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let parent_repo = root.join("mono");
    let sub_ws = parent_repo.join("apps/web");
    fs::create_dir_all(&sub_ws).unwrap();
    write(
        &parent_repo.join(".tandrio/agents/parent_role.md"),
        "---\nname: parent_role\ndescription: Parent repo role\n---\nParent role\n",
    );

    let (sampler, _probe) = scripted_handle(vec![completed_text("ok")]);
    let handle = AgentHost::new_session(
        sub_ws,
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_skill_roots(
                Some(root.join("u-skills")),
                None,
                Some(root.join("c-skills")),
            )
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    assert!(!system_text(&handle).await.contains("parent_role"));

    // Initialize `.git` at the parent directory mid-session; `/reload` must pick up `parent_role`.
    fs::create_dir_all(parent_repo.join(".git")).unwrap();
    let report = reload_resources(&handle).await.unwrap();
    assert!(report.contains("roles ("), "unexpected report: {report}");
    assert!(system_text(&handle).await.contains("parent_role"));
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_resources_discovers_parent_roles_and_skills_when_agents_md_disabled_after_git_init()
{
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let parent_repo = root.join("mono_no_agents");
    let sub_ws = parent_repo.join("apps/web");
    fs::create_dir_all(&sub_ws).unwrap();
    write(
        &parent_repo.join(".tandrio/agents/parent_role_disabled.md"),
        "---\nname: parent_role_disabled\ndescription: Parent role with agents_md disabled\n---\nParent role\n",
    );
    write(
        &parent_repo.join(".tandrio/skills/parent-skill-disabled/SKILL.md"),
        "---\nname: parent-skill-disabled\ndescription: Parent skill with agents_md disabled\n---\nSkill\n",
    );

    let (sampler, _probe) = scripted_handle(vec![completed_text("ok")]);
    let handle = AgentHost::new_session(
        sub_ws,
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_skill_roots(
                Some(root.join("u-skills")),
                None,
                Some(root.join("c-skills")),
            )
            .with_agents_md(false)
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    assert!(!system_text(&handle).await.contains("parent_role_disabled"));
    assert!(!handle
        .skills_status()
        .iter()
        .any(|s| s.name == "parent-skill-disabled"));

    // Initialize `.git` mid-session: `/reload` must still refresh `git_root` for both roles and skills
    // even when `agents_md_enabled == false`.
    fs::create_dir_all(parent_repo.join(".git")).unwrap();
    let report = reload_resources(&handle).await.unwrap();
    assert!(report.contains("roles ("), "{report}");
    assert!(report.contains("skills (1)"), "{report}");
    assert!(system_text(&handle).await.contains("parent_role_disabled"));
    assert!(handle
        .skills_status()
        .iter()
        .any(|s| s.name == "parent-skill-disabled"));
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_local_with_none_user_dir_never_falls_back_to_host_user_agents() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("ws_isolated");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(&ws.join("AGENTS.md"), "WS-AGENTS-ISOLATED\n");

    // Populate a fake `$TANDRIO_HOME/AGENTS.md` or user_dir via explicit root vs `None`.
    // When `with_skill_roots(None, None, None)` is used, `reload_resources` must only reload `ws/AGENTS.md`
    // and never inject an ambient host `AGENTS.md`.
    let (sampler, _probe) = scripted_handle(vec![completed_text("ok")]);
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_skill_roots(None, None, None)
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    write(&ws.join("AGENTS.md"), "WS-AGENTS-ISOLATED-V2\n");
    let report = reload_resources(&handle).await.unwrap();
    assert!(
        report.contains("AGENTS.md (1)"),
        "expected only workspace AGENTS.md, got: {report}"
    );
    assert_eq!(
        handle.tool_bridge().unwrap().initial_agents_md_paths(),
        Some(HashSet::from([ws.join("AGENTS.md")]))
    );
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_commit_updates_system_roles_and_same_bridge_seed_and_failure_preserves_state() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let repo = root.join("repo");
    let ws = repo.join("sub");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let sub_agents = ws.join("AGENTS.md");
    let parent_agents = repo.join("AGENTS.md");
    let parent_file = repo.join("parent_note.rs");
    write(&sub_agents, "SUB-RULE-V1\n");
    write(&parent_file, "pub fn parent() {}\n");
    write(
        &ws.join(".tandrio/agents/alpha_role.md"),
        "---\nname: alpha_role\ndescription: Alpha role\n---\nAlpha\n",
    );

    let (sampler, _probe) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "r1",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, parent_file.display()),
            )],
        ),
        completed_with_calls(
            "",
            vec![tool_call(
                "r2",
                "read_file",
                &format!(r#"{{"file_path":"{}"}}"#, parent_file.display()),
            )],
        ),
        completed_text("done reading parent"),
    ]);
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_subagents(true)
            .with_skill_roots(None, None, None)
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    let bridge_before = handle.tool_bridge().unwrap();
    let sys_before = system_text(&handle).await;
    assert!(sys_before.contains("SUB-RULE-V1"));
    assert!(sys_before.contains("alpha_role"));
    assert_eq!(
        bridge_before.initial_agents_md_paths(),
        Some(HashSet::from([sub_agents.clone()]))
    );

    // Stage changes to both AGENTS.md (new parent + updated sub) and roles, then inject write failure.
    let session_dir = handle.session_path().parent().unwrap().to_path_buf();
    write(&parent_agents, "PARENT-RULE-V2\n");
    write(&sub_agents, "SUB-RULE-V2\n");
    write(
        &ws.join(".tandrio/agents/beta_role.md"),
        "---\nname: beta_role\ndescription: Beta role\n---\nBeta\n",
    );
    fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o555)).unwrap();

    let fail_err = reload_resources(&handle).await.unwrap_err();
    assert!(!fail_err.is_empty());

    // Failure must leave system message, roles, and the same bridge's seed unchanged.
    let bridge_after_fail = handle.tool_bridge().unwrap();
    assert!(Arc::ptr_eq(&bridge_before, &bridge_after_fail));
    assert_eq!(system_text(&handle).await, sys_before);
    {
        let catalog = handle.role_catalog();
        let roles = catalog.read().unwrap();
        assert!(roles.get("alpha_role").is_some());
        assert!(roles.get("beta_role").is_none());
    }
    assert_eq!(
        bridge_after_fail.initial_agents_md_paths(),
        Some(HashSet::from([sub_agents.clone()]))
    );

    // Restore permissions and commit /reload -> updates system message, roles, and the SAME bridge seed.
    fs::set_permissions(&session_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let summary = reload_resources(&handle).await.unwrap();
    assert!(summary.contains("AGENTS.md (2)"), "{summary}");
    assert!(summary.contains("roles"), "{summary}");

    let bridge_after_commit = handle.tool_bridge().unwrap();
    assert!(Arc::ptr_eq(&bridge_before, &bridge_after_commit));
    let sys_after = system_text(&handle).await;
    assert!(sys_after.contains("PARENT-RULE-V2"), "{sys_after}");
    assert!(sys_after.contains("SUB-RULE-V2"), "{sys_after}");
    assert!(!sys_after.contains("SUB-RULE-V1"), "{sys_after}");
    assert!(sys_after.contains("beta_role"), "{sys_after}");
    {
        let catalog = handle.role_catalog();
        let roles = catalog.read().unwrap();
        assert!(roles.get("alpha_role").is_some());
        assert!(roles.get("beta_role").is_some());
    }
    assert_eq!(
        bridge_after_commit.initial_agents_md_paths(),
        Some(HashSet::from([parent_agents.clone(), sub_agents.clone()]))
    );

    // Reading parent_note.rs on the live session must not re-remind newly seeded parent AGENTS.md.
    assert_eq!(
        run_prompt(&handle, "p1", "read parent file").await,
        TurnOutcome::Completed {
            final_text: "done reading parent".into()
        }
    );
    let reminders = reminder_texts(&handle).await;
    assert!(
        !reminders.iter().any(|r| r.contains("AGENTS.md")),
        "newly reloaded startup parent AGENTS.md must not emit duplicate reminder: {reminders:?}"
    );
    let _ = handle.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_resources_reports_roles_changed_when_only_source_changes() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let home = root.join("home");
    let user_dir = home.join(".tandrio");
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    write(&ws.join("AGENTS.md"), "SOURCE-CHANGE-AGENTS\n");

    let role_body =
        "---\nname: migrator\ndescription: Identical role body\n---\nMigrate carefully.\n";
    let user_role_path = user_dir.join("agents/migrator.md");
    let project_role_path = ws.join(".tandrio/agents/migrator.md");
    write(&user_role_path, role_body);

    let (sampler, _probe) = scripted_handle(vec![completed_text("ok")]);
    let handle = AgentHost::new_session(
        ws.clone(),
        sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        test_wiring(&root)
            .with_subagents(true)
            .with_skill_roots(Some(user_dir), Some(home), None)
            .with_sampler_override(sampler),
    )
    .await
    .unwrap();

    {
        let catalog = handle.role_catalog();
        let roles = catalog.read().unwrap();
        assert_eq!(
            roles.source("migrator"),
            Some(&RoleSource {
                kind: RoleSourceKind::User,
                location: "~/.tandrio/agents/migrator.md".to_string(),
            })
        );
    }

    // Move identical role content from user dir to project `.tandrio/agents/`.
    fs::remove_file(&user_role_path).unwrap();
    write(&project_role_path, role_body);

    let summary = reload_resources(&handle).await.unwrap();
    assert!(
        summary.contains("roles ("),
        "expected roles_changed == true in reload summary when only source changed, got: {summary}"
    );
    assert!(
        !summary.contains("AGENTS.md"),
        "AGENTS.md did not change, got: {summary}"
    );
    {
        let catalog = handle.role_catalog();
        let roles = catalog.read().unwrap();
        assert_eq!(
            roles.source("migrator"),
            Some(&RoleSource {
                kind: RoleSourceKind::Project,
                location: ".tandrio/agents/migrator.md".to_string(),
            })
        );
    }
    let _ = handle.shutdown().await;
}
