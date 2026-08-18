use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::oneshot;
use tokio::time::timeout;

use nanobuild_agent::AgentDefinition;
use nanobuild_chat::ChatStateHandle;
use nanobuild_sampler::{scripted_handle, SamplingEvent, ScriptedProbe, ScriptedResponse};
use nanobuild_shell::{AgentHost, SessionCommand, SessionEvent, SessionHandle, TurnOutcome};
use nanobuild_tools::{AtomicPermission, PermissionDecision, PermissionHandle};
use nanobuild_types::{ConversationResponse, ToolCall};

struct ScriptedPermission {
    bypass: AtomicBool,
    decisions: Mutex<VecDeque<PermissionDecision>>,
    seen: Mutex<Vec<(String, String)>>,
}

impl ScriptedPermission {
    fn new(decisions: impl IntoIterator<Item = PermissionDecision>) -> Self {
        Self {
            bypass: AtomicBool::new(false),
            decisions: Mutex::new(decisions.into_iter().collect()),
            seen: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl PermissionHandle for ScriptedPermission {
    async fn request(&self, name: &str, summary: &str) -> PermissionDecision {
        self.seen
            .lock()
            .expect("scripted permission seen")
            .push((name.to_string(), summary.to_string()));
        self.decisions
            .lock()
            .expect("scripted permission decisions")
            .pop_front()
            .unwrap_or(PermissionDecision::Deny)
    }

    fn set_bypass(&self, on: bool) {
        self.bypass.store(on, Ordering::SeqCst);
    }

    fn bypass(&self) -> bool {
        self.bypass.load(Ordering::SeqCst)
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

async fn spawn_session_with(
    scripts: Vec<ScriptedResponse>,
    permission: Arc<dyn PermissionHandle>,
) -> (SessionHandle, ScriptedProbe, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        AgentDefinition::builtin(),
        sampler,
        chat,
        permission,
        "grok-4".into(),
    );
    std::mem::forget(dir);
    (handle, probe, cwd)
}

async fn spawn_session(scripts: Vec<ScriptedResponse>) -> (SessionHandle, ScriptedProbe, PathBuf) {
    spawn_session_with(scripts, Arc::new(AtomicPermission::deny_by_default())).await
}

async fn prompt_and_wait(h: &SessionHandle, prompt_id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    h.send(SessionCommand::Prompt {
        prompt_id: prompt_id.into(),
        text: text.into(),
        respond_to: tx,
    });
    timeout(Duration::from_secs(5), rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap()
}

async fn recv_until_ended(
    ev: &mut tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
) -> Vec<SessionEvent> {
    let mut out = Vec::new();
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        let ended = matches!(event, SessionEvent::TurnEnded { .. });
        out.push(event);
        if ended {
            break;
        }
    }
    out
}

#[tokio::test]
async fn plain_text_returns_full_final_text() {
    let (h, _, _) = spawn_session(vec![ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "Hel".into(),
        },
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "lo".into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse {
                content: "Hello".into(),
                tool_calls: vec![],
            },
        },
    ])])
    .await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "say hello").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "Hello".into()
        }
    );
    let events = recv_until_ended(&mut ev).await;
    let deltas: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, ["Hel", "lo"]);
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::TurnEnded {
            outcome: TurnOutcome::Completed { final_text }
        } if final_text == "Hello"
    )));
}

#[tokio::test]
async fn one_tool_then_final_text() {
    let (h, _, _) = spawn_session(vec![
        completed_with_calls(
            "",
            vec![tool_call("c1", "read_file", r#"{"target_file":"README"}"#)],
        ),
        completed_text("done"),
    ])
    .await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "read it").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );
    let _ = recv_until_ended(&mut ev).await;
}

#[tokio::test]
async fn illegal_json_arguments_do_not_panic_and_continue() {
    let (h, probe, _) = spawn_session(vec![
        completed_with_calls("", vec![tool_call("c1", "read_file", "not-json")]),
        completed_text("recovered"),
    ])
    .await;
    let _ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "bad args").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "recovered".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn deny_does_not_execute_but_loop_continues() {
    let perm = Arc::new(ScriptedPermission::new([PermissionDecision::Deny]));
    let (h, _, cwd) = spawn_session_with(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "write_file",
                    r#"{"path":"tmp/x","content":"secret"}"#,
                )],
            ),
            completed_text("refused"),
        ],
        perm.clone(),
    )
    .await;
    let _ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "write").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "refused".into()
        }
    );
    assert!(!cwd.join("tmp/x").exists());
    let seen = perm.seen.lock().expect("seen");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "write_file");
}

#[tokio::test]
async fn permission_cancelled_ends_turn_not_deny() {
    let perm = Arc::new(ScriptedPermission::new([PermissionDecision::Cancelled]));
    let (h, _, cwd) = spawn_session_with(
        vec![
            completed_with_calls(
                "",
                vec![tool_call(
                    "c1",
                    "write_file",
                    r#"{"path":"tmp/x","content":"secret"}"#,
                )],
            ),
            completed_text("should-not-run"),
        ],
        perm,
    )
    .await;
    let _ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "write").await;
    assert_eq!(outcome, TurnOutcome::Cancelled);
    assert!(!cwd.join("tmp/x").exists());
}

#[tokio::test]
async fn readonly_tools_skip_request() {
    let perm = Arc::new(ScriptedPermission::new([]));
    let (h, _, _) = spawn_session_with(
        vec![
            completed_with_calls(
                "",
                vec![
                    tool_call("c1", "list_dir", r#"{"target_directory":"."}"#),
                    tool_call("c2", "grep", r#"{"pattern":"readme"}"#),
                    tool_call("c3", "read_file", r#"{"target_file":"README"}"#),
                ],
            ),
            completed_text("readonly-ok"),
        ],
        perm.clone(),
    )
    .await;
    let _ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "look around").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "readonly-ok".into()
        }
    );
    assert!(perm.seen.lock().expect("seen").is_empty());
}

#[tokio::test]
async fn twenty_first_sample_is_not_sent() {
    let scripts = (0..20)
        .map(|i| {
            completed_with_calls(
                "",
                vec![tool_call(
                    &format!("c{i}"),
                    "read_file",
                    r#"{"target_file":"README"}"#,
                )],
            )
        })
        .collect();
    let (h, probe, _) = spawn_session(scripts).await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "loop").await;
    match outcome {
        TurnOutcome::Error { message } => assert!(message.contains("20"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(probe.submits.load(Ordering::SeqCst), 20);
    let events = recv_until_ended(&mut ev).await;
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::Error { message } if message.contains("20")
    )));
}

#[tokio::test]
async fn stale_request_id_is_ignored() {
    let (h, _, _) = spawn_session(vec![ScriptedResponse::Events(vec![
        SamplingEvent::TextDelta {
            request_id: "old".into(),
            text: "NO".into(),
        },
        SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "YES".into(),
        },
        SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse {
                content: "YES".into(),
                tool_calls: vec![],
            },
        },
    ])])
    .await;
    let mut ev = h.subscribe().unwrap();
    let outcome = prompt_and_wait(&h, "p1", "stale").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "YES".into()
        }
    );
    let events = recv_until_ended(&mut ev).await;
    assert!(!events.iter().any(|event| match event {
        SessionEvent::TextDelta { text } => text.contains("NO"),
        _ => false,
    }));
    assert!(events
        .iter()
        .any(|event| matches!(event, SessionEvent::TextDelta { text } if text == "YES")));
}
