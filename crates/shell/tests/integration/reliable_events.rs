use crate::temp_session::TempSession;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;
use tokio::time::timeout;

use async_trait::async_trait;
use chat::ChatStateHandle;
use protocol::{
    ApiBackend, ClientMessageMeta, ContentBudget, ConversationItem, ConversationRequest,
    ConversationResponse, ProviderScope, StopReason, TokenUsage, ToolCall, UsageCompleteness,
};
use sampler::{
    scripted_handle, scripted_handle_with_event_capacity, PreludeGate, SamplingError,
    SamplingEvent, ScriptedProbe, ScriptedResponse,
};
use shell::{
    session_event_channel, AgentHost, AgentTreeManager, AgentTreeManagerConfig,
    ChildConfigResolver, ChildSessionConfig, ChildSessionFactory, ClientSubmission,
    EventDeliveryPolicy, FollowUpRoute, PersistedChildConfig, QueuedKind, QueuedPromptView,
    ReloadConfigError, SessionCommand, SessionEvent, SessionHandle, SessionWiring, StopCause,
    SubagentBoot, SubagentStore, TurnKey, TurnOutcome,
};
use tokio_util::sync::CancellationToken;
use tools::{AtomicPermission, FileOpLock, ForkTurns};

const REFUSED_PROMPT: &str = "refused-prompt-drop";

#[tokio::test]
async fn dropping_receiver_reclaims_unread_guards_with_live_sender_clones() {
    let budget = ContentBudget::new(128, 64 * 1024);
    let (tx, mut rx) = session_event_channel();
    let tx = tx.with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
    let retained = tx.clone();
    for index in 0..20 {
        tx.send(SessionEvent::TextDelta {
            text: format!("unread-{index}"),
        })
        .unwrap();
    }
    rx.recv().await.unwrap();
    rx.finish_write();
    assert!(budget.snapshot().bytes > 0);
    drop(rx);
    assert_eq!(
        budget.snapshot().bytes,
        0,
        "unread inflight reservations must not stay alive through sender shared Arc"
    );
    assert!(retained
        .send(SessionEvent::TextDelta {
            text: "after-close".into()
        })
        .is_err());
    assert_eq!(budget.snapshot().bytes, 0);
}
#[test]
fn concurrent_receiver_drop_and_reliable_send_return_all_reservations() {
    for _ in 0..128 {
        let budget = ContentBudget::new(128, 64 * 1024);
        let (tx, rx) = session_event_channel();
        let tx = tx.with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
        tx.send(SessionEvent::TextDelta {
            text: "already unread".into(),
        })
        .unwrap();
        let retained = tx.clone();
        let gate = Arc::new(std::sync::Barrier::new(2));
        let producer_gate = gate.clone();
        let producer = std::thread::spawn(move || {
            producer_gate.wait();
            for _ in 0..32 {
                let _ = tx.send(SessionEvent::TextDelta {
                    text: "racing close".into(),
                });
            }
        });
        gate.wait();
        drop(rx);
        producer.join().unwrap();
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(retained
            .send(SessionEvent::TextDelta {
                text: "closed".into()
            })
            .is_err());
        assert_eq!(budget.snapshot().bytes, 0);
    }
}
const STATIONARITY_PROMPT: &str = "stationarity-prompt-keep";

// Use the real product ledger for request admission; constrain only the
// original event boundary after the real producer has started.
fn request_budget() -> Arc<ContentBudget> {
    ContentBudget::new(usize::MAX / 4, protocol::CONNECTION_CONTENT_BYTES)
}

fn event_pressure(
    budget: &Arc<ContentBudget>,
    items: usize,
    bytes: usize,
) -> protocol::ContentReservation {
    let baseline = budget.snapshot();
    let pressure = budget
        .try_reserve(
            baseline
                .max_items
                .checked_sub(baseline.items + items)
                .unwrap(),
            baseline
                .max_bytes
                .checked_sub(baseline.bytes + bytes)
                .unwrap(),
        )
        .expect("admitted request baseline plus original event allowance");
    let held = budget.snapshot();
    assert_eq!(
        held.max_items - held.items,
        items,
        "original event item headroom"
    );
    assert_eq!(
        held.max_bytes - held.bytes,
        bytes,
        "original event byte headroom"
    );
    eprintln!("event allowance case={} baseline={baseline:?} remaining_items={items} remaining_bytes={bytes}", std::thread::current().name().unwrap_or("unnamed"));
    pressure
}

fn request_gate(
    response: ScriptedResponse,
) -> (
    ScriptedResponse,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
) {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    (
        ScriptedResponse::AtRequestStart {
            started: started.clone(),
            release: release.clone(),
            response: Box::new(response),
        },
        started,
        release,
    )
}

async fn producer_idle(probe: &ScriptedProbe) {
    timeout(Duration::from_secs(2), probe.wait_until_idle())
        .await
        .expect("actual scripted producers finished and dropped their requests");
}

fn test_wiring(budget: Arc<ContentBudget>) -> SessionWiring {
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "gpt-5",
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
) -> (TempSession, ScriptedProbe, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(budget),
    );
    (TempSession::new(handle, dir), probe, cwd)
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
async fn reliable_text_deltas_preserve_every_chunk() {
    // Removing a real repeated UTF-8 chunk, or reordering distinct chunks, loses
    // provider output. TextDelta carries no identity that permits deduplication.
    for (chunks, expected) in [
        (vec!["你好", "你好"], "你好你好"),
        (vec!["你", "好"], "你好"),
        // A completion-only provider may omit both StreamStarted and a stop reason.
        (vec![], "你好"),
        (vec!["你"], "你好"),
    ] {
        let budget = request_budget();
        let mut response_events: Vec<_> = chunks
            .into_iter()
            .map(|text| SamplingEvent::TextDelta {
                request_id: String::new(),
                text: text.into(),
            })
            .collect();
        response_events.push(SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(expected, vec![]),
        });
        let (handle, _, _) =
            spawn_reliable(budget, vec![ScriptedResponse::Events(response_events)]).await;
        let mut events = handle.subscribe().unwrap();
        let prompt = send_prompt(&handle, "p-chunks", "stream both chunks");
        let text = timeout(Duration::from_secs(3), async {
            let mut text = String::new();
            while let Some(event) = events.recv().await {
                let stopped = matches!(&event, SessionEvent::Stopped { prompt_id, .. } if prompt_id == "p-chunks");
                if let SessionEvent::TextDelta { text: delta } = event { text.push_str(&delta); }
                events.finish_write();
                if stopped { return text; }
            }
            panic!("missing actual stop");
        }).await.unwrap();
        let outcome = prompt.await.unwrap();
        handle.shutdown().await.unwrap();
        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                final_text: expected.into()
            }
        );
        assert_eq!(text, expected);
    }
}

#[tokio::test]
async fn reliable_terminal_answer_appends_only_a_verified_suffix_or_opens_a_fresh_final() {
    use protocol::AssistantPhase::{Commentary, FinalAnswer, PartialAnswer};
    let final_row = || ConversationItem::assistant_with_phase("完成✓", vec![], Some(FinalAnswer));
    let progress = || ConversationItem::assistant_with_phase("进度", vec![], Some(Commentary));
    let plain = || ConversationItem::assistant("完成✓", vec![]);
    for (chunks, items, stop, visible) in [
        (vec![], vec![plain()], StopReason::Stop, "完成✓"),
        (
            vec![],
            vec![progress(), final_row()],
            StopReason::Stop,
            "进度完成✓",
        ),
        (
            vec![""],
            vec![progress(), final_row()],
            StopReason::Stop,
            "进度完成✓",
        ),
        (vec!["完"], vec![final_row()], StopReason::Stop, "完成✓"),
        (
            vec!["完", "成✓"],
            vec![final_row()],
            StopReason::Stop,
            "完成✓",
        ),
        (
            vec!["进度"],
            vec![progress(), final_row()],
            StopReason::Stop,
            "进度完成✓",
        ),
        (vec!["other"], vec![plain()], StopReason::Stop, "other完成✓"),
        (
            vec!["进度…"],
            vec![final_row()],
            StopReason::Stop,
            "进度…完成✓",
        ),
        (
            vec!["进度…完成✓"],
            vec![final_row()],
            StopReason::Stop,
            "进度…完成✓",
        ),
        (vec![], vec![progress()], StopReason::Stop, ""),
        (
            vec![],
            vec![ConversationItem::assistant_with_phase(
                "draft",
                vec![],
                Some(PartialAnswer),
            )],
            StopReason::Stop,
            "",
        ),
        (vec![], vec![plain()], StopReason::ProviderRefusal, ""),
        (vec![], vec![plain()], StopReason::MaxTokens, ""),
    ] {
        let mut sequence: Vec<_> = chunks
            .iter()
            .map(|chunk| SamplingEvent::TextDelta {
                request_id: String::new(),
                text: (*chunk).into(),
            })
            .collect();
        let mut response = ConversationResponse::with_items(items);
        response.stop_reason = Some(stop);
        sequence.push(SamplingEvent::Completed {
            request_id: String::new(),
            response,
        });
        let (handle, probe, _) =
            spawn_reliable(request_budget(), vec![ScriptedResponse::Events(sequence)]).await;
        let mut events = handle.subscribe().unwrap();
        let prompt = send_prompt(&handle, "answer", "send the terminal body");
        let mut text = String::new();
        let mut displays = Vec::new();
        timeout(Duration::from_secs(5), async {
            while let Some(event) = events.recv().await {
                events.finish_write();
                match event {
                    SessionEvent::TextDelta { text: delta } => text.push_str(&delta),
                    SessionEvent::DisplayStarted {
                        id,
                        kind: protocol::DisplayKind::Assistant,
                        ..
                    } => displays.push(id),
                    SessionEvent::TurnEnded { .. } => return,
                    _ => {}
                }
            }
            panic!("turn did not finish");
        })
        .await
        .unwrap();
        let outcome = prompt.await.unwrap();
        assert_eq!(text, visible, "{chunks:?} {stop:?} {outcome:?}");
        if chunks.iter().all(|s| s.is_empty()) && visible == "进度完成✓" {
            assert_eq!(displays.len(), 2);
            assert_ne!(displays[0], displays[1]);
            let items = handle.items().await.unwrap();
            let stored: Vec<_> = items
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::Assistant(a) => {
                        let display = a.display.as_ref().unwrap();
                        assert!(display.stream.is_none());
                        Some(&display.id)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(stored, [&displays[0], &displays[1]]);
        } else if chunks == ["进度…"] || chunks == ["other"] || chunks == ["进度…完成✓"]
        {
            let history = handle.items().await.unwrap();
            let persisted = history
                .iter()
                .rev()
                .find_map(|item| match item {
                    ConversationItem::Assistant(a) => a.display.as_ref(),
                    _ => None,
                })
                .unwrap();
            if chunks == ["进度…完成✓"] {
                assert_eq!(displays.len(), 1);
                let span = persisted.stream.as_ref().unwrap();
                assert_eq!(span.message_id, displays[0]);
                assert_eq!(span.byte_offset, "进度…".len());
            } else {
                assert_eq!(displays.len(), 2);
                assert_ne!(displays[0], displays[1]);
                assert_eq!(persisted.id, displays[1]);
            }
        } else {
            assert_eq!(displays.len(), usize::from(!visible.is_empty()));
        }
        assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
        if visible.ends_with("完成✓") {
            assert_eq!(
                outcome,
                TurnOutcome::Completed {
                    final_text: "完成✓".into()
                }
            );
        }
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn reliable_events_preserve_identity_and_stop() {
    let budget = request_budget();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (oversize, oversize_started, oversize_release) =
        request_gate(ScriptedResponse::Events(vec![SamplingEvent::TextDelta {
            request_id: String::new(),
            text: "x".repeat(200_000),
        }]));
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
                            tool_call("prov-same", "read_file", r#"{"file_path":"README"}"#),
                            tool_call("prov-same", "read_file", r#"{"file_path":"OTHER"}"#),
                        ],
                    ),
                },
            ],
        },
        completed_text("done-a"),
        completed_with_calls(vec![tool_call(
            "prov-same",
            "read_file",
            r#"{"file_path":"README"}"#,
        )]),
        completed_text("done-b"),
        oversize,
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
            events.finish_write();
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
    timeout(Duration::from_secs(2), oversize_started.notified())
        .await
        .expect("oversize actual request admitted");
    let pressure = event_pressure(&budget, 128, 32 * 1024);
    oversize_release.notify_one();
    let saturated_outcome = timeout(Duration::from_secs(5), saturated)
        .await
        .expect("saturated turn")
        .unwrap();
    assert!(
        matches!(saturated_outcome, TurnOutcome::Error { .. }),
        "budget failure is a resource error, got {saturated_outcome:?}"
    );
    assert_ne!(saturated_outcome, TurnOutcome::Cancelled);
    drop(pressure);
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
    collector.abort();
    let _ = collector.await;

    let collected_text: String = seen
        .iter()
        .filter_map(|event| match event {
            SessionEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    // The two live deltas and all four completion-only replies arrive once,
    // in order, even though those replies omit the provider stop reason.
    assert_eq!(collected_text, "你好你好done-adone-brecoveredprobe-done");

    let mut tool_ids = Vec::new();
    for event in &seen {
        match event {
            SessionEvent::ToolCallPrepared { call_id, .. }
            | SessionEvent::ToolStarted { call_id, .. }
                if !tool_ids.contains(call_id) =>
            {
                tool_ids.push(call_id.clone());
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
    let persisted_provider_ids: Vec<String> = requests
        .iter()
        .flat_map(|request| provider_tool_ids(request))
        .collect();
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

    drop((requests, items));
    producer_idle(&probe).await;
    probe.requests.lock().unwrap().clear();
    handle.shutdown().await.unwrap();
    handle.shutdown_history().await.unwrap();
    drop(handle);
    let pending_bytes_after_cleanup = budget.snapshot().bytes;
    assert_eq!(pending_bytes_after_cleanup, 0);
}

#[tokio::test]
async fn holding_release_blocks_idle_queue_send_now() {
    let budget = request_budget();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let scripts = vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("first", vec![]),
            }],
        },
        completed_text("second"),
    ];
    let (handle, probe, _) = spawn_reliable(budget.clone(), scripts).await;
    let mut events = handle.subscribe().unwrap();
    let drain = tokio::spawn(async move { while events.recv().await.is_some() {} });
    let first = send_prompt(&handle, "p-hold", "first prompt");
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("first sample starts");
    let second = send_prompt(&handle, "p-queued", "queued prompt");
    release.notify_one();
    let first_outcome = timeout(Duration::from_secs(5), first)
        .await
        .expect("first turn")
        .unwrap();
    assert!(
        matches!(first_outcome, TurnOutcome::Completed { .. }),
        "{first_outcome:?}"
    );
    let pressure = event_pressure(&budget, 64, 32 * 1024);
    let submits = probe.submits.load(Ordering::SeqCst);
    handle.queue_send_now("p-queued".into());
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        submits,
        "queue_send_now must not start the next turn while release is held"
    );
    drop(pressure);
    release_turn(&handle, "p-hold");
    let second_outcome = timeout(Duration::from_secs(5), second)
        .await
        .expect("queued turn after release")
        .unwrap();
    assert_eq!(
        second_outcome,
        TurnOutcome::Completed {
            final_text: "second".into()
        }
    );
    release_turn(&handle, "p-queued");
    handle.send(SessionCommand::Shutdown);
    drain.abort();
}

#[tokio::test]
async fn holding_release_cancel_keep_queue_prevents_auto_start_on_release() {
    let budget = request_budget();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let scripts = vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("first", vec![]),
            }],
        },
        completed_text("should-not-start"),
    ];
    let (handle, probe, _) = spawn_reliable(budget.clone(), scripts).await;
    let mut events = handle.subscribe().unwrap();
    let drain = tokio::spawn(async move { while events.recv().await.is_some() {} });

    let first = send_prompt(&handle, "p-hold", "first prompt");
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("first sample starts");
    let mut second = send_prompt(&handle, "p-queued", "queued prompt");
    release.notify_one();
    let first_outcome = timeout(Duration::from_secs(5), first)
        .await
        .expect("first turn")
        .unwrap();
    assert!(matches!(first_outcome, TurnOutcome::Completed { .. }));

    // Hold ReleaseTurn via budget pressure so holding_release remains active when Cancel arrives.
    let pressure = event_pressure(&budget, 64, 32 * 1024);
    let submits = probe.submits.load(Ordering::SeqCst);
    handle.queue_send_now("p-queued".into());
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("idle holding_release cancel ack")
        .unwrap();

    drop(pressure);
    release_turn(&handle, "p-hold");
    assert!(
        timeout(Duration::from_millis(150), &mut second)
            .await
            .is_err(),
        "ReleaseTurn after Cancel(drop_queue=false) must not auto-start p-queued"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), submits);
    handle.send(SessionCommand::Shutdown);
    drain.abort();
}

#[tokio::test]
async fn merged_text_keeps_content_reservation_until_flushed() {
    let budget = request_budget();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (script, request_started, request_release) =
        request_gate(ScriptedResponse::PreludeGate(PreludeGate {
            started: started.clone(),
            release: release.clone(),
            prelude: vec![SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "aa".into(),
            }],
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("aa", vec![]),
            }],
        }));
    let scripts = vec![script];
    let (handle, probe, _) = spawn_reliable(budget.clone(), scripts).await;
    let _events = handle.subscribe().unwrap();
    let prompt = send_prompt(&handle, "p-pend", "hi");
    timeout(Duration::from_secs(2), request_started.notified())
        .await
        .expect("actual request before prelude");
    let pressure = event_pressure(&budget, 32, 4096);
    let before_prelude = budget.snapshot();
    request_release.notify_one();
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("prelude sent");
    let mut saw_zero = false;
    let mut saw_positive = false;
    for _ in 0..20 {
        let bytes = budget.snapshot().bytes - before_prelude.bytes;
        if bytes == 0 {
            saw_zero = true;
        }
        if bytes >= 2 {
            saw_positive = true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        saw_positive,
        "sampler reservation was never charged for the pending delta"
    );
    assert!(
        !saw_zero,
        "merged pending text dropped its content reservation"
    );
    release.notify_one();
    let _ = timeout(Duration::from_secs(5), prompt).await;
    producer_idle(&probe).await;
    drop(pressure);
    release_turn(&handle, "p-pend");
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn lagged_sampler_events_release_skipped_reservations() {
    let budget = request_budget();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (script, started, release) = request_gate(ScriptedResponse::Events(
        (0..5)
            .map(|_| SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "abcd".into(),
            })
            .collect(),
    ));
    let scripts = vec![script];
    let (sampler, probe) = scripted_handle_with_event_capacity(scripts, 1);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(budget.clone()),
    );
    let mut events = handle.subscribe().unwrap();
    let prompt = send_prompt(&handle, "p-lag", "lag");
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("actual lag request admitted");
    let pressure = event_pressure(&budget, 16, 100);
    release.notify_one();
    let outcome = timeout(Duration::from_secs(5), prompt)
        .await
        .expect("lagged turn")
        .unwrap();
    assert!(
        matches!(outcome, TurnOutcome::Error { .. }),
        "lag is an error, got {outcome:?}"
    );
    assert_ne!(outcome, TurnOutcome::Cancelled);
    // Settle the actual diagnostic and completion writes by their own tokens.
    // Keep the actual prompt body and its lease, plus the unread sampler tail.
    let mut retained_prompt = None;
    let mut stopped_seen = false;
    let mut ended_seen = false;
    timeout(Duration::from_secs(2), async {
        while let Some(event) = events.recv().await {
            stopped_seen |=
                matches!(&event, SessionEvent::Stopped { prompt_id, .. } if prompt_id == "p-lag");
            ended_seen |=
                matches!(&event, SessionEvent::TurnEnded { prompt_id, .. } if prompt_id == "p-lag");
            if matches!(&event, SessionEvent::PromptStarted { .. }) {
                retained_prompt = Some(event);
            } else if let Some(token) = events.last_write_token() {
                events.finish_write_token(token);
            }
            if stopped_seen && ended_seen {
                break;
            }
        }
    })
    .await
    .expect("actual lag diagnostic/completion writes");
    assert!(
        matches!(&retained_prompt, Some(SessionEvent::PromptStarted { text, .. }) if text == "lag")
    );
    producer_idle(&probe).await;
    drop(pressure);
    chat.shutdown_history().await.unwrap();
    let mut captured = probe.requests.lock().unwrap();
    assert_eq!(captured.len(), 1);
    let actual_request = captured.pop().unwrap();
    assert!(actual_request.belongs_to(&budget));
    assert!(context_text(&actual_request).contains("lag"));
    drop(captured);
    let retained = budget.snapshot();
    drop(actual_request);
    let retired = budget.snapshot();
    assert!(
        retained.bytes > retired.bytes,
        "dropping actual last request releases its independent claim: {retained:?} -> {retired:?}"
    );
    assert!(retained.items > retired.items);
    eprintln!("lag actual request retirement {retained:?} -> {retired:?}");
    assert_eq!(
        budget.snapshot().bytes,
        4 + "lag".len(),
        "Lagged(n) must release skipped reservations and keep the unread tail; the prompt body stays reserved until it is read"
    );
    release_turn(&handle, "p-lag");
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn reliable_tool_output_budget_is_resource_error_not_cancel() {
    let budget = request_budget();
    let scripts = vec![
        completed_with_calls(vec![tool_call(
            "bash-1",
            "bash",
            r#"{"command":"for ((i=0; i<500; i++)); do if [ -f release-output ]; then printf '%4000s' ''; exit; fi; sleep 0.01; done"}"#,
        )]),
        completed_text("after-tool"),
    ];
    let mut scripts = scripts;
    let (first, started, release) = request_gate(scripts.remove(0));
    scripts.insert(0, first);
    let (handle, probe, cwd) = spawn_reliable(budget.clone(), scripts).await;
    let mut events = handle.subscribe().unwrap();
    let outcome_rx = send_prompt(&handle, "p-budget", "run it");
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("actual tool request admitted");
    release.notify_one();
    timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.expect("bash start event");
            let started =
                matches!(&event, SessionEvent::ToolStarted { name, .. } if name == "bash");
            events.finish_write();
            if started {
                break;
            }
        }
    })
    .await
    .expect("actual bash must start before its output is released");
    let pressure = event_pressure(&budget, 32, 1024);
    std::fs::write(cwd.join("release-output"), "").unwrap();
    // Reliable output can wait up to 30 seconds for capacity to return.
    let outcome = timeout(Duration::from_secs(40), outcome_rx)
        .await
        .expect("budget turn")
        .unwrap();
    assert!(
        matches!(outcome, TurnOutcome::Error { .. }),
        "tool output budget failure must be a resource error, got {outcome:?}"
    );
    assert_ne!(outcome, TurnOutcome::Cancelled);
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        1,
        "budget failure must cancel the turn before the next sample"
    );
    let mut cause = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(100), events.recv()).await {
            Ok(Some(SessionEvent::Stopped {
                prompt_id,
                cause: stop,
            })) if prompt_id == "p-budget" => {
                cause = Some(stop);
                break;
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert_eq!(cause, Some(StopCause::Error));
    drop(pressure);
    release_turn(&handle, "p-budget");
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn restored_epoch_binds_display_source_and_rewind_keeps_old_projection() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let path = cwd.join("session.jsonl");
    {
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);
    }
    let mut meta = chat::usage::SessionMeta::new(1, 1, chat::usage::TokenLedger::default());
    meta.history_epoch = 4;
    chat::usage::write_meta_atomic(&chat::usage::meta_path_for(&path), &meta).unwrap();
    let chat = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    assert_eq!(chat.history_epoch().await.unwrap(), 4);
    let budget = request_budget();
    let scripts = vec![
        ScriptedResponse::Events(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "hi".into(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("hi", vec![]),
            },
        ]),
        ScriptedResponse::Events(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: "next".into(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("next", vec![]),
            },
        ]),
    ];
    let mut gated = Vec::new();
    let mut gates = Vec::new();
    for script in scripts {
        let ScriptedResponse::Events(mut response_events) = script else {
            unreachable!()
        };
        let completion = response_events.pop().unwrap();
        response_events.push(SamplingEvent::StreamStarted {
            request_id: String::new(),
        });
        let complete = Arc::new(tokio::sync::Notify::new());
        let (script, started, release) = request_gate(ScriptedResponse::PreludeGate(PreludeGate {
            started: Arc::new(tokio::sync::Notify::new()),
            release: complete.clone(),
            prelude: response_events,
            events: vec![completion],
        }));
        gated.push(script);
        gates.push((started, release, complete));
    }
    let (sampler, _) = scripted_handle(gated);
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(budget.clone()),
    );
    let mut events = handle.subscribe().unwrap();
    let first = send_prompt(&handle, "p-epoch", "hello");
    timeout(Duration::from_secs(2), gates[0].0.notified())
        .await
        .expect("restored actual request admitted");
    let first_pressure = event_pressure(&budget, 64, 32 * 1024);
    gates[0].1.notify_one();
    let first_epoch = timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Some(SessionEvent::DisplayStarted { source, .. }) => return source.history_epoch,
                Some(_) => {}
                None => panic!("event stream closed"),
            }
        }
    })
    .await
    .expect("display source");
    assert_eq!(
        first_epoch, 4,
        "restored history epoch must bind the live source"
    );
    drop(first_pressure);
    gates[0].2.notify_one();
    let first_outcome = timeout(Duration::from_secs(5), first)
        .await
        .expect("first turn")
        .unwrap();
    assert!(matches!(first_outcome, TurnOutcome::Completed { .. }));
    release_turn(&handle, "p-epoch");
    let projection_path = cwd.join("session.jsonl.projection");
    let projection_before = std::fs::read_to_string(&projection_path).unwrap_or_default();
    assert!(
        projection_before.contains("\"history_epoch\":4"),
        "projection={projection_before}"
    );
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    let report = timeout(Duration::from_secs(5), rx)
        .await
        .expect("rewind")
        .unwrap();
    assert_eq!(report.message, "rewound", "{report:?}");
    let second = send_prompt(&handle, "p-after", "again");
    timeout(Duration::from_secs(2), gates[1].0.notified())
        .await
        .expect("rewound actual request admitted");
    let second_pressure = event_pressure(&budget, 64, 32 * 1024);
    gates[1].1.notify_one();
    let second_epoch = timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Some(SessionEvent::DisplayStarted { source, .. }) => return source.history_epoch,
                Some(_) => {}
                None => panic!("event stream closed"),
            }
        }
    })
    .await
    .expect("second display source");
    assert_eq!(second_epoch, chat.history_epoch().await.unwrap());
    assert!(second_epoch > first_epoch);
    drop(second_pressure);
    gates[1].2.notify_one();
    let _ = timeout(Duration::from_secs(5), second).await;
    release_turn(&handle, "p-after");
    let projection_after = std::fs::read_to_string(&projection_path).unwrap_or_default();
    assert!(
        projection_after.contains(&projection_before),
        "rewind must not rewrite projection rows already written\nbefore={projection_before}\nafter={projection_after}"
    );
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn compaction_omits_refused_text_and_rewind_drops_stale_exclusion() {
    let budget = request_budget();
    let summary = format!(
        "<summary>\nkept going\n{}\n</summary>",
        sampler::scripted::summary_body(500)
    );
    let (summarizer, started, release) = request_gate(completed_text(&summary));
    let scripts = vec![
        completed_text("ok-a"),
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::ProviderRefusal {
                message: "Provider finish_reason: refusal".into(),
            },
        }]),
        completed_text("ok-b"),
        summarizer,
    ];
    let (handle, probe, _cwd) = spawn_reliable(budget.clone(), scripts).await;
    let mut events = handle.subscribe().unwrap();
    let drain = tokio::spawn(async move { while events.recv().await.is_some() {} });
    let kept = send_prompt(&handle, "p-kept", &"kept-user-turn ".repeat(40));
    timeout(Duration::from_secs(5), kept)
        .await
        .unwrap()
        .unwrap();
    release_turn(&handle, "p-kept");
    let refused = send_prompt(&handle, "p-refused", REFUSED_PROMPT);
    timeout(Duration::from_secs(5), refused)
        .await
        .unwrap()
        .unwrap();
    release_turn(&handle, "p-refused");
    let tail = send_prompt(&handle, "p-tail", "tail-user-turn");
    timeout(Duration::from_secs(5), tail)
        .await
        .unwrap()
        .unwrap();
    release_turn(&handle, "p-tail");

    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("actual summarizer request admitted after refusal setup");
    let pressure = event_pressure(&budget, 128, 64 * 1024);
    // The original boundary checks the actual compact input and exclusion.
    // Inspect it while its real producer is blocked and original headroom held;
    // native result/history commit is a later required-admission phase.
    let requests = probe.captured_requests();
    let summarizer = requests
        .iter()
        .find(|request| context_text(request).contains("Primary Request and Intent"))
        .expect("actual summarizer request");
    let summarized = context_text(summarizer);
    assert!(
        !summarized.contains(REFUSED_PROMPT),
        "refused turn entered the summary input: {summarized}"
    );
    assert!(summarized.contains("kept-user-turn"));
    drop(requests);
    drop(pressure);
    release.notify_one();
    let compact = timeout(Duration::from_secs(5), rx)
        .await
        .expect("compact")
        .unwrap();
    assert!(compact.is_ok(), "{compact:?}");
    let requests = probe.captured_requests();
    let summarizer = requests
        .iter()
        .find(|request| context_text(request).contains("Primary Request and Intent"))
        .expect("summarizer request");
    let summarized = context_text(summarizer);
    assert!(
        !summarized.contains(REFUSED_PROMPT),
        "refused turn entered the summary input: {summarized}"
    );
    assert!(summarized.contains("kept-user-turn"));
    handle.send(SessionCommand::Shutdown);
    drain.abort();
}

#[tokio::test]
async fn rewind_restamps_exclusion_boundary_for_the_new_epoch() {
    let budget = ContentBudget::new(64, 32 * 1024);
    let scripts = vec![
        completed_text("ok-a"),
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::ProviderRefusal {
                message: "Provider finish_reason: refusal".into(),
            },
        }]),
    ];
    let (handle, _, cwd) = spawn_reliable(budget, scripts).await;
    let mut events = handle.subscribe().unwrap();
    let drain = tokio::spawn(async move { while events.recv().await.is_some() {} });
    let kept = send_prompt(&handle, "p-kept", "kept-user-turn");
    timeout(Duration::from_secs(5), kept)
        .await
        .unwrap()
        .unwrap();
    release_turn(&handle, "p-kept");
    let refused = send_prompt(&handle, "p-refused", REFUSED_PROMPT);
    timeout(Duration::from_secs(5), refused)
        .await
        .unwrap()
        .unwrap();
    release_turn(&handle, "p-refused");
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::GetItems { respond_to: tx });
    let items = timeout(Duration::from_secs(2), rx)
        .await
        .expect("items")
        .unwrap()
        .unwrap();
    let refused_index = items
        .iter()
        .find_map(|item| match item {
            ConversationItem::User(user) if user.content.contains(REFUSED_PROMPT) => {
                user.prompt_index
            }
            _ => None,
        })
        .expect("refused prompt index");
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: Some(refused_index),
        respond_to: tx,
    });
    let report = timeout(Duration::from_secs(5), rx)
        .await
        .expect("rewind")
        .unwrap();
    assert_eq!(report.message, "rewound", "{report:?}");
    let meta: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(cwd.join("session.jsonl.meta.json")).unwrap_or_default(),
    )
    .unwrap_or(serde_json::Value::Null);
    let epoch = meta
        .get("history_epoch")
        .and_then(|epoch| epoch.as_u64())
        .expect("chat epoch");
    assert!(epoch > 0, "rewind must advance history epoch, meta={meta}");
    let boundary =
        std::fs::read_to_string(cwd.join("session.jsonl.model-context")).unwrap_or_default();
    let value: serde_json::Value =
        serde_json::from_str(&boundary).unwrap_or(serde_json::Value::Null);
    assert_eq!(
        value.get("history_epoch").and_then(|epoch| epoch.as_u64()),
        Some(epoch),
        "rewind must restamp the exclusion boundary, file={boundary}"
    );
    let excluded = value
        .get("excluded")
        .and_then(|ids| ids.as_array())
        .cloned()
        .unwrap_or_default();
    assert!(
        excluded.iter().all(|id| id.as_str() != Some("p-refused")),
        "an index that is gone must not keep excluding a restored turn: {boundary}"
    );
    handle.send(SessionCommand::Shutdown);
    drain.abort();
}

struct UnusedResolver;

#[async_trait]
impl ChildConfigResolver for UnusedResolver {
    async fn resolve(
        &self,
        _saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        Err(ReloadConfigError::EphemeralConfig)
    }
}

#[tokio::test]
async fn prompt_and_transcript_bodies_use_real_content_bytes() {
    let budget = ContentBudget::new(8, 100);
    let (tx, _rx) = session_event_channel();
    let tx = tx.with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
    let text = "p".repeat(500);
    assert!(
        tx.send(SessionEvent::PromptStarted {
            prompt_id: "p".into(),
            text: text.clone(),
            skill_name: None,
        })
        .is_err(),
        "PromptStarted text must enter ContentBudget instead of a flat 32-byte control exemption"
    );
    assert!(
        tx.send(SessionEvent::PromptSteered {
            prompt_id: "s".into(),
            text: text.clone(),
        })
        .is_err(),
        "PromptSteered text must enter ContentBudget"
    );
    assert!(
        tx.send(SessionEvent::PromptQueueState {
            running_prompt_id: None,
            running_key: None,
            queued: vec![QueuedPromptView {
                prompt_id: "q".into(),
                preview: "short".into(),
                text: text.clone(),
                image_spans: Vec::new(),
                kind: QueuedKind::Prompt,
                inject: false,
                leased: false,
            }],
        })
        .is_err(),
        "queued prompt text must enter ContentBudget"
    );
    assert!(
        tx.send(SessionEvent::SubagentTranscript {
            written: None,
            source: None,
            generation: 0,
            agent_id: "aa".into(),
            correlation: shell::session::AgentEventCorrelation {
                root_session_id: "root".into(),
                parent_session_id: Some("root".into()),
                session_id: "aa".into(),
                agent_path: "/root/aa".into(),
                turn_id: None,
                tool_call_id: None,
            },
            event: Box::new(SessionEvent::TextDelta { text }),
        })
        .is_err(),
        "a transcript that wraps body text must enter ContentBudget at the nested size"
    );
    assert_eq!(budget.snapshot().bytes, 0);
    assert_eq!(budget.snapshot().items, 0);

    let budget = ContentBudget::new(4, 8_000);
    let (tx, _rx) = session_event_channel();
    let tx = tx.with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
    let body = "y".repeat(400);
    tx.send(SessionEvent::PromptStarted {
        prompt_id: "fit".into(),
        text: body.clone(),
        skill_name: None,
    })
    .unwrap();
    assert_eq!(
        budget.snapshot().bytes,
        body.len(),
        "prompt text must be charged at its real length, not 32"
    );
    assert_eq!(budget.snapshot().items, 1);
    tx.send(SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 0,
        agent_id: "aa".into(),
        correlation: shell::session::AgentEventCorrelation {
            root_session_id: "root".into(),
            parent_session_id: Some("root".into()),
            session_id: "aa".into(),
            agent_path: "/root/aa".into(),
            turn_id: None,
            tool_call_id: None,
        },
        event: Box::new(SessionEvent::TextDelta {
            text: "nested".into(),
        }),
    })
    .unwrap();
    assert_eq!(
        budget.snapshot().bytes,
        body.len() + "nested".len(),
        "nested transcript bytes must be added to the content budget"
    );

    let budget = ContentBudget::new(1, 8_000);
    let (tx, _rx) = session_event_channel();
    let tx = tx.with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
    tx.send(SessionEvent::TextDelta { text: "hi".into() })
        .unwrap();
    assert!(
        tx.send(SessionEvent::Stopped {
            prompt_id: "p".into(),
            cause: StopCause::Error,
        })
        .is_ok(),
        "terminal events keep the reserved outbox quota"
    );
    assert_eq!(
        budget.snapshot().items,
        1,
        "a terminal event must not take a content-budget item"
    );
}

// The real todo tool uses a synchronous state mutex. A separate owner holds it
// until ToolStarted is observed; Drop always unblocks it, including on panic.
struct TodoStoreGate {
    unlock: Option<std::sync::mpsc::Sender<()>>,
    holder: Option<std::thread::JoinHandle<()>>,
}
impl Drop for TodoStoreGate {
    fn drop(&mut self) {
        if let Some(unlock) = self.unlock.take() {
            let _ = unlock.send(());
        }
        if let Some(holder) = self.holder.take() {
            holder.join().unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reliable_tool_lifecycle_budget_is_resource_error_not_cancel() {
    let budget = request_budget();
    let todo = "t".repeat(800);
    let arguments = serde_json::json!({
        "todos": [{"id": "a", "content": todo, "status": "pending"}]
    })
    .to_string();
    let scripts = vec![
        completed_with_calls(vec![tool_call("todo-1", "todo_write", &arguments)]),
        completed_text("after-tool"),
    ];
    let mut scripts = scripts;
    let (first, started, release) = request_gate(scripts.remove(0));
    scripts.insert(0, first);
    let (handle, probe, _) = spawn_reliable(budget.clone(), scripts).await;
    let mut events = handle.subscribe().unwrap();
    let bridge = handle.tool_bridge().unwrap();
    let todos = bridge.todos.clone();
    let (locked_tx, locked_rx) = oneshot::channel();
    let (unlock_tx, unlock_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _actual_todo_store = todos.lock().unwrap();
        locked_tx.send(()).unwrap();
        let _ = unlock_rx.recv();
    });
    locked_rx.await.unwrap();
    let tool_gate = TodoStoreGate {
        unlock: Some(unlock_tx),
        holder: Some(holder),
    };
    let outcome_rx = send_prompt(&handle, "p-todo", "write todos");
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("actual tool request admitted");
    release.notify_one();
    timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.expect("actual todo lifecycle");
            let started =
                matches!(&event, SessionEvent::ToolStarted { name, .. } if name == "todo_write");
            events.finish_write();
            if started {
                break;
            }
        }
    })
    .await
    .expect("actual todo tool blocked on real state mutex");
    let pressure = event_pressure(&budget, 32, 200);
    drop(tool_gate);
    let outcome = timeout(Duration::from_secs(5), outcome_rx)
        .await
        .expect("todo budget turn")
        .unwrap();
    assert!(
        matches!(outcome, TurnOutcome::Error { .. }),
        "tool lifecycle budget failure must be a resource error, got {outcome:?}"
    );
    assert_ne!(outcome, TurnOutcome::Cancelled);
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        1,
        "budget failure must stop the turn before the next sample"
    );
    let mut cause = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(100), events.recv()).await {
            Ok(Some(SessionEvent::Stopped {
                prompt_id,
                cause: stop,
            })) if prompt_id == "p-todo" => {
                cause = Some(stop);
                break;
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert_eq!(
        bridge.todo_items().first().unwrap().content.len(),
        800,
        "actual todo result exists; its oversized lifecycle snapshot failed delivery"
    );
    assert_eq!(cause, Some(StopCause::Error));
    drop(pressure);
    release_turn(&handle, "p-todo");
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn subagent_transcript_body_budget_ends_turn_with_error() {
    let budget = request_budget();
    let parent_started = Arc::new(tokio::sync::Notify::new());
    let parent_release = Arc::new(tokio::sync::Notify::new());
    let (parent_sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
        started: parent_started.clone(),
        release: parent_release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("parent-done", vec![]),
        }],
    }]);
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        parent_sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(budget.clone()).with_file_op_lock(FileOpLock::new()),
    );
    let store = SubagentStore::open(handle.session_path()).unwrap();
    let body = "t".repeat(2_000);
    let child_release = Arc::new(tokio::sync::Notify::new());
    let child_release_for_factory = child_release.clone();
    let child_started = Arc::new(tokio::sync::Notify::new());
    let child_go = Arc::new(tokio::sync::Notify::new());
    let child_started_for_factory = child_started.clone();
    let child_go_for_factory = child_go.clone();
    let factory = ChildSessionFactory::new(handle.permission(), store.directory().to_path_buf())
        .with_sampler_factory(move |_| {
            let (sampler, _) = scripted_handle(vec![ScriptedResponse::AtRequestStart {
                started: child_started_for_factory.clone(),
                release: child_go_for_factory.clone(),
                response: Box::new(ScriptedResponse::PreludeGate(PreludeGate {
                    started: Arc::new(tokio::sync::Notify::new()),
                    release: child_release_for_factory.clone(),
                    prelude: vec![SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: body.clone(),
                    }],
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("child-done", vec![]),
                    }],
                })),
            }]);
            sampler
        });
    let manager = AgentTreeManager::new(
        &handle,
        factory,
        SubagentBoot::empty(store),
        Arc::new(UnusedResolver),
        AgentTreeManagerConfig::default(),
    );
    let mut events = handle.subscribe().unwrap();
    let parent_turn = send_prompt(&handle, "p-parent", "hold");
    timeout(Duration::from_secs(5), parent_started.notified())
        .await
        .expect("parent sample started");
    let root_id = handle.session_id();
    timeout(
        Duration::from_secs(5),
        manager.spawn_agent(
            &root_id,
            "child_task",
            "child-task".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("p-parent"),
            "call-child-task",
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("spawn")
    .expect("child");

    timeout(Duration::from_secs(2), child_started.notified())
        .await
        .expect("actual child request before transcript prelude");
    let pressure = event_pressure(&budget, 16, 200);
    child_go.notify_one();
    let mut saw_body = false;
    let mut saw_error = false;
    let mut saw_cancel = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Some(SessionEvent::SubagentTranscript { event, written, .. })) => {
                if let Some(receipt) = written {
                    receipt.confirm(shell::SubagentWriteStatus::Written);
                }
                match event.as_ref() {
                    SessionEvent::TextDelta { text } if text.len() > 200 => saw_body = true,
                    SessionEvent::TurnEnded { outcome, .. } => {
                        saw_error = matches!(outcome, TurnOutcome::Error { .. });
                        saw_cancel = matches!(outcome, TurnOutcome::Cancelled);
                        break;
                    }
                    _ => {}
                }
            }
            Ok(Some(_)) => {}
            _ => {}
        }
    }
    drop(pressure);
    let _ = timeout(Duration::from_secs(3), manager.shutdown_descendants()).await;
    parent_release.notify_one();
    child_release.notify_one();
    let _ = timeout(Duration::from_secs(2), parent_turn).await;
    release_turn(&handle, "p-parent");
    handle.send(SessionCommand::Shutdown);
    assert!(
        !saw_body,
        "SubagentTranscript text larger than the content budget was delivered"
    );
    assert!(
        saw_error,
        "transcript budget failure must end the child turn with TurnOutcome::Error"
    );
    assert!(
        !saw_cancel,
        "transcript budget failure must not be StopCause::Cancel / TurnOutcome::Cancelled"
    );
}

fn release_received(events: &mut shell::SessionEventReceiver) {
    events.finish_write();
}

#[tokio::test]
async fn prompt_started_budget_ends_before_worker() {
    let budget = ContentBudget::new(8, 32);
    let (handle, probe, _) = spawn_reliable(budget, vec![completed_text("should-not-run")]).await;
    let mut events = handle.subscribe().unwrap();
    let outcome_rx = send_prompt(&handle, "p-big", &"p".repeat(500));
    let outcome = timeout(Duration::from_secs(5), outcome_rx)
        .await
        .expect("prompt started budget turn")
        .unwrap();
    assert!(
        matches!(outcome, TurnOutcome::Error { .. }),
        "PromptStarted budget failure must end the turn with TurnOutcome::Error before the worker starts, got {outcome:?}"
    );
    assert_ne!(outcome, TurnOutcome::Cancelled);
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        0,
        "PromptStarted budget failure must not start the worker"
    );
    let mut cause = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(100), events.recv()).await {
            Ok(Some(event)) => {
                release_received(&mut events);
                if let SessionEvent::Stopped {
                    prompt_id,
                    cause: stop,
                } = event
                {
                    if prompt_id == "p-big" {
                        cause = Some(stop);
                        break;
                    }
                }
            }
            _ => break,
        }
    }
    assert_eq!(cause, Some(StopCause::Error));
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn prompt_queue_budget_is_not_a_successful_send() {
    let budget = request_budget();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let scripts = vec![ScriptedResponse::Gated {
        started: started.clone(),
        release: release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("held", vec![]),
        }],
    }];
    let (handle, probe, _) = spawn_reliable(budget.clone(), scripts).await;
    let mut events = handle.subscribe().unwrap();
    let parent = send_prompt(&handle, "p-hold", "hold");
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("parent sample started");
    let pressure = event_pressure(&budget, 32, 200);
    let queued_text = "q".repeat(2_000);
    let queued = send_prompt(&handle, "p-queued", &queued_text);
    let queued_outcome = timeout(Duration::from_secs(2), queued).await;
    release.notify_one();
    let parent_outcome = timeout(Duration::from_secs(5), parent).await;
    let mut cause = None;
    let mut delivered_queue_body = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(100), events.recv()).await {
            Ok(Some(event)) => {
                release_received(&mut events);
                match event {
                    SessionEvent::PromptQueueState { queued, .. } => {
                        if queued.iter().any(|row| row.text == queued_text) {
                            delivered_queue_body = true;
                        }
                    }
                    SessionEvent::Stopped {
                        prompt_id,
                        cause: stop,
                    } if prompt_id == "p-hold" => {
                        cause = Some(stop);
                    }
                    _ => {}
                }
            }
            _ => break,
        }
    }
    drop(pressure);
    handle.send(SessionCommand::Shutdown);
    assert!(
        matches!(queued_outcome, Ok(Ok(TurnOutcome::Error { .. }))),
        "PromptQueueState budget failure was treated as a successful queue send: {queued_outcome:?}"
    );
    assert!(
        !delivered_queue_body,
        "the queued prompt body was delivered after the content budget rejected it"
    );
    let parent_outcome = parent_outcome.expect("parent turn").unwrap();
    assert!(
        matches!(parent_outcome, TurnOutcome::Error { .. }),
        "queue budget failure must not leave the running turn to complete, got {parent_outcome:?}"
    );
    assert_ne!(parent_outcome, TurnOutcome::Cancelled);
    assert_eq!(cause, Some(StopCause::Error));
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        1,
        "the queued prompt must not start after PromptQueueState was rejected"
    );
}

#[tokio::test]
async fn prompt_steered_budget_is_not_a_successful_send() {
    // Early queue state is released. The lease republish stays charged, so a
    // second copy of the steered text does not fit.
    let budget = request_budget();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let scripts = vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("ok", vec![]),
            }],
        },
        completed_text("after-steer"),
    ];
    let (handle, probe, _) = spawn_reliable(budget.clone(), scripts).await;
    let after_persist = Arc::new(tokio::sync::Notify::new());
    let resume = Arc::new(tokio::sync::Notify::new());
    handle.set_inject_test_pause(Some(shell::InjectTestPause {
        after_lease: None,
        after_persist: Some(after_persist.clone()),
        after_empty_lease: None,
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let resolving = Arc::new(tokio::sync::Notify::new());
    let resolve = Arc::new(tokio::sync::Notify::new());
    handle.set_steer_resolve_test_hold(resolving.clone(), resolve.clone());
    let mut events = handle.subscribe().unwrap();
    let parent = send_prompt(&handle, "p-run", "run");
    timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("parent sample started");
    let mut running_key = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while running_key.is_none() && tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Some(event)) => {
                release_received(&mut events);
                if let SessionEvent::PromptQueueState {
                    running_key: Some(key),
                    ..
                } = event
                {
                    if key.prompt_id == "p-run" {
                        running_key = Some(key);
                    }
                }
            }
            _ => break,
        }
    }
    let running_key = running_key.expect("running turn key");
    let setup_pressure = event_pressure(&budget, 64, 500);
    // Both independent setup owners coexist in the actor's synchronous batch:
    // PromptQueued preview 80 + queue text 320 + queue preview 80 = 480 <= 500.
    // The original 400 setup was already 560 > 500 before reaching the
    // tested boundary. Lease queue 400 + PromptSteered 320 still exceeds 500.
    let steer_text = "s".repeat(320);
    let (steer_tx, mut steer_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p-steer".into(),
        text: steer_text.clone(),
        route: FollowUpRoute::SteerCurrent {
            expected_target: TurnKey {
                prompt_id: running_key.prompt_id.clone(),
                generation: running_key.generation,
            },
        },
        respond_to: steer_tx,
        image_spans: Vec::new(),
    });
    let mut saw_queue_body = false;
    let queue_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !saw_queue_body && tokio::time::Instant::now() < queue_deadline {
        match timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Some(event)) => {
                release_received(&mut events);
                if let SessionEvent::PromptQueueState { queued, .. } = event {
                    if queued.iter().any(|row| row.text == steer_text) {
                        saw_queue_body = true;
                    }
                }
            }
            _ => break,
        }
    }
    assert!(
        saw_queue_body,
        "the steer must be queued inside the budget before PromptSteered is sent"
    );
    drop(setup_pressure);
    release.notify_one();
    timeout(Duration::from_secs(2), after_persist.notified())
        .await
        .expect("real steer lease and native interjection persisted");
    // Only this actual lease republish remains unacknowledged: 320 body + 80
    // preview = 400 bytes of the original 500-byte event allowance.
    let mut retained_lease_queue = None;
    timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.expect("actual lease queue republish");
            let leased = matches!(&event, SessionEvent::PromptQueueState { queued, .. }
                if queued.iter().any(|row| row.text == steer_text && row.leased));
            if leased {
                retained_lease_queue = Some(event);
                break;
            }
            if let Some(token) = events.last_write_token() {
                events.finish_write_token(token);
            }
        }
    })
    .await
    .expect("actual leased queue body before successful receipt");
    resume.notify_one();
    timeout(Duration::from_secs(2), resolving.notified())
        .await
        .expect("actual receipt producer holds resolved lease");
    let before_resolution = budget.snapshot();
    let pressure = event_pressure(&budget, 64 - 1, 500 - (320 + 80));
    assert_eq!(
        budget.snapshot().max_bytes - budget.snapshot().bytes + 320 + 80,
        500
    );
    eprintln!(
        "steer held lease 1 item/400 bytes original total=64/500 baseline={before_resolution:?}"
    );
    resolve.notify_one();
    let mut saw_steered_event = false;
    let steer_outcome = timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                event = events.recv() => {
                    let Some(event) = event else {
                        break TurnOutcome::Error { message: "event channel closed".into() };
                    };
                    if let SessionEvent::PromptSteered { text, .. } = &event {
                        if text == &steer_text {
                            saw_steered_event = true;
                        }
                    }
                    // Do not finish_write: the lease-time queue reservation must stay
                    // charged so PromptSteered cannot reuse that budget.
                }
                result = &mut steer_rx => {
                    break result.expect("steer reply");
                }
            }
        }
    })
    .await
    .expect("steer outcome");
    let _ = timeout(Duration::from_secs(3), parent).await;
    release_turn(&handle, "p-run");
    handle.shutdown().await.unwrap();
    assert!(
        saw_queue_body,
        "PromptQueueState of the steered prompt must have fit"
    );
    assert!(
        !saw_steered_event,
        "PromptSteered text was delivered after the content budget rejected it"
    );
    assert!(
        matches!(steer_outcome, TurnOutcome::Error { .. }),
        "PromptSteered budget failure was treated as TurnOutcome::Steered, got {steer_outcome:?}"
    );
    assert!(!matches!(steer_outcome, TurnOutcome::Steered { .. }));
    producer_idle(&probe).await;
    probe.requests.lock().unwrap().clear();
    drop(pressure);
    handle.shutdown_history().await.unwrap();
    drop((retained_lease_queue, events, handle));
    assert_eq!(budget.snapshot().bytes, 0);
    assert_eq!(budget.snapshot().items, 0);
}

#[tokio::test]
async fn subagent_updated_budget_ends_child_with_error() {
    let description = "d".repeat(180);
    let command = "sleep 2";
    // Same string bash uses for the tool summary. The status snapshot adds the
    // activity name and task line, so it does not fit once ToolStarted is held.
    // Slack covers a short ToolFinished preview after ToolStarted is released.
    let summary = format!("{description}\n$ {command}");
    let budget = request_budget();
    let summary_len = summary.len();
    let parent_started = Arc::new(tokio::sync::Notify::new());
    let parent_release = Arc::new(tokio::sync::Notify::new());
    let (parent_sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
        started: parent_started.clone(),
        release: parent_release.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("parent-done", vec![]),
        }],
    }]);
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        parent_sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(budget.clone()).with_file_op_lock(FileOpLock::new()),
    );
    let store = SubagentStore::open(handle.session_path()).unwrap();
    let description_for_child = description.clone();
    let child_lock_slot: Arc<Mutex<Option<tools::PendingFileOpLock>>> = Arc::new(Mutex::new(None));
    let child_lock_capture = Arc::clone(&child_lock_slot);
    let factory = ChildSessionFactory::new(handle.permission(), store.directory().to_path_buf())
        .with_sampler_factory(move |_| {
            let (sampler, _) = scripted_handle(vec![
                completed_with_calls(vec![tool_call(
                    "bash-1",
                    "bash",
                    &serde_json::json!({
                        "command": command,
                        "description": description_for_child,
                    })
                    .to_string(),
                )]),
                completed_text("child-done"),
            ]);
            sampler
        })
        .on_created(move |child| {
            if let Some(lock) = child.file_op_lock() {
                *child_lock_capture.lock().unwrap() = Some(lock.reserve_exclusive());
            }
        });
    let manager = AgentTreeManager::new(
        &handle,
        factory,
        SubagentBoot::empty(store),
        Arc::new(UnusedResolver),
        AgentTreeManagerConfig::default(),
    );
    let mut events = handle.subscribe().unwrap();
    let parent_turn = send_prompt(&handle, "p-parent", "hold");
    timeout(Duration::from_secs(5), parent_started.notified())
        .await
        .expect("parent sample started");
    let root_id = handle.session_id();
    timeout(
        Duration::from_secs(5),
        manager.spawn_agent(
            &root_id,
            "go",
            "go".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("p-parent"),
            "call-go",
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("spawn")
    .expect("child");
    let guard = child_lock_slot
        .lock()
        .unwrap()
        .take()
        .expect("child exclusive lock");

    let mut saw_prepared = false;
    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < drain_deadline {
        match timeout(Duration::from_millis(200), events.recv()).await {
            Ok(Some(event)) => {
                let prepared = matches!(
                    &event,
                    SessionEvent::SubagentTranscript { event, .. }
                        if matches!(event.as_ref(), SessionEvent::ToolCallPrepared { summary, .. } if summary.len() == summary_len)
                );
                if let SessionEvent::SubagentTranscript {
                    written: Some(receipt),
                    ..
                } = &event
                {
                    receipt.confirm(shell::SubagentWriteStatus::Written);
                }
                release_received(&mut events);
                if prepared {
                    saw_prepared = true;
                }
            }
            _ => {
                if saw_prepared {
                    break;
                }
            }
        }
    }
    assert!(
        saw_prepared,
        "child tool preparation must be visible before the status snapshot"
    );
    // The parent/child actual requests remain paid. Retire all earlier event
    // writes above, then restore exactly the original 64/270 event allowance
    // while the real tool is still blocked by its exclusive file-op lock.
    let pressure = event_pressure(&budget, 64, summary.len() + 80);
    drop(guard);

    let mut saw_update = false;
    let mut saw_error = false;
    let mut saw_cancel = false;
    let mut child_outcome = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(event)) = timeout(Duration::from_millis(200), events.recv()).await {
            if let SessionEvent::SubagentTranscript {
                written: Some(receipt),
                ..
            } = &event
            {
                receipt.confirm(shell::SubagentWriteStatus::Written);
            }
            release_received(&mut events);
            match event {
                SessionEvent::SubagentUpdated { snapshot } => {
                    if snapshot
                        .activity_summary
                        .as_ref()
                        .is_some_and(|summary| summary.len() >= summary_len)
                    {
                        saw_update = true;
                    }
                }
                SessionEvent::SubagentTranscript { event, .. } => {
                    if let SessionEvent::TurnEnded { outcome, .. } = event.as_ref() {
                        saw_error = matches!(outcome, TurnOutcome::Error { .. });
                        saw_cancel = matches!(outcome, TurnOutcome::Cancelled);
                        child_outcome = Some(outcome.clone());
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    drop(pressure);
    let _ = timeout(Duration::from_secs(3), manager.shutdown_descendants()).await;
    parent_release.notify_one();
    let _ = timeout(Duration::from_secs(2), parent_turn).await;
    release_turn(&handle, "p-parent");
    handle.send(SessionCommand::Shutdown);
    assert!(
        !saw_update,
        "SubagentUpdated status text larger than the content budget was delivered"
    );
    assert!(
        saw_error,
        "SubagentUpdated budget failure must end the child turn with TurnOutcome::Error, got {child_outcome:?}"
    );
    assert!(
        !saw_cancel,
        "SubagentUpdated budget failure must not be StopCause::Cancel / TurnOutcome::Cancelled"
    );
}

#[tokio::test]
async fn refused_turn_usage_does_not_restore_excluded_text() {
    let budget = request_budget();
    let refused = "r".repeat(400);
    let mut first = ConversationResponse::assistant("ok", vec![]);
    first.usage = Some(TokenUsage {
        input_tokens: Some(32),
        cached_input_tokens: Some(8),
        total_tokens: Some(40),
        completeness: UsageCompleteness::Complete,
        ..TokenUsage::default()
    });
    let scripts = vec![
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: first,
        }]),
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::ProviderRefusal {
                message: "Provider finish_reason: refusal".into(),
            },
        }]),
    ];
    let mut gated = Vec::new();
    let mut gates = Vec::new();
    for script in scripts {
        let (script, started, release) = request_gate(script);
        gated.push(script);
        gates.push((started, release));
    }
    let (handle, _, cwd) = spawn_reliable(budget.clone(), gated).await;
    let mut events = handle.subscribe().unwrap();
    let kept = send_prompt(&handle, "p-kept", "kept");
    timeout(Duration::from_secs(2), gates[0].0.notified())
        .await
        .expect("usage actual request admitted");
    let first_pressure = event_pressure(&budget, 64, 32 * 1024);
    gates[0].1.notify_one();
    timeout(Duration::from_secs(5), kept)
        .await
        .expect("kept turn")
        .unwrap();
    drop(first_pressure);
    release_turn(&handle, "p-kept");
    let before = handle.context_snapshot().await.unwrap();
    assert!(before.provider);
    assert_eq!(before.used, Some(40));
    assert_eq!(before.cache.total_input_tokens, 32);
    assert_eq!(before.cache.total_cached_input_tokens, 8);
    assert_eq!(before.breakdown.prompts.len(), 1);
    let kept_estimate = before.estimate.expect("visible kept turn");

    let refused_turn = send_prompt(&handle, "p-refused", &refused);
    timeout(Duration::from_secs(2), gates[1].0.notified())
        .await
        .expect("refused actual request admitted");
    let refused_pressure = event_pressure(&budget, 64, 32 * 1024);
    gates[1].1.notify_one();
    timeout(Duration::from_secs(5), refused_turn)
        .await
        .expect("refused turn")
        .unwrap();
    assert_eq!(
        handle.context_snapshot().await.unwrap_err(),
        chat::ChatError::ContentBudgetExceeded.to_string()
    );
    let mut refused_started = false;
    let mut saw_usage = false;
    let mut cause = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        match timeout(Duration::from_millis(100), events.recv()).await {
            Ok(Some(event)) => match event {
                SessionEvent::PromptStarted { prompt_id, .. } if prompt_id == "p-refused" => {
                    refused_started = true;
                }
                SessionEvent::Usage {
                    used_tokens,
                    used_known,
                    ..
                } if refused_started => {
                    // The full request projection cannot fit in the event allowance.
                    assert_eq!((used_known, used_tokens), (false, 0));
                    assert_eq!(event.usage(), None);
                    assert_eq!(event.cache_usage(), Some(before.cache));
                    saw_usage = true;
                }
                SessionEvent::Stopped {
                    prompt_id,
                    cause: stop,
                } if prompt_id == "p-refused" => {
                    cause = Some(stop);
                    break;
                }
                _ => {}
            },
            _ => break,
        }
    }
    drop(refused_pressure);
    release_turn(&handle, "p-refused");
    let after = handle.context_snapshot().await.unwrap();
    handle.send(SessionCommand::Shutdown);
    assert_eq!(cause, Some(StopCause::ProviderRefusal));
    assert!(saw_usage, "expected usage during the refused turn");
    // Check the filtered request independently of the unknown display value.
    // The last complete provider response predates the excluded prompt.
    assert!(after.provider);
    assert_eq!(after.used, Some(40));
    assert_eq!(after.breakdown.prompts, before.breakdown.prompts);
    assert_eq!(
        after.estimate,
        Some(kept_estimate),
        "the refused text must not contribute to the projected request"
    );
    let ledger = chat::usage::read_meta(&chat::usage::meta_path_for(&cwd.join("session.jsonl")))
        .unwrap()
        .expect("persisted usage after exclusion")
        .usage;
    assert_eq!(ledger.authoritative_total, Some(40));
    assert_eq!(ledger.estimated_since_model, 0);
}

fn write_held_skill(cwd: &std::path::Path) {
    let skill_dir = cwd.join(".tandrio").join("skills").join("heldreview");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: heldreview\ndescription: Notes held for release.\n---\nReview the held notes.\n",
    )
    .unwrap();
}

async fn stage_client_submission(
    path: &std::path::Path,
    message_id: &str,
    text: &str,
) -> ClientSubmission {
    let store = chat::ClientContentStore::open(path).unwrap();
    let staged = store
        .stage(vec![serde_json::json!({
            "type": "text",
            "text": text,
            "annotations": {"audience": ["user"], "note": "not-a-system-instruction"}
        })])
        .await
        .unwrap();
    let prepared = store.publish_ready(staged).await.unwrap();
    let meta = ClientMessageMeta {
        message_id: message_id.into(),
        content_ref: prepared.content_ref().clone(),
        history_epoch: 0,
    };
    ClientSubmission::new(prepared, meta)
}

fn user_contains(items: &[ConversationItem], needle: &str) -> bool {
    items.iter().any(|item| match item {
        ConversationItem::User(user) => user.content.contains(needle),
        _ => false,
    })
}

#[tokio::test]
async fn native_client_sample_keeps_execution_turn_separate_from_message_id() {
    for (turn_id, message_id) in [("same", "same"), ("internal-turn", "wire-message")] {
        let budget = request_budget();
        let (handle, _, _) = spawn_reliable(budget, vec![completed_text("identity done")]).await;
        let mut events = handle.subscribe().unwrap();
        let drain = tokio::spawn(async move {
            while events.recv().await.is_some() {
                events.finish_write();
            }
        });
        let submission =
            stage_client_submission(&handle.session_path(), message_id, "client body").await;
        let (accepted, completion) = handle
            .prompt_client(turn_id.into(), "client body".into(), submission)
            .unwrap();
        assert_eq!(accepted.await.unwrap().unwrap().prompt_id, turn_id);
        let outcome = timeout(Duration::from_secs(3), completion)
            .await
            .unwrap()
            .unwrap();
        let items = handle.items().await.unwrap();
        assert!(items.iter().any(|item| matches!(item, ConversationItem::User(user) if user.client_message.as_ref().is_some_and(|meta| meta.message_id == message_id))));
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drain.abort();
        let _ = drain.await;
        assert_eq!(
            outcome,
            TurnOutcome::Completed {
                final_text: "identity done".into()
            }
        );
        assert!(items.iter().any(|item| matches!(item, ConversationItem::Assistant(assistant) if assistant.display.as_ref().is_some_and(|display| display.source.owner.turn_id.as_deref() == Some(turn_id)))));
    }
}

#[tokio::test]
async fn holding_release_queues_prompt_skill_and_subagent() {
    let budget = request_budget();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let scripts = vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("held", vec![]),
            }],
        },
        completed_text("from-prompt"),
        completed_text("from-skill"),
        completed_text("from-client"),
        completed_text("from-subagent"),
    ];
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    std::fs::write(cwd.join("README"), "readme body\n").unwrap();
    write_held_skill(&cwd);
    let session_path = cwd.join("session.jsonl");
    let chat = ChatStateHandle::spawn(session_path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::allow_all()),
        test_wiring(budget.clone()),
    );
    let mut events = handle.subscribe().unwrap();
    let first_written = Arc::new(tokio::sync::Notify::new());
    let written = first_written.clone();
    let drain = tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            let first_stopped =
                matches!(&event, SessionEvent::Stopped { prompt_id, .. } if prompt_id == "p-hold");
            events.finish_write();
            if first_stopped {
                written.notify_one();
            }
        }
    });

    let first = send_prompt(&handle, "p-hold", "first prompt");
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("first sample starts");
    release.notify_one();
    let first_outcome = timeout(Duration::from_secs(5), first)
        .await
        .expect("first turn")
        .unwrap();
    assert!(matches!(first_outcome, TurnOutcome::Completed { .. }));
    timeout(Duration::from_secs(2), first_written.notified())
        .await
        .expect("actual first stop write settled");
    producer_idle(&probe).await;
    probe.requests.lock().unwrap().clear();
    assert_eq!(
        handle.pending_event_content_bytes(),
        0,
        "first turn event reservations must retire before the held barrier"
    );
    // The live native history remains paid; ledger zero belongs after shutdown.
    let pressure = event_pressure(&budget, 128, 64 * 1024);
    let submits = probe.submits.load(Ordering::SeqCst);

    let mut prompt = send_prompt(&handle, "p-prompt", "ordinary-held");
    let (skill_tx, mut skill_rx) = oneshot::channel();
    handle.send(SessionCommand::SkillPrompt {
        prompt_id: "p-skill".into(),
        name: "heldreview".into(),
        args: "notes".into(),
        original_input: "/heldreview notes".into(),
        image_spans: Vec::new(),
        respond_to: skill_tx,
    });
    let submission = stage_client_submission(&session_path, "msg-held", "client-held").await;
    let (accept_tx, mut accept_rx) = oneshot::channel();
    let (client_tx, mut client_rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: "p-client".into(),
        text: "client-held".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: client_tx,
        accepted_to: Some(accept_tx),
        client_submission: Some(submission),
    });
    let (sub_accept_tx, sub_accept_rx) = oneshot::channel();
    let (sub_tx, mut sub_rx) = oneshot::channel();
    handle.send(SessionCommand::SubmitSubagentPrompt {
        prompt_id: "p-sub".into(),
        text: "subagent-held".into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        accept: sub_accept_tx,
        respond_to: sub_tx,
    });
    let accepted_id = timeout(Duration::from_secs(2), sub_accept_rx)
        .await
        .expect("subagent accept")
        .unwrap();
    assert!(accepted_id.is_ok(), "{accepted_id:?}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        probe.submits.load(Ordering::SeqCst),
        submits,
        "prompt, skill, or subagent submission must not start a turn before ReleaseTurn"
    );
    assert!(
        timeout(Duration::from_millis(50), &mut prompt)
            .await
            .is_err(),
        "prompt must not start a turn before ReleaseTurn"
    );
    assert!(
        timeout(Duration::from_millis(50), &mut skill_rx)
            .await
            .is_err(),
        "skill must not start a turn before ReleaseTurn"
    );
    assert!(
        timeout(Duration::from_millis(50), &mut client_rx)
            .await
            .is_err(),
        "client submission must not start a turn before ReleaseTurn"
    );
    assert!(
        timeout(Duration::from_millis(50), &mut sub_rx)
            .await
            .is_err(),
        "subagent submission must not start a turn before ReleaseTurn"
    );
    let items = handle.items().await.expect("items while release is held");
    assert!(
        !user_contains(&items, "subagent-held"),
        "subagent idle persist must wait until after ReleaseTurn"
    );
    assert!(
        !user_contains(&items, "client-held"),
        "client submission must stay queued until after ReleaseTurn"
    );
    assert!(
        timeout(Duration::from_millis(50), &mut accept_rx)
            .await
            .is_err(),
        "client submission must not insert before ReleaseTurn"
    );

    drop(pressure);
    drop(items);
    release_turn(&handle, "p-hold");
    let prompt_outcome = timeout(Duration::from_secs(5), &mut prompt)
        .await
        .expect("prompt after release")
        .unwrap();
    assert_eq!(
        prompt_outcome,
        TurnOutcome::Completed {
            final_text: "from-prompt".into()
        }
    );
    release_turn(&handle, "p-prompt");
    let skill_outcome = timeout(Duration::from_secs(5), &mut skill_rx)
        .await
        .expect("skill after release")
        .unwrap();
    assert_eq!(
        skill_outcome,
        TurnOutcome::Completed {
            final_text: "from-skill".into()
        }
    );
    release_turn(&handle, "p-skill");
    let accepted = timeout(Duration::from_secs(5), &mut accept_rx)
        .await
        .expect("client accept")
        .unwrap()
        .unwrap();
    assert_eq!(accepted.prompt_id, "p-client");
    let client_outcome = timeout(Duration::from_secs(5), &mut client_rx)
        .await
        .expect("client after release")
        .unwrap();
    assert_eq!(
        client_outcome,
        TurnOutcome::Completed {
            final_text: "from-client".into()
        }
    );
    release_turn(&handle, "p-client");
    let sub_outcome = timeout(Duration::from_secs(5), &mut sub_rx)
        .await
        .expect("subagent after release")
        .unwrap();
    assert_eq!(
        sub_outcome,
        TurnOutcome::Completed {
            final_text: "from-subagent".into()
        }
    );
    let items = handle.items().await.expect("items after release");
    assert!(user_contains(&items, "subagent-held"));
    release_turn(&handle, "p-sub");
    drop(items);
    handle.shutdown().await.unwrap();
    drain.abort();
    let _ = drain.await;
    producer_idle(&probe).await;
    probe.requests.lock().unwrap().clear();
    handle.shutdown_history().await.unwrap();
    drop(handle);
    assert_eq!(
        budget.snapshot().bytes,
        0,
        "all original event and actual native owners retire after shutdown"
    );
    assert_eq!(budget.snapshot().items, 0);
}

#[test]
fn native_dequeue_clears_previous_identity_without_releasing_pending_write() {
    let budget = ContentBudget::new(32, 4096);
    let (tx, mut rx) = session_event_channel();
    tx.bind_identity(
        "session",
        "executor",
        std::path::Path::new("session.jsonl"),
        0,
    );
    let tx = tx.with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
    tx.set_turn_generation("reliable", 1);
    tx.send(SessionEvent::TextDelta {
        text: "root".into(),
    })
    .unwrap();
    let root_body = rx.try_recv().unwrap();
    let root = rx.last_write_token().unwrap();
    let root_source = rx.last_source().unwrap();
    assert_eq!(
        root_source.display_source().owner.turn_id.as_deref(),
        Some("reliable")
    );
    assert_eq!(budget.snapshot().bytes, 4);

    let tx = tx.with_policy(EventDeliveryPolicy::Native);
    tx.send(SessionEvent::TextDelta {
        text: "native".into(),
    })
    .unwrap();
    let native_body = rx.try_recv().unwrap();
    assert_eq!(
        rx.last_write_token(),
        None,
        "a dequeue with no actual inflight has no write token"
    );
    assert!(
        rx.last_source().is_none(),
        "native dequeue must not inherit the preceding reliable source"
    );
    assert_eq!(
        budget.snapshot().bytes,
        4,
        "clearing last identity must preserve the earlier actual pending owner"
    );
    rx.finish_write_token(root);
    assert_eq!(budget.snapshot().bytes, 0);
    drop((root_body, native_body, root_source));
}

#[tokio::test]
async fn frozen_child_sender_preserves_actual_old_turn_and_generation_after_new_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("child.jsonl");
    let (tx, mut rx) = session_event_channel();
    tx.bind_identity("child", "child", &path, 0);
    let tx = tx.with_policy(EventDeliveryPolicy::Reliable(ContentBudget::new(
        100,
        1024 * 1024,
    )));
    tx.set_turn_generation("old", 7);
    let old = tx.scoped_turn("old", 7);
    tx.set_turn_generation("new", 8);
    let new = tx.scoped_turn("new", 8);
    new.send(SessionEvent::TextDelta {
        text: "current".into(),
    })
    .unwrap();
    old.send(SessionEvent::TextDelta {
        text: "late from actual old worker".into(),
    })
    .unwrap();
    rx.recv().await.unwrap();
    let current = rx.last_source().unwrap();
    assert_eq!(
        current.display_source().owner.turn_id.as_deref(),
        Some("new")
    );
    assert_eq!(current.generation(), 8);
    rx.finish_write();
    rx.recv().await.unwrap();
    let late = rx.last_source().unwrap();
    assert_eq!(late.display_source().owner.turn_id.as_deref(), Some("old"));
    assert_eq!(late.generation(), 7);
    rx.finish_write();
    assert!(
        Arc::ptr_eq(&late, &rx.last_source().unwrap()),
        "legacy last_source remains observable after finish_write"
    );
}

#[test]
fn fix1_dequeue_tokens_release_only_the_named_event_and_native_needs_no_token() {
    let budget = ContentBudget::new(100, 1024 * 1024);
    let (tx, mut rx) = session_event_channel();
    let tx = tx.with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
    tx.send(SessionEvent::TextDelta {
        text: "root".repeat(1000),
    })
    .unwrap();
    tx.send(SessionEvent::TextDelta {
        text: "child".into(),
    })
    .unwrap();
    let _root = rx.try_recv().unwrap();
    let root = rx.last_write_token().unwrap();
    let _child = rx.try_recv().unwrap();
    let child = rx.last_write_token().unwrap();
    rx.finish_write_token(child);
    assert_eq!(budget.snapshot().bytes, 4000);
    rx.finish_write_token(child);
    assert_eq!(budget.snapshot().bytes, 4000, "duplicate ACK must be inert");
    let (other, mut other_rx) = session_event_channel();
    let other = other.with_policy(EventDeliveryPolicy::Reliable(budget.clone()));
    other
        .send(SessionEvent::TextDelta {
            text: "other".into(),
        })
        .unwrap();
    other_rx.try_recv().unwrap();
    rx.finish_write_token(other_rx.last_write_token().unwrap());
    assert_eq!(
        budget.snapshot().bytes,
        4005,
        "foreign receiver token must be inert"
    );
    rx.finish_write_token(root);
    assert_eq!(budget.snapshot().bytes, 5);
    other_rx.finish_write();
    assert_eq!(
        budget.snapshot().bytes,
        0,
        "sequential native consumers retain the FIFO API"
    );
    let (native, mut native_rx) = session_event_channel();
    native
        .send(SessionEvent::TextDelta {
            text: "native".into(),
        })
        .unwrap();
    native_rx.try_recv().unwrap();
    assert_eq!(native_rx.last_write_token(), None);
    native_rx.finish_write();
}

#[tokio::test]
async fn automatic_compaction_waits_for_fallback_delivery_before_the_next_tool() {
    for mode in ["confirmed", "abandoned", "dropped", "cancelled", "failed"] {
        let failed = mode == "failed";
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("README"), "real tool result").unwrap();
        let budget = request_budget();
        let processing = shell::EventProcessingAdmission::new(budget.clone(), |_, _| {
            shell::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            }
        })
        .unwrap();
        let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        chat.push_indexed_user_message("old".into(), 1)
            .await
            .unwrap();
        chat.push_item(ConversationItem::assistant("previous", vec![]))
            .await
            .unwrap();
        let mut scripts = if failed {
            // A soft threshold failure resumes the ordinary turn, after
            // delivering the failure notice from the exhausted retries.
            (0..3).map(|_| completed_text("still working")).collect()
        } else {
            vec![
                ScriptedResponse::Events(vec![SamplingEvent::Error {
                    request_id: String::new(),
                    error: SamplingError::ContextWindowExceeded,
                }]),
                completed_text(&sampler::scripted::summary_body(1024)),
            ]
        };
        let before_tool = scripts.len();
        scripts.extend([
            completed_with_calls(vec![tool_call(
                "fast",
                "read_file",
                r#"{"file_path":"README"}"#,
            )]),
            completed_text("done"),
        ]);
        let (sampler, probe) = sampler::scripted_handle_with_limits(scripts, 56_000, 8192);
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat.clone(),
            Arc::new(AtomicPermission::allow_all()),
            test_wiring(budget.clone()).with_delivery_policy(
                EventDeliveryPolicy::ReliablePrepared(budget.clone(), processing),
            ),
        );
        if failed {
            handle.set_auto_compact_threshold(1);
            assert_eq!(handle.auto_compact_threshold_percent().await.unwrap(), 1);
        }
        let mut events = handle.subscribe().unwrap();
        let reply = send_prompt(&handle, "fast", "read");
        // Integration builds use the real three-second delay between attempts.
        let terminal_timeout = Duration::from_secs(if failed { 15 } else { 5 });
        let receipt = timeout(terminal_timeout, async {
            let mut finished = false;
            loop {
                let event = events.recv().await.unwrap();
                events.finish_write();
                match event {
                    SessionEvent::CompactionFinished { status, .. } => {
                        let expected = if failed {
                            shell::CompactionTerminal::Failed
                        } else {
                            shell::CompactionTerminal::Completed
                        };
                        assert_eq!(status, expected);
                        finished = true;
                    }
                    SessionEvent::OutputBarrier { receipt } => {
                        assert!(finished);
                        break receipt;
                    }
                    SessionEvent::TurnEnded { outcome, .. } => panic!("premature end: {outcome:?}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        // A delayed consumer must be able to commit its fallback before a
        // new provider assistant or its tool binding reaches the writer.
        assert_eq!(probe.submits.load(Ordering::SeqCst) as usize, before_tool);
        let stored = chat.items().await.unwrap();
        let summary = chat::retained_compaction_summary(&stored);
        let (text, kind) = if failed {
            assert!(summary.is_none());
            (
                "Compaction failed.".to_owned(),
                protocol::NativeFallbackKind::Notice,
            )
        } else {
            (
                format!("Compaction completed.\n\n{}", summary.unwrap()),
                protocol::NativeFallbackKind::CompactionSummary,
            )
        };
        let display = protocol::NativeAssistantDisplay {
            id: chat::native_fallback_display_id(),
            source: protocol::DisplaySource {
                owner: protocol::ExecutionOwner {
                    session_id: "session".into(),
                    executor_id: None,
                    turn_id: None,
                },
                history_epoch: chat.history_epoch().await.unwrap(),
            },
            stream: None,
            fallback: Some(kind),
        };
        // Only a receipted native display append can legitimately advance
        // the history after preflight without invalidating its sample anchor.
        let mut append = chat
            .prepare_native_assistant_display(&text, &display, &budget)
            .unwrap();
        let written = append.resume().await.unwrap();
        assert_eq!(written.history_epoch, display.source.history_epoch);
        drop(append);
        assert_eq!(probe.submits.load(Ordering::SeqCst) as usize, before_tool);
        if mode == "cancelled" {
            let (ack, stopped) = oneshot::channel();
            handle.send(SessionCommand::Cancel {
                drop_queue: false,
                quiet_drop: false,
                respond_to: ack,
            });
            timeout(Duration::from_secs(3), stopped)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                timeout(Duration::from_secs(3), reply)
                    .await
                    .unwrap()
                    .unwrap(),
                TurnOutcome::Cancelled
            );
            assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
            drop(receipt);
        } else {
            if mode == "confirmed" || failed {
                receipt.confirm();
            } else if mode == "abandoned" {
                receipt.abandon();
            }
            drop(receipt);
            let outcome = timeout(Duration::from_secs(5), async {
                loop {
                    let event = events.recv().await.unwrap();
                    events.finish_write();
                    match event {
                        SessionEvent::OutputBarrier { receipt } => receipt.confirm(),
                        SessionEvent::TurnEnded { outcome, .. } => break outcome,
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(reply.await.unwrap(), outcome);
            if mode == "confirmed" || failed {
                assert_eq!(
                    outcome,
                    TurnOutcome::Completed {
                        final_text: "done".into()
                    }
                );
                let requests = probe.captured_requests();
                assert_eq!(requests.len(), before_tool + 2);
                assert!(!context_text(&requests[before_tool]).contains("Compaction completed."));
                assert!(context_text(&requests[before_tool + 1]).contains("real tool result"));
            } else {
                assert!(
                    matches!(outcome, TurnOutcome::Error { message } if message.contains("output delivery"))
                );
                assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
            }
        }
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn accepted_prompt_keeps_completion_funding_when_content_is_full() {
    for (full_items, full_bytes) in [(false, true), (true, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let budget = ContentBudget::new(4096, 2 * 1024 * 1024);
        let processing = shell::EventProcessingAdmission::new(budget.clone(), |event, _| {
            shell::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: if matches!(
                    event,
                    SessionEvent::TurnEnded { .. } | SessionEvent::TextDelta { .. }
                ) {
                    1024
                } else {
                    0
                },
                retained_growth: 0,
            }
        })
        .unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
            started: started.clone(),
            release,
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("", vec![]),
            }],
        }]);
        let chat = ChatStateHandle::spawn(dir.path().join("history.jsonl"), "sys".into())
            .await
            .unwrap();
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat,
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(budget.clone()).with_delivery_policy(
                EventDeliveryPolicy::ReliablePrepared(budget.clone(), processing.clone()),
            ),
        );
        let mut events = handle.subscribe().unwrap();
        let (done, reply) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "prepaid".into(),
            text: "start".into(),
            image_spans: vec![],
            route: FollowUpRoute::Queue,
            respond_to: done,
            accepted_to: None,
            client_submission: None,
        });
        timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        drop(handle.config_snapshot().await.unwrap());
        while events.try_recv().is_ok() {
            events.finish_write();
        }
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if full_items {
                    state.max_items - state.items
                } else {
                    0
                },
                if full_bytes {
                    state.max_bytes - state.bytes
                } else {
                    0
                },
            )
            .unwrap();
        let (ack, cancelled) = oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue: false,
            quiet_drop: false,
            respond_to: ack,
        });
        timeout(Duration::from_secs(2), cancelled)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(2), reply)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::Cancelled
        );
        let terminal = timeout(Duration::from_millis(300), async {
        while let Some(event) = events.recv().await {
            let done = matches!(event, SessionEvent::TurnEnded { ref prompt_id, outcome: TurnOutcome::Cancelled, .. } if prompt_id == "prepaid");
            events.finish_write();
            if done { return true; }
        }
        false
    }).await.unwrap_or(false);
        drop(pressure);
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(events);
        drop(handle);
        drop(processing);
        assert!(
            terminal,
            "accepted prompt lost its necessary terminal at full content budget"
        );
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }
}

#[tokio::test]
async fn accepted_queue_lease_cancel_drains_complete_snapshots_at_full_quota() {
    check_queue_lease_full(false, false).await;
}

#[tokio::test]
async fn accepted_steer_resolution_retains_payload_owner_at_full_quota() {
    check_queue_lease_full(true, false).await;
}

#[tokio::test]
async fn dropped_steer_lease_resolves_without_a_written_or_successful_receipt() {
    check_queue_lease_full(false, true).await;
}

async fn check_queue_lease_full(persisted: bool, abandoned: bool) {
    for (full_items, full_bytes) in [(false, true), (true, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let budget = ContentBudget::new(4096, 8 * 1024 * 1024);
        let processing = shell::EventProcessingAdmission::new(budget.clone(), |_, _| {
            shell::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 0,
                retained_growth: 0,
            }
        })
        .unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let (sampler, _) = scripted_handle(vec![ScriptedResponse::Gated {
            started: started.clone(),
            release: Arc::new(tokio::sync::Notify::new()),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("", vec![]),
            }],
        }]);
        let chat = ChatStateHandle::spawn(dir.path().join("history.jsonl"), "sys".into())
            .await
            .unwrap();
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat,
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(budget.clone()).with_delivery_policy(
                EventDeliveryPolicy::ReliablePrepared(budget.clone(), processing.clone()),
            ),
        );
        let mut events = handle.subscribe().unwrap();
        let parent_id = "parent-".to_owned() + &"p".repeat(513);
        let parent = send_prompt(&handle, &parent_id, "start");
        timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        drop(handle.config_snapshot().await.unwrap());
        let target = handle.running_turn().unwrap();
        let image = protocol::ImageSpan {
            id: "image-".to_owned() + &"i".repeat(211),
            start: 0,
            end: 7,
            placeholder: "[image]".into(),
            image: protocol::ImageRef::path("/tmp/queue image.png"),
        };
        let first_text = "[image]\n".to_owned() + &"中文 queue body ".repeat(2000);
        let first_id = "queued-".to_owned() + &"q".repeat(381);
        let (first_tx, first) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: first_id.clone(),
            text: first_text.clone(),
            image_spans: vec![image.clone()],
            route: FollowUpRoute::Queue,
            respond_to: first_tx,
            accepted_to: None,
            client_submission: None,
        });
        handle.send(SessionCommand::QueueSteer {
            prompt_id: first_id.clone(),
            expected_target: target.clone(),
        });
        let (second_tx, second) = oneshot::channel();
        let (accepted_tx, accepted_rx) = oneshot::channel();
        handle.send(SessionCommand::Prompt {
            prompt_id: "second".into(),
            text: "second complete body".into(),
            image_spans: vec![],
            route: FollowUpRoute::StrictSteer {
                expected_target: target.clone(),
            },
            respond_to: second_tx,
            accepted_to: Some(accepted_tx),
            client_submission: None,
        });
        assert!(timeout(Duration::from_secs(2), accepted_rx)
            .await
            .unwrap()
            .unwrap()
            .is_ok());
        // Accepted strict steer has its own before-start terminal even while
        // its edit hold excludes it from the lease granted for the first row.
        handle.send(SessionCommand::QueueBeginEdit {
            prompt_id: "second".into(),
        });
        let (lease_tx, lease_rx) = oneshot::channel();
        handle.send(SessionCommand::LeasePendingSteers {
            target,
            close_if_empty: false,
            respond_to: lease_tx,
        });
        let lease = timeout(Duration::from_secs(2), lease_rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(lease.items.len(), 1);
        assert_eq!(lease.items[0].text, first_text);
        let lease_id = lease.lease_id;
        let mut lease = Some(lease);
        let retained_previews = handle.queued_previews();
        assert_eq!(retained_previews.len(), 2);

        drop(handle.config_snapshot().await.unwrap());
        let mut last_queue = None;
        while let Ok(event) = events.try_recv() {
            if let SessionEvent::PromptQueueState { queued, .. } = event {
                last_queue = Some(queued);
            }
            events.finish_write();
        }
        let queued = last_queue.unwrap();
        assert_eq!(queued.len(), 2);
        assert!(queued[0].leased && queued[0].inject);
        assert_eq!(queued[0].text, first_text);
        assert_eq!(queued[0].image_spans, vec![image.clone()]);
        drop(queued);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if full_items {
                    state.max_items - state.items
                } else {
                    0
                },
                if full_bytes {
                    state.max_bytes - state.bytes
                } else {
                    0
                },
            )
            .unwrap();
        let full = budget.snapshot();
        let same_previews = handle.queued_previews();
        assert!(Arc::ptr_eq(&retained_previews, &same_previews));
        assert_eq!(
            budget.snapshot(),
            full,
            "a full-quota reader shares the paid snapshot without a new allocation"
        );
        drop(same_previews);
        // Ordinary new work must fail before replacing accepted queue state.
        let refused = send_prompt(&handle, "over-quota", &"new work".repeat(10000));
        assert!(matches!(
            timeout(Duration::from_secs(2), refused)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::Error { .. }
        ));
        assert_eq!(
            budget.snapshot(),
            full,
            "rejected admission leaked a queue obligation"
        );
        if abandoned {
            drop(lease.take());
            // The actual actor processes the lease's Drop return before cancel.
            drop(handle.config_snapshot().await.unwrap());
        }
        let (cancel_tx, cancel_rx) = oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: true,
            respond_to: cancel_tx,
        });
        drop(handle.config_snapshot().await.unwrap());
        if !abandoned {
            handle.send(SessionCommand::ResolveSteerLease {
                lease_id,
                persisted_prompt_ids: if persisted {
                    vec![first_id.clone()]
                } else {
                    vec![]
                },
                reason: shell::SteerResolveReason::Cancelled,
            });
        }
        timeout(Duration::from_secs(2), cancel_rx)
            .await
            .unwrap()
            .unwrap();
        let first_outcome = timeout(Duration::from_secs(2), first)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            first_outcome,
            if persisted {
                TurnOutcome::Steered {
                    target_prompt_id: parent_id.clone(),
                }
            } else {
                TurnOutcome::Cancelled
            }
        );
        for reply in [second, parent] {
            assert_eq!(
                timeout(Duration::from_secs(2), reply)
                    .await
                    .unwrap()
                    .unwrap(),
                TurnOutcome::Cancelled
            );
        }
        drop(handle.config_snapshot().await.unwrap());
        let mut states = Vec::new();
        let mut before_start = Vec::new();
        let mut parent_terminal = false;
        let mut steered = false;
        while let Ok(event) = events.try_recv() {
            match event {
                SessionEvent::PromptQueueState {
                    running_prompt_id,
                    running_key,
                    queued,
                } => states.push((running_prompt_id, running_key, queued)),
                SessionEvent::PromptSteered { prompt_id, text } => {
                    assert_eq!(prompt_id, first_id);
                    assert_eq!(text, first_text);
                    steered = true;
                }
                SessionEvent::PromptCompletedBeforeStart {
                    prompt_id, outcome, ..
                } => {
                    assert_eq!(outcome, TurnOutcome::Cancelled);
                    before_start.push(prompt_id);
                }
                SessionEvent::TurnEnded {
                    prompt_id, outcome, ..
                } if prompt_id == parent_id => {
                    assert_eq!(outcome, TurnOutcome::Cancelled);
                    parent_terminal = true;
                }
                _ => {}
            }
            events.finish_write();
        }
        if abandoned {
            assert_eq!(states.len(), 4);
            let released = states.remove(0);
            assert!(released.1.is_some());
            assert_eq!(released.2.len(), 2);
            assert!(!released.2[0].leased && !released.2[0].inject);
        }
        assert_eq!(
            states.len(),
            3,
            "close admission, drain lease, retire worker each publish exactly once"
        );
        assert_eq!(states[0].0.as_deref(), Some(parent_id.as_str()));
        assert!(states[0].1.is_none());
        assert_eq!(states[0].2.len(), 2);
        assert_eq!(states[0].2[0].prompt_id, first_id);
        assert_eq!(states[0].2[0].text, first_text);
        assert_eq!(states[0].2[0].image_spans, vec![image]);
        assert_eq!(states[0].2[0].leased, !abandoned);
        assert!(states[1].2.is_empty());
        assert!(states[2].0.is_none() && states[2].1.is_none() && states[2].2.is_empty());
        assert_eq!(
            before_start,
            if persisted {
                vec!["second".to_owned()]
            } else {
                vec![first_id, "second".to_owned()]
            }
        );
        assert_eq!(steered, persisted);
        assert!(parent_terminal);
        handle.send(SessionCommand::ReleaseTurn {
            prompt_id: parent_id,
        });
        drop(handle.config_snapshot().await.unwrap());
        assert!(
            events.try_recv().is_err(),
            "release with identical observable state creates no duplicate snapshot"
        );
        drop(pressure);
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        let closed_previews = handle.queued_previews();
        assert!(closed_previews.is_empty());
        drop((states, events, handle, processing));
        assert!(
            budget.snapshot().bytes > 0,
            "external lease DTO still owns its paid payload"
        );
        let with_lease = budget.snapshot().bytes;
        drop(lease);
        if !abandoned {
            assert!(
                budget.snapshot().bytes < with_lease,
                "the lease has its own paid allocation, independent of shared previews"
            );
        }
        assert!(
            budget.snapshot().bytes > 0,
            "external immutable previews retain their actual owner after the hub and lease drop"
        );
        drop(retained_previews);
        assert_eq!(
            budget.snapshot().bytes,
            0,
            "an empty closed-session preview must not retain a per-session budget reservation"
        );
        assert_eq!(budget.snapshot().items, 0);
        drop(closed_previews);
    }
}

#[tokio::test]
async fn completion_summary_preserves_full_body_and_reply_across_delivery_modes() {
    for mode in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let budget = ContentBudget::new(4096, 2 * 1024 * 1024);
        let processing = shell::EventProcessingAdmission::new(budget.clone(), |_, _| {
            shell::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            }
        })
        .unwrap();
        let policy = match mode {
            0 => EventDeliveryPolicy::Native,
            1 => EventDeliveryPolicy::Reliable(budget.clone()),
            _ => EventDeliveryPolicy::ReliablePrepared(budget.clone(), processing.clone()),
        };
        let body = "界".repeat(6000);
        let (sampler, _) = scripted_handle(vec![ScriptedResponse::Events(vec![
            SamplingEvent::TextDelta {
                request_id: String::new(),
                text: body.clone(),
            },
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(&body, vec![]),
            },
        ])]);
        let chat = ChatStateHandle::spawn(dir.path().join("history.jsonl"), "sys".into())
            .await
            .unwrap();
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_owned(),
            sampler,
            chat,
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(budget.clone()).with_delivery_policy(policy),
        );
        let mut events = handle.subscribe().unwrap();
        let reply = send_prompt(&handle, "unicode-completion", "go");
        let (displayed, terminal) = timeout(Duration::from_secs(3), async {
            let mut displayed = String::new();
            while let Some(event) = events.recv().await {
                match event {
                    SessionEvent::TextDelta { text } => displayed.push_str(&text),
                    SessionEvent::TurnEnded { outcome, .. } => {
                        events.finish_write();
                        return (displayed, outcome);
                    }
                    _ => {}
                }
                events.finish_write();
            }
            panic!("terminal stream closed");
        })
        .await
        .unwrap();
        assert_eq!(displayed, body, "stream body is unchanged in mode {mode}");
        assert_eq!(
            timeout(Duration::from_secs(2), reply)
                .await
                .unwrap()
                .unwrap(),
            TurnOutcome::Completed {
                final_text: body.clone()
            }
        );
        let TurnOutcome::Completed { final_text } = terminal else {
            panic!("completed class retained")
        };
        assert_eq!(
            final_text,
            if mode == 2 {
                body[..8193].to_owned()
            } else {
                body
            }
        );
        release_turn(&handle, "unicode-completion");
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
        drop(events);
        drop(handle);
        drop(processing);
        assert_eq!(budget.snapshot().bytes, 0);
    }
}

#[tokio::test]
async fn skill_catalog_budget_rejection_preserves_configuration_and_releases_owners() {
    for (full_items, full_bytes) in [(false, true), (true, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".agents/skills/ship");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: ship\ndescription: Ship a release\n---\nRelease instructions.\n",
        )
        .unwrap();
        let budget = ContentBudget::new(128, 2 * 1024 * 1024);
        let processing = shell::EventProcessingAdmission::new(budget.clone(), |_, _| {
            shell::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 1024,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sampler, _) = scripted_handle(Vec::new());
        let chat = ChatStateHandle::spawn(dir.path().join("history.jsonl"), "sys".into())
            .await
            .unwrap();
        let handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            sampler,
            chat,
            Arc::new(AtomicPermission::deny_by_default()),
            test_wiring(budget.clone()).with_delivery_policy(
                EventDeliveryPolicy::ReliablePrepared(budget.clone(), processing.clone()),
            ),
        );
        let mut events = handle.subscribe().unwrap();
        let roots = skills::DiscoveryRoots {
            cwd: dir.path().to_path_buf(),
            ..Default::default()
        };
        let config = skills::SkillsConfig::default();
        let catalog = skills::discover(&roots, &config).unwrap();
        assert!(catalog.get("ship").unwrap().enabled);
        handle
            .extensions()
            .configure_skills(config, roots, Arc::new(catalog));
        // ReadConfig is handled after run() has published its initial usage and
        // model windows, so their real owners are drained before pressure.
        drop(handle.config_snapshot().await.unwrap());
        while events.try_recv().is_ok() {
            events.finish_write();
        }
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if full_items {
                    state.max_items - state.items
                } else {
                    0
                },
                if full_bytes {
                    state.max_bytes - state.bytes
                } else {
                    0
                },
            )
            .unwrap();
        let full = budget.snapshot();
        let result = timeout(
            Duration::from_secs(2),
            handle
                .submit_set_skill_enabled("ship".into(), false)
                .completion,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            result.is_err(),
            "a failed catalog admission must not report a committed skill toggle: {result:?}"
        );
        assert!(
            handle
                .skills_status()
                .iter()
                .find(|skill| skill.name == "ship")
                .unwrap()
                .enabled
        );
        assert_eq!(
            budget.snapshot().bytes,
            full.bytes,
            "rejected preparation leaves no ghost reservation"
        );
        assert_eq!(budget.snapshot().items, full.items);
        drop(pressure);
        handle.shutdown().await.unwrap();
        drop((events, handle, processing));
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }
}
