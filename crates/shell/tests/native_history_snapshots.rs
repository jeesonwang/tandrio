use std::sync::Arc;
use std::time::Duration;

use chat::ChatStateHandle;
use protocol::{ApiBackend, ContentBudget, ConversationItem, ConversationResponse, ProviderScope};
use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{AgentHost, FollowUpRoute, SessionCommand, SessionWiring};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;

#[tokio::test]
async fn native_snapshots_actual_shell_waiting_question_replaces_paid_payload() {
    let dir = tempfile::tempdir().unwrap();
    let budget = ContentBudget::new(1024, 8 * 1024 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        dir.path().join("question.jsonl"),
        "system".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let mut question = ConversationItem::tool_result("call-id", "question body");
    if let ConversationItem::ToolResult(result) = &mut question {
        result.control = Some(protocol::WaitingUserControl {
            version: 1,
            question_id: "question-id".into(),
            call_id: "call-id".into(),
            message: "question?".into(),
            consumed: false,
        });
    }
    chat.push_item(question).await.unwrap();
    let before = chat.items().await.unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("done", vec![]),
        }],
    }]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        agent::AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        Arc::new(tools::AtomicPermission::allow_all()),
        SessionWiring::new(ProviderScope::new(ApiBackend::ChatCompletions, "test", "m")),
    );
    let gate = chat::arm_writer_pause_for_test(&chat.path(), chat::WriterPause::Rewrite);
    let (respond_to, response) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "answer".into(),
        text: "my answer".into(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        respond_to,
    });
    timeout(Duration::from_secs(5), gate.wait_entered())
        .await
        .expect("actual waiting-question replace reaches writer");
    assert!(
        matches!(&before[1], ConversationItem::ToolResult(r) if !r.control.as_ref().unwrap().consumed)
    );
    assert!(
        budget.snapshot().items >= 6,
        "original, reader and mutable command remain funded"
    );
    gate.release();
    let after = handle.items().await.unwrap();
    assert!(
        matches!(&after[1], ConversationItem::ToolResult(r) if r.tool_call_id == "call-id" && r.content == "question body" && r.control.as_ref().is_some_and(|c| c.question_id == "question-id" && c.call_id == "call-id" && c.message == "question?" && c.consumed))
    );
    let (cancel_to, _cancelled) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: true,
        respond_to: cancel_to,
    });
    release.notify_one();
    let _ = timeout(Duration::from_secs(5), response).await.unwrap();
    handle.shutdown().await.unwrap();
    // Dropping the last handle only hands the writer to its reaper. Observe
    // the actual writer join before asserting that its retained history is gone.
    handle.shutdown_history().await.unwrap();
    drop((handle, chat, before));
    assert!(budget.snapshot().items >= after.len());
    drop(after);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

#[tokio::test]
async fn native_request_late_reliable_binding_pays_first_model_copy_on_same_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let budget = ContentBudget::new(4096, protocol::CONNECTION_CONTENT_BYTES);
    // This supported public composition starts a legacy chat, then supplies the
    // connection ledger through the shell's actual reliable wiring.
    let chat = ChatStateHandle::spawn(dir.path().join("late-request.jsonl"), "system".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(vec![ScriptedResponse::Events(vec![
        SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("same ledger done", vec![]),
        },
    ])]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_owned(),
        agent::AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        Arc::new(tools::AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(ApiBackend::ChatCompletions, "test", "m"))
            .with_delivery_policy(shell::EventDeliveryPolicy::Reliable(budget.clone())),
    );
    let mut events = handle.subscribe().unwrap();
    let drain = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            drop(event);
            events.finish_write();
        }
    });
    let body = "late reliable actual request".repeat(64);
    let prompt = handle.submit_prompt(body.clone()).unwrap();
    prompt.accepted.await.unwrap().unwrap();
    let outcome = timeout(Duration::from_secs(3), prompt.completion)
        .await
        .unwrap()
        .unwrap();
    handle.shutdown().await.unwrap();
    // The history writer owns its paid scratch until the actual thread joins.
    handle.shutdown_history().await.unwrap();
    drop((handle, chat));
    drain.await.unwrap();
    assert_eq!(
        outcome,
        shell::TurnOutcome::Completed {
            final_text: "same ledger done".into()
        },
        "late Some wiring must bind chat before its first independent request allocation"
    );
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].belongs_to(&budget));
    assert!(requests[0]
        .items
        .iter()
        .any(|item| matches!(item,ConversationItem::User(u) if u.content==body)));
    assert!(budget.snapshot().bytes >= body.len());
    eprintln!(
        "late reliable retained actual request only: {:?}; {} history rows, {} tools",
        budget.snapshot(),
        requests[0].items.len(),
        requests[0].tools.len()
    );
    probe.requests.lock().unwrap().clear();
    drop(requests);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
}

fn pending_question() -> ConversationItem {
    let mut item = ConversationItem::tool_result("pending-call", "waiting");
    if let ConversationItem::ToolResult(result) = &mut item {
        result.control = Some(protocol::WaitingUserControl {
            version: 1,
            question_id: "pending-question".into(),
            call_id: "pending-call".into(),
            message: "answer?".into(),
            consumed: false,
        });
    }
    item
}

#[tokio::test]
async fn waiting_answer_starts_only_after_rewrite_with_committed_source_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("waiting-start.jsonl");
    let budget = ContentBudget::new(2048, 8 * 1024 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        path.clone(),
        "system".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    chat.push_item(pending_question()).await.unwrap();
    let old_epoch = chat.history_epoch().await.unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("answer complete", vec![]),
        }],
    }]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        agent::AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        Arc::new(tools::AtomicPermission::allow_all()),
        SessionWiring::new(ProviderScope::new(ApiBackend::ChatCompletions, "test", "m"))
            .with_delivery_policy(shell::EventDeliveryPolicy::Reliable(budget)),
    );
    let mut events = handle.subscribe().unwrap();
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::Rewrite);
    let (respond_to, response) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "answer".into(),
        text: "my answer".into(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        respond_to,
    });
    timeout(Duration::from_secs(5), gate.wait_entered())
        .await
        .expect("waiting rewrite must reach the real writer");
    let mut observed_epoch = None;
    while let Ok(Some(event)) = timeout(Duration::from_millis(100), events.recv()).await {
        if matches!(event, shell::SessionEvent::PromptStarted { .. }) {
            observed_epoch = events
                .processing_source(events.last_write_token())
                .map(|source| source.display_source().history_epoch);
        }
        events.finish_write();
    }
    let published_before_commit = observed_epoch.is_some();
    gate.release();
    if observed_epoch.is_none() {
        observed_epoch = Some(
            timeout(Duration::from_secs(5), async {
                loop {
                    let event = events.recv().await.expect("session event stream");
                    let epoch = if matches!(event, shell::SessionEvent::PromptStarted { .. }) {
                        Some(
                            events
                                .processing_source(events.last_write_token())
                                .expect("reliable prompt source")
                                .display_source()
                                .history_epoch,
                        )
                    } else {
                        None
                    };
                    events.finish_write();
                    if let Some(epoch) = epoch {
                        break epoch;
                    }
                }
            })
            .await
            .expect("answer prompt starts after history commit"),
        );
    }
    let committed_epoch = chat.history_epoch().await.unwrap();
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("real sampler starts");
    release.notify_one();
    let _ = timeout(Duration::from_secs(5), response).await.unwrap();
    handle.send(SessionCommand::ReleaseTurn {
        prompt_id: "answer".into(),
    });
    handle.shutdown().await.unwrap();
    handle.shutdown_history().await.unwrap();
    assert_eq!(committed_epoch, old_epoch + 1);
    assert!(
        !published_before_commit,
        "PromptStarted was published before the waiting question rewrite committed"
    );
    assert_eq!(
        observed_epoch,
        Some(committed_epoch),
        "the accepted turn must use the committed question history epoch"
    );
}

#[tokio::test]
async fn waiting_answer_rewrite_failure_does_not_start_or_sample() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("waiting-failure.jsonl");
    let budget = ContentBudget::new(2048, 8 * 1024 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        path.clone(),
        "system".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    chat.push_item(pending_question()).await.unwrap();
    let before = tokio::fs::read(&path).await.unwrap();
    let (sampler, probe) = scripted_handle(vec![ScriptedResponse::Events(vec![
        SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("unexpected", vec![]),
        },
    ])]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        agent::AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        Arc::new(tools::AtomicPermission::allow_all()),
        SessionWiring::new(ProviderScope::new(ApiBackend::ChatCompletions, "test", "m"))
            .with_delivery_policy(shell::EventDeliveryPolicy::Reliable(budget)),
    );
    let mut events = handle.subscribe().unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let observed = starts.clone();
    let drain = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if matches!(event, shell::SessionEvent::PromptStarted { .. }) {
                observed.fetch_add(1, Ordering::SeqCst);
            }
            events.finish_write();
        }
    });
    chat::persist_fault::fail_atomic_replace_for(path.clone());
    let (respond_to, response) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "failed-answer".into(),
        text: "my answer".into(),
        image_spans: vec![],
        route: FollowUpRoute::Queue,
        respond_to,
    });
    let outcome = timeout(Duration::from_secs(5), response)
        .await
        .unwrap()
        .unwrap();
    handle.send(SessionCommand::ReleaseTurn {
        prompt_id: "failed-answer".into(),
    });
    handle.shutdown().await.unwrap();
    let _ = handle.shutdown_history().await;
    drop(handle);
    timeout(Duration::from_secs(5), drain)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        tokio::fs::read(&path).await.unwrap(),
        before,
        "an uncommitted rewrite must preserve the pending question"
    );
    assert!(
        matches!(outcome, shell::TurnOutcome::Error { .. }),
        "rewrite failure must fail the answer: {outcome:?}"
    );
    assert_eq!(
        starts.load(Ordering::SeqCst),
        0,
        "a failed rewrite must not publish PromptStarted"
    );
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        0,
        "a failed rewrite must not start the model"
    );
}

#[tokio::test]
async fn rejected_waiting_answer_does_not_consume_the_question() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("waiting-rejected.jsonl");
    let budget = ContentBudget::new(2048, 8 * 1024 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        path.clone(),
        "system".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    chat.push_item(pending_question()).await.unwrap();
    let before = tokio::fs::read(&path).await.unwrap();
    let epoch = chat.history_epoch().await.unwrap();
    let (sampler, probe) = scripted_handle(vec![ScriptedResponse::Events(vec![])]);
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        agent::AgentDefinition::builtin(),
        sampler,
        chat.clone(),
        Arc::new(tools::AtomicPermission::allow_all()),
        SessionWiring::new(ProviderScope::new(ApiBackend::ChatCompletions, "test", "m"))
            .with_delivery_policy(shell::EventDeliveryPolicy::Reliable(budget)),
    );
    let mut events = handle.subscribe().unwrap();
    let drain = tokio::spawn(async move {
        while events.recv().await.is_some() {
            events.finish_write();
        }
    });
    let (respond_to, response) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "invalid-answer".into(),
        text: "answer".into(),
        image_spans: vec![protocol::ImageSpan {
            id: "bad".into(),
            start: 0,
            end: 99,
            placeholder: "bad".into(),
            image: protocol::ImageRef::path("bad.png"),
        }],
        route: FollowUpRoute::Queue,
        respond_to,
    });
    let outcome = timeout(Duration::from_secs(5), response)
        .await
        .unwrap()
        .unwrap();
    let after_epoch = chat.history_epoch().await.unwrap();
    handle.shutdown().await.unwrap();
    handle.shutdown_history().await.unwrap();
    drop(handle);
    timeout(Duration::from_secs(5), drain)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, shell::TurnOutcome::Error { .. }));
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
    assert_eq!(after_epoch, epoch);
    assert_eq!(
        tokio::fs::read(&path).await.unwrap(),
        before,
        "an answer rejected before start must leave the original question unchanged"
    );
}
