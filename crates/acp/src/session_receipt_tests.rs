use super::*;
use serde_json::Value;

async fn fixture() -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    fixture_for(2).await
}

async fn fixture_for(
    version: u64,
) -> (
    tempfile::TempDir,
    crate::Gateway,
    SessionCell,
    tokio::task::JoinHandle<crate::AcpResult<()>>,
    tokio::io::BufReader<tokio::io::DuplexStream>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
    let home = tempfile::tempdir().unwrap();
    let storage = crate::SessionStorageLayout {
        root: home.path().into(),
    };
    let factory = crate::ShellSessionFactory::new(storage.clone()).with_sampler_factory(|| {
        let mut response = protocol::ConversationResponse::assistant("done", vec![]);
        response.stop_reason = Some(protocol::StopReason::Stop);
        sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
            sampler::SamplingEvent::Completed {
                request_id: String::new(),
                response,
            },
        ])])
        .0
    });
    let gateway = crate::Gateway::new(
        Arc::new(factory),
        crate::AcpServerOptions {
            limits: crate::ServerLimits::default(),
            storage,
            workspace: crate::WorkspaceProfile {
                namespace: "receipt-phases".into(),
                writable_roots: vec![],
            },
            shutdown: CancellationToken::new(),
        },
    );
    let (client, agent) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(agent);
    let serving = gateway.clone();
    let driver = tokio::spawn(async move {
        serving
            .serve_streams(read.compat(), write.compat_write())
            .await
    });
    let mut client = tokio::io::BufReader::new(client);
    let mut session = None;
    for (id, method, params) in [
        (
            "init",
            "initialize",
            if version == 1 {
                serde_json::json!({"protocolVersion":1,"clientCapabilities":{}})
            } else {
                serde_json::json!({"protocolVersion":2,"info":{"name":"receipt-phases","version":"1"},"capabilities":{}})
            },
        ),
        (
            "new",
            "session/new",
            serde_json::json!({"cwd":home.path(),"mcpServers":[]}),
        ),
    ] {
        let request = serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        client
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let response: Value = serde_json::from_str(&line).unwrap();
            if response["id"] == id {
                assert!(response["result"].is_object(), "{response}");
                if id == "new" {
                    session = response["result"]["sessionId"].as_str().map(str::to_owned);
                }
                break;
            }
        }
    }
    let cell = gateway.lifecycle().session(&session.unwrap()).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !cell.inner.live_ready.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    (home, gateway, cell, driver, client)
}

#[tokio::test]
async fn written_foreground_stays_owned_until_deferred_operation_finishes() {
    let (_home, gateway, cell, driver, _client) = fixture().await;
    let share = cell.share_foreground().unwrap();
    share.started.store(true, Ordering::SeqCst);
    let ticket = gateway.peer().notify("session/update", serde_json::json!({"sessionId":cell.native_id(),"update":{"sessionUpdate":"state_update","state":"idle"}})).unwrap();
    share.submitted(&[ticket]);
    gateway.outbox().written(ticket).await.unwrap();
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        cell.is_busy(),
        "Written cannot end a still-running deferred operation"
    );
    assert!(cell.share_foreground().is_err());
    share.finish();
    assert!(
        !cell.is_busy(),
        "the successful barrier and operation completion settle synchronously"
    );
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn dropping_submitted_operation_keeps_actual_turn_owner_until_close() {
    let (_home, gateway, cell, driver, _client) = fixture().await;
    let share = cell.share_foreground().unwrap();
    let prepared = cell.prepare_follow_up("hello").await.unwrap();
    let (accepted, _) = cell
        .handle()
        .prompt_client(
            "future-drop".into(),
            prepared.text,
            prepared.client_submission,
        )
        .unwrap();
    let handle = cell.handle().clone();
    share.hold_lease(TurnLease::hold(
        cell.inner.owner.clone(),
        "future-drop",
        1,
        move || {
            handle.send(SessionCommand::ReleaseTurn {
                prompt_id: "future-drop".into(),
            });
        },
    ));
    let (started, ready) = oneshot::channel();
    let operation = tokio::spawn(async move {
        let _share = share;
        accepted.await.unwrap().unwrap();
        let _ = started.send(());
        std::future::pending::<()>().await;
    });
    ready.await.unwrap();
    operation.abort();
    assert!(operation.await.unwrap_err().is_cancelled());
    assert!(
        cell.is_busy(),
        "future Drop is not a terminal response receipt"
    );
    assert!(cell.share_foreground().is_err());
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    assert!(
        !cell.is_busy(),
        "confirmed actor close can settle the retained real owner"
    );
    driver.abort();
}

#[tokio::test]
async fn admission_settles_exact_written_owner_before_watcher_runs() {
    let (_home, gateway, cell, driver, _client) = fixture().await;
    let ticket = gateway.peer().notify("session/update", serde_json::json!({"sessionId":cell.native_id(),"update":{"sessionUpdate":"state_update","state":"idle"}})).unwrap();
    gateway.outbox().written(ticket).await.unwrap();
    let share = cell.share_foreground().unwrap();
    share.started.store(true, Ordering::SeqCst);
    let rpc = share.rpc;
    drop(share);
    assert!(
        cell.is_busy(),
        "operation end without its terminal ticket stays pending"
    );
    gateway.lifecycle().submit_receipt(rpc, vec![ticket]);
    // No await: the physical receipt exists, but the weak watcher cannot run.
    let next = cell
        .share_foreground()
        .expect("exact Written admission must settle synchronously");
    drop(next);
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[path = "session_setup_receipt_tests.rs"]
mod setup_tests;

#[tokio::test]
async fn task3b_public_skip_survives_actual_notify_rejection() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(version).await;
        let mut reserved = Vec::new();
        while let Ok(ticket) = gateway
            .outbox()
            .enqueue(crate::OutboundAction::notification(
                "session/update",
                serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
            ))
        {
            reserved.push(ticket);
        }
        cell.inner.skip_agent_journal.store(true, Ordering::SeqCst);
        let send = || {
            if version == 1 {
                cell.emit(&v1::SessionId::new(cell.native_id()), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"SKIP_RETRY"}})).unwrap())
            } else {
                emit_v2(&cell.inner, &cell.native_id(), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message","messageId":"skip-retry","content":[]})).unwrap())
            }
        };
        assert!(send().is_err(), "real data outbox is full");
        assert!(
            cell.inner.skip_agent_journal.load(Ordering::SeqCst),
            "rejected notify consumed journal skip"
        );
        for ticket in reserved {
            gateway.outbox().release_unsent(ticket);
        }
        let ticket = send().unwrap().unwrap();
        gateway.outbox().written(ticket).await.unwrap();
        assert!(!cell.inner.skip_agent_journal.load(Ordering::SeqCst));
        assert!(flush_pending_journal(&cell.inner));
        let (rows, _hold) = chat::ProjectionJournal::snapshot_reserved(
            &cell.handle().session_path(),
            &cell.inner.links.content_budget,
        )
        .unwrap();
        assert!(!rows
            .iter()
            .any(|row| row.payload.to_string().contains("SKIP_RETRY")
                || row.payload.to_string().contains("skip-retry")));
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

#[tokio::test]
async fn task3b_public_prepare_budget_and_rejected_notify_reclaim_hold() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(version).await;
        let send = || {
            if version == 1 {
                cell.emit(&v1::SessionId::new(cell.native_id()), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"PREPARED_BUDGET"}})).unwrap())
            } else {
                emit_v2(&cell.inner, &cell.native_id(), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message","messageId":"prepared-budget","content":[{"type":"text","text":"PREPARED_BUDGET"}]})).unwrap())
            }
        };
        let budget = &cell.inner.links.content_budget;
        // Borrow the real existing scanner without preparing or warming any
        // candidate row. Its capacity and reservation survive rejected rows.
        let scanner = chat::ProjectionJournal::open(&cell.handle().session_path()).unwrap()
            .prepare_append_workspace(budget).unwrap();
        let initial_scanner = scanner.lock().unwrap().reserved_bytes();
        let initial_capacity = scanner.lock().unwrap().line_capacity();
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(1, snapshot.max_bytes - snapshot.bytes - 128)
            .unwrap();
        let queued = gateway.outbox().queued_bytes();
        assert!(send().is_err(), "row reservation must reject before notify");
        assert_eq!(gateway.outbox().queued_bytes(), queued);
        drop(pressure);
        let before = budget.snapshot().bytes;
        let mut reserved = Vec::new();
        while let Ok(ticket) = gateway
            .outbox()
            .enqueue(crate::OutboundAction::notification(
                "session/update",
                serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
            ))
        {
            reserved.push(ticket);
        }
        assert!(
            send().is_err(),
            "actual notify admission rejects full outbox"
        );
        let scanner_growth = scanner.lock().unwrap().reserved_bytes() - initial_scanner;
        assert!(scanner.lock().unwrap().line_capacity() > initial_capacity,
            "first rejected candidate still leaves its actual raw scanner allocation");
        assert_eq!(budget.snapshot().bytes, before + scanner_growth,
            "only the independently observed actual scanner survives rejection; row/encoding guards drop");
        let retained = budget.snapshot().bytes;
        for _ in 0..100 {
            assert!(send().is_err());
            assert_eq!(budget.snapshot().bytes, retained,
                "repeated rejection must not accumulate phantom reservations");
        }
        let smaller = if version == 1 {
            cell.emit(&v1::SessionId::new(cell.native_id()), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"x"}})).unwrap())
        } else {
            emit_v2(&cell.inner, &cell.native_id(), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message","messageId":"prepared-budget","content":[{"type":"text","text":"x"}]})).unwrap())
        };
        assert!(smaller.is_err());
        assert_eq!(budget.snapshot().bytes, retained, "smaller rejected row reuses the same capacity");
        for ticket in reserved {
            gateway.outbox().release_unsent(ticket);
        }
        let ticket = send().unwrap().unwrap();
        assert!(
            budget.snapshot().bytes > before,
            "admitted row retains independent hold"
        );
        gateway.outbox().written(ticket).await.unwrap();
        assert!(flush_pending_journal(&cell.inner));
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        assert_eq!(budget.snapshot().bytes, scanner.lock().unwrap().reserved_bytes(),
            "after actual close only this explicit scanner owner remains");
        drop(scanner);
        assert_eq!(budget.snapshot().bytes, 0, "last actual scanner owner releases its buffer");
        driver.abort();
    }
}


#[tokio::test]
async fn root_neutral_partial_append_resumes_exact_suffix() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    let path = cell.inner.handle.session_path();
    let source = protocol::DisplaySource {
        owner: crate::factory::execution_owner(&cell.native_id()), history_epoch: 0,
    };
    prepare_root_event(&cell.inner, &SessionEvent::CompactionStarted {
        id: "recovery".into(), source, epoch: 0,
    }).unwrap();
    for text in ["first retained summary", "second retained summary"] {
        prepare_root_event(&cell.inner, &SessionEvent::CompactionSummary {
            id: "recovery".into(), text: text.repeat(1024),
            op: shell::CompactionSummaryOp::Append, epoch: 0,
        }).unwrap();
    }
    let end = SessionEvent::CompactionFinished {
        id: "recovery".into(), status: shell::CompactionTerminal::Completed,
        error: None, epoch: 0,
    };
    crate::projection::fail_neutral_append_after(&path, 1);
    assert!(prepare_root_event(&cell.inner, &end).is_err());
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    let first = journal.snapshot().await.unwrap();
    let first: Vec<_> = first.iter().filter(|row| row.payload.get("neutralCompaction").is_some()).collect();
    assert_eq!(first.len(), 1, "the first real append must be committed");
    let id = first[0].id.clone();
    assert!(cell.inner.pending_neutral.lock().unwrap().contains_key("recovery"),
        "a failed append must retain the actual unwritten suffix");
    assert!(cell.inner.links.content_budget.snapshot().bytes >= 40_000,
        "the retained suffix must still own its actual allocation");
    prepare_root_event(&cell.inner, &end).unwrap();
    let rows = journal.snapshot().await.unwrap();
    let rows: Vec<_> = rows.iter().filter(|row| row.payload.get("neutralCompaction").is_some()).collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].id, id, "the committed prefix must not be appended again");
    assert_eq!(rows.iter().map(|row| row.payload["neutralCompaction"]["op"].as_str().unwrap()).collect::<Vec<_>>(),
        ["start", "chunk", "chunk", "finish"]);
    assert_eq!(rows[1].payload["neutralCompaction"]["text"], "first retained summary".repeat(1024));
    assert_eq!(rows[2].payload["neutralCompaction"]["text"], "second retained summary".repeat(1024));
    assert!(cell.inner.pending_neutral.lock().unwrap().is_empty());
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_fallback_precommit_failure_keeps_pending_text() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
    let path = cell.inner.handle.session_path();
    crate::projection::fail_next_fallback_commits(&path, 1);
    let mut tickets = Vec::new();
    assert!(commit_pending_fallbacks(&cell.inner, &mut tickets).await.is_err());
    assert_eq!(cell.inner.pending_fallback.lock().unwrap().len(), 1,
        "precommit failure may not discard the pending history/wire responsibility");
    commit_pending_fallbacks(&cell.inner, &mut tickets).await.unwrap();
    assert_eq!(tickets.len(), 1);
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    gateway.outbox().barrier(&tickets).await.unwrap();
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}


fn fallback_history_count(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path).unwrap().matches("Images omitted for this model.").count()
}

#[tokio::test]
async fn root_fallback_wire_rejection_does_not_repeat_native_history() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
    let mut reserved = Vec::new();
    while let Ok(ticket) = gateway.outbox().enqueue(crate::OutboundAction::notification(
        "session/update", serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
    )) { reserved.push(ticket); }
    let mut tickets = Vec::new();
    assert!(commit_pending_fallbacks(&cell.inner, &mut tickets).await.is_err());
    let path = cell.handle().session_path();
    assert_eq!(fallback_history_count(&path), 1, "history committed before the wire rejection");
    assert_eq!(cell.inner.pending_fallback.lock().unwrap().len(), 1,
        "wire failure must preserve the stable message and history committed state");
    let stable_id = cell.inner.pending_fallback.lock().unwrap().front().unwrap().id.clone();
    for _ in 0..4 {
        assert!(commit_pending_fallbacks(&cell.inner, &mut tickets).await.is_err());
        assert_eq!(cell.inner.pending_fallback.lock().unwrap().front().unwrap().id, stable_id);
        assert_eq!(fallback_history_count(&path), 1);
    }
    for ticket in reserved { gateway.outbox().release_unsent(ticket); }
    commit_pending_fallbacks(&cell.inner, &mut tickets).await.unwrap();
    assert_eq!(fallback_history_count(&path), 1, "only wire may be retried");
    assert_eq!(tickets.len(), 1);
    gateway.outbox().barrier(&tickets).await.unwrap();
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    client.read_line(&mut line).await.unwrap();
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(frame["params"]["update"]["messageId"], stable_id);
    assert_eq!(frame["params"]["update"]["content"]["text"], "Images omitted for this model.");
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_fallback_dropped_pending_append_resumes_original_request() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    for _ in 0..2 { queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap(); }
    let mut tickets = Vec::new();
    {
        let mut operation = Box::pin(commit_pending_fallbacks(&cell.inner, &mut tickets));
        assert!(futures::poll!(operation.as_mut()).is_pending(), "real native history request awaits its actor");
    }
    // This actor barrier establishes the original Push has actually committed.
    cell.handle().history_epoch().await.unwrap();
    let path = cell.handle().session_path();
    assert_eq!(fallback_history_count(&path), 1);
    assert_eq!(cell.inner.pending_fallback.lock().unwrap().len(), 2,
        "dropping the caller cannot drop the original pending request or its suffix");
    commit_pending_fallbacks(&cell.inner, &mut tickets).await.unwrap();
    assert_eq!(fallback_history_count(&path), 2);
    assert_eq!(tickets.len(), 2);
    gateway.outbox().barrier(&tickets).await.unwrap();
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_history_identity_keeps_actual_reader_owner_after_replacement() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    let budget = Arc::clone(&cell.inner.links.content_budget);
    let before = budget.snapshot();
    let source = protocol::DisplaySource {
        owner: crate::factory::execution_owner(&cell.native_id()), history_epoch: 0,
    };
    let first = SessionEvent::DisplayStarted {
        id: "a".repeat(128 * 1024), kind: protocol::DisplayKind::Assistant, source: source.clone(),
    };
    let mut tickets = Vec::new();
    let mut first = DequeuedEvent::new(first, None, None, None, None);
    assert!(admit_held_root(&cell, &cell.inner, &mut first).await);
    tickets.extend(std::mem::take(&mut first.writes));
    let first_event = std::mem::replace(&mut first.event, SessionEvent::StreamStarted);
    drop(first);
    let first = first_event;
    assert!(budget.snapshot().bytes >= before.bytes + 128 * 1024,
        "history_displays is an independent live copy after the envelope retires");
    let reader = cell.inner.history_displays.lock().unwrap().0.clone().unwrap();
    let second = SessionEvent::DisplayStarted {
        id: "b".repeat(64 * 1024), kind: protocol::DisplayKind::Assistant, source,
    };
    let mut second = DequeuedEvent::new(second, None, None, None, None);
    assert!(admit_held_root(&cell, &cell.inner, &mut second).await);
    tickets.extend(std::mem::take(&mut second.writes));
    drop(second);
    assert!(budget.snapshot().bytes >= before.bytes + 192 * 1024,
        "replacement cannot retire the actual previous reader");
    drop(reader);
    assert!(budget.snapshot().bytes < before.bytes + 192 * 1024);
    let current = cell.inner.history_displays.lock().unwrap().0.clone().unwrap();
    for (bytes_full, items_full) in [(true, false), (false, true), (true, true)] {
        let snapshot = budget.snapshot();
        let pressure = budget.try_reserve(
            if items_full { snapshot.max_items - snapshot.items } else { 0 },
            if bytes_full { snapshot.max_bytes - snapshot.bytes } else { 0 },
        ).unwrap();
        let full = budget.snapshot();
        assert!(retain_root_history(&cell.inner, &first).is_err(), "replacement preflight honors bytes/items");
        assert_eq!(budget.snapshot(), full, "failed preflight leaves no unpaid copy or extra claim");
        assert!(Arc::ptr_eq(cell.inner.history_displays.lock().unwrap().0.as_ref().unwrap(), &current));
        drop(pressure);
    }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    // Isolate the actual owners rather than attributing a residual balance
    // merely because dropping the enclosing SessionCell happens to refund it.
    let handle = Arc::clone(&cell.inner.handle);
    let translator = std::mem::take(&mut *cell.inner.usage.lock().unwrap());
    let previews = handle.queued_previews();
    assert!(previews.is_empty());
    let preview_bytes = std::mem::size_of::<shell::QueuePreviews>()
        + 2 * std::mem::size_of::<usize>();
    let with_owners = budget.snapshot();
    drop(cell);
    assert_eq!(budget.snapshot(), with_owners,
        "the separately retained handle, translator and identity reader keep their actual owners");
    drop(translator);
    assert_eq!(budget.snapshot(), with_owners,
        "the unused v1 translator owns no independently charged storage");
    drop(handle);
    assert_eq!(budget.snapshot(), with_owners,
        "the external preview reader retains the closed handle's cached snapshot");
    drop(previews);
    assert_eq!(with_owners.bytes - budget.snapshot().bytes, preview_bytes,
        "the isolated empty preview snapshot retires its actual Arc allocation");
    assert_eq!(budget.snapshot().items, 1, "only the actual external identity reader remains");
    assert!(budget.snapshot().bytes >= 64 * 1024);
    drop(current);
    assert_eq!(budget.snapshot().bytes, 0);
    assert_eq!(budget.snapshot().items, 0);
    driver.abort();
}


#[tokio::test]
async fn root_read_future_drop_returns_exact_dequeued_envelope() {
    let budget = protocol::ContentBudget::new(16, 64 * 1024);
    let (sender, mut source_rx) = shell::session_event_channel();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    sender.send(SessionEvent::TextDelta { text: "READ_BUT_UNFINISHED".into() }).unwrap();
    let event = source_rx.recv().await.unwrap();
    let token = source_rx.last_write_token();
    assert!(token.is_some());
    let packet = DequeuedEvent::new(event, token, source_rx.processing_workspace(token),
        source_rx.processing_presentation(token), source_rx.processing_source(token));
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(packet).unwrap();
    let slot = Mutex::new(Some(tx));
    let (pump, mut commands) = mpsc::unbounded_channel();
    let mut hold = EventHold { slot: &slot, rx: Some(rx), pump,
        reads: Vec::new(), packets: Vec::new(), workspace: None, source: None, failed: None };
    assert!(matches!(recv_event(&mut hold).await, Some(DequeuedEvent { event: SessionEvent::TextDelta { .. }, .. })));
    let charged = budget.snapshot().bytes;
    assert!(charged > 0);
    drop(hold);
    let returned = commands.try_recv().expect("Drop must return the read, unfinished envelope");
    let packets = match returned {
        V1PumpCommand::Returned(packets) | V1PumpCommand::Unconfirmed { pending: packets, .. } => packets,
        V1PumpCommand::Finished(_) => panic!("FutureDrop is not Written"),
    };
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].token, token);
    assert!(matches!(&packets[0].event, SessionEvent::TextDelta { text } if text == "READ_BUT_UNFINISHED"));
    assert_eq!(budget.snapshot().bytes, charged, "the actual source remains charged");
    drop(packets);
    drop(source_rx);
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn root_held_v2_preserves_stateful_update_suffix() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    let event = SessionEvent::PromptStarted {
        prompt_id: "held-v2-start".into(), text: "ROOT_HELD_V2".into(), skill_name: None,
    };
    let mut reserved = Vec::new();
    while let Ok(ticket) = gateway.outbox().enqueue(crate::OutboundAction::notification(
        "session/update", serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
    )) { reserved.push(ticket); }
    gateway.outbox().release_unsent(reserved.pop().unwrap());
    let mut packet = DequeuedEvent::new(event, None, None, None, None);
    assert!(!admit_held_root(&cell, &cell.inner, &mut packet).await,
        "one admitted update cannot complete the two-update start envelope");
    assert_eq!(packet.writes.len(), 1);
    for ticket in reserved { gateway.outbox().release_unsent(ticket); }
    assert!(admit_held_root(&cell, &cell.inner, &mut packet).await);
    let tickets = &packet.writes;
    assert_eq!(tickets.len(), 2, "resume only the original running-state suffix");
    gateway.outbox().barrier(&tickets).await.unwrap();
    use tokio::io::AsyncBufReadExt;
    let mut updates = Vec::new();
    while updates.len() < 2 {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line)).await.unwrap().unwrap();
        let update = serde_json::from_str::<Value>(&line).unwrap()["params"]["update"].clone();
        if update["sessionUpdate"] == "user_message" || update["state"] == "running" { updates.push(update); }
    }
    assert_eq!(updates[0]["messageId"], "held-v2-start");
    assert_eq!(updates[0]["sessionUpdate"], "user_message");
    assert_eq!(updates[1]["sessionUpdate"], "state_update");
    assert_eq!(updates[1]["state"], "running");
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_read_drop_native_await_and_close_resume_same_packet_once() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    // Transfer consumer ownership deterministically before installing the
    // exact returned packet; an unrelated startup pump must not replace it.
    cell.stop_event_pump().await;
    let budget = cell.inner.links.content_budget.clone();
    let (sender, mut source_rx) = shell::session_event_channel();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    sender.send(SessionEvent::ImagesOmitted).unwrap();
    let event = source_rx.recv().await.unwrap();
    let token = source_rx.last_write_token();
    let packet = DequeuedEvent::new(event, token, source_rx.processing_workspace(token),
        source_rx.processing_presentation(token), source_rx.processing_source(token));
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(packet).unwrap();
    let slot = Mutex::new(Some(tx));
    let (pump, mut commands) = mpsc::unbounded_channel();
    let mut hold = EventHold { slot: &slot, rx: Some(rx), pump,
        reads: Vec::new(), packets: Vec::new(), workspace: None, source: None, failed: None };
    {
        let packet = recv_event(&mut hold).await.unwrap();
        let mut operation = Box::pin(admit_root_envelope(&cell.inner, packet));
        assert!(futures::poll!(operation.as_mut()).is_pending(), "the real native request awaits its actor");
    }
    drop(hold);
    let V1PumpCommand::Returned(packets) = commands.try_recv().unwrap() else { panic!("Drop cannot finish an unwritten token") };
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].token, token);
    assert!(packets[0].root_prepared);
    cell.handle().history_epoch().await.unwrap();
    let path = cell.handle().session_path();
    assert_eq!(fallback_history_count(&path), 1);
    let stable_id = cell.inner.pending_fallback.lock().unwrap().front().unwrap().id.clone();
    let mut reserved = Vec::new();
    while let Ok(ticket) = gateway.outbox().enqueue(crate::OutboundAction::notification(
        "session/update", serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
    )) { reserved.push(ticket); }
    *cell.inner.failed_consumer.lock().await = Some((source_rx, Vec::new(), Some(packets.into())));
    cell.inner.consumer_transport_pending.store(true, Ordering::SeqCst);
    assert!(cell.close().await.is_err(), "a wire rejection cannot retire the original source");
    let pending = budget.snapshot();
    for _ in 0..4 {
        assert!(cell.close().await.is_err());
        assert_eq!(fallback_history_count(&path), 1);
        assert_eq!(cell.inner.pending_fallback.lock().unwrap().front().unwrap().id, stable_id);
        assert_eq!(budget.snapshot(), pending, "persistent failure keeps the same paid suffix without new owners");
        let failed = cell.inner.failed_consumer.lock().await;
        let held = failed.as_ref().unwrap().2.as_ref().unwrap();
        assert_eq!(held.front().unwrap().token, token);
        assert!(held.front().unwrap().root_prepared);
    }
    for ticket in reserved { gateway.outbox().release_unsent(ticket); }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    assert_eq!(fallback_history_count(&path), 1);
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line)).await.unwrap().unwrap();
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(frame["params"]["update"]["messageId"], stable_id);
    assert_eq!(frame["params"]["update"]["content"]["text"], "Images omitted for this model.");
    assert!(cell.inner.failed_consumer.lock().await.is_none());
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    assert_eq!(budget.snapshot().bytes, 0, "all actual root/cache/source owners retire through close while Cell remains alive");
    assert_eq!(budget.snapshot().items, 0);
    driver.abort();
}


#[tokio::test]
async fn root_pure_control_does_not_contend_for_global_content_budget() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(version).await;
        cell.stop_event_pump().await;
        let budget = cell.inner.links.content_budget.clone();
        let mut packet = DequeuedEvent::new(SessionEvent::HistoryPosition {
            before_assistant_ordinal: 19,
        }, None, None, None, None);
        let snapshot = budget.snapshot();
        let pressure = budget.try_reserve(snapshot.max_items - snapshot.items, snapshot.max_bytes - snapshot.bytes).unwrap();
        assert!(admit_root_envelope(&cell.inner, &mut packet).await.is_ok(),
            "a scalar no-output control needs no new global content credit");
        assert!(packet.writes.is_empty());
        assert_eq!(cell.inner.history_before_assistant.load(Ordering::SeqCst), 19);
        drop(pressure);
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}


#[tokio::test]
async fn root_v2_cache_pays_retained_display_identity_before_copy() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    let id = "large-root-display-".repeat(4096);
    let source = protocol::DisplaySource { owner: crate::factory::execution_owner(&cell.native_id()), history_epoch: 0 };
    let mut display = DequeuedEvent::new(SessionEvent::DisplayStarted {
        id: id.clone(), kind: protocol::DisplayKind::Assistant, source,
    }, None, None, None, None);
    admit_root_envelope(&cell.inner, &mut display).await.unwrap();
    let mut text = DequeuedEvent::new(SessionEvent::TextDelta { text: "RETAINED_ROOT_ID".into() }, None, None, None, None);
    admit_root_envelope(&cell.inner, &mut text).await.unwrap();
    gateway.outbox().barrier(&text.writes).await.unwrap();
    use tokio::io::AsyncBufReadExt;
    loop {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line)).await.unwrap().unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["params"]["update"]["messageId"] == id {
            assert_eq!(frame["params"]["update"]["sessionUpdate"], "agent_message");
            assert_eq!(frame["params"]["update"]["content"][0]["text"], "RETAINED_ROOT_ID");
            break;
        }
    }
    drop((display, text));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}
