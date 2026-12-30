use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chat::rewind::{
    load_points, rewind_points_path, FileSnapshot, RewindPoint, MAX_SNAPSHOT_BYTES,
};
use chat::{list_session_paths, ChatStateHandle};
use protocol::{ApiBackend, ConversationItem, ConversationResponse, ProviderScope, ToolCall};
use sampler::{scripted_handle, SamplingError, SamplingEvent, ScriptedResponse};
use shell::{
    AgentHost, FollowUpRoute, RewindReport, SessionCommand, SessionEvent, SessionOperation,
    SessionWiring, TurnOutcome,
};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tools::AtomicPermission;
use uuid::Uuid;

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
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
    handle: shell::SessionHandle,
    chat: ChatStateHandle,
    cwd: PathBuf,
    _workspace: tempfile::TempDir,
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
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );
    Spawned {
        handle,
        chat,
        cwd,
        _workspace: dir,
    }
}

async fn prompt_and_wait(
    handle: &shell::SessionHandle,
    prompt_id: &str,
    text: &str,
) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: prompt_id.into(),
        text: text.into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap()
}

fn session_path(cwd: &std::path::Path) -> PathBuf {
    cwd.join("session.jsonl")
}

async fn rewind_and_wait(handle: &shell::SessionHandle, target: Option<u64>) -> RewindReport {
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

fn operation_marks(events: &[SessionEvent], want: SessionOperation) -> Vec<&'static str> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::OperationStarted { operation } if *operation == want => Some("started"),
            SessionEvent::OperationFinished { operation } if *operation == want => Some("finished"),
            SessionEvent::OperationStarted { .. } => Some("started_other"),
            SessionEvent::OperationFinished { .. } => Some("finished_other"),
            _ => None,
        })
        .collect()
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
async fn operation_rewind_success_emits_started_finished_pair() {
    let spawned = spawn_allowed(vec![completed_text("hi")]).await;
    let mut ev = spawned.handle.subscribe().unwrap();
    let _ = prompt_and_wait(&spawned.handle, "p1", "hello").await;
    while ev.try_recv().is_ok() {}
    let report = rewind_and_wait(&spawned.handle, None).await;
    assert_eq!(report.message, "rewound");
    let mut events = Vec::new();
    while let Ok(event) = ev.try_recv() {
        events.push(event);
    }
    assert_eq!(
        operation_marks(&events, SessionOperation::Rewinding),
        ["started", "finished"],
        "expected exactly one Rewinding started/finished pair, events={events:?}"
    );
    let mut phase = 0u8;
    for event in &events {
        match event {
            SessionEvent::OperationStarted {
                operation: SessionOperation::Rewinding,
            } => phase = 1,
            SessionEvent::Usage { .. } if phase == 1 => phase = 2,
            SessionEvent::OperationFinished {
                operation: SessionOperation::Rewinding,
            } => {
                assert_eq!(
                    phase, 2,
                    "expected Usage between OperationStarted and OperationFinished, events={events:?}"
                );
                phase = 3;
            }
            _ => {}
        }
    }
    assert_eq!(
        phase, 3,
        "expected OperationStarted → Usage → OperationFinished, events={events:?}"
    );
}

#[tokio::test]
async fn write_file_persists_history_checkpoint_without_file_snapshots() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"file_path":"hello.txt","content":"hello rewind"}"#,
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
    assert!(loaded[0].before.is_empty(), "{:?}", loaded[0].before);
    assert!(loaded[0].after.is_empty(), "{:?}", loaded[0].after);
    assert!(loaded[0].taints.is_empty(), "{:?}", loaded[0].taints);
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("hello.txt")).unwrap(),
        "hello rewind"
    );
}

#[tokio::test]
async fn cancelled_turn_still_persists_checkpoint() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"file_path":"hello.txt","content":"partial"}"#,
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
    let path = session_path(&spawned.cwd);
    assert_eq!(
        chat::session_picker_meta(&path).unwrap().last_turn,
        Some(chat::LastTurn::Cancelled)
    );
    let chat::ResumeEligibility::Resumable(meta) = chat::inspect_resume_log(&path) else {
        panic!("cancelled prompt should be resumable");
    };
    assert_eq!(meta.last_turn, Some(chat::LastTurn::Cancelled));
    let loaded = load_points(&rewind_points_path(&session_path(&spawned.cwd)))
        .await
        .unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].prompt_index, 1);
    assert!(loaded[0].before.is_empty());
    assert!(loaded[0].after.is_empty());
    assert!(loaded[0].taints.is_empty());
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
                tool_call("c1", "list_dir", r#"{"file_path":"."}"#),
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
    let (sampler, _) = scripted_handle(vec![completed_with_calls(
        "",
        vec![tool_call(
            "c1",
            "write_file",
            r#"{"file_path":"secret.txt","content":"nope"}"#,
        )],
    )]);
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    let outcome = prompt_and_wait(&handle, "p1", "write").await;
    assert_eq!(outcome, TurnOutcome::PermissionDenied);
    let loaded = load_points(&rewind_points_path(&session_path(&cwd)))
        .await
        .unwrap();
    assert!(loaded[0].before.is_empty());
}

#[tokio::test]
async fn read_then_write_does_not_persist_file_snapshots() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call("c1", "read_file", r#"{"file_path":"note.txt"}"#)],
        ),
        completed_with_calls(
            "",
            vec![tool_call(
                "c2",
                "write_file",
                r#"{"file_path":"note.txt","content":"v2"}"#,
            )],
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
    assert!(loaded[0].before.is_empty(), "{:?}", loaded[0].before);
    assert!(loaded[0].after.is_empty(), "{:?}", loaded[0].after);
    assert!(loaded[0].taints.is_empty(), "{:?}", loaded[0].taints);
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("note.txt")).unwrap(),
        "v2"
    );
}

#[tokio::test]
async fn read_file_of_oversized_file_does_not_block_unrelated_rewind() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"file_path":"note.txt","content":"v1"}"#,
            )],
        ),
        completed_text("wrote v1"),
        completed_with_calls(
            "",
            vec![
                tool_call("c2", "read_file", r#"{"file_path":"big.txt"}"#),
                tool_call(
                    "c3",
                    "write_file",
                    r#"{"file_path":"note.txt","content":"v2"}"#,
                ),
            ],
        ),
        // History tool results are capped at 16KiB, so this oversized read no longer
        // fills the default 256k window and does not auto-compact.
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
        "v2"
    );
}

#[tokio::test]
async fn bash_checkpoint_has_no_file_taint() {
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
    assert!(loaded[0].taints.is_empty(), "{:?}", loaded[0].taints);
    let report = rewind_and_wait(&spawned.handle, Some(1)).await;
    assert!(
        report.conflicts.is_empty() && report.taints.is_empty(),
        "{report:?}"
    );
    assert!(user_indices(&spawned.chat.items().await.unwrap()).is_empty());
}

#[tokio::test]
async fn background_bash_checkpoint_has_no_file_taint() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "bash",
                r#"{"command":"sleep 30","block_until_ms":0}"#,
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
    assert_eq!(
        loaded[0].taints,
        vec![chat::rewind::CheckpointTaint::BackgroundTask]
    );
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
    chat::rewind::append_point(&rewind_points_path(&session), &point)
        .await
        .unwrap();
    let listed = list_session_paths(dir.path()).unwrap();
    assert_eq!(listed, vec![session]);
}

#[tokio::test]
async fn rewind_truncates_conversation_without_touching_files() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"file_path":"a.txt","content":"one"}"#,
            )],
        ),
        completed_text("wrote one"),
        completed_with_calls(
            "",
            vec![tool_call(
                "c2",
                "write_file",
                r#"{"file_path":"a.txt","content":"two"}"#,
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
    assert_eq!(report.prompt_text.as_deref(), Some("write two"));
    assert!(
        report.restored.is_empty() && report.deleted.is_empty(),
        "{report:?}"
    );
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("a.txt")).unwrap(),
        "two"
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
async fn rewind_report_keeps_full_multiline_prompt_text() {
    let spawned = spawn_allowed(vec![completed_text("first"), completed_text("second")]).await;
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p1", "hello").await,
        TurnOutcome::Completed {
            final_text: "first".into()
        }
    );
    let prompt = "line one\nline two";
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p2", prompt).await,
        TurnOutcome::Completed {
            final_text: "second".into()
        }
    );

    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert_eq!(report.message, "rewound");
    assert_eq!(report.prompt_text.as_deref(), Some(prompt));
}

#[tokio::test]
async fn rewind_keeps_workspace_files_unchanged() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"file_path":"a.txt","content":"keep-me"}"#,
            )],
        ),
        completed_text("created"),
        completed_with_calls(
            "",
            vec![tool_call("c2", "bash", r#"{"command":"rm a.txt"}"#)],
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
    assert_eq!(
        prompt_and_wait(&spawned.handle, "p2", "delete").await,
        TurnOutcome::Completed {
            final_text: "deleted".into()
        }
    );
    assert!(!path.exists());

    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert!(report.conflicts.is_empty(), "{report:?}");
    assert!(!path.exists());
    let items = spawned.chat.items().await.unwrap();
    assert_eq!(user_indices(&items), vec![1]);

    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"file_path":"a.txt","content":"keep-me"}"#,
            )],
        ),
        completed_text("created"),
        completed_with_calls(
            "",
            vec![tool_call("c2", "bash", r#"{"command":"rm a.txt"}"#)],
        ),
        completed_text("deleted"),
    ])
    .await;
    prompt_and_wait(&spawned.handle, "p1", "create").await;
    prompt_and_wait(&spawned.handle, "p2", "delete").await;
    std::fs::write(spawned.cwd.join("a.txt"), "external-recreate").unwrap();
    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert!(report.conflicts.is_empty(), "{report:?}");
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("a.txt")).unwrap(),
        "external-recreate"
    );
    assert_eq!(user_indices(&spawned.chat.items().await.unwrap()), vec![1]);
}

#[tokio::test]
async fn rewind_truncates_conversation_when_file_modified_externally() {
    let spawned = spawn_allowed(vec![
        completed_with_calls(
            "",
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"file_path":"a.txt","content":"one"}"#,
            )],
        ),
        completed_text("wrote one"),
        completed_with_calls(
            "",
            vec![tool_call(
                "c2",
                "write_file",
                r#"{"file_path":"a.txt","content":"two"}"#,
            )],
        ),
        completed_text("wrote two"),
    ])
    .await;
    prompt_and_wait(&spawned.handle, "p1", "write one").await;
    prompt_and_wait(&spawned.handle, "p2", "write two").await;
    std::fs::write(spawned.cwd.join("a.txt"), "external-edit").unwrap();
    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert!(report.conflicts.is_empty(), "{report:?}");
    assert_eq!(
        std::fs::read_to_string(spawned.cwd.join("a.txt")).unwrap(),
        "external-edit"
    );
    let items = spawned.chat.items().await.unwrap();
    assert_eq!(user_indices(&items), vec![1]);
}

#[tokio::test]
async fn rewind_discards_pruned_branch_task_wake_and_resets_kept_branch_proof_to_pending() {
    let spawned = spawn_allowed(vec![
        completed_text("turn 1"),
        completed_text("turn 2"),
        completed_text("wake response"),
    ])
    .await;
    prompt_and_wait(&spawned.handle, "p1", "one").await;
    prompt_and_wait(&spawned.handle, "p2", "two").await;

    let tasks = spawned.handle.tasks().expect("tasks registry");
    let coordinator = spawned.handle.tasks_coordinator();

    let res_a = tasks.reserve_capacity().expect("reserve a");
    let id_a = tasks.register_reserved(
        res_a,
        "echo a".into(),
        1,
        Arc::new(std::sync::Mutex::new(String::new())),
        Some("call-a".into()),
    );

    let res_b = tasks.reserve_capacity().expect("reserve b");
    let id_b = tasks.register_reserved(
        res_b,
        "echo b".into(),
        1,
        Arc::new(std::sync::Mutex::new(String::new())),
        Some("call-b".into()),
    );

    let res_wake = tasks.reserve_capacity().expect("reserve wake");
    let id_wake = tasks.register_reserved(
        res_wake,
        "echo wake".into(),
        1,
        Arc::new(std::sync::Mutex::new(String::new())),
        Some("call-wake-cut".into()),
    );

    // Turn 1 starts Task A, completed and delivered on Turn 2
    {
        let mut coord = coordinator.lock().unwrap();
        coord.on_task_started(
            tools::TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: id_a.clone(),
                command: "echo a".into(),
                description: None,
                cwd: None,
                started_at_ms: 100,
                tool_call_id: Some("call-a".into()),
                owner_session_id: None,
            },
            Some(1),
            false,
        );
        coord.on_task_completed(tools::TaskCompleteEvent {
            id: id_a.clone(),
            snapshot: tools::TaskRecordSnapshot {
                provenance: None,
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: id_a.clone(),
                command: "echo a".into(),
                description: None,
                cwd: None,
                owner_session_id: None,
                owner_agent_path: None,
                tool_call_id: Some("call-a".into()),
                started_at_ms: 100,
                finished_at_ms: Some(150),
                phase: tools::TaskPhase::Terminal,
                termination: Some(tools::TerminationReason::Exited(0)),
                cleanup_unconfirmed: false,
                output_drain_incomplete: false,
                log_availability: tools::LogAvailability::Available,
                output_bytes: 2,
                tail_preview: "a\n".into(),
                observed: None,
                needs_model_delivery: true,
                origin_branch_active: true,
            },
        });
        coord.on_terminal_tool_result_persisted(
            std::slice::from_ref(&id_a),
            "proof-call-turn-2",
            Some(2),
            &tasks,
        );

        // Turn 2 starts Task B (pruned branch)
        coord.on_task_started(
            tools::TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: id_b.clone(),
                command: "echo b".into(),
                description: None,
                cwd: None,
                started_at_ms: 200,
                tool_call_id: Some("call-b".into()),
                owner_session_id: None,
            },
            Some(2),
            false,
        );

        // Task started inside synthetic wake whose origin bash call is pruned
        coord.on_task_started(
            tools::TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: id_wake.clone(),
                command: "echo wake".into(),
                description: None,
                cwd: None,
                started_at_ms: 220,
                tool_call_id: Some("call-wake-cut".into()),
                owner_session_id: None,
            },
            Some(1),
            true, // started_in_synthetic_wake!
        );

        // Uncertain task with started_turn_prompt_index: None
        coord.on_task_started(
            tools::TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: "b-task-uncertain".into(),
                command: "echo unc".into(),
                description: None,
                cwd: None,
                started_at_ms: 250,
                tool_call_id: None,
                owner_session_id: None,
            },
            None,
            false,
        );
        coord.set_auto_wake_suppressed(true);
    }

    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert_eq!(report.message, "rewound");

    {
        let coord = coordinator.lock().unwrap();
        // Task B and Uncertain task must be marked DiscardedBranch with origin_branch_active = false
        let task_b = coord.get_task(&id_b).expect("task b exists");
        assert!(
            !task_b.origin_branch_active,
            "expected task b origin_branch_active == false"
        );
        assert_eq!(task_b.delivery, shell::DeliveryState::DiscardedBranch);
        assert!(
            !tasks.record_snapshot(&id_b).unwrap().origin_branch_active,
            "registry origin_branch_active must be false"
        );

        // Synthetic wake task must be marked DiscardedBranch because origin call id was pruned
        let task_wake = coord.get_task(&id_wake).expect("task wake exists");
        assert!(
            !task_wake.origin_branch_active,
            "expected wake task origin_branch_active == false"
        );
        assert_eq!(task_wake.delivery, shell::DeliveryState::DiscardedBranch);
        assert!(
            !tasks
                .record_snapshot(&id_wake)
                .unwrap()
                .origin_branch_active,
            "registry wake task origin_branch_active must be false"
        );

        let task_unc = coord.get_task("b-task-uncertain").expect("task unc exists");
        assert!(
            !task_unc.origin_branch_active,
            "expected uncertain task origin_branch_active == false"
        );
        assert_eq!(task_unc.delivery, shell::DeliveryState::DiscardedBranch);

        // Kept branch Task A had proof stripped -> reset to Pending!
        let task_a = coord.get_task(&id_a).expect("task a exists");
        assert!(
            task_a.origin_branch_active,
            "expected task a origin_branch_active == true"
        );
        assert_eq!(task_a.delivery, shell::DeliveryState::Pending);
        assert!(
            tasks.record_snapshot(&id_a).unwrap().origin_branch_active,
            "registry kept task origin_branch_active must be true"
        );
    }

    // Verify format_runtime_compaction_reminder shows [discarded branch] for pruned tasks
    {
        let snapshots = tasks.record_snapshots();
        let reminder = shell::format_runtime_compaction_reminder(&snapshots, &[])
            .expect("compaction reminder");
        assert!(reminder.contains(&id_b));
        assert!(reminder.contains(&id_wake));
        assert!(reminder.contains("[discarded branch]"));
    }

    // Compacted history case: live indices differ from rewind_history()[..cut] while proof matching survives accurately
    {
        let res_compact = tasks.reserve_capacity().expect("reserve compact task");
        let id_compact = tasks.register_reserved(
            res_compact,
            "echo compact".into(),
            1,
            Arc::new(std::sync::Mutex::new(String::new())),
            None,
        );
        tasks.commit_terminal(
            &id_compact,
            tools::TerminationReason::Exited(0),
            false,
            false,
            None,
        );
        let mut display = serde_json::to_value(tools::ToolDisplayData::Task(tools::TaskDisplay {
            tasks: vec![tools::TaskItem {
                id: id_compact.clone(),
                status: tools::ToolDisplayStatus::Completed { exit_code: Some(0) },
                output: String::new(),
                output_truncated: false,
            }],
        }))
        .unwrap();
        display["executed_tool"] = serde_json::json!({
            "version": 1, "name": "get_task_output", "origin": "builtin", "bridged": false
        });
        let compacted_items = vec![
            ConversationItem::system("system instructions"),
            ConversationItem::system("summary of earlier turns"),
            ConversationItem::user("user message"),
            ConversationItem::assistant(
                "",
                vec![ToolCall {
                    id: "surviving-compacted-proof".into(),
                    name: "get_task_output".into(),
                    arguments: serde_json::json!({"task_id":id_compact}).to_string(),
                }],
            ),
            ConversationItem::ToolResult(protocol::ToolResultItem {
                tool_call_id: "surviving-compacted-proof".into(),
                content: "exit: 0".into(),
                images: vec![],
                ok: Some(true),
                outcome: Some(protocol::InvocationOutcome::Succeeded),
                display: Some(display),
                control: None,
            }),
        ];
        let mut coord = coordinator.lock().unwrap();
        coord.on_task_started(
            tools::TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: id_compact.clone(),
                command: "echo compact".into(),
                description: None,
                cwd: None,
                started_at_ms: 100,
                tool_call_id: None,
                owner_session_id: None,
            },
            Some(1),
            false,
        );
        coord.on_task_completed(tools::TaskCompleteEvent {
            id: id_compact.clone(),
            snapshot: tasks.record_snapshot(&id_compact).unwrap(),
        });
        coord.on_terminal_tool_result_persisted(
            std::slice::from_ref(&id_compact),
            "surviving-compacted-proof",
            Some(1),
            &tasks,
        );

        // on_rewind_committed against compacted items where indices shifted still matches proof by identity
        coord.on_rewind_committed(2, &compacted_items, &tasks);
        let task_c = coord.get_task(&id_compact).unwrap();
        assert!(task_c.origin_branch_active);
        assert!(matches!(
            task_c.delivery,
            shell::DeliveryState::Delivered { .. }
        ));
    }

    // Now unsuppress auto wake and verify re-delivery on surviving branch
    coordinator.lock().unwrap().set_auto_wake_suppressed(false);
    let (draft, batch_ids) = coordinator
        .lock()
        .unwrap()
        .reserve_next_batch(10, 1000)
        .expect("can reserve on surviving branch");
    assert_eq!(batch_ids, vec![id_a.as_str()]);
    assert_eq!(draft.entries[0].task_id, id_a.as_str());
}

#[tokio::test]
async fn rewind_succeeds_even_when_reset_pushes_undelivered_to_or_above_256_blocking_only_new_admissions(
) {
    let spawned = spawn_allowed(vec![
        completed_text("turn 1"),
        completed_text("turn 2"),
        completed_text("wake response"),
    ])
    .await;
    prompt_and_wait(&spawned.handle, "p1", "one").await;
    prompt_and_wait(&spawned.handle, "p2", "two").await;

    let tasks = spawned.handle.tasks().expect("tasks registry");
    let coordinator = spawned.handle.tasks_coordinator();

    {
        let mut coord = coordinator.lock().unwrap();
        coord.on_task_started(
            tools::TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: "b-task-a".into(),
                command: "echo a".into(),
                description: None,
                cwd: None,
                started_at_ms: 100,
                tool_call_id: Some("call-a".into()),
                owner_session_id: None,
            },
            Some(1),
            false,
        );
        coord.on_task_completed(tools::TaskCompleteEvent {
            id: "b-task-a".into(),
            snapshot: tools::TaskRecordSnapshot {
                provenance: None,
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: "b-task-a".into(),
                command: "echo a".into(),
                description: None,
                cwd: None,
                owner_session_id: None,
                owner_agent_path: None,
                tool_call_id: Some("call-a".into()),
                started_at_ms: 100,
                finished_at_ms: Some(150),
                phase: tools::TaskPhase::Terminal,
                termination: Some(tools::TerminationReason::Exited(0)),
                cleanup_unconfirmed: false,
                output_drain_incomplete: false,
                log_availability: tools::LogAvailability::Available,
                output_bytes: 2,
                tail_preview: "a\n".into(),
                observed: None,
                needs_model_delivery: true,
                origin_branch_active: true,
            },
        });
        coord.on_terminal_tool_result_persisted(
            &["b-task-a".into()],
            "proof-call-turn-2",
            Some(2),
            &tasks,
        );
    }
    assert_eq!(coordinator.lock().unwrap().pending_count(), 0);

    // Fill undelivered count up to 256
    while tasks.undelivered_count() < tools::MAX_UNDELIVERED_TASKS {
        tasks.force_reclaim_undelivered_slot(&format!("b-filler-{}", tasks.undelivered_count()));
    }
    assert_eq!(tasks.undelivered_count(), 256);

    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert_eq!(report.message, "rewound");

    // Task A re-delivered on surviving branch!
    let items = spawned.chat.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(item, ConversationItem::BackgroundTaskNotice(n) if n.entries.iter().any(|e| e.task_id == "b-task-a"))));

    // New admissions blocked because undelivered >= 256
    assert!(tasks.reserve_capacity().is_err());
}

#[tokio::test]
async fn rewind_with_background_task_taint_returns_advisory_taint_and_does_not_block() {
    let spawned = spawn_allowed(vec![completed_text("turn 1"), completed_text("turn 2")]).await;
    prompt_and_wait(&spawned.handle, "p1", "one").await;
    prompt_and_wait(&spawned.handle, "p2", "two").await;

    let points_path = rewind_points_path(&spawned.cwd.join("session.jsonl"));
    let mut points = load_points(&points_path).await.unwrap();
    if let Some(p) = points.last_mut() {
        p.taints.push(chat::rewind::CheckpointTaint::BackgroundTask);
    }
    chat::rewind::rewrite_points_atomic(&points_path, &points)
        .await
        .unwrap();

    let report = rewind_and_wait(&spawned.handle, Some(2)).await;
    assert_eq!(report.message, "rewound");
    assert!(report
        .taints
        .contains(&chat::rewind::CheckpointTaint::BackgroundTask));
}

#[tokio::test]
async fn session_delete_stops_admissions_shuts_down_concurrently_quiesces_logs_and_deletes_sidecar_first(
) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();

    // 1. Session with unconfirmed cleanup: shutdown_with_report() returns unconfirmed IDs cleanly,
    // and handle.shutdown() preserves Result<(), String> compat.
    let session_shutdown_path = cwd.join("session_shutdown.jsonl");
    let chat_shutdown = ChatStateHandle::spawn(session_shutdown_path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler1, _) = scripted_handle(vec![completed_text("ok")]);
    let handle_shutdown = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler1,
        chat_shutdown.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );

    let tasks_shutdown = handle_shutdown.tasks().expect("tasks registry");
    let store_shutdown = tasks_shutdown.log_store().expect("log store");
    let task_id_shutdown = tasks_shutdown.insert_test_task(
        "sleep 60",
        Arc::new(std::sync::Mutex::new(String::new())),
        tools::TaskStatus::Running,
    );
    store_shutdown.register_task(&task_id_shutdown, None);
    store_shutdown.append_chunk(&task_id_shutdown, b"in-flight task logs\n");
    tasks_shutdown.mark_cleanup_unconfirmed(&task_id_shutdown);

    let shutdown_task_dir = tools::task_dir_for(&session_shutdown_path);
    assert!(shutdown_task_dir.exists());

    // shutdown_with_report returns unconfirmed IDs cleanly:
    let report = handle_shutdown
        .shutdown_with_report()
        .await
        .expect("shutdown report");
    assert!(report
        .cleanup_unconfirmed_task_ids
        .contains(&task_id_shutdown));

    // Subsequent or concurrent shutdown() preserves Result<(), String> compat:
    assert_eq!(handle_shutdown.shutdown().await, Ok(()));

    // Admissions are closed immediately on shutdown:
    assert!(
        tasks_shutdown.reserve_capacity().is_err(),
        "admissions must be closed"
    );

    // 2. Session delete with unconfirmed cleanup fails, preserving session files and sidecar for retry:
    let session_del_unconf_path = cwd.join("session_del_unconf.jsonl");
    let chat_del_unconf = ChatStateHandle::spawn(session_del_unconf_path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler_del, _) = scripted_handle(vec![completed_text("ok")]);
    let handle_del_unconf = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler_del,
        chat_del_unconf.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );

    let tasks_del_unconf = handle_del_unconf.tasks().expect("tasks registry");
    let store_del_unconf = tasks_del_unconf.log_store().expect("log store");
    let task_id_del_unconf = tasks_del_unconf.insert_test_task(
        "sleep unconfirmed",
        Arc::new(std::sync::Mutex::new(String::new())),
        tools::TaskStatus::Running,
    );
    store_del_unconf.register_task(&task_id_del_unconf, None);
    store_del_unconf.append_chunk(&task_id_del_unconf, b"in-flight logs\n");
    tasks_del_unconf.mark_cleanup_unconfirmed(&task_id_del_unconf);

    let del_unconf_task_dir = tools::task_dir_for(&session_del_unconf_path);
    assert!(del_unconf_task_dir.exists());

    // Delete fails with error naming the unconfirmed task:
    let del_err = handle_del_unconf
        .delete()
        .await
        .expect_err("delete must fail when unconfirmed tasks exist");
    assert!(
        del_err.contains(&task_id_del_unconf),
        "error must name unconfirmed task: {del_err}"
    );

    // Admissions are closed immediately on delete attempt:
    assert!(
        tasks_del_unconf.reserve_capacity().is_err(),
        "admissions must be closed"
    );

    // Session files and sidecar are preserved for retry when delete fails:
    assert!(
        session_del_unconf_path.exists(),
        "session jsonl must be preserved when delete fails"
    );
    assert!(
        del_unconf_task_dir.exists(),
        "sidecar task dir must be preserved when delete fails"
    );

    // 3. Non-delete close: shutdown() quiesces log writer cleanly and preserves sidecar for restart:
    let session_close_path = cwd.join("session_close.jsonl");
    let chat_close = ChatStateHandle::spawn(session_close_path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler2, _) = scripted_handle(vec![completed_text("ok")]);
    let handle_close = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler2,
        chat_close.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );

    let tasks_close = handle_close.tasks().expect("tasks registry");
    let store_close = tasks_close.log_store().expect("log store");
    let task_id_close = tasks_close.insert_test_task(
        "echo close",
        Arc::new(std::sync::Mutex::new(String::new())),
        tools::TaskStatus::Exited(0),
    );
    store_close.register_task(&task_id_close, None);
    store_close.append_chunk(&task_id_close, b"persisted logs on close\n");

    let close_task_dir = tools::task_dir_for(&session_close_path);
    assert!(close_task_dir.exists());

    handle_close.shutdown().await.expect("clean shutdown");
    assert!(
        session_close_path.exists(),
        "session file must remain after non-delete shutdown"
    );
    assert!(
        close_task_dir.exists(),
        "task sidecar must remain after non-delete shutdown"
    );

    // 4. Clean session delete: stops admissions, shuts down, quiesces writer, and deletes sidecar first then jsonl:
    let session_clean_path = cwd.join("session_clean.jsonl");
    let chat_clean = ChatStateHandle::spawn(session_clean_path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler3, _) = scripted_handle(vec![completed_text("ok")]);
    let handle_clean = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler3,
        chat_clean.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(),
    );

    let tasks_clean = handle_clean.tasks().expect("tasks registry");
    let store_clean = tasks_clean.log_store().expect("log store");
    let task_id_clean = tasks_clean.insert_test_task(
        "echo clean",
        Arc::new(std::sync::Mutex::new(String::new())),
        tools::TaskStatus::Exited(0),
    );
    store_clean.register_task(&task_id_clean, None);
    store_clean.append_chunk(&task_id_clean, b"logs before clean delete\n");

    let clean_task_dir = tools::task_dir_for(&session_clean_path);
    assert!(clean_task_dir.exists());

    handle_clean.delete().await.expect("clean delete succeeds");

    assert!(
        tasks_clean.reserve_capacity().is_err(),
        "admissions must be closed after delete"
    );
    assert!(
        !clean_task_dir.exists(),
        "sidecar task dir must be deleted on clean delete"
    );
    assert!(
        !session_clean_path.exists(),
        "session jsonl must be deleted on clean delete"
    );
}
