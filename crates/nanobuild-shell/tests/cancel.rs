use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::oneshot;
use tokio::time::timeout;

use nanobuild_agent::AgentDefinition;
use nanobuild_chat::ChatStateHandle;
use nanobuild_sampler::{scripted_handle, SamplerHandle, SamplingEvent, ScriptedResponse};
use nanobuild_shell::{AgentHost, SessionCommand, SessionEvent, SessionHandle, TurnOutcome};
use nanobuild_tools::{AtomicPermission, PermissionDecision, PermissionHandle};
use nanobuild_types::{ConversationItem, ConversationResponse, ToolCall};

struct ScriptedPermission {
    bypass: AtomicBool,
    decisions: Mutex<VecDeque<PermissionDecision>>,
    seen: Mutex<Vec<(String, String)>>,
}

impl ScriptedPermission {
    pub fn pending() -> Arc<Self> {
        Arc::new(Self {
            bypass: AtomicBool::new(false),
            decisions: Mutex::new(VecDeque::new()),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn new(decisions: impl IntoIterator<Item = PermissionDecision>) -> Arc<Self> {
        Arc::new(Self {
            bypass: AtomicBool::new(false),
            decisions: Mutex::new(decisions.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl PermissionHandle for ScriptedPermission {
    async fn request(&self, name: &str, summary: &str) -> PermissionDecision {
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

async fn spawn_session_with(
    sampler: SamplerHandle,
    permission: Arc<dyn PermissionHandle>,
) -> Spawned {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        permission,
        "grok-4".into(),
    );
    std::mem::forget(dir);
    Spawned { handle, chat, cwd }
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
