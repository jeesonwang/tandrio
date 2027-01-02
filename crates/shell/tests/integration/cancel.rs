use crate::temp_session::TempSession;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;

use chat::ChatStateHandle;
use protocol::{ApiBackend, ConversationItem, ConversationResponse, ProviderScope, ToolCall};
use sampler::{scripted_handle, SamplerHandle, SamplingEvent, ScriptedResponse};
use shell::{AgentHost, FollowUpRoute, SessionCommand, SessionEvent, SessionWiring, TurnOutcome};
use tools::{AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle};

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
    ))
}

struct ScriptedPermission {
    bypass: AtomicBool,
    accept_edits: AtomicBool,
    grants: Mutex<Vec<PermissionGrant>>,
    decisions: Mutex<VecDeque<PermissionDecision>>,
    seen: Mutex<Vec<(String, String)>>,
}

impl ScriptedPermission {
    pub fn pending() -> Arc<Self> {
        Arc::new(Self {
            bypass: AtomicBool::new(false),
            accept_edits: AtomicBool::new(false),
            grants: Mutex::new(Vec::new()),
            decisions: Mutex::new(VecDeque::new()),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn new(decisions: impl IntoIterator<Item = PermissionDecision>) -> Arc<Self> {
        Arc::new(Self {
            bypass: AtomicBool::new(false),
            accept_edits: AtomicBool::new(false),
            grants: Mutex::new(Vec::new()),
            decisions: Mutex::new(decisions.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl PermissionHandle for ScriptedPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.seen
            .lock()
            .unwrap()
            .push((name.into(), summary.into()));
        if let Some(d) = self.decisions.lock().unwrap().pop_front() {
            return d;
        }
        // 空队列：挂起直到 turn 的 select! 因 cancel 把它 drop 掉
        std::future::pending::<()>().await;
        PermissionDecision::Cancelled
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
        self.grants.lock().unwrap().push(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants
            .lock()
            .unwrap()
            .iter()
            .any(|stored| stored == grant)
    }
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

fn jsonl_has_user(raw: &str) -> bool {
    raw.lines().any(|line| {
        matches!(
            serde_json::from_str::<ConversationItem>(line),
            Ok(ConversationItem::User(_))
        )
    })
}

fn jsonl_has_cancelled_tool_result(raw: &str) -> bool {
    raw.lines().any(|line| {
        matches!(
            serde_json::from_str::<ConversationItem>(line),
            Ok(ConversationItem::ToolResult(t))
                if t.content.contains("cancelled") || t.content.contains("interrupt")
        )
    })
}

struct Spawned {
    handle: TempSession,
    chat: ChatStateHandle,
    cwd: PathBuf,
}

async fn spawn_session_with_chat(
    sampler: SamplerHandle,
    permission: Arc<dyn PermissionHandle>,
    chat: ChatStateHandle,
    dir: tempfile::TempDir,
) -> Spawned {
    let cwd = dir.path().to_path_buf();
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat.clone(),
        permission,
        test_wiring(),
    );
    Spawned {
        handle: TempSession::new(handle, dir),
        chat,
        cwd,
    }
}

async fn spawn_session_with(
    sampler: SamplerHandle,
    permission: Arc<dyn PermissionHandle>,
) -> Spawned {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    spawn_session_with_chat(sampler, permission, chat, dir).await
}

async fn spawn_session_with_sampler(sampler: SamplerHandle) -> TempSession {
    spawn_session_with(sampler, Arc::new(AtomicPermission::deny_by_default()))
        .await
        .handle
}

async fn spawn_session_with_sampler_and_chat(
    sampler: SamplerHandle,
) -> (TempSession, ChatStateHandle) {
    let spawned = spawn_session_with(sampler, Arc::new(AtomicPermission::deny_by_default())).await;
    (spawned.handle, spawned.chat)
}

#[tokio::test]
async fn cancel_during_http() {
    let (sampler, probe) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
    let spawned = spawn_session_with(sampler, Arc::new(AtomicPermission::deny_by_default())).await;
    let _ev = spawned.handle.subscribe().unwrap();
    let (ptx, prx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "http-1".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: ptx,
        image_spans: Vec::new(),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (ctx, crx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ctx,
    });
    assert_eq!(
        timeout(Duration::from_secs(2), prx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), crx).await.unwrap().unwrap();
    let raw = std::fs::read_to_string(spawned.chat.path()).unwrap();
    assert!(
        jsonl_has_user(&raw),
        "User must be flushed before cancel ack"
    );
    assert_eq!(probe.active_requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancel_immediately_after_prompt_cannot_miss_sampler_submit() {
    for i in 0..20 {
        let (sampler, probe) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
        let h = spawn_session_with_sampler(sampler).await;
        let _ev = h.subscribe().unwrap();
        let (ptx, prx) = oneshot::channel();
        h.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: format!("race-{i}"),
            text: "hi".into(),
            route: FollowUpRoute::Queue,
            respond_to: ptx,
            image_spans: Vec::new(),
        });
        let (ctx, crx) = oneshot::channel();
        h.send(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: false,
            respond_to: ctx,
        });
        let outcome = timeout(Duration::from_secs(2), prx).await.unwrap().unwrap();
        assert!(
            matches!(outcome, TurnOutcome::Cancelled | TurnOutcome::Error { .. }),
            "iter {i}: {outcome:?}"
        );
        timeout(Duration::from_secs(2), crx).await.unwrap().unwrap();
        assert_eq!(probe.active_requests.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn cancel_during_retry_backoff_completes_promptly() {
    let (sampler, probe) = scripted_handle(vec![ScriptedResponse::RetryThenHang {
        reason: "429".into(),
    }]);
    let (h, chat) = spawn_session_with_sampler_and_chat(sampler).await;
    let _ev = h.subscribe().unwrap();
    let (ptx, prx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "retry-1".into(),
        text: "hi".into(),
        route: FollowUpRoute::Queue,
        respond_to: ptx,
        image_spans: Vec::new(),
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let started = Instant::now();
    let (ctx, crx) = oneshot::channel();
    h.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ctx,
    });
    assert!(matches!(
        timeout(Duration::from_secs(2), prx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    ));
    timeout(Duration::from_secs(2), crx).await.unwrap().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(probe.active_requests.load(Ordering::SeqCst), 0);
    let _ = chat;
}

#[tokio::test]
async fn cancel_during_permission() {
    let perm = ScriptedPermission::pending();
    let (sampler, _probe) = scripted_handle(vec![completed_with_calls(
        "",
        vec![tool_call(
            "c1",
            "write_file",
            r#"{"file_path":"tmp/x","content":"secret"}"#,
        )],
    )]);
    let spawned = spawn_session_with(sampler, perm.clone()).await;
    let _ev = spawned.handle.subscribe().unwrap();
    let (ptx, prx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "perm-1".into(),
        text: "write".into(),
        route: FollowUpRoute::Queue,
        respond_to: ptx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), async {
        loop {
            if !perm.seen.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("permission request not seen");

    let (ctx, crx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ctx,
    });
    assert_eq!(
        timeout(Duration::from_secs(2), prx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), crx).await.unwrap().unwrap();
    let raw = std::fs::read_to_string(spawned.chat.path()).unwrap();
    assert!(
        jsonl_has_cancelled_tool_result(&raw),
        "cancelled ToolResult must be on disk before cancel ack: {raw}"
    );
    assert!(!spawned.cwd.join("tmp/x").exists());
}

#[tokio::test]
async fn cancel_during_bash() {
    let (sampler, _probe) = scripted_handle(vec![completed_with_calls(
        "",
        vec![tool_call("c1", "bash", r#"{"command":"sleep 30"}"#)],
    )]);
    let spawned = spawn_session_with(sampler, Arc::new(AtomicPermission::allow_all())).await;
    let mut ev = spawned.handle.subscribe().unwrap();
    let (ptx, prx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "bash-1".into(),
        text: "sleep".into(),
        route: FollowUpRoute::Queue,
        respond_to: ptx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), async {
        loop {
            match ev.recv().await {
                Some(SessionEvent::ToolStarted { name, .. }) if name == "bash" => break,
                Some(_) => {}
                None => panic!("event channel closed before ToolStarted"),
            }
        }
    })
    .await
    .expect("ToolStarted");

    let (ctx, crx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ctx,
    });
    assert_eq!(
        timeout(Duration::from_secs(2), prx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), crx).await.unwrap().unwrap();
    let raw = std::fs::read_to_string(spawned.chat.path()).unwrap();
    assert!(
        jsonl_has_cancelled_tool_result(&raw),
        "bash cancel result must be on disk before cancel ack: {raw}"
    );
}

#[tokio::test]
async fn remaining_calls_get_cancelled_results() {
    let perm = ScriptedPermission::new([PermissionDecision::Cancelled]);
    let (sampler, _probe) = scripted_handle(vec![completed_with_calls(
        "",
        vec![
            tool_call("c1", "write_file", r#"{"file_path":"a.txt","content":"1"}"#),
            tool_call("c2", "write_file", r#"{"file_path":"b.txt","content":"2"}"#),
        ],
    )]);
    let spawned = spawn_session_with(sampler, perm).await;
    let _ev = spawned.handle.subscribe().unwrap();
    let (ptx, prx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "remain-1".into(),
        text: "write two".into(),
        route: FollowUpRoute::Queue,
        respond_to: ptx,
        image_spans: Vec::new(),
    });
    assert_eq!(
        timeout(Duration::from_secs(2), prx).await.unwrap().unwrap(),
        TurnOutcome::Cancelled
    );
    let items = spawned.chat.items().await.unwrap();
    let results: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(t)
                if t.content.contains("cancelled") || t.content.contains("interrupt") =>
            {
                Some(t)
            }
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2, "{items:?}");
}

#[tokio::test]
async fn cancel_persist_failure_is_error_not_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cancel-persist.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let perm = ScriptedPermission::pending();
    let (sampler, _probe) = scripted_handle(vec![completed_with_calls(
        "",
        vec![tool_call(
            "c1",
            "write_file",
            r#"{"file_path":"tmp/x","content":"secret"}"#,
        )],
    )]);
    let spawned = spawn_session_with_chat(sampler, perm.clone(), chat, dir).await;
    let mut ev = spawned.handle.subscribe().unwrap();
    let (ptx, prx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "persist-fail-1".into(),
        text: "write".into(),
        route: FollowUpRoute::Queue,
        respond_to: ptx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), async {
        loop {
            if !perm.seen.lock().unwrap().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("permission request not seen");

    // The assistant call is committed; fail the cancelled tool result append.
    chat::persist_fault::fail_short_append_for(path);
    let (ctx, crx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: ctx,
    });

    let outcome = timeout(Duration::from_secs(2), prx).await.unwrap().unwrap();
    match outcome {
        TurnOutcome::Error { message } => {
            assert!(
                message.contains("failed to persist cancellation"),
                "unexpected message: {message}"
            );
        }
        other => panic!("expected Error, got {other:?}"),
    }
    timeout(Duration::from_secs(2), crx).await.unwrap().unwrap();

    let mut saw_error_event = false;
    while let Ok(event) = ev.try_recv() {
        if let SessionEvent::Error { message } = event {
            if message.contains("failed to persist cancellation") {
                saw_error_event = true;
                break;
            }
        }
    }
    assert!(
        saw_error_event,
        "SessionEvent::Error with persist cancellation message required"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn idle_shutdown_kills_and_reaps_background_tasks() {
    let args = serde_json::json!({
        "command": "printf '%s\\n' \"$$\" > bg.pid; sleep 30",
        "block_until_ms": 0
    })
    .to_string();
    let (answer, events) = oneshot::channel();
    let started = Arc::new(Notify::new());
    let (sampler, _probe) = scripted_handle(vec![
        completed_with_calls("", vec![tool_call("c1", "bash", &args)]),
        ScriptedResponse::DeferredEvents {
            started: started.clone(),
            events,
        },
    ]);
    let spawned = spawn_session_with(sampler, Arc::new(AtomicPermission::allow_all())).await;
    let mut ev = spawned.handle.subscribe().unwrap();
    let pid_path = spawned.cwd.join("bg.pid");
    let (ptx, prx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "idle-bg".into(),
        text: "bg".into(),
        route: FollowUpRoute::Queue,
        respond_to: ptx,
        image_spans: Vec::new(),
    });

    timeout(Duration::from_secs(2), async {
        loop {
            if pid_path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pid file");

    timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    let tasks = spawned.handle.tasks().unwrap();
    let id = tasks.running_snapshots()[0].id.clone();
    let reply = serde_json::json!({"answer":"done","retain_task_ids":[id]}).to_string();
    answer
        .send(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(reply, vec![]),
        }])
        .unwrap();
    let outcome = timeout(Duration::from_secs(2), prx)
        .await
        .expect("turn should finish after background bash returns")
        .unwrap();

    assert!(matches!(outcome,TurnOutcome::Completed{final_text} if final_text=="done"));
    assert!(tasks.is_retained(&id));
    let pid: i32 = std::fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(
        unsafe { libc::kill(pid, 0) },
        0,
        "background pid should be alive before shutdown"
    );

    spawned.handle.send(SessionCommand::Shutdown);
    timeout(Duration::from_secs(2), async {
        while ev.recv().await.is_some() {}
    })
    .await
    .expect("actor join");

    assert_eq!(
        tasks.record_snapshot(&id).unwrap().confirmed_termination(),
        Some(&tools::TerminationReason::SessionClosed)
    );
    let rc = unsafe { libc::kill(pid, 0) };
    assert_eq!(rc, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[tokio::test]
async fn cancel_drops_queued_prompt() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("one", vec![]),
        }],
    }]);
    let spawned = spawn_session_with(sampler, Arc::new(AtomicPermission::deny_by_default())).await;
    let mut ev = spawned.handle.subscribe().unwrap();

    let (a_tx, a_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "A".into(),
        text: "first".into(),
        route: FollowUpRoute::Queue,
        respond_to: a_tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("A sample should start");

    let (b_tx, b_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "B".into(),
        text: "second".into(),
        route: FollowUpRoute::Queue,
        respond_to: b_tx,
        image_spans: Vec::new(),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (c_tx, c_rx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: c_tx,
    });

    assert_eq!(
        timeout(Duration::from_secs(2), b_rx)
            .await
            .expect("B oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    timeout(Duration::from_secs(2), c_rx)
        .await
        .expect("cancel ack timed out")
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), a_rx)
            .await
            .expect("A oneshot timed out")
            .unwrap(),
        TurnOutcome::Cancelled
    );
    let _ = release;

    let mut states = Vec::new();
    let mut saw_turn_ended_b = false;
    let mut saw_completed_before_start = false;
    while let Ok(Some(event)) = timeout(Duration::from_millis(300), ev.recv()).await {
        saw_completed_before_start |=
            format!("{event:?}").starts_with("PromptCompletedBeforeStart { prompt_id: \"B\"");
        match event {
            SessionEvent::PromptQueueState {
                running_prompt_id,
                queued,
                ..
            } => states.push((running_prompt_id, queued.len())),
            SessionEvent::TurnEnded { prompt_id, .. } if prompt_id == "B" => {
                saw_turn_ended_b = true;
            }
            _ => {}
        }
    }
    assert!(
        states
            .iter()
            .any(|(running, queued)| running.as_deref() == Some("A") && *queued == 0),
        "expected running=A queued=0 after cancel-clear: {states:?}"
    );
    assert_eq!(
        states.last(),
        Some(&(None, 0)),
        "expected final running=None queued=0: {states:?}"
    );
    assert!(
        saw_completed_before_start,
        "accepted queued B needs a neutral completion notification"
    );
    assert!(
        !saw_turn_ended_b,
        "dropped queued B must not emit TurnEnded"
    );
}
