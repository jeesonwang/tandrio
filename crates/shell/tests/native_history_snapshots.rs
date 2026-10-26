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
