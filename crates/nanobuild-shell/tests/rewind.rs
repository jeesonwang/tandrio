use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nanobuild_agent::AgentDefinition;
use nanobuild_chat::rewind::{
    load_points, rewind_points_path, CheckpointTaint, FileSnapshot, RewindPoint,
};
use nanobuild_chat::{list_session_paths, ChatStateHandle};
use nanobuild_sampler::{scripted_handle, SamplingError, SamplingEvent, ScriptedResponse};
use nanobuild_shell::{AgentHost, SessionCommand, SessionWiring, TurnOutcome};
use nanobuild_tools::AtomicPermission;
use nanobuild_types::{
    ApiBackend, ConversationItem, ConversationResponse, ProviderScope, ToolCall,
};
use tokio::sync::oneshot;
use tokio::time::timeout;
use uuid::Uuid;

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "grok-4",
    ))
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

struct Spawned {
    handle: nanobuild_shell::SessionHandle,
    chat: ChatStateHandle,
    cwd: PathBuf,
}

async fn spawn_allowed(scripts: Vec<ScriptedResponse>) -> Spawned {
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
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );
    std::mem::forget(dir);
    Spawned { handle, chat, cwd }
}

async fn prompt_and_wait(
    handle: &nanobuild_shell::SessionHandle,
    prompt_id: &str,
    text: &str,
) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: prompt_id.into(),
        text: text.into(),
        respond_to: tx,
    });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap()
}

fn session_path(cwd: &std::path::Path) -> PathBuf {
    cwd.join("session.jsonl")
}

#[tokio::test]
async fn write_file_persists_before_none_and_after_content() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"path":"hello.txt","content":"hello rewind"}"#,
            )],
        ),
        completed_text("done"),
    ])
    .await;
    let outcome = prompt_and_wait(&spawned.handle, "p1", "write").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );
    let points_path = rewind_points_path(&session_path(&spawned.cwd));
    assert!(points_path.exists());
    assert!(
        !points_path.extension().is_some_and(|ext| ext == "jsonl"),
        "{}",
        points_path.display()
    );
    let loaded = load_points(&points_path).await.unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].prompt_index, 1);
    let target = spawned.cwd.join("hello.txt").canonicalize().unwrap();
    let before = loaded[0]
        .before
        .values()
        .find(|snap| snap.path == target)
        .expect("before snapshot");
    assert!(before.content.is_none());
    let after = loaded[0]
        .after
        .values()
        .find(|snap| snap.path == target)
        .expect("after snapshot");
    assert_eq!(after.content.as_deref(), Some("hello rewind"));
}

#[tokio::test]
async fn cancelled_turn_still_persists_checkpoint() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"path":"hello.txt","content":"partial"}"#,
            )],
        ),
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::Cancelled,
        }]),
    ])
    .await;
    let outcome = prompt_and_wait(&spawned.handle, "p1", "write then cancel").await;
    assert_eq!(outcome, TurnOutcome::Cancelled);
    let loaded = load_points(&rewind_points_path(&session_path(&spawned.cwd)))
        .await
        .unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].prompt_index, 1);
    assert!(!loaded[0].before.is_empty());
}

#[tokio::test]
async fn plain_text_prompt_persists_empty_checkpoint() {
    let spawned = spawn_allowed(vec![completed_text("ok")]).await;
    let outcome = prompt_and_wait(&spawned.handle, "p1", "hello").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "ok".into()
        }
    );
    let loaded = load_points(&rewind_points_path(&session_path(&spawned.cwd)))
        .await
        .unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].prompt_index, 1);
    assert!(loaded[0].before.is_empty());
    assert!(loaded[0].after.is_empty());
    let items = spawned.chat.items().await.unwrap();
    let user = items
        .iter()
        .find_map(|item| match item {
            ConversationItem::User(user) => Some(user),
            _ => None,
        })
        .unwrap();
    assert_eq!(user.prompt_index, Some(1));
}

#[tokio::test]
async fn grep_and_list_dir_do_not_create_content_snapshots() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![
                tool_call("c1", "list_dir", r#"{"target_directory":"."}"#),
                tool_call("c2", "grep", r#"{"pattern":"hello"}"#),
            ],
        ),
        completed_text("scanned"),
    ])
    .await;
    std::fs::write(spawned.cwd.join("a.txt"), "hello").unwrap();
    std::fs::write(spawned.cwd.join("b.txt"), "hello").unwrap();
    let outcome = prompt_and_wait(&spawned.handle, "p1", "scan").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "scanned".into()
        }
    );
    let loaded = load_points(&rewind_points_path(&session_path(&spawned.cwd)))
        .await
        .unwrap();
    assert!(loaded[0].before.is_empty(), "{:?}", loaded[0].before);
    assert!(loaded[0].taints.is_empty(), "{:?}", loaded[0].taints);
}

#[tokio::test]
async fn denied_write_does_not_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"path":"secret.txt","content":"nope"}"#,
            )],
        ),
        completed_text("denied"),
    ]);
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    let outcome = prompt_and_wait(&handle, "p1", "write").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "denied".into()
        }
    );
    let loaded = load_points(&rewind_points_path(&session_path(&cwd)))
        .await
        .unwrap();
    assert!(loaded[0].before.is_empty());
}

#[tokio::test]
async fn read_file_captures_first_wins_before_write() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![
                tool_call("c1", "read_file", r#"{"target_file":"note.txt"}"#),
                tool_call("c2", "write_file", r#"{"path":"note.txt","content":"v2"}"#),
            ],
        ),
        completed_text("updated"),
    ])
    .await;
    std::fs::write(spawned.cwd.join("note.txt"), "v1").unwrap();
    let outcome = prompt_and_wait(&spawned.handle, "p1", "edit").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "updated".into()
        }
    );
    let loaded = load_points(&rewind_points_path(&session_path(&spawned.cwd)))
        .await
        .unwrap();
    let target = spawned.cwd.join("note.txt").canonicalize().unwrap();
    assert_eq!(loaded[0].before[&target].content.as_deref(), Some("v1"));
    assert_eq!(loaded[0].after[&target].content.as_deref(), Some("v2"));
}

#[tokio::test]
async fn delete_file_before_is_some_after_is_none() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call("c1", "delete_file", r#"{"path":"gone.txt"}"#)],
        ),
        completed_text("deleted"),
    ])
    .await;
    std::fs::write(spawned.cwd.join("gone.txt"), "keep-me").unwrap();
    let outcome = prompt_and_wait(&spawned.handle, "p1", "delete").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "deleted".into()
        }
    );
    assert!(!spawned.cwd.join("gone.txt").exists());
    let loaded = load_points(&rewind_points_path(&session_path(&spawned.cwd)))
        .await
        .unwrap();
    let target = spawned
        .cwd
        .join("gone.txt")
        .canonicalize()
        .unwrap_or_else(|_| spawned.cwd.join("gone.txt"));
    let before = loaded[0]
        .before
        .values()
        .find(|snap| snap.path.file_name() == target.file_name())
        .expect("delete before");
    assert_eq!(before.content.as_deref(), Some("keep-me"));
    let after = loaded[0]
        .after
        .values()
        .find(|snap| snap.path.file_name() == target.file_name())
        .expect("delete after");
    assert!(after.content.is_none());
}

#[tokio::test]
async fn bash_taints_checkpoint() {
    let spawned = spawn_allowed(vec![
        completed_with_calls("", vec![tool_call("c1", "bash", r#"{"command":"true"}"#)]),
        completed_text("ran"),
    ])
    .await;
    let outcome = prompt_and_wait(&spawned.handle, "p1", "bash").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "ran".into()
        }
    );
    let loaded = load_points(&rewind_points_path(&session_path(&spawned.cwd)))
        .await
        .unwrap();
    assert!(loaded[0]
        .taints
        .iter()
        .any(|taint| matches!(taint, CheckpointTaint::BashExecuted)));
}

#[tokio::test]
async fn background_bash_taints_checkpoint() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "bash",
                r#"{"command":"sleep 30","background":true}"#,
            )],
        ),
        completed_text("bg"),
    ])
    .await;
    let outcome = prompt_and_wait(&spawned.handle, "p1", "bg").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "bg".into()
        }
    );
    let loaded = load_points(&rewind_points_path(&session_path(&spawned.cwd)))
        .await
        .unwrap();
    assert!(loaded[0]
        .taints
        .iter()
        .any(|taint| matches!(taint, CheckpointTaint::BashExecuted)));
    assert!(loaded[0]
        .taints
        .iter()
        .any(|taint| matches!(taint, CheckpointTaint::BackgroundTask)));
}

#[tokio::test]
async fn rewind_sidecar_is_not_listed_as_session() {
    let dir = tempfile::tempdir().unwrap();
    let id = Uuid::now_v7();
    let session = dir.path().join(format!("{id}.jsonl"));
    std::fs::write(&session, "").unwrap();
    let mut point = RewindPoint::new(1);
    point.add_before(FileSnapshot {
        path: dir.path().join("f.txt"),
        content: None,
        unix_mode: None,
    });
    nanobuild_chat::rewind::append_point(&rewind_points_path(&session), &point)
        .await
        .unwrap();
    let listed = list_session_paths(dir.path()).unwrap();
    assert_eq!(listed, vec![session]);
}
