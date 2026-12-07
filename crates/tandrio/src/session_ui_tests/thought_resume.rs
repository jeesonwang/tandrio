use super::*;
use crossterm::event::{Event, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use serde_json::{json, Value};

const THOUGHT: &str = "Check the file before editing.";

fn reasoning_output() -> Value {
    json!({
        "type": "reasoning",
        "id": "rs_test",
        "summary": [],
        "content": [
            {"type": "reasoning_text", "text": "Check the file "},
            {"type": "reasoning_text", "text": "before editing."}
        ]
    })
}

fn responses_scope() -> ProviderScope {
    ProviderScope::new(ApiBackend::Responses, "test", "gpt-5")
}

async fn resume_and_expand_thought(path: PathBuf) -> String {
    let cwd = path.parent().unwrap().to_path_buf();
    let (_, current) = chat::create_session_file(&cwd).unwrap();
    let (permission, asks_rx) = InteractivePermission::pair();
    let factory = live_host_factory(
        cwd.clone(),
        permission.clone(),
        Arc::new(AtomicUsize::new(0)),
    );
    let handle = AgentHost::new_session(
        cwd,
        test_sampler_config(),
        permission.clone(),
        Some(current),
        test_wiring(),
    )
    .await
    .unwrap();
    let events = handle.subscribe().unwrap();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let mut view = RecordingView::with_inner(TuiView::headless_for_test(80, 24));
    view.hosted = true;
    let pickers = view.session_pickers.clone();
    let bound = view.bound_changes.clone();
    let ui = tokio::spawn(async move {
        let code = run_session_loop_with_factory(
            handle,
            events,
            permission,
            asks_rx,
            input_rx,
            None,
            None,
            test_sampler_config(),
            test_wiring(),
            factory,
            &mut view,
        )
        .await;
        (code, view.inner)
    });

    input_tx.send(InputEvent::Line("/resume".into())).unwrap();
    wait_fork_cond(
        || {
            pickers
                .lock()
                .unwrap()
                .iter()
                .flatten()
                .flatten()
                .any(|entry| entry.path == path)
        },
        "the saved session to appear in /resume",
    )
    .await;
    let session_id = path.file_stem().unwrap().to_str().unwrap().to_owned();
    input_tx.send(InputEvent::ResumeSession(path)).unwrap();
    wait_fork_cond(
        || bound.lock().unwrap().last() == Some(&session_id),
        "the saved session to replace the current session",
    )
    .await;
    input_tx.send(InputEvent::Line("/exit".into())).unwrap();
    let (code, mut view) = timeout(Duration::from_secs(5), ui).await.unwrap().unwrap();
    assert_eq!(code, 0);
    view.draw().unwrap();
    let collapsed = view.test_backend().to_string();
    let row = collapsed
        .lines()
        .position(|line| line.contains("Thought for"))
        .unwrap_or_else(|| panic!("missing Thought header\n{collapsed}"));
    assert!(!collapsed.contains(THOUGHT), "{collapsed}");
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        view.handle_crossterm(Event::Mouse(MouseEvent {
            kind,
            column: 4,
            row: row as u16,
            modifiers: KeyModifiers::NONE,
        }));
    }
    view.handle_crossterm(Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    view.draw().unwrap();
    view.test_backend().to_string()
}

#[tokio::test]
async fn resume_thought_recovers_visible_text_from_legacy_history() {
    let dir = tempfile::tempdir().unwrap();
    let (_, path) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("Review a file".into())
        .await
        .unwrap();
    chat.push_item(ConversationItem::Reasoning(protocol::ReasoningItem {
        scope: responses_scope(),
        text: None,
        encrypted: None,
        id: Some("rs_test".into()),
        raw: Some(protocol::ProviderRawItem::new(reasoning_output().to_string()).unwrap()),
        duration_ms: Some(1200),
    }))
    .await
    .unwrap();
    chat.push_item(ConversationItem::assistant("Done.", vec![]))
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();

    let expanded = resume_and_expand_thought(path).await;
    assert!(expanded.contains("Thought for 1.2s"), "{expanded}");
    assert!(expanded.contains(THOUGHT), "{expanded}");
}

#[tokio::test]
async fn resume_thought_preserves_new_responses_body_after_saving() {
    let mut acc = sampler::ResponsesAccumulator::new(responses_scope());
    let delta = json!({"output_index": 0, "item_id": "rs_test", "delta": THOUGHT});
    acc.apply("response.reasoning_text.delta", &delta, &delta.to_string())
        .unwrap();
    let terminal = json!({"response": {"output": [reasoning_output(), {
        "type": "message", "content": [{"type": "output_text", "text": "Done."}]
    }]}});
    acc.apply("response.completed", &terminal, &terminal.to_string())
        .unwrap();
    let (sampler, _) = scripted_handle(vec![ScriptedResponse::Events(vec![
        SamplingEvent::Completed {
            request_id: String::new(),
            response: acc.into_response().unwrap(),
        },
    ])]);
    let dir = tempfile::tempdir().unwrap();
    let (_, path) = chat::create_session_file(dir.path()).unwrap();
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        dir.path().to_path_buf(),
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(responses_scope()),
    );
    let mut events = handle.subscribe().unwrap();
    let _turn = handle.submit_prompt("Review a file".into()).unwrap();
    let outcome = timeout(Duration::from_secs(5), async {
        loop {
            if let SessionEvent::TurnEnded { outcome, .. } = events.recv().await.unwrap() {
                break outcome;
            }
        }
    })
    .await
    .unwrap();
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    handle.retire().await.unwrap();

    let saved = std::fs::read_to_string(&path).unwrap();
    let reasoning = saved
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|item| item["type"] == "reasoning")
        .expect("the turn saved a reasoning item");
    let expanded = resume_and_expand_thought(path).await;
    assert_eq!(reasoning["text"].as_str(), Some(THOUGHT), "{expanded}");
    assert!(expanded.contains(THOUGHT), "{expanded}");
}
