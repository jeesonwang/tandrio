//! Ordinary prompts accept only after the user item and its sidecar are durable.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use chat::client_insert_fault::InsertPoint;
use chat::{ChatStateHandle, ClientContentStore};
use protocol::{ApiBackend, ConversationItem, ConversationResponse, ProviderScope};
use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{
    AgentHost, ClientSubmission, FollowUpRoute, InjectTestPause, SessionCommand, SessionEvent,
    SessionWiring, TurnKey, TurnOutcome,
};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tools::AtomicPermission;

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ))
}

fn completed(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn blocks(text: &str) -> Vec<serde_json::Value> {
    vec![serde_json::json!({
        "type": "text",
        "text": text,
        "annotations": {"audience": ["user"], "note": "not-a-system-instruction"}
    })]
}

async fn spawn_session(
    scripts: Vec<ScriptedResponse>,
) -> (
    tempfile::TempDir,
    shell::SessionHandle,
    sampler::ScriptedProbe,
    std::path::PathBuf,
) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme\n").unwrap();
    let path = cwd.join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    (dir, handle, probe, path)
}

async fn prepare_submission(
    path: &std::path::Path,
    message_id: &str,
    text: &str,
) -> (ClientSubmission, std::path::PathBuf) {
    let store = ClientContentStore::open(path).unwrap();
    let staged = store.stage(blocks(text)).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: message_id.into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    (ClientSubmission::new(prepared, meta), content_path)
}

fn user_message_id(items: &[ConversationItem]) -> Option<String> {
    items.iter().find_map(|item| match item {
        ConversationItem::User(user) => user
            .client_message
            .as_ref()
            .map(|meta| meta.message_id.clone()),
        _ => None,
    })
}

async fn reload_after(handle: shell::SessionHandle, path: std::path::PathBuf) -> ChatStateHandle {
    handle.shutdown().await.expect("shutdown");
    drop(handle);
    let mut last = None;
    for _ in 0..50 {
        match ChatStateHandle::load(path.clone(), "sys".into()).await {
            Ok(chat) => return chat,
            Err(chat::ChatError::WriterActive) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => last = Some(error),
        }
    }
    panic!("reload failed: {last:?}");
}

#[tokio::test]
async fn accepted_only_after_durable_user() {
    let (_dir, handle, probe, path) = spawn_session(vec![completed("ok")]).await;
    let store = ClientContentStore::open(&path).unwrap();
    chat::client_insert_fault::arm(&path, InsertPoint::Prepare);
    let staged = store.stage(blocks("prepare")).await.unwrap();
    assert!(store.publish_ready(staged).await.is_err());
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);

    let (submission, content_path) = prepare_submission(&path, "msg-append", "append").await;
    chat::client_insert_fault::arm(&path, InsertPoint::Append);
    let (accept_tx, accept_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "p-append".into(),
        text: "append".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: done_tx,
        accepted_to: Some(accept_tx),
        client_submission: Some(submission),
    });
    let rejected = timeout(Duration::from_secs(5), accept_rx)
        .await
        .expect("append receipt")
        .unwrap()
        .unwrap_err();
    assert_eq!(rejected, chat::PromptInsertError::NotInserted);
    let _ = timeout(Duration::from_secs(5), done_rx).await;
    assert!(!content_path.exists());
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);

    let (submission, _) = prepare_submission(&path, "msg-durable", "hello from client").await;
    let pause = chat::client_insert_fault::arm_prefix_pause(&path);
    let (accept_tx, accept_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "p-durable".into(),
        text: "hello from client".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: done_tx,
        accepted_to: Some(accept_tx),
        client_submission: Some(submission),
    });
    pause.wait_entered().await;
    let sample_requests_before_commit = probe.submits.load(Ordering::SeqCst);
    assert_eq!(sample_requests_before_commit, 0);
    pause.release();
    let accepted = timeout(Duration::from_secs(5), accept_rx)
        .await
        .expect("durable receipt")
        .unwrap()
        .unwrap();
    assert_eq!(accepted.prompt_id, "p-durable");
    let outcome = timeout(Duration::from_secs(5), done_rx)
        .await
        .expect("turn")
        .unwrap();
    assert!(matches!(
        outcome,
        TurnOutcome::Completed { .. } | TurnOutcome::Empty
    ));
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 1);
    let rendered = protocol::encode_chat_completions(&requests[0])
        .unwrap()
        .to_string();
    assert!(!rendered.contains("msg-durable"));
    assert!(!rendered.contains("not-a-system-instruction"));
    assert!(rendered.contains("hello from client"));
    let reloaded = reload_after(handle, path.clone()).await;
    assert_eq!(
        accepted.message_id,
        user_message_id(&reloaded.items().await.unwrap()).unwrap()
    );
    reloaded.shutdown_history().await.unwrap();
    drop(reloaded);

    let (sampler, probe_again) = scripted_handle(vec![completed("again")]);
    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let resumed = AgentHost::new_session_with_handles(
        _dir.path().to_path_buf(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(probe_again.submits.load(Ordering::SeqCst), 0);
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn uncertain_commit_never_reports_not_inserted() {
    for (point, prompt_id, message_id) in [
        (InsertPoint::Flush, "p-flush", "msg-flush"),
        (InsertPoint::Receipt, "p-receipt", "msg-receipt"),
    ] {
        let (_dir, handle, probe, path) = spawn_session(vec![completed("should-not-run")]).await;
        let (submission, content_path) = prepare_submission(&path, message_id, message_id).await;
        chat::client_insert_fault::arm(&path, point);
        let (accept_tx, accept_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: prompt_id.into(),
            text: message_id.into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: done_tx,
            accepted_to: Some(accept_tx),
            client_submission: Some(submission),
        });
        let uncertain_error = timeout(Duration::from_secs(5), accept_rx)
            .await
            .expect("uncertain receipt")
            .unwrap()
            .unwrap_err();
        assert_eq!(uncertain_error, chat::PromptInsertError::CommitUnknown);
        assert_ne!(uncertain_error, chat::PromptInsertError::NotInserted);
        let _ = timeout(Duration::from_secs(5), done_rx).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
        assert!(content_path.exists());
        let (items_tx, items_rx) = oneshot::channel();
        handle.send(SessionCommand::GetItems {
            respond_to: items_tx,
        });
        let items = timeout(Duration::from_secs(5), items_rx)
            .await
            .expect("items")
            .unwrap();
        assert!(
            items.is_err(),
            "failed session does not serve a clean snapshot"
        );
        let reloaded = reload_after(handle, path).await;
        assert_eq!(
            user_message_id(&reloaded.items().await.unwrap()).as_deref(),
            Some(message_id)
        );
    }
}

#[tokio::test]
async fn queued_client_steer_is_not_sampled_before_receipt() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let after_persist = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let (_dir, handle, probe, path) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("draft", vec![]),
            }],
        },
        completed("after-steer"),
    ])
    .await;
    handle.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: Some(after_persist.clone()),
        after_empty_lease: None,
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let mut events = handle.subscribe().unwrap();
    let (running_tx, running_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "A".into(),
        text: "first".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: running_tx,
        accepted_to: None,
        client_submission: None,
    });
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("running sample should start");
    let running_key = wait_running_key(&mut events, "A").await;
    let (submission, content_path) = prepare_submission(&path, "msg-steer", "STEER_SECRET").await;
    let (accept_tx, mut accept_rx) = oneshot::channel();
    let (steer_tx, steer_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "S".into(),
        text: "STEER_SECRET".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::SteerCurrent {
            expected_target: running_key,
        },
        respond_to: steer_tx,
        accepted_to: Some(accept_tx),
        client_submission: Some(submission),
    });
    wait_queued_steer(&mut events, "S").await;
    release.notify_one();

    let receipt = timeout(Duration::from_secs(5), async {
        tokio::select! {
            biased;
            _ = after_persist.notified() => {
                let receipt_now = accept_rx.try_recv();
                resume.notify_one();
                Err(format!(
                    "steer sampled before receipt: inject persisted while receipt was {receipt_now:?}"
                ))
            }
            receipt = &mut accept_rx => Ok(receipt),
        }
    })
    .await
    .expect("steer receipt timed out")
    .expect("steer was persisted before its receipt");
    let accepted = receipt.expect("receipt channel closed").unwrap();
    assert_eq!(accepted.prompt_id, "S");
    assert_eq!(accepted.message_id, "msg-steer");

    let running_outcome = timeout(Duration::from_secs(5), running_rx)
        .await
        .expect("running turn")
        .unwrap();
    assert!(matches!(
        running_outcome,
        TurnOutcome::Completed { .. } | TurnOutcome::Empty
    ));
    let steer_outcome = timeout(Duration::from_secs(5), steer_rx)
        .await
        .expect("client steer outcome")
        .unwrap();
    assert!(matches!(
        steer_outcome,
        TurnOutcome::Completed { .. } | TurnOutcome::Empty
    ));
    let requests = probe.captured_requests();
    assert!(
        requests
            .iter()
            .any(|request| request_has_text(request, "STEER_SECRET")),
        "client text must be sampled only after the receipt"
    );
    assert!(content_path.exists(), "sidecar dropped before reload");
    let reloaded = reload_after(handle, path).await;
    let items = reloaded.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::User(user)
            if user.content == "STEER_SECRET"
                && !user.interjection
                && user
                    .client_message
                    .as_ref()
                    .is_some_and(|meta| meta.message_id == "msg-steer")
    )));
    assert!(!items.iter().any(|item| matches!(
        item,
        ConversationItem::User(user) if user.content == "STEER_SECRET" && user.client_message.is_none()
    )));
    assert!(
        content_path.exists(),
        "unreferenced sidecar was swept on the next load"
    );
}

fn request_has_text(request: &protocol::ConversationRequest, needle: &str) -> bool {
    request.items.iter().any(|item| match item {
        ConversationItem::User(user) => user.content.contains(needle),
        ConversationItem::SystemReminder(reminder) => reminder.content.contains(needle),
        _ => false,
    })
}

async fn wait_running_key(events: &mut shell::SessionEventReceiver, prompt_id: &str) -> TurnKey {
    loop {
        let event = timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("running key timed out")
            .expect("event channel closed");
        if let SessionEvent::PromptQueueState {
            running_key: Some(key),
            ..
        } = event
        {
            if key.prompt_id == prompt_id {
                return key;
            }
        }
    }
}

async fn wait_queued_steer(events: &mut shell::SessionEventReceiver, prompt_id: &str) {
    loop {
        let event = timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("queued steer timed out")
            .expect("event channel closed");
        if let SessionEvent::PromptQueueState { queued, .. } = event {
            if queued
                .iter()
                .any(|row| row.prompt_id == prompt_id && row.inject)
            {
                return;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_v1_request_surface() {
    check_prompt_requests().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_prompt_surface() {
    check_prompt_requests().await
}

async fn check_prompt_requests() {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use agent::{AgentRole, InteractionMode, PromptMode, RoleCatalog};
    use async_trait::async_trait;
    use protocol::{AuthScheme, ToolCall, WorkspaceIdentity};
    use sampler::{EndpointUpdate, ScriptedProbe};
    use shell::{
        ChildConfigResolver, ChildSessionConfig, PersistedChildConfig, ReloadConfigError,
        RouteSnapshot, SubagentStore, ToolBackends,
    };
    use tools::{
        AgentStatus, BackendError, BackendOperationContext, CommandBackend, CommandHandle,
        CommandSpec, DirectoryEntry, FileBackend, FileIntent, FileOpLock, ForkTurns, PathIdentity,
        TextRevision, TextSnapshot, ToolsConfig, ToolsLoadMode, WriteGuarantee, WritePrecondition,
        WriteReceipt,
    };

    struct TestChildResolver;

    #[async_trait]
    impl ChildConfigResolver for TestChildResolver {
        async fn resolve(
            &self,
            saved: &PersistedChildConfig,
        ) -> Result<ChildSessionConfig, ReloadConfigError> {
            let route = test_route(&saved.route.model_id);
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
                initial_items: None,
                fork_surface: None,
                reload_spec: saved.clone(),
            })
        }
    }

    struct EmptyRemoteFiles;

    #[async_trait]
    impl FileBackend for EmptyRemoteFiles {
        fn authority(&self) -> String {
            "remote-test".into()
        }

        async fn resolve(
            &self,
            path: &Path,
            _intent: FileIntent,
            _op: &BackendOperationContext,
        ) -> Result<PathIdentity, BackendError> {
            let logical = protocol::workspace::normalize_lexically(path);
            Ok(PathIdentity {
                authority: "remote-test".into(),
                namespace: "remote-test".into(),
                logical_path: logical.clone(),
                verified: logical.to_string_lossy().into_owned(),
            })
        }

        async fn read_text(
            &self,
            _path: &PathIdentity,
            _op: &BackendOperationContext,
        ) -> Result<TextSnapshot, BackendError> {
            Ok(TextSnapshot::Missing)
        }

        async fn read_binary(
            &self,
            _path: &PathIdentity,
            _op: &BackendOperationContext,
        ) -> Result<Vec<u8>, BackendError> {
            Err(BackendError::not_found("missing"))
        }

        async fn list_dir(
            &self,
            _path: &PathIdentity,
            _op: &BackendOperationContext,
        ) -> Result<Vec<DirectoryEntry>, BackendError> {
            Ok(Vec::new())
        }

        async fn write_text(
            &self,
            _path: &PathIdentity,
            _text: &str,
            _precondition: WritePrecondition,
            _op: &BackendOperationContext,
        ) -> Result<WriteReceipt, BackendError> {
            Ok(WriteReceipt {
                after_invalid: false,
                operation_id: "noop".into(),
                after: Some(TextSnapshot::Present {
                    text: String::new(),
                    revision: TextRevision { token: "1".into() },
                }),
                guarantee: WriteGuarantee::BestEffort,
            })
        }
    }

    struct UnknownShellCommandBackend;

    #[async_trait]
    impl CommandBackend for UnknownShellCommandBackend {
        async fn spawn(
            &self,
            _spec: CommandSpec,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> tools::BackendResult<Arc<dyn CommandHandle>> {
            Ok(Arc::new(tools::IdleCommandHandle))
        }
    }

    fn test_route(model_id: &str) -> RouteSnapshot {
        RouteSnapshot {
            route_name: "a".to_string(),
            model_id: model_id.to_string(),
            endpoint: EndpointUpdate {
                base_url: "https://inference.example/v1".to_string(),
                api_key: None,
                api_backend: ApiBackend::ChatCompletions,
                auth_scheme: AuthScheme::None,
                headers: Vec::new(),
                header_values: Default::default(),
                command_cwd: None,
                query_params: Vec::new(),
                model: model_id.to_string(),
                context_window: 128_000,
                max_completion_tokens: 1024,
                context_window_overridden: false,
                max_completion_tokens_overridden: false,
                parallel_tool_calls: None,
                parallel_tool_calls_overridden: false,
                model_discovery: false,
                models_url: None,
                models_inherit_request_config: false,
                prompt_cache: Default::default(),
                prompt_cache_overrides: Default::default(),
                include_stream_options: false,
                accepts_images: false,
            },
            parallel_tool_calls: None,
            reasoning: false,
            startup_thinking: None,
            thinking_map: BTreeMap::new(),
        }
    }

    fn test_sampler_config(model_id: &str) -> sampler::SamplerConfig {
        sampler::SamplerConfig {
            base_url: "https://inference.example/v1".into(),
            api_key: None,
            model: model_id.into(),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            context_window: 128_000,
            context_window_overridden: false,
            max_completion_tokens: 1024,
            max_completion_tokens_overridden: false,
            auto_compact_threshold_percent: 85,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            generation: 0,
            provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "a", model_id),
        }
    }

    fn tool_call_response(id: &str, name: &str, arguments: serde_json::Value) -> ScriptedResponse {
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: arguments.to_string(),
                }],
            ),
        }])
    }

    struct SurfaceExtract {
        system: String,
        env: String,
        user_tasks: Vec<String>,
        tools: Vec<String>,
    }

    fn extract_request_surface(req: &protocol::ConversationRequest) -> SurfaceExtract {
        let systems: Vec<String> = req
            .items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::System(s) => Some(s.content.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            systems.len(),
            1,
            "expected exactly 1 system item: {systems:?}"
        );

        let envs: Vec<String> = req
            .items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(u) if item.is_environment_context() => {
                    Some(u.content.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(envs.len(), 1, "expected exactly 1 env user item: {envs:?}");

        let user_tasks: Vec<String> = req
            .items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(u) if !item.is_environment_context() => {
                    Some(u.content.clone())
                }
                _ => None,
            })
            .collect();

        let tools: Vec<String> = req.tools.iter().map(|t| t.name.clone()).collect();
        SurfaceExtract {
            system: systems.into_iter().next().unwrap(),
            env: envs.into_iter().next().unwrap(),
            user_tasks,
            tools,
        }
    }

    fn expand_expected_env(
        template: &str,
        cwd_display: &str,
        os_name: &str,
        shell_path: &str,
        local_date: &str,
    ) -> String {
        template
            .replace("{{CWD}}", cwd_display)
            .replace("{{OS}}", os_name)
            .replace("{{SHELL}}", shell_path)
            .replace("{{LOCAL_DATE}}", local_date)
    }

    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let isolated_home = base.join("isolated_home");
    let isolated_user_dir = isolated_home.join(".tandrio");
    let isolated_config_dir = isolated_home.join(".config").join("tandrio");
    std::fs::create_dir_all(&isolated_user_dir).unwrap();
    std::fs::create_dir_all(&isolated_config_dir).unwrap();

    let os_name = std::env::consts::OS;
    let native_shell = tools::resolve_posix_shell().binary_path();

    struct SurfaceCase {
        name: &'static str,
        extract: SurfaceExtract,
        cwd_display: String,
        local_date: String,
    }
    let mut captured_cases: Vec<SurfaceCase> = Vec::new();

    // Case 1: Root Interactive + Git + AGENTS.md + Subagents + two fork scenarios (none & all)
    {
        let ws = base.join("ws_interactive");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::write(ws.join(".git/HEAD"), "ref: refs/heads/acceptance-v1\n").unwrap();
        std::fs::write(ws.join("AGENTS.md"), "Root acceptance rule.\n").unwrap();

        let mut catalog = RoleCatalog::builtin();
        catalog
            .register(AgentRole {
                name: "full_none".into(),
                description: "Full none role".into(),
                instructions: "Full none role instructions.".into(),
                allowed_tools: Some(vec!["read_file".into(), "grep".into(), "bash".into()]),
                fork_turns: Some(ForkTurns::None),
                prompt_mode: Some(PromptMode::Full),
                can_delegate: false,
                can_background_bash: false,
                ..Default::default()
            })
            .unwrap();
        catalog
            .register(AgentRole {
                name: "full_all".into(),
                description: "Full all role".into(),
                instructions: "Full all role instructions.".into(),
                allowed_tools: Some(vec!["read_file".into(), "grep".into()]),
                fork_turns: Some(ForkTurns::All),
                prompt_mode: Some(PromptMode::Full),
                can_delegate: false,
                can_background_bash: false,
                ..Default::default()
            })
            .unwrap();

        let route = test_route("a-model");
        let sampler_cfg = test_sampler_config("a-model");
        let (root_sampler, root_probe) = scripted_handle(vec![
            tool_call_response(
                "sp-none",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "child_none",
                    "agent_type": "full_none",
                    "fork_turns": "none",
                    "message": "run none child task"
                }),
            ),
            tool_call_response("w-none", "wait_agent", serde_json::json!({})),
            tool_call_response(
                "sp-all",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "child_all",
                    "agent_type": "full_all",
                    "message": "run all child task"
                }),
            ),
            tool_call_response("w-all", "wait_agent", serde_json::json!({})),
            completed("root interactive done"),
        ]);

        let child_probes: Arc<Mutex<Vec<(String, ForkTurns, ScriptedProbe)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let child_probes_cb = Arc::clone(&child_probes);
        let child_batches = Arc::new(Mutex::new(std::collections::VecDeque::from([
            vec![completed("child none done")],
            vec![completed("child all done")],
        ])));
        let child_batches_cb = Arc::clone(&child_batches);

        let wiring = SessionWiring::new(sampler_cfg.provider_scope.clone())
            .with_active_route(route.clone())
            .with_route_catalog(vec![route], protocol::ThinkingLevel::Medium)
            .with_storage(chat::SessionStorageLayout {
                root: base.join("sessions_interactive"),
            })
            .with_skill_roots(
                Some(isolated_user_dir.clone()),
                Some(isolated_home.clone()),
                Some(isolated_config_dir.clone()),
            )
            .with_role_catalog(catalog)
            .with_child_config_resolver(Arc::new(TestChildResolver))
            .with_sampler_override(root_sampler)
            .with_child_sampler_factory(move |cfg| {
                let batch = child_batches_cb.lock().unwrap().pop_front().unwrap();
                let (sampler, probe) = scripted_handle(batch);
                child_probes_cb.lock().unwrap().push((
                    cfg.role.name.clone(),
                    cfg.reload_spec.fork_turns,
                    probe,
                ));
                sampler
            });

        let date_before = chrono::Local::now().date_naive();
        let handle = AgentHost::new_session(
            ws.clone(),
            sampler_cfg,
            Arc::new(AtomicPermission::allow_all()),
            None,
            wiring,
        )
        .await
        .unwrap();
        let date_after = chrono::Local::now().date_naive();
        assert_eq!(
            date_before, date_after,
            "midnight crossed during session spawn; re-run test"
        );
        let local_date = date_before.format("%Y-%m-%d").to_string();

        let root_path = handle.session_path();
        let turn = handle
            .submit_prompt("root task interactive".into())
            .unwrap();
        timeout(Duration::from_secs(5), turn.accepted)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let outcome = timeout(Duration::from_secs(10), turn.completion)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );

        timeout(Duration::from_secs(5), async {
            loop {
                let snaps = handle.agent_snapshots().await.unwrap();
                let children: Vec<_> = snaps
                    .iter()
                    .filter(|s| s.canonical_path != "/root")
                    .collect();
                if children.len() == 2
                    && children.iter().all(|s| s.status == AgentStatus::Completed)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("both forked children should complete");

        let root_reqs = root_probe.captured_requests();
        assert!(!root_reqs.is_empty());
        // Count the rendered prompt and tool schemas together. The same policy
        // belongs only in the system prompt. An 8K session must start without compacting.
        let estimate = sampler::estimate_request_token_budget(&root_reqs[0]);
        let tokens = estimate
            .input_tokens()
            .max(estimate.conservative_input_tokens());
        assert!(
            tokens * 100 < 8192 * u64::from(sampler::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT),
            "initial prompt and tools already trigger auto-compaction at 8K ({tokens} tokens)"
        );
        let root_extract = extract_request_surface(&root_reqs[0]);
        assert_eq!(root_extract.user_tasks, vec!["root task interactive"]);
        let policy = tools::SpawnAgentTool::DELEGATION_POLICY.trim_end();
        assert_eq!(root_extract.system.matches(policy).count(), 1);
        let spawn = root_reqs[0]
            .tools
            .iter()
            .find(|tool| tool.name == "spawn_agent")
            .unwrap();
        assert!(!spawn.description.contains(policy));
        let fork = spawn.parameters["properties"]["fork_turns"]["description"]
            .as_str()
            .unwrap();
        assert!(fork.contains("self-contained task"));
        assert!(fork.contains("needs the conversation history"));
        assert!(!root_extract.system.contains("a-model"));
        assert!(spawn.parameters["properties"].get("model").is_none());
        assert!(!root_extract.system.contains("- Available models:"));

        let (none_reqs, all_reqs) = {
            let captured_children = child_probes.lock().unwrap();
            assert_eq!(captured_children.len(), 2);
            assert_eq!(captured_children[0].0, "full_none");
            assert_eq!(captured_children[0].1, ForkTurns::None);
            assert_eq!(captured_children[1].0, "full_all");
            assert_eq!(captured_children[1].1, ForkTurns::All);
            (
                captured_children[0].2.captured_requests(),
                captured_children[1].2.captured_requests(),
            )
        };

        let none_extract = extract_request_surface(&none_reqs[0]);
        assert!(
            none_extract.user_tasks.is_empty(),
            "fork_turns=none child must have no inherited user task items, only env user item: {:?}",
            none_extract.user_tasks
        );
        assert!(none_reqs[0].items.iter().any(|item| matches!(
            item,
            ConversationItem::AgentMessage(msg) if msg.body == "run none child task"
        )));

        let all_extract = extract_request_surface(&all_reqs[0]);
        assert_eq!(
            all_extract.user_tasks,
            vec!["root task interactive"],
            "fork_turns=all child must inherit parent user task item distinct from env user item"
        );
        assert!(all_reqs[0].items.iter().any(|item| matches!(
            item,
            ConversationItem::SystemReminder(r) if r.content.starts_with("<fork_context")
        )));
        assert!(all_reqs[0].items.iter().any(|item| matches!(
            item,
            ConversationItem::AgentMessage(msg) if msg.body == "run all child task"
        )));

        // fork_turns = all inherits root's exact system prompt, environment context, and ordered tools.
        assert_eq!(
            all_extract.system.as_bytes(),
            root_extract.system.as_bytes()
        );
        assert_eq!(all_extract.env.as_bytes(), root_extract.env.as_bytes());
        assert_eq!(all_extract.tools, root_extract.tools);
        assert!(root_extract
            .system
            .contains("may wake an eligible idle session"));
        assert!(root_extract.system.contains("retain_task_ids"));
        assert!(none_extract
            .system
            .contains("Completion will not wake this session"));
        assert_eq!(all_reqs[0].items.iter().filter(|item| matches!(item, ConversationItem::SystemReminder(r) if r.content.contains("Completion will not wake this session") && r.content.contains("Parent task IDs"))).count(),1);

        // Persisted record for `all` child with `PromptMode::Full` role writes `extend` and omits custom body.
        let store = SubagentStore::open(&root_path).unwrap();
        let snaps = handle.agent_snapshots().await.unwrap();
        let all_snap = snaps
            .iter()
            .find(|s| s.canonical_path == "/root/child_all")
            .unwrap();
        let all_record = store.read_record(&all_snap.session_id).unwrap();
        assert_eq!(all_record.creation_config.definition.prompt_mode, "extend");
        assert_eq!(
            all_record.creation_config.definition.custom_system_prompt,
            None
        );

        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();

        let ws_display = ws.display().to_string();
        captured_cases.push(SurfaceCase {
            name: "root_interactive_git",
            extract: root_extract,
            cwd_display: ws_display.clone(),
            local_date: local_date.clone(),
        });
        captured_cases.push(SurfaceCase {
            name: "child_none_full",
            extract: none_extract,
            cwd_display: ws_display.clone(),
            local_date: local_date.clone(),
        });
        captured_cases.push(SurfaceCase {
            name: "child_all_full",
            extract: all_extract,
            cwd_display: ws_display,
            local_date,
        });
    }

    // Case 2: Root Headless + Catalog deferred tools + agents_md = false + non-Git
    {
        let ws = base.join("ws_headless");
        std::fs::create_dir_all(&ws).unwrap();

        let route = test_route("a-model");
        let sampler_cfg = test_sampler_config("a-model");
        let (sampler, probe) = scripted_handle(vec![completed("headless ok")]);
        let wiring = SessionWiring::new(sampler_cfg.provider_scope.clone())
            .with_active_route(route.clone())
            .with_route_catalog(vec![route], protocol::ThinkingLevel::Medium)
            .with_storage(chat::SessionStorageLayout {
                root: base.join("sessions_headless"),
            })
            .with_skill_roots(
                Some(isolated_user_dir.clone()),
                Some(isolated_home.clone()),
                Some(isolated_config_dir.clone()),
            )
            .with_subagents(false)
            .with_interaction_mode(InteractionMode::Headless)
            .with_background_task_auto_wake(false)
            .with_agents_md(false)
            .with_tools_config(
                ToolsConfig::default()
                    .with_mode(ToolsLoadMode::Catalog)
                    .with_eager(["read_file"]),
            )
            .with_sampler_override(sampler);

        let date_before = chrono::Local::now().date_naive();
        let handle = AgentHost::new_session(
            ws.clone(),
            sampler_cfg,
            Arc::new(AtomicPermission::allow_all()),
            None,
            wiring,
        )
        .await
        .unwrap();
        let date_after = chrono::Local::now().date_naive();
        assert_eq!(date_before, date_after);

        let turn = handle
            .submit_prompt("headless catalog task".into())
            .unwrap();
        let outcome = timeout(Duration::from_secs(5), turn.completion)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();

        let reqs = probe.captured_requests();
        let extract = extract_request_surface(&reqs[0]);
        assert_eq!(extract.user_tasks, vec!["headless catalog task"]);
        for hint in [
            "Completion will not wake this session",
            "tool_search",
            "tool_call",
            "get_task_output",
            "This root cannot hand off its own tasks",
            "including transferred ones",
        ] {
            assert!(extract.system.contains(hint), "{hint}");
        }
        assert!(!extract.system.contains("retain_task_ids"));
        assert!(!extract.system.contains("host authorization"));
        captured_cases.push(SurfaceCase {
            name: "root_headless_catalog",
            extract,
            cwd_display: ws.display().to_string(),
            local_date: date_before.format("%Y-%m-%d").to_string(),
        });
    }

    // Case 3: Root ACP + empty AGENTS.md + non-Git
    {
        let ws = base.join("ws_acp");
        std::fs::create_dir_all(&ws).unwrap();

        let route = test_route("a-model");
        let sampler_cfg = test_sampler_config("a-model");
        let (sampler, probe) = scripted_handle(vec![completed("acp ok")]);
        let wiring = SessionWiring::new(sampler_cfg.provider_scope.clone())
            .with_active_route(route.clone())
            .with_route_catalog(vec![route], protocol::ThinkingLevel::Medium)
            .with_storage(chat::SessionStorageLayout {
                root: base.join("sessions_acp"),
            })
            .with_skill_roots(
                Some(isolated_user_dir.clone()),
                Some(isolated_home.clone()),
                Some(isolated_config_dir.clone()),
            )
            .with_subagents(false)
            .with_interaction_mode(InteractionMode::Acp);
        let startup_wiring = wiring.clone().with_sampler_override(sampler);

        let date_before = chrono::Local::now().date_naive();
        let handle = AgentHost::new_session(
            ws.clone(),
            sampler_cfg.clone(),
            Arc::new(AtomicPermission::allow_all()),
            None,
            startup_wiring,
        )
        .await
        .unwrap();
        let date_after = chrono::Local::now().date_naive();
        assert_eq!(date_before, date_after);

        let turn = handle.submit_prompt("acp task".into()).unwrap();
        let outcome = timeout(Duration::from_secs(5), turn.completion)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
        let session_path = handle.session_path();
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();

        let reqs = probe.captured_requests();
        let extract = extract_request_surface(&reqs[0]);
        assert_eq!(extract.user_tasks, vec!["acp task"]);
        captured_cases.push(SurfaceCase {
            name: "root_acp_empty_agents",
            extract,
            cwd_display: ws.display().to_string(),
            local_date: date_before.format("%Y-%m-%d").to_string(),
        });

        // Resume the same history after the workspace becomes a detached worktree.
        let git_dir = base.join("acp_worktree_gitdir");
        std::fs::create_dir(&git_dir).unwrap();
        std::fs::write(ws.join(".git"), "gitdir: ../acp_worktree_gitdir\n").unwrap();
        std::fs::write(
            git_dir.join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        std::fs::write(ws.join("AGENTS.md"), "Resumed worktree rule.\n").unwrap();
        let (resume_sampler, resume_probe) = scripted_handle(vec![completed("resume ok")]);
        let resumed = AgentHost::new_session(
            ws,
            sampler_cfg,
            Arc::new(AtomicPermission::allow_all()),
            Some(session_path),
            wiring.with_sampler_override(resume_sampler),
        )
        .await
        .unwrap();
        let turn = resumed.submit_prompt("resume acp task".into()).unwrap();
        let outcome = timeout(Duration::from_secs(5), turn.completion)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
        let extract = extract_request_surface(&resume_probe.captured_requests()[0]);
        assert!(extract.system.contains("## Git\n"));
        assert!(extract.system.contains("Resumed worktree rule."));
        assert!(extract.env.contains("<git_branch>detached</git_branch>"));
        assert_eq!(extract.user_tasks, ["acp task", "resume acp task"]);
        resumed.shutdown().await.unwrap();
        resumed.shutdown_history().await.unwrap();
    }

    // Case 4: Root Remote workspace with unknown OS/shell and empty remote discovery
    {
        let remote_root = PathBuf::from("/remote/v1_ws");
        let workspace =
            WorkspaceIdentity::new("remote-test".into(), remote_root.clone(), vec![]).unwrap();
        let backends = ToolBackends {
            files: Arc::new(EmptyRemoteFiles),
            commands: Arc::new(UnknownShellCommandBackend),
            discovery_files: Arc::new(EmptyRemoteFiles),
        };
        let route = test_route("a-model");
        let sampler_cfg = test_sampler_config("a-model");
        let (sampler, probe) = scripted_handle(vec![completed("remote ok")]);
        let wiring = SessionWiring::new(sampler_cfg.provider_scope.clone())
            .with_active_route(route.clone())
            .with_route_catalog(vec![route], protocol::ThinkingLevel::Medium)
            .with_storage(chat::SessionStorageLayout {
                root: base.join("sessions_remote"),
            })
            .with_skill_roots(
                Some(isolated_user_dir),
                Some(isolated_home),
                Some(isolated_config_dir),
            )
            .with_file_op_lock(FileOpLock::new())
            .with_backends(workspace.clone(), backends)
            .with_subagents(false)
            .with_sampler_override(sampler);

        let date_before = chrono::Local::now().date_naive();
        let handle = AgentHost::new_session_in_workspace(
            workspace,
            sampler_cfg,
            Arc::new(AtomicPermission::allow_all()),
            None,
            None,
            wiring,
        )
        .await
        .unwrap();
        let date_after = chrono::Local::now().date_naive();
        assert_eq!(date_before, date_after);

        let turn = handle.submit_prompt("remote task".into()).unwrap();
        let outcome = timeout(Duration::from_secs(5), turn.completion)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(outcome, TurnOutcome::Completed { .. }));
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();

        let reqs = probe.captured_requests();
        let extract = extract_request_surface(&reqs[0]);
        assert_eq!(extract.user_tasks, vec!["remote task"]);
        captured_cases.push(SurfaceCase {
            name: "root_remote",
            extract,
            cwd_display: "/remote/v1_ws".to_string(),
            local_date: date_before.format("%Y-%m-%d").to_string(),
        });
    }

    let fixture_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("prompt_v1");

    for case in &captured_cases {
        let expected_system =
            std::fs::read_to_string(fixture_dir.join(format!("{}.system.txt", case.name)))
                .unwrap_or_else(|err| panic!("missing system fixture {}: {err}", case.name));
        let raw_env = std::fs::read_to_string(fixture_dir.join(format!("{}.env.txt", case.name)))
            .unwrap_or_else(|err| panic!("missing env fixture {}: {err}", case.name));
        let expected_env = expand_expected_env(
            &raw_env,
            &case.cwd_display,
            os_name,
            native_shell,
            &case.local_date,
        );
        let raw_tools =
            std::fs::read_to_string(fixture_dir.join(format!("{}.tools.txt", case.name)))
                .unwrap_or_else(|err| panic!("missing tools fixture {}: {err}", case.name));
        let expected_tools: Vec<String> = if raw_tools.is_empty() {
            Vec::new()
        } else {
            raw_tools.lines().map(ToString::to_string).collect()
        };

        assert_eq!(
            case.extract.system.as_bytes(),
            expected_system.as_bytes(),
            "system prompt mismatch for {}",
            case.name
        );
        assert_eq!(
            case.extract.env.as_bytes(),
            expected_env.as_bytes(),
            "environment_context mismatch for {}",
            case.name
        );
        assert_eq!(
            case.extract.tools, expected_tools,
            "ordered tools mismatch for {}",
            case.name
        );
    }
}
