//! Ordinary prompts accept only after the user item and its sidecar are durable.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use agent::AgentDefinition;
use chat::client_insert_fault::InsertPoint;
use chat::{ChatStateHandle, ClientContentStore};
use protocol::{ApiBackend, ConversationItem, ConversationResponse, ProviderScope};
use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{
    AgentHost, ClientSubmission, FollowUpRoute, InjectTestPause, SessionCommand, SessionEvent,
    SessionWiring, TurnKey, TurnOutcome,
};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tools::AtomicPermission;

fn test_wiring() -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "grok-4",
    ))
}

fn completed(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn blocks(text: &str) -> Vec<serde_json::Value> {
    vec![serde_json::json!({
        "type": "text",
        "text": text,
        "annotations": {"audience": ["user"], "note": "not-a-system-instruction"}
    })]
}

async fn spawn_session(
    scripts: Vec<ScriptedResponse>,
) -> (
    tempfile::TempDir,
    shell::SessionHandle,
    sampler::ScriptedProbe,
    std::path::PathBuf,
) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme\n").unwrap();
    let path = cwd.join("session.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    (dir, handle, probe, path)
}

async fn prepare_submission(
    path: &std::path::Path,
    message_id: &str,
    text: &str,
) -> (ClientSubmission, std::path::PathBuf) {
    let store = ClientContentStore::open(path).unwrap();
    let staged = store.stage(blocks(text)).await.unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let content_path = store.resolve(prepared.content_ref()).unwrap();
    let meta = protocol::ClientMessageMeta {
        message_id: message_id.into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    (ClientSubmission::new(prepared, meta), content_path)
}

fn user_message_id(items: &[ConversationItem]) -> Option<String> {
    items.iter().find_map(|item| match item {
        ConversationItem::User(user) => user
            .client_message
            .as_ref()
            .map(|meta| meta.message_id.clone()),
        _ => None,
    })
}

async fn reload_after(handle: shell::SessionHandle, path: std::path::PathBuf) -> ChatStateHandle {
    handle.shutdown().await.expect("shutdown");
    drop(handle);
    let mut last = None;
    for _ in 0..50 {
        match ChatStateHandle::load(path.clone(), "sys".into()).await {
            Ok(chat) => return chat,
            Err(chat::ChatError::WriterActive) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => last = Some(error),
        }
    }
    panic!("reload failed: {last:?}");
}

#[tokio::test]
async fn accepted_only_after_durable_user() {
    let (_dir, handle, probe, path) = spawn_session(vec![completed("ok")]).await;
    let store = ClientContentStore::open(&path).unwrap();
    chat::client_insert_fault::arm(&path, InsertPoint::Prepare);
    let staged = store.stage(blocks("prepare")).await.unwrap();
    assert!(store.publish_ready(staged).await.is_err());
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);

    let (submission, content_path) = prepare_submission(&path, "msg-append", "append").await;
    chat::client_insert_fault::arm(&path, InsertPoint::Append);
    let (accept_tx, accept_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "p-append".into(),
        text: "append".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: done_tx,
        accepted_to: Some(accept_tx),
        client_submission: Some(submission),
    });
    let rejected = timeout(Duration::from_secs(5), accept_rx)
        .await
        .expect("append receipt")
        .unwrap()
        .unwrap_err();
    assert_eq!(rejected, chat::PromptInsertError::NotInserted);
    let _ = timeout(Duration::from_secs(5), done_rx).await;
    assert!(!content_path.exists());
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);

    let (submission, _) = prepare_submission(&path, "msg-durable", "hello from client").await;
    let pause = chat::client_insert_fault::arm_prefix_pause(&path);
    let (accept_tx, accept_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "p-durable".into(),
        text: "hello from client".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: done_tx,
        accepted_to: Some(accept_tx),
        client_submission: Some(submission),
    });
    pause.wait_entered().await;
    let sample_requests_before_commit = probe.submits.load(Ordering::SeqCst);
    assert_eq!(sample_requests_before_commit, 0);
    pause.release();
    let accepted = timeout(Duration::from_secs(5), accept_rx)
        .await
        .expect("durable receipt")
        .unwrap()
        .unwrap();
    assert_eq!(accepted.prompt_id, "p-durable");
    let outcome = timeout(Duration::from_secs(5), done_rx)
        .await
        .expect("turn")
        .unwrap();
    assert!(matches!(
        outcome,
        TurnOutcome::Completed { .. } | TurnOutcome::Empty
    ));
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 1);
    let rendered = protocol::encode_chat_completions(&requests[0])
        .unwrap()
        .to_string();
    assert!(!rendered.contains("msg-durable"));
    assert!(!rendered.contains("not-a-system-instruction"));
    assert!(rendered.contains("hello from client"));
    let reloaded = reload_after(handle, path.clone()).await;
    assert_eq!(
        accepted.message_id,
        user_message_id(&reloaded.items().await.unwrap()).unwrap()
    );
    reloaded.shutdown_history().await.unwrap();
    drop(reloaded);

    let (sampler, probe_again) = scripted_handle(vec![completed("again")]);
    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let resumed = AgentHost::new_session_with_handles(
        _dir.path().to_path_buf(),
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        test_wiring(),
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(probe_again.submits.load(Ordering::SeqCst), 0);
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn uncertain_commit_never_reports_not_inserted() {
    for (point, prompt_id, message_id) in [
        (InsertPoint::Flush, "p-flush", "msg-flush"),
        (InsertPoint::Receipt, "p-receipt", "msg-receipt"),
    ] {
        let (_dir, handle, probe, path) = spawn_session(vec![completed("should-not-run")]).await;
        let (submission, content_path) = prepare_submission(&path, message_id, message_id).await;
        chat::client_insert_fault::arm(&path, point);
        let (accept_tx, accept_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: prompt_id.into(),
            text: message_id.into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: done_tx,
            accepted_to: Some(accept_tx),
            client_submission: Some(submission),
        });
        let uncertain_error = timeout(Duration::from_secs(5), accept_rx)
            .await
            .expect("uncertain receipt")
            .unwrap()
            .unwrap_err();
        assert_eq!(uncertain_error, chat::PromptInsertError::CommitUnknown);
        assert_ne!(uncertain_error, chat::PromptInsertError::NotInserted);
        let _ = timeout(Duration::from_secs(5), done_rx).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
        assert!(content_path.exists());
        let (items_tx, items_rx) = oneshot::channel();
        handle.send(SessionCommand::GetItems {
            respond_to: items_tx,
        });
        let items = timeout(Duration::from_secs(5), items_rx)
            .await
            .expect("items")
            .unwrap();
        assert!(
            items.is_err(),
            "failed session does not serve a clean snapshot"
        );
        let reloaded = reload_after(handle, path).await;
        assert_eq!(
            user_message_id(&reloaded.items().await.unwrap()).as_deref(),
            Some(message_id)
        );
    }
}

#[tokio::test]
async fn queued_client_steer_is_not_sampled_before_receipt() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let after_persist = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let (_dir, handle, probe, path) = spawn_session(vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("draft", vec![]),
            }],
        },
        completed("after-steer"),
    ])
    .await;
    handle.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: Some(after_persist.clone()),
        after_empty_lease: None,
        after_usage: None,
        resume: resume.clone(),
    }));
    let mut events = handle.subscribe().unwrap();
    let (running_tx, running_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "A".into(),
        text: "first".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: running_tx,
        accepted_to: None,
        client_submission: None,
    });
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("running sample should start");
    let running_key = wait_running_key(&mut events, "A").await;
    let (submission, content_path) = prepare_submission(&path, "msg-steer", "STEER_SECRET").await;
    let (accept_tx, mut accept_rx) = oneshot::channel();
    let (steer_tx, steer_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "S".into(),
        text: "STEER_SECRET".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::SteerCurrent {
            expected_target: running_key,
        },
        respond_to: steer_tx,
        accepted_to: Some(accept_tx),
        client_submission: Some(submission),
    });
    wait_queued_steer(&mut events, "S").await;
    release.notify_one();

    let receipt = timeout(Duration::from_secs(5), async {
        tokio::select! {
            biased;
            _ = after_persist.notified() => {
                let receipt_now = accept_rx.try_recv();
                resume.notify_one();
                Err(format!(
                    "steer sampled before receipt: inject persisted while receipt was {receipt_now:?}"
                ))
            }
            receipt = &mut accept_rx => Ok(receipt),
        }
    })
    .await
    .expect("steer receipt timed out")
    .expect("steer was persisted before its receipt");
    let accepted = receipt.expect("receipt channel closed").unwrap();
    assert_eq!(accepted.prompt_id, "S");
    assert_eq!(accepted.message_id, "msg-steer");

    let running_outcome = timeout(Duration::from_secs(5), running_rx)
        .await
        .expect("running turn")
        .unwrap();
    assert!(matches!(
        running_outcome,
        TurnOutcome::Completed { .. } | TurnOutcome::Empty
    ));
    let steer_outcome = timeout(Duration::from_secs(5), steer_rx)
        .await
        .expect("client steer outcome")
        .unwrap();
    assert!(matches!(
        steer_outcome,
        TurnOutcome::Completed { .. } | TurnOutcome::Empty
    ));
    let requests = probe.captured_requests();
    assert!(
        requests
            .iter()
            .any(|request| request_has_text(request, "STEER_SECRET")),
        "client text must be sampled only after the receipt"
    );
    assert!(content_path.exists(), "sidecar dropped before reload");
    let reloaded = reload_after(handle, path).await;
    let items = reloaded.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::User(user)
            if user.content == "STEER_SECRET"
                && !user.interjection
                && user
                    .client_message
                    .as_ref()
                    .is_some_and(|meta| meta.message_id == "msg-steer")
    )));
    assert!(!items.iter().any(|item| matches!(
        item,
        ConversationItem::User(user) if user.content == "STEER_SECRET" && user.client_message.is_none()
    )));
    assert!(
        content_path.exists(),
        "unreferenced sidecar was swept on the next load"
    );
}

fn request_has_text(request: &protocol::ConversationRequest, needle: &str) -> bool {
    request.items.iter().any(|item| match item {
        ConversationItem::User(user) => user.content.contains(needle),
        ConversationItem::SystemReminder(reminder) => reminder.content.contains(needle),
        _ => false,
    })
}

async fn wait_running_key(events: &mut shell::SessionEventReceiver, prompt_id: &str) -> TurnKey {
    loop {
        let event = timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("running key timed out")
            .expect("event channel closed");
        if let SessionEvent::PromptQueueState {
            running_key: Some(key),
            ..
        } = event
        {
            if key.prompt_id == prompt_id {
                return key;
            }
        }
    }
}

async fn wait_queued_steer(events: &mut shell::SessionEventReceiver, prompt_id: &str) {
    loop {
        let event = timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("queued steer timed out")
            .expect("event channel closed");
        if let SessionEvent::PromptQueueState { queued, .. } = event {
            if queued
                .iter()
                .any(|row| row.prompt_id == prompt_id && row.inject)
            {
                return;
            }
        }
    }
}
