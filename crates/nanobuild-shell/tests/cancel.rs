use std::collections::VecDeque;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::io::AsyncWrite;
use tokio::sync::oneshot;
use tokio::time::timeout;

use nanobuild_agent::AgentDefinition;
use nanobuild_chat::ChatStateHandle;
use nanobuild_sampler::{scripted_handle, SamplerHandle, SamplingEvent, ScriptedResponse};
use nanobuild_shell::{AgentHost, SessionCommand, SessionEvent, SessionHandle, TurnOutcome};
use nanobuild_tools::{AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle};
use nanobuild_types::{ConversationItem, ConversationResponse, ToolCall};

/// Each JSONL item does one `write_all` + one `flush`; count both toward `remaining_ok`.
struct FailAfterNWriter {
    remaining_ok: usize,
}

impl AsyncWrite for FailAfterNWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.remaining_ok == 0 {
            return Poll::Ready(Err(std::io::Error::other("injected write failure")));
        }
        self.remaining_ok -= 1;
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        if self.remaining_ok == 0 {
            return Poll::Ready(Err(std::io::Error::other("injected flush failure")));
        }
        self.remaining_ok -= 1;
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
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

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse {
            content: text.into(),
            tool_calls: vec![],
        },
    }])
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse {
            content: content.into(),
            tool_calls,
        },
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
    handle: SessionHandle,
    chat: ChatStateHandle,
    cwd: PathBuf,
}

async fn spawn_session_with_chat(
    sampler: SamplerHandle,
    permission: Arc<dyn PermissionHandle>,
    chat: ChatStateHandle,
    cwd: PathBuf,
) -> Spawned {
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        permission,
        "grok-4".into(),
    );
    Spawned { handle, chat, cwd }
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
    std::mem::forget(dir);
    spawn_session_with_chat(sampler, permission, chat, cwd).await
}

async fn spawn_session_with_sampler(sampler: SamplerHandle) -> SessionHandle {
    spawn_session_with(sampler, Arc::new(AtomicPermission::deny_by_default()))
        .await
        .handle
}

async fn spawn_session_with_sampler_and_chat(
    sampler: SamplerHandle,
) -> (SessionHandle, ChatStateHandle) {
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
        prompt_id: "http-1".into(),
        text: "hi".into(),
        respond_to: ptx,
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (ctx, crx) = oneshot::channel();
    spawned
        .handle
        .send(SessionCommand::Cancel { respond_to: ctx });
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
            prompt_id: format!("race-{i}"),
            text: "hi".into(),
            respond_to: ptx,
        });
        let (ctx, crx) = oneshot::channel();
        h.send(SessionCommand::Cancel { respond_to: ctx });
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
        prompt_id: "retry-1".into(),
        text: "hi".into(),
        respond_to: ptx,
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let started = Instant::now();
    let (ctx, crx) = oneshot::channel();
    h.send(SessionCommand::Cancel { respond_to: ctx });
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
            r#"{"path":"tmp/x","content":"secret"}"#,
        )],
    )]);
    let spawned = spawn_session_with(sampler, perm.clone()).await;
    let _ev = spawned.handle.subscribe().unwrap();
    let (ptx, prx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        prompt_id: "perm-1".into(),
        text: "write".into(),
        respond_to: ptx,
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
    spawned
        .handle
        .send(SessionCommand::Cancel { respond_to: ctx });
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
        prompt_id: "bash-1".into(),
        text: "sleep".into(),
        respond_to: ptx,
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
    spawned
        .handle
        .send(SessionCommand::Cancel { respond_to: ctx });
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
            tool_call("c1", "write_file", r#"{"path":"a.txt","content":"1"}"#),
            tool_call("c2", "write_file", r#"{"path":"b.txt","content":"2"}"#),
        ],
    )]);
    let spawned = spawn_session_with(sampler, perm).await;
    let _ev = spawned.handle.subscribe().unwrap();
    let (ptx, prx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        prompt_id: "remain-1".into(),
        text: "write two".into(),
        respond_to: ptx,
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
    // system + user + assistant = 3 items × (write + flush); next push (cancelled ToolResult) fails
    let chat = ChatStateHandle::spawn_with_writer(
        PathBuf::from("/tmp/unused-cancel-persist.jsonl"),
        FailAfterNWriter { remaining_ok: 6 },
        "sys".into(),
    )
    .await
    .unwrap();
    let perm = ScriptedPermission::pending();
    let (sampler, _probe) = scripted_handle(vec![completed_with_calls(
        "",
        vec![tool_call(
            "c1",
            "write_file",
            r#"{"path":"tmp/x","content":"secret"}"#,
        )],
    )]);
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::mem::forget(dir);
    let spawned = spawn_session_with_chat(sampler, perm.clone(), chat, cwd).await;
    let mut ev = spawned.handle.subscribe().unwrap();
    let (ptx, prx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        prompt_id: "persist-fail-1".into(),
        text: "write".into(),
        respond_to: ptx,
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
    spawned
        .handle
        .send(SessionCommand::Cancel { respond_to: ctx });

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
        "background": true
    })
    .to_string();
    let (sampler, _probe) = scripted_handle(vec![
        completed_with_calls("", vec![tool_call("c1", "bash", &args)]),
        completed_text("done"),
    ]);
    let spawned = spawn_session_with(sampler, Arc::new(AtomicPermission::allow_all())).await;
    let mut ev = spawned.handle.subscribe().unwrap();
    let pid_path = spawned.cwd.join("bg.pid");
    let (ptx, prx) = oneshot::channel();
    spawned.handle.send(SessionCommand::Prompt {
        prompt_id: "idle-bg".into(),
        text: "bg".into(),
        respond_to: ptx,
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

    timeout(Duration::from_secs(2), prx)
        .await
        .expect("turn should finish after background bash returns")
        .unwrap();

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

    let rc = unsafe { libc::kill(pid, 0) };
    assert_eq!(rc, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
