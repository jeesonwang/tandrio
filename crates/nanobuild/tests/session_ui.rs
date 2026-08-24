use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use nanobuild::{
    handle_clear, handle_exit, parse_input, resolve_resume_path, resolve_slash_resume,
    run_session_loop, run_session_ui_with_input, split_continuation, InputEvent, InputPolicy,
    InteractivePermission, ParsedInput, PromptQueueView, SlashCommand,
};
use nanobuild_agent::AgentDefinition;
use nanobuild_chat::ChatStateHandle;
use nanobuild_sampler::derive_provider_scope;
use nanobuild_sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use nanobuild_shell::{
    session_event_channel, AgentHost, HostError, RewindReport, SamplerConfig, SessionCommand,
    SessionEvent, SessionHandle, SessionWiring, TurnOutcome,
};
use nanobuild_tools::{AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle};
use nanobuild_types::{ApiBackend, AuthScheme, ConversationResponse, ProviderScope, ToolCall};

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "grok-4",
    ))
}
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::time::{sleep, timeout};

fn test_sampler_config() -> SamplerConfig {
    SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("k".into()),
        model: "grok-4".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: Vec::new(),
        query_params: Vec::new(),
        context_window: 256_000,
        context_window_overridden: true,
        max_completion_tokens: 8_192,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        include_stream_options: true,
        provider_scope: derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "grok-4",
            "https://example.invalid/v1",
        )
        .unwrap(),
    }
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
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

fn dummy_handle() -> SessionHandle {
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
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

fn spawn_latched_handle(open: oneshot::Receiver<()>) -> SessionHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    tokio::spawn(async move {
        let mut gate = Some(open);
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Cancel { respond_to } => {
                    if let Some(rx) = gate.take() {
                        let _ = rx.await;
                    }
                    let _ = respond_to.send(());
                }
                SessionCommand::Shutdown => break,
                SessionCommand::Compact { respond_to } => {
                    let _ = respond_to.send(Ok(false));
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::default());
                }
                SessionCommand::Prompt { respond_to, .. } => {
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
            }
        }
        drop(event_tx);
    });
    SessionHandle::from_parts(
        cmd_tx,
        event_rx,
        "latched".into(),
        PathBuf::from("/tmp"),
        PathBuf::from("/tmp/latched.jsonl"),
        Arc::new(AtomicPermission::deny_by_default()),
    )
}

async fn spawn_scripted(
    scripts: Vec<ScriptedResponse>,
    permission: Arc<dyn PermissionHandle>,
) -> (SessionHandle, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        AgentDefinition::builtin(),
        sampler,
        chat,
        permission,
        test_wiring(),
    );
    std::mem::forget(dir);
    (handle, cwd)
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
        parse_input("/always-approve"),
        ParsedInput::Slash(SlashCommand::AlwaysApprove)
    ));
    assert!(matches!(
        parse_input("/accept-edits"),
        ParsedInput::Slash(SlashCommand::AcceptEdits)
    ));
    assert!(matches!(
        parse_input("/clear"),
        ParsedInput::Slash(SlashCommand::Clear)
    ));
    assert!(matches!(
        parse_input("/compact"),
        ParsedInput::Slash(SlashCommand::Compact)
    ));
    assert!(matches!(
        parse_input("/rewind"),
        ParsedInput::Slash(SlashCommand::Rewind { target: None })
    ));
    assert!(matches!(
        parse_input("/rewind 3"),
        ParsedInput::Slash(SlashCommand::Rewind { target: Some(ref s) }) if s == "3"
    ));
    assert!(matches!(
        parse_input("/resume"),
        ParsedInput::Slash(SlashCommand::Resume { id: None })
    ));
    assert!(matches!(
        parse_input("/resume abc"),
        ParsedInput::Slash(SlashCommand::Resume { id: Some(ref s) }) if s == "abc"
    ));
    assert!(matches!(
        parse_input("/yes"),
        ParsedInput::Slash(SlashCommand::Unknown(_))
    ));
    assert!(matches!(
        parse_input(" /always-approve"),
        ParsedInput::Prompt(_)
    )); // 前导空格不当命令
    assert!(matches!(parse_input("hello"), ParsedInput::Prompt(s) if s == "hello"));
}

#[test]
fn mid_turn_can_submit() {
    assert!(InputPolicy { turn_running: true }.can_submit());
    assert!(InputPolicy {
        turn_running: false
    }
    .can_submit());
}

#[test]
fn authoritative_queue_state_recovers_after_ctrl_c() {
    let mut queue = PromptQueueView::default();
    queue.apply(&SessionEvent::PromptQueueState {
        running_prompt_id: Some("A".into()),
        queued_count: 2,
    });
    assert!(queue.busy());
    assert!(InputPolicy { turn_running: true }.can_submit());

    queue.apply(&SessionEvent::PromptQueued {
        prompt_id: "C".into(),
        preview: "ignored".into(),
    });
    queue.apply(&SessionEvent::TurnEnded {
        prompt_id: "B".into(),
        outcome: TurnOutcome::Cancelled,
    });
    assert_eq!(queue.queued_count, 2);
    assert_eq!(queue.running_prompt_id.as_deref(), Some("A"));

    queue.apply(&SessionEvent::PromptQueueState {
        running_prompt_id: Some("A".into()),
        queued_count: 0,
    });
    assert!(queue.busy());

    queue.apply(&SessionEvent::PromptQueueState {
        running_prompt_id: None,
        queued_count: 0,
    });
    assert!(!queue.busy());
    assert!(InputPolicy {
        turn_running: false
    }
    .can_submit());
}

#[test]
fn backslash_continues_line() {
    assert_eq!(split_continuation("hello\\"), Some("hello".into()));
    assert_eq!(split_continuation("hello"), None);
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
    let _ = ask.reply.send(PermissionDecision::Cancelled);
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
    let (handle, cwd) = spawn_scripted(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "write_file",
                    r#"{"path":"created.txt","content":"secret"}"#,
                )],
            ),
            completed_text("done"),
        ],
        wrapped,
    )
    .await;
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = mpsc::unbounded_channel();

    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        Some("write it".into()),
        AgentDefinition::builtin(),
        test_sampler_config(),
        test_wiring(),
    ));

    timeout(Duration::from_secs(2), hit.notified())
        .await
        .expect("permission request should start");
    input_tx.send(InputEvent::Line("n".into())).unwrap();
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
    let (handle, cwd) = spawn_scripted(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "write_file",
                    r#"{"path":"created.txt","content":"secret"}"#,
                )],
            ),
            completed_text("done"),
        ],
        wrapped,
    )
    .await;
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = mpsc::unbounded_channel();

    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission.clone(),
        asks_rx,
        input_rx,
        Some("write it".into()),
        AgentDefinition::builtin(),
        test_sampler_config(),
        test_wiring(),
    ));

    timeout(Duration::from_secs(2), hit.notified())
        .await
        .expect("permission request should start");
    input_tx.send(InputEvent::Line("a".into())).unwrap();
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
async fn slash_clear_during_turn_does_not_block_second_ctrl_c() {
    let (_open_tx, open_rx) = oneshot::channel::<()>();
    let handle = spawn_latched_handle(open_rx);
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = mpsc::unbounded_channel();

    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        Some("hi".into()),
        AgentDefinition::builtin(),
        test_sampler_config(),
        test_wiring(),
    ));

    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::Line("/clear".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::CtrlC).unwrap();

    let code = timeout(Duration::from_secs(2), ui)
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
    let (input_tx, input_rx) = mpsc::unbounded_channel();

    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        Some("hi".into()),
        AgentDefinition::builtin(),
        test_sampler_config(),
        test_wiring(),
    ));

    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    sleep(Duration::from_millis(50)).await;
    input_tx.send(InputEvent::CtrlC).unwrap();

    let code = timeout(Duration::from_secs(2), ui)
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
    let (handle, _) = spawn_scripted(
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
        prompt_id: "after-clear-fail".into(),
        text: "hello".into(),
        respond_to: tx,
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
    let (_input_tx, input_rx) = mpsc::unbounded_channel();
    let code = timeout(
        Duration::from_secs(2),
        run_session_loop(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            AgentDefinition::builtin(),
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
    let (handle, _) = spawn_scripted(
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
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        Some("think".into()),
        AgentDefinition::builtin(),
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
    let (_id, path) = nanobuild_chat::create_session_file(dir.path()).unwrap();
    drop(
        ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap(),
    );
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    input_tx.send(InputEvent::Line("/help".into())).unwrap();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(
        Duration::from_secs(5),
        run_session_ui_with_input(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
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
async fn injected_permission_receives_slash_always_approve() {
    let dir = tempfile::tempdir().unwrap();
    let (_id, path) = nanobuild_chat::create_session_file(dir.path()).unwrap();
    drop(
        ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap(),
    );
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    input_tx
        .send(InputEvent::Line("/always-approve".into()))
        .unwrap();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(
        Duration::from_secs(5),
        run_session_ui_with_input(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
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
    assert!(permission.bypass());
}

#[tokio::test]
async fn injected_permission_receives_slash_accept_edits() {
    let dir = tempfile::tempdir().unwrap();
    let (_id, path) = nanobuild_chat::create_session_file(dir.path()).unwrap();
    drop(
        ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap(),
    );
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    input_tx
        .send(InputEvent::Line("/accept-edits".into()))
        .unwrap();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(
        Duration::from_secs(5),
        run_session_ui_with_input(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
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
    assert!(permission.accept_edits());
}

#[tokio::test]
async fn session_ui_new_session_receives_resume_path() {
    let dir = tempfile::tempdir().unwrap();
    let (id, path) = nanobuild_chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(path.clone(), "old-sys".into())
        .await
        .unwrap();
    chat.push_user_message("remember me".into()).await.unwrap();
    drop(chat);

    let h = AgentHost::new_session(
        dir.path().to_path_buf(),
        AgentDefinition::builtin(),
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

#[test]
fn resolve_slash_resume_exact_prefix_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let a_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let b_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaab";
    let c_id = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let a = dir.path().join(format!("{a_id}.jsonl"));
    let b = dir.path().join(format!("{b_id}.jsonl"));
    let c = dir.path().join(format!("{c_id}.jsonl"));
    std::fs::write(&a, "").unwrap();
    std::fs::write(&b, "").unwrap();
    std::fs::write(&c, "").unwrap();

    assert_eq!(resolve_slash_resume(&a, c_id).unwrap(), c);
    assert_eq!(
        resolve_slash_resume(&a, &format!("{c_id}.jsonl")).unwrap(),
        c
    );
    assert_eq!(resolve_slash_resume(&a, "bbbb").unwrap(), c);
    assert_eq!(resolve_slash_resume(&a, a_id).unwrap(), a);
    let err = resolve_slash_resume(&a, "aaaaaaaa").unwrap_err();
    assert!(err.contains("ambiguous"), "{err}");
    let err = resolve_slash_resume(&a, "zzz").unwrap_err();
    assert!(err.contains("no session"), "{err}");
}

#[tokio::test]
async fn slash_resume_loads_named_session() {
    let dir = tempfile::tempdir().unwrap();
    let (id_a, path_a) = nanobuild_chat::create_session_file(dir.path()).unwrap();
    let (id_b, path_b) = nanobuild_chat::create_session_file(dir.path()).unwrap();
    let chat_a = ChatStateHandle::spawn(path_a.clone(), "old-sys".into())
        .await
        .unwrap();
    chat_a.push_user_message("from A".into()).await.unwrap();
    drop(chat_a);
    let chat_b = ChatStateHandle::spawn(path_b.clone(), "old-sys".into())
        .await
        .unwrap();
    chat_b.push_user_message("from B".into()).await.unwrap();
    drop(chat_b);

    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    input_tx
        .send(InputEvent::Line(format!("/resume {id_b}")))
        .unwrap();
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let code = timeout(
        Duration::from_secs(5),
        run_session_ui_with_input(
            dir.path().to_path_buf(),
            AgentDefinition::builtin(),
            test_sampler_config(),
            permission,
            asks_rx,
            Some(path_a.clone()),
            None,
            Some(input_rx),
            test_wiring(),
        ),
    )
    .await
    .expect("ui should finish");
    assert_eq!(code, 0);

    let jsonl_a = std::fs::read_to_string(&path_a).unwrap();
    let jsonl_b = std::fs::read_to_string(&path_b).unwrap();
    assert!(jsonl_a.contains("from A"));
    assert!(jsonl_b.contains("from B"));
    assert!(!jsonl_b.lines().next().unwrap().contains("old-sys"));
    assert_ne!(id_a, id_b);
}

struct CompactLatch {
    compact_started: Arc<Notify>,
    compact_count: Arc<AtomicUsize>,
    prompt_count: Arc<AtomicUsize>,
    cancel_count: Arc<AtomicUsize>,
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
    let latch = CompactLatch {
        compact_started: compact_started.clone(),
        compact_count: compact_count.clone(),
        prompt_count: prompt_count.clone(),
        cancel_count: cancel_count.clone(),
    };
    tokio::spawn(async move {
        let mut gate = Some(cancel_open);
        let mut compact_respond = None;
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Compact { respond_to } => {
                    compact_count.fetch_add(1, Ordering::SeqCst);
                    compact_started.notify_waiters();
                    compact_respond = Some(respond_to);
                }
                SessionCommand::Rewind { respond_to, .. } => {
                    let _ = respond_to.send(RewindReport::error("compact is already running"));
                }
                SessionCommand::Cancel { respond_to } => {
                    cancel_count.fetch_add(1, Ordering::SeqCst);
                    if let Some(rx) = gate.take() {
                        let _ = rx.await;
                    }
                    drop(compact_respond.take());
                    let _ = respond_to.send(());
                }
                SessionCommand::Prompt { respond_to, .. } => {
                    prompt_count.fetch_add(1, Ordering::SeqCst);
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::Shutdown => break,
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
) -> (
    tokio::task::JoinHandle<i32>,
    mpsc::UnboundedSender<InputEvent>,
    CompactLatch,
) {
    let (handle, latch) = spawn_latched_compact_handle(cancel_open);
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        None,
        AgentDefinition::builtin(),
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

    input_tx.send(InputEvent::CtrlC).unwrap();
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
}

fn spawn_latched_rewind_handle(cancel_open: oneshot::Receiver<()>) -> (SessionHandle, RewindLatch) {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = session_event_channel();
    let rewind_started = Arc::new(Notify::new());
    let rewind_count = Arc::new(AtomicUsize::new(0));
    let prompt_count = Arc::new(AtomicUsize::new(0));
    let latch = RewindLatch {
        rewind_started: rewind_started.clone(),
        rewind_count: rewind_count.clone(),
        prompt_count: prompt_count.clone(),
    };
    tokio::spawn(async move {
        let mut gate = Some(cancel_open);
        let mut rewind_respond = None;
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::Rewind { respond_to, .. } => {
                    rewind_count.fetch_add(1, Ordering::SeqCst);
                    rewind_started.notify_waiters();
                    rewind_respond = Some(respond_to);
                }
                SessionCommand::Cancel { respond_to } => {
                    if let Some(rx) = gate.take() {
                        let _ = rx.await;
                    }
                    drop(rewind_respond.take());
                    let _ = respond_to.send(());
                }
                SessionCommand::Prompt { respond_to, .. } => {
                    prompt_count.fetch_add(1, Ordering::SeqCst);
                    let _ = respond_to.send(TurnOutcome::Completed {
                        final_text: "ok".into(),
                    });
                }
                SessionCommand::Compact { respond_to } => {
                    let _ = respond_to.send(Err("rewind is already running".into()));
                }
                SessionCommand::GetItems { respond_to } => {
                    let _ = respond_to.send(Ok(Vec::new()));
                }
                SessionCommand::Shutdown => break,
            }
        }
        drop(event_tx);
    });
    (
        SessionHandle::from_parts(
            cmd_tx,
            event_rx,
            "rewind-latch".into(),
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp/rewind-latch.jsonl"),
            Arc::new(AtomicPermission::deny_by_default()),
        ),
        latch,
    )
}

async fn start_rewind_ui(
    cancel_open: oneshot::Receiver<()>,
) -> (
    tokio::task::JoinHandle<i32>,
    mpsc::UnboundedSender<InputEvent>,
    RewindLatch,
) {
    let (handle, latch) = spawn_latched_rewind_handle(cancel_open);
    let events = handle.subscribe().unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let ui = tokio::spawn(run_session_loop(
        handle,
        events,
        permission,
        asks_rx,
        input_rx,
        None,
        AgentDefinition::builtin(),
        test_sampler_config(),
        test_wiring(),
    ));
    (ui, input_tx, latch)
}

async fn confirm_rewind(input_tx: &mpsc::UnboundedSender<InputEvent>, latch: &RewindLatch) {
    input_tx.send(InputEvent::Line("/rewind".into())).unwrap();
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
    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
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
    let _ = open_tx.send(());
    let code = timeout(Duration::from_secs(2), ui)
        .await
        .expect("ui should finish after /exit")
        .expect("ui task");
    assert_eq!(code, 0);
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
