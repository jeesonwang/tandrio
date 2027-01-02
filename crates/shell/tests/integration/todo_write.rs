use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chat::ChatStateHandle;
use protocol::{ApiBackend, ConversationItem, ProviderScope, ToolCall};
use sampler::scripted_handle;
use schemars::JsonSchema;
use serde::Deserialize;
use shell::session::tool_calls::{execute_tool_calls, ToolBatch};
use shell::{session_event_channel, SessionEvent, TurnCtx, TurnOutcome};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tools::implementations::todo::format_tool_result;
use tools::{
    AtomicPermission, BashEnforcement, PermissionPolicy, SessionPolicy, TodoItem, TodoListSnapshot,
    TodoStatus, Tool, ToolBridge, ToolContext, ToolRunResult,
};

fn empty_policy() -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(&[]).unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

async fn turn_ctx(
    cwd: PathBuf,
    bridge: Arc<ToolBridge>,
) -> (TurnCtx, ChatStateHandle, shell::SessionEventReceiver) {
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let (events, rx) = session_event_channel();
    *bridge.shell_state().lock().expect("shell cwd") = tools::ShellState::new(cwd.clone());
    let ctx = TurnCtx {
        workspace: None,
        sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
        sampler,
        current_request_id: Arc::new(std::sync::Mutex::new(None)),
        chat: chat.clone(),
        bridge,
        permission: Arc::new(AtomicPermission::allow_all()),
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
        policy: empty_policy(),
        events,
        max_turns: None,
        rewind: Arc::new(shell::RewindState::new(cwd.join("session.jsonl"))),
        compact: shell::CompactPolicy::new(),
        cwd,
        extensions: shell::ExtensionOps::disabled(),
        cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
        test_hooks: Default::default(),
        accepts_images: true,
        routes: Vec::new(),
        default_thinking_level: protocol::ThinkingLevel::Medium,
        route_name: String::new(),
        reasoning: false,
        thinking_level: TurnCtx::idle_thinking_level(),
        thinking_map: std::collections::BTreeMap::new(),
        sampling_blocked: false,
        startup_route: None,
        live_route: None,
        steer_note: shell::INTERJECTION_NOTE,
        resume_queue_after_cancel: false,
        changes: None,
        executor_session_id: String::new(),
        change_turn: shell::TurnCtx::idle_change_turn(),
        background_task_auto_wake: true,
        finish_policy: tools::FinishPolicy::InteractiveRoot,
        tasks_coordinator: TurnCtx::idle_tasks_coordinator(),
        inbox_drainer: None,
        turn_key: None,
        current_turn_id: TurnCtx::idle_current_turn_id(),
        live_root_policy: None,
        caller_taint: None,
        event_correlation: None,
        tandrio_home: None,
        protected_skill_roots: Vec::new(),
        repo_root: None,
        auto_title_enabled: false,
        aux_model: TurnCtx::idle_aux_model(),
        effort_auto: TurnCtx::idle_effort_auto(),
        agents_md_enabled: true,
        discovery_files: None,
        role_catalog: TurnCtx::idle_role_catalog(),
        system_prompt_spec: None,
        agents_md_dirty: TurnCtx::idle_agents_md_dirty(),
        agents_md_dirty_epoch: TurnCtx::idle_agents_md_dirty_epoch(),
        request_surfaces: TurnCtx::idle_request_surfaces(),
        inherited_fork_surface: None,
        workspace_trust_source: None,
        pending_approval_guidance: TurnCtx::idle_pending_approval_guidance(),
        context_state: Default::default(),
    };
    (ctx, chat, rx)
}

async fn run(arguments: &str, id: &str, ctx: &TurnCtx, cancel: &CancellationToken) -> ToolBatch {
    let tools = ctx.bridge.snapshot();
    execute_tool_calls(
        vec![ToolCall {
            id: id.into(),
            name: "todo_write".into(),
            arguments: arguments.into(),
        }],
        ctx,
        cancel,
        &tools,
    )
    .await
}

#[derive(Debug, Deserialize, JsonSchema)]
struct StagedTodoArgs {
    id: String,
}

struct StagedTodoTool {
    written: Arc<Mutex<Vec<String>>>,
    delay_first: bool,
    after_write: Option<(Arc<Notify>, Arc<Notify>)>,
}

#[async_trait]
impl Tool for StagedTodoTool {
    type Args = StagedTodoArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "todo_write"
    }

    fn description(&self) -> &'static str {
        "controlled todo writer for coordinator tests"
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        if self.delay_first && args.id == "a" {
            sleep(Duration::from_millis(100)).await;
        }
        let snapshot = {
            let mut written = self.written.lock().expect("written todos");
            written.push(args.id);
            TodoListSnapshot {
                generation: written.len() as u64,
                items: written
                    .iter()
                    .map(|id| TodoItem {
                        id: id.clone(),
                        content: id.clone(),
                        status: TodoStatus::Pending,
                    })
                    .collect(),
            }
        };
        if let Some((written, release)) = &self.after_write {
            let released = release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            written.notify_one();
            released.await;
        }
        ToolRunResult::new(true, rendered(&snapshot.items), "todos").with_todo_list(snapshot)
    }
}

#[tokio::test]
async fn todo_write_success_emits_snapshot_before_finish() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let (ctx, chat, mut rx) = turn_ctx(dir.path().to_path_buf(), bridge).await;
    let cancel = CancellationToken::new();
    let batch = run(
        r#"{"todos":[{"id":"a","content":"read"},{"id":"b","content":"paint"}]}"#,
        "c1",
        &ctx,
        &cancel,
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue));
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    let update = events.iter().find_map(|event| match event {
        SessionEvent::TodosUpdated {
            items, prompt_text, ..
        } => Some((items, prompt_text)),
        _ => None,
    });
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolStarted { name, summary, .. }
            if name == "todo_write" && summary == "todos"
    )));
    let (items, prompt_text) = update.expect("TodosUpdated");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].id, "a");
    assert_eq!(prompt_text.as_str(), format_tool_result(&[], items));
    let update_at = events
        .iter()
        .position(|event| matches!(event, SessionEvent::TodosUpdated { .. }))
        .unwrap();
    let finish_at = events
        .iter()
        .position(
            |event| matches!(event, SessionEvent::ToolFinished { call_id, .. } if call_id == "c1"),
        )
        .unwrap();
    assert!(update_at < finish_at);

    let second = run(
        r#"{"todos":[{"id":"a","content":"read","status":"in_progress"},{"id":"b","content":"paint","status":"pending"}]}"#,
        "c2",
        &ctx,
        &cancel,
    )
    .await;
    assert!(matches!(second, ToolBatch::Continue));
    assert_eq!(
        ctx.bridge.todo_items()[0].status,
        tools::TodoStatus::InProgress
    );
    assert_eq!(ctx.bridge.todo_items()[0].content, "read");

    let stored = chat.items().await.unwrap();
    let bodies: Vec<_> = stored
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(bodies[0].as_str(), format_tool_result(&[], items));
}

#[tokio::test]
async fn todo_write_duplicate_does_not_emit_or_change_state() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let (ctx, _chat, mut rx) = turn_ctx(dir.path().to_path_buf(), bridge).await;
    let cancel = CancellationToken::new();
    run(
        r#"{"todos":[{"id":"a","content":"read"}]}"#,
        "c1",
        &ctx,
        &cancel,
    )
    .await;
    while rx.try_recv().is_ok() {}
    let batch = run(
        r#"{"todos":[{"id":"b","content":"one"},{"id":"b","content":"two"}]}"#,
        "c2",
        &ctx,
        &cancel,
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue));
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert!(!events
        .iter()
        .any(|event| matches!(event, SessionEvent::TodosUpdated { .. })));
    assert_eq!(ctx.bridge.todo_items().len(), 1);
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolFinished { ok: false, preview, .. }
            if preview.contains("Duplicate todo ID")
    )));
}

fn rendered(items: &[tools::TodoItem]) -> String {
    let mut out = String::new();
    for item in items {
        out.push_str(&format!(
            "- [{}] {}: {}\n",
            item.status.as_str(),
            item.id,
            item.content
        ));
    }
    if out.is_empty() {
        "No tasks currently tracked.".to_string()
    } else {
        out
    }
}

#[tokio::test]
async fn todo_write_batch_keeps_each_snapshot_with_its_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let (ctx, chat, mut rx) = turn_ctx(dir.path().to_path_buf(), bridge).await;
    let cancel = CancellationToken::new();
    let tools = ctx.bridge.snapshot();
    let batch = execute_tool_calls(
        vec![
            ToolCall {
                id: "c1".into(),
                name: "todo_write".into(),
                arguments: r#"{"todos":[{"id":"a","content":"one"}]}"#.into(),
            },
            ToolCall {
                id: "c2".into(),
                name: "todo_write".into(),
                arguments: r#"{"todos":[{"id":"b","content":"two"}]}"#.into(),
            },
        ],
        &ctx,
        &cancel,
        &tools,
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue));
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    let updates: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::TodosUpdated {
                items,
                prompt_text,
                generation,
            } => Some((items, prompt_text, *generation)),
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].1.as_str(), format_tool_result(&[], updates[0].0));
    assert_eq!(
        updates[1].1.as_str(),
        format_tool_result(updates[0].0, updates[1].0)
    );
    let (_, _, newest) = updates
        .iter()
        .max_by_key(|(_, _, generation)| *generation)
        .unwrap();
    let latest = updates
        .iter()
        .find(|(_, _, generation)| generation == newest)
        .unwrap();
    assert_eq!(latest.0.as_slice(), ctx.bridge.todo_items().as_slice());
    let stored = chat.items().await.unwrap();
    let bodies: Vec<_> = stored
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(bodies.len(), 2);
    assert!(bodies.iter().any(|body| body.contains("one")));
    assert!(bodies.iter().any(|body| body.contains("two")));
    assert!(bodies.iter().all(|body| !body.contains("[truncated")));
}

#[tokio::test]
async fn todo_write_batch_applies_calls_in_model_result_order() {
    let dir = tempfile::tempdir().unwrap();
    let written = Arc::new(Mutex::new(Vec::new()));
    let mut bridge = ToolBridge::new();
    bridge.register(StagedTodoTool {
        written: Arc::clone(&written),
        delay_first: true,
        after_write: None,
    });
    let (ctx, chat, mut rx) = turn_ctx(dir.path().to_path_buf(), Arc::new(bridge)).await;
    let batch = execute_tool_calls(
        vec![
            ToolCall {
                id: "c1".into(),
                name: "todo_write".into(),
                arguments: r#"{"id":"a"}"#.into(),
            },
            ToolCall {
                id: "c2".into(),
                name: "todo_write".into(),
                arguments: r#"{"id":"b"}"#.into(),
            },
        ],
        &ctx,
        &CancellationToken::new(),
        &ctx.bridge.snapshot(),
    )
    .await;
    assert!(matches!(batch, ToolBatch::Continue));
    assert_eq!(*written.lock().unwrap(), ["a", "b"]);
    let updates: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            SessionEvent::TodosUpdated {
                items, generation, ..
            } => Some((items, generation)),
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].1, 1);
    assert_eq!(updates[0].0[0].id, "a");
    assert_eq!(updates[1].1, 2);
    assert_eq!(updates[1].0[1].id, "b");
    let stored = chat.items().await.unwrap();
    let bodies: Vec<_> = stored
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(bodies, [rendered(&updates[0].0), rendered(&updates[1].0)]);
}

#[tokio::test]
async fn cancelling_after_todo_write_preserves_its_result_and_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let written = Arc::new(Mutex::new(Vec::new()));
    let wrote = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut bridge = ToolBridge::new();
    bridge.register(StagedTodoTool {
        written: Arc::clone(&written),
        delay_first: false,
        after_write: Some((Arc::clone(&wrote), Arc::clone(&release))),
    });
    let (ctx, chat, mut rx) = turn_ctx(dir.path().to_path_buf(), Arc::new(bridge)).await;
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let mut task =
        tokio::spawn(async move { run(r#"{"id":"a"}"#, "c1", &ctx, &task_cancel).await });
    timeout(Duration::from_secs(2), wrote.notified())
        .await
        .expect("todo write reached its post-write wait");
    cancel.cancel();
    let premature = timeout(Duration::from_millis(100), &mut task).await;
    release.notify_one();
    assert!(premature.is_err(), "the written call must not be aborted");
    let batch = timeout(Duration::from_secs(2), task)
        .await
        .expect("todo write completes after release")
        .expect("tool batch task");
    assert!(matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)));
    assert_eq!(*written.lock().unwrap(), ["a"]);
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::TodosUpdated { items, .. } if items.len() == 1 && items[0].id == "a"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ToolFinished { call_id, ok: true, .. } if call_id == "c1"
    )));
    let stored = chat.items().await.unwrap();
    assert!(stored.iter().any(|item| matches!(
        item,
        ConversationItem::ToolResult(result)
            if result.tool_call_id == "c1" && result.ok == Some(true)
                && result.content == "- [pending] a: a\n"
    )));
}

#[tokio::test]
async fn todo_write_keeps_the_middle_of_a_long_list() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(ToolBridge::mvp());
    let (ctx, chat, mut rx) = turn_ctx(dir.path().to_path_buf(), bridge).await;
    let cancel = CancellationToken::new();
    let mut body = "x".repeat(20_000);
    body.replace_range(10_000..10_006, "MIDDLE");
    let arguments = serde_json::json!({
        "todos": [{"id": "a", "content": body.clone()}]
    })
    .to_string();
    let batch = run(&arguments, "c1", &ctx, &cancel).await;
    assert!(matches!(batch, ToolBatch::Continue));
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    let (items, prompt_text) = events
        .iter()
        .find_map(|event| match event {
            SessionEvent::TodosUpdated {
                items, prompt_text, ..
            } => Some((items, prompt_text)),
            _ => None,
        })
        .expect("TodosUpdated");
    assert!(prompt_text.contains("MIDDLE"), "{prompt_text}");
    assert!(!prompt_text.contains("[truncated"));
    assert_eq!(items[0].content, body);
    let stored = chat.items().await.unwrap();
    let persisted = stored.iter().find_map(|item| match item {
        ConversationItem::ToolResult(result) => Some(result.content.as_str()),
        _ => None,
    });
    let persisted = persisted.expect("tool result");
    assert!(persisted.contains("MIDDLE"));
    assert!(!persisted.contains("[truncated"));
}
