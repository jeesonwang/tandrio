use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::timeout;

use agent::AgentDefinition;
use chat::ChatStateHandle;
use protocol::{
    ApiBackend, ContentBudget, ConversationItem, ConversationRequest, ConversationResponse,
    ProviderScope, ToolCall,
};
use sampler::{scripted_handle, SamplingError, SamplingEvent, ScriptedProbe, ScriptedResponse};
use shell::{
    AgentHost, EventDeliveryPolicy, FollowUpRoute, SessionCommand, SessionEvent, SessionHandle,
    SessionWiring, StopCause, TurnOutcome,
};
use tools::AtomicPermission;

const REFUSED_PROMPT: &str = "refused-prompt-drop";
const STATIONARITY_PROMPT: &str = "stationarity-prompt-keep";

fn test_wiring(budget: Arc<ContentBudget>) -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "grok-4",
    ))
    .with_delivery_policy(EventDeliveryPolicy::Reliable(budget))
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn completed_with_calls(calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant("", calls),
    }])
}

fn bash_true(id: &str) -> ScriptedResponse {
    completed_with_calls(vec![tool_call(id, "bash", r#"{"command":"true"}"#)])
}

async fn spawn_reliable(
    budget: Arc<ContentBudget>,
    scripts: Vec<ScriptedResponse>,
) -> (SessionHandle, ScriptedProbe, std::path::PathBuf) {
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
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(budget),
    );
    std::mem::forget(dir);
    (handle, probe, cwd)
}

fn send_prompt(
    handle: &SessionHandle,
    prompt_id: &str,
    text: &str,
) -> oneshot::Receiver<TurnOutcome> {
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
    rx
}

fn release_turn(handle: &SessionHandle, prompt_id: &str) {
    handle.send(SessionCommand::ReleaseTurn {
        prompt_id: prompt_id.into(),
    });
}

fn context_text(request: &ConversationRequest) -> String {
    request
        .items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(user) => Some(user.content.as_str()),
            ConversationItem::Assistant(assistant) => Some(assistant.content.as_str()),
            ConversationItem::SystemReminder(reminder) => Some(reminder.content.as_str()),
            ConversationItem::ToolResult(result) => Some(result.content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn provider_tool_ids(request: &ConversationRequest) -> Vec<String> {
    request
        .items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::Assistant(assistant) => Some(
                assistant
                    .tool_calls
                    .iter()
                    .map(|call| call.id.clone())
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect()
}

#[tokio::test]
async fn reliable_events_preserve_identity_and_stop() {
    let budget = ContentBudget::new(128, 32 * 1024);
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let scripts = vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![
                SamplingEvent::StreamStarted {
                    request_id: String::new(),
                },
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "你好".into(),
                },
                SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "你好".into(),
                },
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        "",
                        vec![
                            tool_call("prov-same", "read_file", r#"{"target_file":"README"}"#),
                            tool_call("prov-same", "read_file", r#"{"target_file":"OTHER"}"#),
                        ],
                    ),
                },
            ],
        },
        completed_text("done-a"),
        completed_with_calls(vec![tool_call(
            "prov-same",
            "read_file",
            r#"{"target_file":"README"}"#,
        )]),
        completed_text("done-b"),
        ScriptedResponse::Events(vec![SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "x".repeat(200_000),
        }]),
        completed_text("recovered"),
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::ProviderRefusal {
                message: "Provider finish_reason: refusal".into(),
            },
        }]),
        bash_true("s1"),
        bash_true("s2"),
        bash_true("s3"),
        bash_true("s4"),
        completed_text("probe-done"),
    ];
    let (handle, probe, cwd) = spawn_reliable(budget.clone(), scripts).await;
    let mut events = handle.subscribe().unwrap();
    let seen_events = Arc::new(Mutex::new(Vec::new()));
    let collect_into = seen_events.clone();
    let collector = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            collect_into.lock().expect("events").push(event);
        }
    });

    let first = send_prompt(&handle, "p-tools", "see the files");
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("first sample starts");
    let second = send_prompt(&handle, "p-next", "same provider id again");
    release.notify_one();
    let first_outcome = timeout(Duration::from_secs(5), first)
        .await
        .expect("first turn")
        .unwrap();
    assert_eq!(
        first_outcome,
        TurnOutcome::Completed {
            final_text: "done-a".into()
        }
    );
    let submits_after_first = probe.submits.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        submits_after_first,
        "reliable mode must not start the queued turn before ReleaseTurn"
    );
    release_turn(&handle, "p-tools");
    let second_outcome = timeout(Duration::from_secs(5), second)
        .await
        .expect("second turn")
        .unwrap();
    assert_eq!(
        second_outcome,
        TurnOutcome::Completed {
            final_text: "done-b".into()
        }
    );
    release_turn(&handle, "p-next");

    let saturated = send_prompt(&handle, "p-sat", "overflow the budget");
    let saturated_outcome = timeout(Duration::from_secs(5), saturated)
        .await
        .expect("saturated turn")
        .unwrap();
    assert!(
        matches!(saturated_outcome, TurnOutcome::Error { .. }),
        "budget failure is a resource error, got {saturated_outcome:?}"
    );
    assert_ne!(saturated_outcome, TurnOutcome::Cancelled);
    release_turn(&handle, "p-sat");

    let recovered = send_prompt(&handle, "p-recover", "after truncation");
    let recovered_outcome = timeout(Duration::from_secs(5), recovered)
        .await
        .expect("recovery turn")
        .unwrap();
    assert_eq!(
        recovered_outcome,
        TurnOutcome::Completed {
            final_text: "recovered".into()
        }
    );
    release_turn(&handle, "p-recover");

    let refused = send_prompt(&handle, "p-refuse", REFUSED_PROMPT);
    let refused_outcome = timeout(Duration::from_secs(5), refused)
        .await
        .expect("refusal turn")
        .unwrap();
    assert_ne!(refused_outcome, TurnOutcome::Cancelled);
    release_turn(&handle, "p-refuse");

    let stationary = send_prompt(&handle, "p-still", STATIONARITY_PROMPT);
    let stationary_outcome = timeout(Duration::from_secs(5), stationary)
        .await
        .expect("stationarity turn")
        .unwrap();
    assert_eq!(stationary_outcome, TurnOutcome::StationarityEnded);
    release_turn(&handle, "p-still");

    let probe_turn = send_prompt(&handle, "p-probe", "what remains");
    let probe_outcome = timeout(Duration::from_secs(5), probe_turn)
        .await
        .expect("probe turn")
        .unwrap();
    assert_eq!(
        probe_outcome,
        TurnOutcome::Completed {
            final_text: "probe-done".into()
        }
    );
    release_turn(&handle, "p-probe");

    let (items_tx, items_rx) = oneshot::channel();
    handle.send(SessionCommand::GetItems {
        respond_to: items_tx,
    });
    let items = timeout(Duration::from_secs(2), items_rx)
        .await
        .expect("items")
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(2), async {
        loop {
            let ready = seen_events.lock().expect("events").iter().any(|event| {
                matches!(
                    event,
                    SessionEvent::Stopped { prompt_id, .. } if prompt_id == "p-probe"
                )
            });
            if ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("probe stop event");
    let seen = seen_events.lock().expect("events").clone();
    handle.send(SessionCommand::Shutdown);
    collector.abort();

    let collected_text: String = seen
        .iter()
        .filter_map(|event| match event {
            SessionEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(collected_text, "你好你好");

    let mut tool_ids = Vec::new();
    for event in &seen {
        match event {
            SessionEvent::ToolCallPrepared { call_id, .. }
            | SessionEvent::ToolStarted { call_id, .. } => {
                if !tool_ids.contains(call_id) {
                    tool_ids.push(call_id.clone());
                }
            }
            _ => {}
        }
    }
    let same_turn_first_tool_id = tool_ids.first().expect("first tool id").clone();
    let same_turn_second_tool_id = tool_ids.get(1).expect("second tool id").clone();
    let first_turn_tool_id = same_turn_first_tool_id.clone();
    let next_turn_tool_id = tool_ids
        .iter()
        .find(|id| *id != &same_turn_first_tool_id && *id != &same_turn_second_tool_id)
        .expect("next turn tool id")
        .clone();
    assert_ne!(same_turn_first_tool_id, same_turn_second_tool_id);
    assert_ne!(first_turn_tool_id, next_turn_tool_id);
    assert_ne!(same_turn_first_tool_id, "prov-same");

    let requests = probe.captured_requests();
    let persisted_provider_ids: Vec<String> = requests.iter().flat_map(provider_tool_ids).collect();
    assert!(
        persisted_provider_ids.iter().any(|id| id == "prov-same"),
        "provider payload keeps the original call id, got {persisted_provider_ids:?}"
    );

    let next_model_context = context_text(requests.last().expect("probe request"));
    assert!(!next_model_context.contains(REFUSED_PROMPT));
    assert!(next_model_context.contains(STATIONARITY_PROMPT));

    let stationarity_cause = seen
        .iter()
        .find_map(|event| match event {
            SessionEvent::Stopped { prompt_id, cause } if prompt_id == "p-still" => {
                Some(cause.clone())
            }
            _ => None,
        })
        .expect("stationarity stop cause");
    assert_ne!(stationarity_cause, StopCause::ProviderRefusal);
    assert_eq!(stationarity_cause, StopCause::Stationarity);

    let saturation_cause = seen
        .iter()
        .find_map(|event| match event {
            SessionEvent::Stopped { prompt_id, cause } if prompt_id == "p-sat" => {
                Some(cause.clone())
            }
            _ => None,
        })
        .expect("saturation stop cause");
    assert_eq!(saturation_cause, StopCause::Error);
    assert_ne!(saturation_cause, StopCause::Cancel);

    let replay = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(user) => Some(user.content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(replay.contains(REFUSED_PROMPT));
    assert!(replay.contains(STATIONARITY_PROMPT));

    let projection =
        std::fs::read_to_string(cwd.join("session.jsonl.projection")).unwrap_or_default();
    assert!(
        projection.contains(&first_turn_tool_id),
        "display id is durable before use, journal={projection}"
    );

    let pending_bytes_after_cleanup = budget.snapshot().bytes;
    assert_eq!(pending_bytes_after_cleanup, 0);
}
