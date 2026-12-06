use super::*;

fn ready(call: ToolCall) -> SamplingEvent {
    SamplingEvent::ToolCallReady {
        request_id: String::new(),
        tool_index: 0,
        call,
    }
}

fn read(id: &str, path: &str) -> ToolCall {
    tool_call(
        id,
        "read_file",
        &serde_json::json!({"target_file":path}).to_string(),
    )
}

fn screen(view: &mut TuiView) -> String {
    view.draw().unwrap();
    view.test_backend().to_string()
}

async fn session(scripts: Vec<ScriptedResponse>) -> (tempfile::TempDir, SessionHandle) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["first-fixture.txt", "second-fixture.txt"] {
        std::fs::write(dir.path().join(name), name).unwrap();
    }
    let chat = ChatStateHandle::spawn(dir.path().join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(scripts);
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(ProviderScope::new(ApiBackend::Responses, "test", "gpt-5")),
    );
    (dir, handle)
}

async fn collect_turn(
    events: &mut shell::SessionEventReceiver,
    view: &mut TuiView,
    mut on_event: impl FnMut(&SessionEvent),
) -> TurnOutcome {
    timeout(Duration::from_secs(7), async {
        loop {
            let event = events.recv().await.unwrap();
            view.apply_event(&event);
            on_event(&event);
            if let SessionEvent::TurnEnded { outcome, .. } = event {
                break outcome;
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn tool_lifecycle_cancel_and_discard_settle_the_original_read_card() {
    for cancel in [false, true] {
        let release = Arc::new(Notify::new());
        let (_dir, handle) = session(vec![
            ScriptedResponse::PrefixGated {
                started: Arc::new(Notify::new()),
                release: release.clone(),
                prefix: vec![ready(read("wire-id", "first-fixture.txt"))],
                suffix: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        "",
                        vec![read("wire-id|fc_item", "second-fixture.txt")],
                    ),
                }],
            },
            completed_text("Done."),
        ])
        .await;
        let mut events = handle.subscribe().unwrap();
        let mut view = TuiView::headless_for_test(100, 25);
        view.begin_turn();
        let _turn = handle.submit_prompt("Read a fixture".into()).unwrap();
        let mut finished = Vec::new();
        let mut started = false;
        let outcome = collect_turn(&mut events, &mut view, |event| match event {
            SessionEvent::ToolStarted { call_id, .. } if call_id == "wire-id" => {
                started = true;
                if cancel {
                    handle.send(SessionCommand::Cancel {
                        drop_queue: false,
                        quiet_drop: false,
                        respond_to: oneshot::channel().0,
                    });
                } else {
                    release.notify_one();
                }
            }
            SessionEvent::ToolFinished {
                call_id, outcome, ..
            } => finished.push((call_id.clone(), *outcome)),
            _ => {}
        })
        .await;

        let display = screen(&mut view);
        assert!(
            started,
            "the provisional read must start before cancellation or discard"
        );
        assert!(!display.contains("running"), "{display}");
        assert!(
            display.contains("first-fixture.txt") || display.contains("2 files"),
            "{display}"
        );
        let old_outcome = if cancel {
            assert!(matches!(outcome, TurnOutcome::Cancelled), "{outcome:?}");
            protocol::InvocationOutcome::Cancelled
        } else {
            assert!(
                matches!(outcome, TurnOutcome::Completed { .. }),
                "{outcome:?}"
            );
            assert!(
                finished.contains(&(
                    "wire-id|fc_item".into(),
                    protocol::InvocationOutcome::Succeeded
                )),
                "{finished:?}"
            );
            protocol::InvocationOutcome::Skipped
        };
        assert_eq!(
            finished.iter().filter(|(id, _)| id == "wire-id").count(),
            1,
            "{finished:?}"
        );
        assert!(
            finished.contains(&("wire-id".into(), old_outcome)),
            "{finished:?}"
        );
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn tool_lifecycle_truncated_response_finishes_the_existing_preview_once() {
    let call = read("wire-id", "first-fixture.txt");
    let release = Arc::new(Notify::new());
    let mut response = ConversationResponse::assistant("", vec![call.clone()]);
    response.stop_reason = Some(protocol::StopReason::MaxTokens);
    let (_dir, handle) = session(vec![
        ScriptedResponse::PrefixGated {
            started: Arc::new(Notify::new()),
            release: release.clone(),
            prefix: vec![ready(call)],
            suffix: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response,
            }],
        },
        completed_text("Done."),
    ])
    .await;
    let mut events = handle.subscribe().unwrap();
    let mut view = TuiView::headless_for_test(100, 25);
    view.begin_turn();
    let _turn = handle.submit_prompt("Read a fixture".into()).unwrap();
    let mut prepared = 0;
    let mut outcomes = Vec::new();
    let outcome = collect_turn(&mut events, &mut view, |event| match event {
        SessionEvent::ToolCallPrepared { call_id, .. } if call_id == "wire-id" => prepared += 1,
        SessionEvent::ToolStarted { call_id, .. } if call_id == "wire-id" => release.notify_one(),
        SessionEvent::ToolFinished {
            call_id,
            outcome,
            summary,
            ..
        } if call_id == "wire-id" => {
            assert!(summary.contains("output token limit"), "{summary}");
            outcomes.push(*outcome);
        }
        _ => {}
    })
    .await;
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_eq!(prepared, 1);
    assert_eq!(outcomes, [protocol::InvocationOutcome::Failed]);
    let display = screen(&mut view);
    assert!(!display.contains("running"), "{display}");
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn tool_lifecycle_reused_id_keeps_each_turns_read_card() {
    let (_dir, handle) = session(vec![
        completed_with_calls("", vec![read("same-id", "first-fixture.txt")]),
        completed_text("First response"),
        completed_with_calls("", vec![read("same-id", "second-fixture.txt")]),
        completed_text("Second response"),
    ])
    .await;
    let mut events = handle.subscribe().unwrap();
    let mut view = TuiView::headless_for_test(100, 25);
    for prompt in ["First prompt.", "Second prompt."] {
        view.echo_user(prompt);
        view.begin_turn();
        let _turn = handle.submit_prompt(prompt.into()).unwrap();
        let outcome = collect_turn(&mut events, &mut view, |_| {}).await;
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
    }
    let live = screen(&mut view);
    assert_eq!(live.matches("second-fixture.txt").count(), 1, "{live}");
    assert_eq!(live.matches("first-fixture.txt").count(), 1, "{live}");
    assert!(
        live.find("first-fixture.txt") < live.find("Second prompt."),
        "{live}"
    );
    assert!(
        live.find("Second prompt.") < live.find("second-fixture.txt"),
        "{live}"
    );
    let items = handle.items().await.unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|i| matches!(i, ConversationItem::ToolResult(_)))
            .count(),
        2
    );
    view.replace_items(&items);
    let replayed = screen(&mut view);
    assert!(
        replayed.contains("first-fixture.txt") && replayed.contains("second-fixture.txt"),
        "{replayed}"
    );
    handle.shutdown().await.unwrap();
}
