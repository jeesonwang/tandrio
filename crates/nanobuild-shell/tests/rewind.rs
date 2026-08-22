use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nanobuild_agent::AgentDefinition;
use nanobuild_chat::rewind::{
    load_points, rewind_points_path, CheckpointTaint, ConflictKind, FileSnapshot, RewindPoint,
    MAX_SNAPSHOT_BYTES,
};
use nanobuild_chat::{list_session_paths, ChatStateHandle};
use nanobuild_sampler::{scripted_handle, SamplingError, SamplingEvent, ScriptedResponse};
use nanobuild_shell::{AgentHost, RewindReport, SessionCommand, SessionWiring, TurnOutcome};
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

async fn rewind_and_wait(
    handle: &nanobuild_shell::SessionHandle,
    target: Option<u64>,
) -> RewindReport {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("rewind oneshot timed out")
        .unwrap()
}

fn user_indices(items: &[ConversationItem]) -> Vec<u64> {
    items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(user) => user.prompt_index,
            _ => None,
        })
        .collect()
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
        points_path.extension().is_none_or(|ext| ext != "jsonl"),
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
async fn read_file_of_oversized_file_does_not_block_unrelated_rewind() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"path":"note.txt","content":"v1"}"#,
            )],
        ),
        completed_text("wrote v1"),
        completed_with_calls(
            "",
            vec![
                tool_call("c2", "read_file", r#"{"target_file":"big.txt"}"#),
                tool_call("c3", "write_file", r#"{"path":"note.txt","content":"v2"}"#),
            ],
        ),
        completed_text("read then edit"),
    ])
    .await;
    std::fs::write(
        spawned.cwd.join("big.txt"),
        vec![b'a'; MAX_SNAPSHOT_BYTES + 1],
    )
    .unwrap();
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p1", "create").await,
        TurnOutcome::Completed {
            final_text: "wrote v1".into()
        }
    );
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p2", "read big then edit").await,
        TurnOutcome::Completed {
            final_text: "read then edit".into()
        }
    );
    let loaded = load_points(&rewind_points_path(&session_path(&spawned.cwd)))
        .await
        .unwrap();
    let point = loaded
        .iter()
        .find(|point| point.prompt_index == 2)
        .expect("prompt 2 checkpoint");
    assert!(
        point.taints.is_empty(),
        "oversized read_file must not taint checkpoint: {:?}",
        point.taints
    );
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("note.txt")).unwrap(),
        "v2"
    );
    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert!(
        report.conflicts.is_empty() && report.taints.is_empty(),
        "{report:?}"
    );
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("note.txt")).unwrap(),
        "v1"
    );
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

#[tokio::test]
async fn rewind_restores_files_and_truncates_conversation() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"path":"a.txt","content":"one"}"#,
            )],
        ),
        completed_text("wrote one"),
        completed_with_calls(
            "",
            vec![tool_call(
                "c2",
                "write_file",
                r#"{"path":"a.txt","content":"two"}"#,
            )],
        ),
        completed_text("wrote two"),
        completed_text("after rewind"),
    ])
    .await;
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p1", "write one").await,
        TurnOutcome::Completed {
            final_text: "wrote one".into()
        }
    );
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p2", "write two").await,
        TurnOutcome::Completed {
            final_text: "wrote two".into()
        }
    );
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("a.txt")).unwrap(),
        "two"
    );

    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert!(
        report.conflicts.is_empty() && report.taints.is_empty(),
        "{report:?}"
    );
    assert_eq!(report.target, Some(2));
    assert!(
        report
            .restored
            .iter()
            .any(|path| path.file_name() == spawned.cwd.join("a.txt").file_name()),
        "{:?}",
        report.restored
    );
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("a.txt")).unwrap(),
        "one"
    );
    let items = spawned.chat.items().await.unwrap();
    assert_eq!(user_indices(&items), vec![1]);
    assert!(!items.iter().any(|item| {
        matches!(item, ConversationItem::User(user) if user.prompt_index == Some(2))
    }));

    let next = spawned.chat.reserve_prompt_index().await.unwrap();
    assert!(
        next > 2,
        "next_prompt_index must stay monotonic, got {next}"
    );
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p3", "continue").await,
        TurnOutcome::Completed {
            final_text: "after rewind".into()
        }
    );
    let items = spawned.chat.items().await.unwrap();
    let users = user_indices(&items);
    assert!(users.contains(&1));
    assert!(!users.contains(&2));
    assert!(users.iter().any(|index| *index >= 3), "{users:?}");
}

#[tokio::test]
async fn rewind_restores_file_deleted_by_delete_file() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"path":"a.txt","content":"keep-me"}"#,
            )],
        ),
        completed_text("created"),
        completed_with_calls(
            "",
            vec![tool_call("c2", "delete_file", r#"{"path":"a.txt"}"#)],
        ),
        completed_text("deleted"),
    ])
    .await;
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p1", "create").await,
        TurnOutcome::Completed {
            final_text: "created".into()
        }
    );
    let path = spawned.cwd.join("a.txt");
    #[cfg(unix)]
    let original_mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(&path).unwrap().permissions().mode()
    };
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p2", "delete").await,
        TurnOutcome::Completed {
            final_text: "deleted".into()
        }
    );
    assert!(!path.exists());

    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert!(report.conflicts.is_empty(), "{report:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep-me");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode(),
            original_mode
        );
    }
    let items = spawned.chat.items().await.unwrap();
    assert_eq!(user_indices(&items), vec![1]);

    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, "external-recreate").unwrap();
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"path":"a.txt","content":"keep-me"}"#,
            )],
        ),
        completed_text("created"),
        completed_with_calls(
            "",
            vec![tool_call("c2", "delete_file", r#"{"path":"a.txt"}"#)],
        ),
        completed_text("deleted"),
    ])
    .await;
    prompt_and_wait(&spawned.handle, "p1", "create").await;
    prompt_and_wait(&spawned.handle, "p2", "delete").await;
    std::fs::write(spawned.cwd.join("a.txt"), "external-recreate").unwrap();
    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert!(
        report
            .conflicts
            .iter()
            .any(|conflict| conflict.kind == ConflictKind::CreatedExternally
                || conflict.kind == ConflictKind::ModifiedExternally),
        "{report:?}"
    );
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("a.txt")).unwrap(),
        "external-recreate"
    );
}

#[tokio::test]
async fn rewind_refuses_when_file_modified_externally() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"path":"a.txt","content":"one"}"#,
            )],
        ),
        completed_text("wrote one"),
        completed_with_calls(
            "",
            vec![tool_call(
                "c2",
                "write_file",
                r#"{"path":"a.txt","content":"two"}"#,
            )],
        ),
        completed_text("wrote two"),
    ])
    .await;
    prompt_and_wait(&spawned.handle, "p1", "write one").await;
    prompt_and_wait(&spawned.handle, "p2", "write two").await;
    std::fs::write(spawned.cwd.join("a.txt"), "external-edit").unwrap();
    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert!(
        !report.conflicts.is_empty()
            && report
                .conflicts
                .iter()
                .any(|conflict| conflict.kind == ConflictKind::ModifiedExternally),
        "{report:?}"
    );
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("a.txt")).unwrap(),
        "external-edit"
    );
    let items = spawned.chat.items().await.unwrap();
    assert_eq!(user_indices(&items), vec![1, 2]);
}
