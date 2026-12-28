use crate::temp_session::TempSession;
use std::sync::Arc;
use std::time::Duration;

use chat::ChatStateHandle;
use protocol::{ApiBackend, ConversationResponse, ProviderScope, TokenUsage, UsageCompleteness};
use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{
    AgentHost, FollowUpRoute, SessionCommand, SessionEvent, SessionEventReceiver, SessionHandle,
    SessionOperation, SessionWiring, TurnOutcome,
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

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn compacted_summary(marker: &str) -> String {
    format!(
        "<summary>\n{marker}\n{}\n</summary>",
        sampler::scripted::summary_body(500)
    )
}

fn completed_compact_summary(marker: &str) -> ScriptedResponse {
    completed_text(&compacted_summary(marker))
}

async fn spawn_session(scripts: Vec<ScriptedResponse>) -> TempSession {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    TempSession::new(handle, dir)
}

fn complete_usage(total: u64) -> TokenUsage {
    TokenUsage {
        total_tokens: Some(total),
        completeness: UsageCompleteness::Complete,
        ..Default::default()
    }
}

async fn spawn_resumed_session(path: std::path::PathBuf) -> SessionHandle {
    let cwd = path.parent().expect("session jsonl parent").to_path_buf();
    let chat = ChatStateHandle::load(path, "sys".into()).await.unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    )
}

async fn prompt(handle: &SessionHandle, id: &str, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: id.into(),
        text: text.into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    rx.await.unwrap()
}

#[tokio::test]
async fn turn_end_emits_usage_before_turn_ended() {
    let handle = spawn_session(vec![completed_text("hi")]).await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt(&handle, "p1", "hello").await;
    let mut saw_usage = false;
    let mut usage_before_end = false;
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        match event {
            SessionEvent::Usage { used_tokens, .. } => {
                assert!(used_tokens > 0);
                saw_usage = true;
            }
            SessionEvent::TurnEnded { .. } => {
                usage_before_end = saw_usage;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_usage, "expected Usage");
    assert!(usage_before_end, "Usage must precede TurnEnded");
}

#[tokio::test]
async fn get_items_returns_system_and_user() {
    let handle = spawn_session(vec![completed_text("hi")]).await;
    let _events = handle.subscribe().unwrap();
    let _ = prompt(&handle, "p1", "hello").await;
    let items = handle.items().await.expect("items");
    assert!(items
        .iter()
        .any(|item| matches!(item, protocol::ConversationItem::User(_))));
}

#[tokio::test]
async fn get_items_answers_while_turn_hangs() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let handle = spawn_session(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("later", vec![]),
        }],
    }])
    .await;
    let _events = handle.subscribe().unwrap();
    let (tx, _rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "hang".into(),
        text: "wait".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn started");
    let items = timeout(Duration::from_secs(1), handle.items())
        .await
        .expect("GetItems must not wait for the turn")
        .expect("items ok");
    assert!(!items.is_empty());
    release.notify_one();
}

#[tokio::test]
async fn compact_success_emits_usage_and_summary() {
    let scripts = vec![
        completed_text("a"),
        completed_text("b"),
        completed_text("c"),
        completed_compact_summary("summary"),
    ];
    let handle = spawn_session(scripts).await;
    let mut ev = handle.subscribe().unwrap();
    let dropped_context = "one ".repeat(2_000);
    let _ = prompt(&handle, "1", &dropped_context).await;
    let _ = prompt(&handle, "2", "two").await;
    let _ = prompt(&handle, "3", "three").await;
    while ev.try_recv().is_ok() {}
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let compacted = rx.await.unwrap().expect("compact command");
    assert!(compacted, "three completed turns must compact");
    let mut saw_usage = false;
    let mut summary = None;
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        match event {
            SessionEvent::Usage { .. } => saw_usage = true,
            SessionEvent::CompactionCompleted {
                elapsed,
                before_tokens,
                after_tokens,
            } => {
                summary = Some((elapsed, before_tokens, after_tokens));
                break;
            }
            _ => {}
        }
    }
    assert!(saw_usage, "compact success must emit Usage");
    let (elapsed, before_tokens, after_tokens) =
        summary.expect("compact success must emit CompactionCompleted");
    assert!(elapsed <= Duration::from_secs(2));
    assert!(
        before_tokens > after_tokens,
        "compaction must report a smaller context: {before_tokens} -> {after_tokens}"
    );
}

#[tokio::test]
async fn rewind_success_emits_usage() {
    let handle = spawn_session(vec![completed_text("hi")]).await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt(&handle, "p1", "hello").await;
    while ev.try_recv().is_ok() {}
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    let report = rx.await.unwrap();
    assert_eq!(report.message, "rewound");
    let mut saw = false;
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        if matches!(event, SessionEvent::Usage { .. }) {
            saw = true;
            break;
        }
    }
    assert!(saw, "rewind success must emit Usage");
}

#[tokio::test]
async fn pc_observe_resume_emits_usage_from_sidecar_without_a_new_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("remember me".into()).await.unwrap();
    for (input, cached) in [(300, 75), (100, 25)] {
        let anchor = chat::RequestAnchor {
            item_count: chat.items().await.unwrap().len() as u64,
            history_epoch: chat.history_epoch().await.unwrap(),
            notice_seq: 0,
        };
        chat.commit_sample(
            anchor,
            vec![protocol::ConversationItem::assistant("response", vec![])],
            TokenUsage {
                input_tokens: Some(input),
                cached_input_tokens: Some(cached),
                completeness: UsageCompleteness::Partial,
                ..Default::default()
            },
            "",
        )
        .await
        .unwrap();
    }
    chat.record_usage(Some(complete_usage(4_200)))
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);

    let meta = chat::usage::read_meta(&chat::usage::meta_path_for(&path))
        .unwrap()
        .expect("saved session usage");
    assert_eq!(meta.usage.authoritative_total, Some(4_200));
    let handle = spawn_resumed_session(path).await;
    let mut ev = handle.subscribe().unwrap();
    let mut saw = None;
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        if matches!(event, SessionEvent::Usage { .. }) {
            saw = event.usage();
            break;
        }
    }
    // Resume restores cache counters without a matching request projection.
    let report = handle.context_snapshot().await.unwrap();
    let estimate = report.estimate.expect("visible resumed request");
    assert!(estimate > 0);
    assert_ne!(estimate, 4_200);
    assert!(!report.provider);
    assert_eq!(report.used, Some(estimate));
    assert_eq!(
        saw,
        Some((
            estimate,
            shell::CacheUsageSnapshot {
                last_input_tokens: Some(100),
                last_cached_input_tokens: Some(25),
                total_input_tokens: 400,
                total_cached_input_tokens: 100,
                ..Default::default()
            }
        )),
        "resume must emit projected usage and restored cache counters before any new turn"
    );
}

fn drain_pending(ev: &mut SessionEventReceiver) -> Vec<SessionEvent> {
    let mut events = Vec::new();
    while let Ok(event) = ev.try_recv() {
        events.push(event);
    }
    events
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

fn assert_started_then_finished(events: &[SessionEvent], want: SessionOperation) {
    assert_eq!(
        operation_marks(events, want),
        ["started", "finished"],
        "expected exactly one {want:?} started/finished pair, events={events:?}"
    );
}

fn assert_started_usage_finished(events: &[SessionEvent], want: SessionOperation) {
    assert_started_then_finished(events, want);
    let mut phase = 0u8;
    for event in events {
        match event {
            SessionEvent::OperationStarted { operation } if *operation == want => phase = 1,
            SessionEvent::Usage { .. } if phase == 1 => phase = 2,
            SessionEvent::OperationFinished { operation } if *operation == want => {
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
async fn operation_compact_success_emits_started_usage_finished() {
    let scripts = vec![
        completed_text("a"),
        completed_text("b"),
        completed_text("c"),
        completed_compact_summary("summary"),
    ];
    let handle = spawn_session(scripts).await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt(&handle, "1", &"one ".repeat(150)).await;
    let _ = prompt(&handle, "2", "two").await;
    let _ = prompt(&handle, "3", "three").await;
    while ev.try_recv().is_ok() {}
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let compacted = rx.await.unwrap().expect("compact command");
    assert!(compacted, "three completed turns must compact");
    let events = drain_pending(&mut ev);
    assert_started_usage_finished(&events, SessionOperation::Compacting);
}

#[tokio::test]
async fn operation_compact_cancel_emits_started_finished_pair() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let handle = spawn_session(vec![
        completed_text("a"),
        completed_text("b"),
        completed_text("c"),
        ScriptedResponse::Gated {
            started: started.clone(),
            release,
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("summary", vec![]),
            }],
        },
    ])
    .await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt(&handle, "1", &"one ".repeat(150)).await;
    let _ = prompt(&handle, "2", "two").await;
    let _ = prompt(&handle, "3", "three").await;
    while ev.try_recv().is_ok() {}

    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("compact sampling should start");

    let (cancel_tx, cancel_rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("compact cancel ack timed out")
        .unwrap();
    let compacted = timeout(Duration::from_secs(2), rx)
        .await
        .expect("compact reply timed out")
        .unwrap();
    assert_eq!(compacted, Err("compact cancelled".into()));

    let events = drain_pending(&mut ev);
    assert_started_then_finished(&events, SessionOperation::Compacting);
}

#[tokio::test]
async fn operation_compact_nothing_to_compact_emits_no_operation_events() {
    let handle = spawn_session(vec![completed_text("unused")]).await;
    let mut ev = handle.subscribe().unwrap();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let compacted = rx.await.unwrap().expect("compact command");
    assert!(!compacted, "empty session must not compact");
    let events = drain_pending(&mut ev);
    assert!(
        operation_marks(&events, SessionOperation::Compacting).is_empty(),
        "NothingToCompact must not emit operation events, events={events:?}"
    );
}

#[tokio::test]
async fn operation_rewind_error_emits_started_finished_pair() {
    let handle = spawn_session(vec![completed_text("unused")]).await;
    let mut ev = handle.subscribe().unwrap();
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    let report = rx.await.unwrap();
    assert_eq!(report.message, "no rewind points recorded yet");
    let events = drain_pending(&mut ev);
    assert_started_then_finished(&events, SessionOperation::Rewinding);
}

#[tokio::test]
async fn operation_rewind_busy_emits_no_operation_events() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let handle = spawn_session(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("later", vec![]),
        }],
    }])
    .await;
    let mut ev = handle.subscribe().unwrap();
    let (tx, _rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "hang".into(),
        text: "wait".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("turn started");
    while ev.try_recv().is_ok() {}
    let (rw_tx, rw_rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: rw_tx,
    });
    let report = timeout(Duration::from_secs(2), rw_rx)
        .await
        .expect("rewind reply")
        .unwrap();
    assert_eq!(report.message, "a turn or queued prompt is already pending");
    let events = drain_pending(&mut ev);
    assert!(
        operation_marks(&events, SessionOperation::Rewinding).is_empty(),
        "busy rewind must not emit operation events, events={events:?}"
    );
    release.notify_one();
}

#[tokio::test]
async fn compact_then_thinking_turn_emits_no_extra_operation_events() {
    let scripts = vec![
        completed_text("a"),
        completed_text("b"),
        completed_text("c"),
        completed_compact_summary("summary"),
        ScriptedResponse::Events(vec![
            SamplingEvent::ReasoningDelta {
                request_id: String::new(),
                text: "think".into(),
            },
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "after".into(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("after", vec![]),
            },
        ]),
    ];
    let handle = spawn_session(scripts).await;
    let mut ev = handle.subscribe().unwrap();
    let _ = prompt(&handle, "1", &"one ".repeat(150)).await;
    let _ = prompt(&handle, "2", "two").await;
    let _ = prompt(&handle, "3", "three").await;
    while ev.try_recv().is_ok() {}
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    let compacted = rx.await.unwrap().expect("compact command");
    assert!(compacted, "three completed turns must compact");
    let compact_events = drain_pending(&mut ev);
    assert_started_usage_finished(&compact_events, SessionOperation::Compacting);

    let _ = prompt(&handle, "4", "next").await;
    let mut events = Vec::new();
    while let Ok(Some(event)) = timeout(Duration::from_secs(2), ev.recv()).await {
        let ended = matches!(event, SessionEvent::TurnEnded { .. });
        events.push(event);
        if ended {
            break;
        }
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SessionEvent::ReasoningDelta { text } if text == "think")),
        "thinking turn must emit ReasoningDelta, events={events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SessionEvent::TextDelta { text } if text == "after")),
        "thinking turn must emit TextDelta, events={events:?}"
    );
    assert!(
        operation_marks(&events, SessionOperation::Compacting).is_empty(),
        "subsequent thinking turn must not emit extra compact operations, events={events:?}"
    );
    assert!(
        operation_marks(&events, SessionOperation::Rewinding).is_empty(),
        "subsequent thinking turn must not emit rewind operations, events={events:?}"
    );
}
