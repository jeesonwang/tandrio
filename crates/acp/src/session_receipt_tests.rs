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
    let mut response = protocol::ConversationResponse::assistant("done", vec![]);
    response.stop_reason = Some(protocol::StopReason::Stop);
    let (sampler, _) = sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
        sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response,
        },
    ])]);
    fixture_for_sampler(version, sampler).await
}

async fn fixture_for_sampler(
    version: u64,
    sampler: sampler::SamplerHandle,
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
    let factory = crate::ShellSessionFactory::new(storage.clone())
        .with_sampler_factory(move || sampler.clone());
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
        let budget = Arc::clone(&cell.inner.links.content_budget);
        // Borrow the real existing scanner without preparing or warming any
        // candidate row. Its capacity and reservation survive rejected rows.
        let scanner = chat::ProjectionJournal::open(&cell.handle().session_path())
            .unwrap()
            .prepare_append_workspace(&budget)
            .unwrap();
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
        assert!(
            scanner.lock().unwrap().line_capacity() > initial_capacity,
            "first rejected candidate still leaves its actual raw scanner allocation"
        );
        assert_eq!(budget.snapshot().bytes, before + scanner_growth,
            "only the independently observed actual scanner survives rejection; row/encoding guards drop");
        let retained = budget.snapshot().bytes;
        for _ in 0..100 {
            assert!(send().is_err());
            assert_eq!(
                budget.snapshot().bytes,
                retained,
                "repeated rejection must not accumulate phantom reservations"
            );
        }
        let smaller = if version == 1 {
            cell.emit(&v1::SessionId::new(cell.native_id()), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"x"}})).unwrap())
        } else {
            emit_v2(&cell.inner, &cell.native_id(), serde_json::from_value(serde_json::json!({"sessionUpdate":"agent_message","messageId":"prepared-budget","content":[{"type":"text","text":"x"}]})).unwrap())
        };
        assert!(smaller.is_err());
        assert_eq!(
            budget.snapshot().bytes,
            retained,
            "smaller rejected row reuses the same capacity"
        );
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
        let handle = Arc::clone(&cell.inner.handle);
        let previews = handle.queued_previews();
        assert!(previews.is_empty());
        let before_drop = budget.snapshot();
        drop(cell);
        assert_eq!(
            budget.snapshot(),
            before_drop,
            "external handle and preview reader retain the actual closed cache"
        );
        drop(handle);
        assert_eq!(
            budget.snapshot(),
            before_drop,
            "external preview reader still owns its actual cache allocation"
        );
        drop(previews);
        assert_eq!(
            budget.snapshot(),
            before_drop,
            "the shared immutable empty preview has no per-session allocation to refund"
        );
        assert_eq!(
            budget.snapshot().bytes,
            scanner.lock().unwrap().reserved_bytes(),
            "after dropping actual cache readers only this explicit scanner owner remains"
        );
        drop(scanner);
        assert_eq!(
            budget.snapshot().bytes,
            0,
            "last actual scanner owner releases its buffer"
        );
        driver.abort();
    }
}

#[tokio::test]
async fn root_neutral_partial_append_resumes_exact_suffix() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    let path = cell.inner.handle.session_path();
    let source = protocol::DisplaySource {
        owner: crate::factory::execution_owner(cell.native_id()),
        history_epoch: 0,
    };
    prepare_root_event(
        &cell.inner,
        &SessionEvent::CompactionStarted {
            id: "recovery".into(),
            source,
            epoch: 0,
        },
    )
    .unwrap();
    for text in ["first retained summary", "second retained summary"] {
        prepare_root_event(
            &cell.inner,
            &SessionEvent::CompactionSummary {
                id: "recovery".into(),
                text: text.repeat(1024),
                op: shell::CompactionSummaryOp::Append,
                epoch: 0,
            },
        )
        .unwrap();
    }
    let end = SessionEvent::CompactionFinished {
        id: "recovery".into(),
        status: shell::CompactionTerminal::Completed,
        error: None,
        epoch: 0,
    };
    crate::projection::fail_neutral_append_after(&path, 1);
    assert!(prepare_root_event(&cell.inner, &end).is_err());
    let journal = chat::ProjectionJournal::open(&path).unwrap();
    let first = journal.snapshot().await.unwrap();
    let first: Vec<_> = first
        .iter()
        .filter(|row| row.payload.get("neutralCompaction").is_some())
        .collect();
    assert_eq!(first.len(), 1, "the first real append must be committed");
    let id = first[0].id.clone();
    assert!(
        cell.inner
            .pending_neutral
            .lock()
            .unwrap()
            .contains_key("recovery"),
        "a failed append must retain the actual unwritten suffix"
    );
    assert!(
        cell.inner.links.content_budget.snapshot().bytes >= 40_000,
        "the retained suffix must still own its actual allocation"
    );
    prepare_root_event(&cell.inner, &end).unwrap();
    let rows = journal.snapshot().await.unwrap();
    let rows: Vec<_> = rows
        .iter()
        .filter(|row| row.payload.get("neutralCompaction").is_some())
        .collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        rows[0].id, id,
        "the committed prefix must not be appended again"
    );
    assert_eq!(
        rows.iter()
            .map(|row| row.payload["neutralCompaction"]["op"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["start", "chunk", "chunk", "finish"]
    );
    assert_eq!(
        rows[1].payload["neutralCompaction"]["text"],
        "first retained summary".repeat(1024)
    );
    assert_eq!(
        rows[2].payload["neutralCompaction"]["text"],
        "second retained summary".repeat(1024)
    );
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
    assert!(commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .is_err());
    assert_eq!(
        cell.inner.pending_fallback.lock().unwrap().len(),
        1,
        "precommit failure may not discard the pending history/wire responsibility"
    );
    commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .unwrap();
    assert_eq!(tickets.len(), 1);
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    gateway.outbox().barrier(&tickets).await.unwrap();
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

fn fallback_history_count(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path)
        .unwrap()
        .matches("Images omitted for this model.")
        .count()
}

#[tokio::test]
async fn root_fallback_real_short_append_recovers_original_native_request() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
    let path = cell.handle().session_path();
    let prefix = std::fs::read(&path).unwrap();
    chat::persist_fault::fail_short_append_for(path.clone());
    let mut tickets = Vec::new();
    assert!(commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .is_err());
    let partial = std::fs::read(&path).unwrap();
    assert_eq!(&partial[..prefix.len()], &prefix);
    assert_eq!(
        partial.len(),
        prefix.len() + 4,
        "the real native writer left four bytes"
    );
    assert!(tickets.is_empty());
    let stable_id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    assert!(matches!(
        chat::SessionWriteLease::acquire(&path),
        Err(chat::ChatError::WriterActive)
    ));
    commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .expect("recover the retained original IO request");
    assert_eq!(fallback_history_count(&path), 1);
    assert_eq!(tickets.len(), 1);
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    assert!(!stable_id.is_empty());
    cell.handle()
        .push_item(protocol::ConversationItem::assistant(
            "ordinary after recovery",
            vec![],
        ))
        .await
        .unwrap();
    gateway.outbox().barrier(&tickets).await.unwrap();
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_fallback_wire_rejection_does_not_repeat_native_history() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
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
    let mut tickets = Vec::new();
    assert!(commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .is_err());
    let path = cell.handle().session_path();
    assert_eq!(
        fallback_history_count(&path),
        1,
        "history committed before the wire rejection"
    );
    assert_eq!(
        cell.inner.pending_fallback.lock().unwrap().len(),
        1,
        "wire failure must preserve the stable message and history committed state"
    );
    let stable_id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    for _ in 0..4 {
        assert!(commit_pending_fallbacks(&cell.inner, &mut tickets)
            .await
            .is_err());
        assert_eq!(
            cell.inner
                .pending_fallback
                .lock()
                .unwrap()
                .front()
                .unwrap()
                .id,
            stable_id
        );
        assert_eq!(fallback_history_count(&path), 1);
    }
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .unwrap();
    assert_eq!(fallback_history_count(&path), 1, "only wire may be retried");
    assert_eq!(tickets.len(), 1);
    gateway.outbox().barrier(&tickets).await.unwrap();
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    client.read_line(&mut line).await.unwrap();
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(frame["params"]["update"]["messageId"], stable_id);
    assert_eq!(
        frame["params"]["update"]["content"]["text"],
        "Images omitted for this model."
    );
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_fallback_dropped_pending_append_resumes_original_request() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    for _ in 0..2 {
        queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
    }
    let mut tickets = Vec::new();
    {
        let mut operation = Box::pin(commit_pending_fallbacks(&cell.inner, &mut tickets));
        assert!(
            futures::poll!(operation.as_mut()).is_pending(),
            "real native history request awaits its actor"
        );
    }
    // This actor barrier establishes the original Push has actually committed.
    cell.handle().history_epoch().await.unwrap();
    let path = cell.handle().session_path();
    assert_eq!(fallback_history_count(&path), 1);
    assert_eq!(
        cell.inner.pending_fallback.lock().unwrap().len(),
        2,
        "dropping the caller cannot drop the original pending request or its suffix"
    );
    commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .unwrap();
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
        owner: crate::factory::execution_owner(cell.native_id()),
        history_epoch: 0,
    };
    let first = SessionEvent::DisplayStarted {
        id: "a".repeat(128 * 1024),
        kind: protocol::DisplayKind::Assistant,
        source: source.clone(),
    };
    let mut tickets = Vec::new();
    let mut first = DequeuedEvent::new(first, None, None, None, None);
    assert!(admit_held_root(&cell, &cell.inner, &mut first).await);
    tickets.extend(std::mem::take(&mut first.writes));
    let first_event = std::mem::replace(&mut first.event, SessionEvent::StreamStarted);
    drop(first);
    let first = first_event;
    assert!(
        budget.snapshot().bytes >= before.bytes + 128 * 1024,
        "history_displays is an independent live copy after the envelope retires"
    );
    let reader = cell
        .inner
        .history_displays
        .lock()
        .unwrap()
        .0
        .clone()
        .unwrap();
    let second = SessionEvent::DisplayStarted {
        id: "b".repeat(64 * 1024),
        kind: protocol::DisplayKind::Assistant,
        source,
    };
    let mut second = DequeuedEvent::new(second, None, None, None, None);
    assert!(admit_held_root(&cell, &cell.inner, &mut second).await);
    tickets.extend(std::mem::take(&mut second.writes));
    drop(second);
    assert!(
        budget.snapshot().bytes >= before.bytes + 192 * 1024,
        "replacement cannot retire the actual previous reader"
    );
    drop(reader);
    assert!(budget.snapshot().bytes < before.bytes + 192 * 1024);
    let current = cell
        .inner
        .history_displays
        .lock()
        .unwrap()
        .0
        .clone()
        .unwrap();
    for (bytes_full, items_full) in [(true, false), (false, true), (true, true)] {
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if items_full {
                    snapshot.max_items - snapshot.items
                } else {
                    0
                },
                if bytes_full {
                    snapshot.max_bytes - snapshot.bytes
                } else {
                    0
                },
            )
            .unwrap();
        let full = budget.snapshot();
        assert!(
            retain_root_history(&cell.inner, &first).is_err(),
            "replacement preflight honors bytes/items"
        );
        assert_eq!(
            budget.snapshot(),
            full,
            "failed preflight leaves no unpaid copy or extra claim"
        );
        assert!(Arc::ptr_eq(
            cell.inner
                .history_displays
                .lock()
                .unwrap()
                .0
                .as_ref()
                .unwrap(),
            &current
        ));
        drop(pressure);
    }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    // Isolate the actual owners rather than attributing a residual balance
    // merely because dropping the enclosing SessionCell happens to refund it.
    let handle = Arc::clone(&cell.inner.handle);
    let translator = std::mem::take(&mut *cell.inner.usage.lock().unwrap());
    let previews = handle.queued_previews();
    assert!(previews.is_empty());
    let with_owners = budget.snapshot();
    drop(cell);
    assert_eq!(
        budget.snapshot(),
        with_owners,
        "the separately retained handle, translator and identity reader keep their actual owners"
    );
    drop(translator);
    assert_eq!(
        budget.snapshot(),
        with_owners,
        "the unused v1 translator owns no independently charged storage"
    );
    drop(handle);
    assert_eq!(
        budget.snapshot(),
        with_owners,
        "the external preview reader retains the closed handle's cached snapshot"
    );
    drop(previews);
    assert_eq!(
        budget.snapshot(),
        with_owners,
        "the shared immutable empty preview has no per-session allocation to refund"
    );
    assert_eq!(
        budget.snapshot().items,
        1,
        "only the actual external identity reader remains"
    );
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
    sender
        .send(SessionEvent::TextDelta {
            text: "READ_BUT_UNFINISHED".into(),
        })
        .unwrap();
    let event = source_rx.recv().await.unwrap();
    let token = source_rx.last_write_token();
    assert!(token.is_some());
    let packet = DequeuedEvent::new(
        event,
        token,
        source_rx.processing_workspace(token),
        source_rx.processing_presentation(token),
        source_rx.processing_source(token),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(packet).unwrap();
    let slot = Mutex::new(Some(tx));
    let (pump, mut commands) = mpsc::unbounded_channel();
    let mut hold = EventHold {
        slot: &slot,
        rx: Some(rx),
        pump: Some(pump),
        reads: Vec::new(),
        packets: Vec::new(),
        workspace: None,
        source: None,
        failed: None,
        detached: false,
    };
    assert!(matches!(
        recv_event(&mut hold).await,
        Some(DequeuedEvent {
            event: SessionEvent::TextDelta { .. },
            ..
        })
    ));
    let charged = budget.snapshot().bytes;
    assert!(charged > 0);
    drop(hold);
    let returned = commands
        .try_recv()
        .expect("Drop must return the read, unfinished envelope");
    let packets = match returned {
        V1PumpCommand::Returned(packets)
        | V1PumpCommand::Unconfirmed {
            pending: packets, ..
        } => packets,
        V1PumpCommand::Finished { .. } => panic!("FutureDrop is not Written"),
        V1PumpCommand::Detach { .. } => panic!("FutureDrop must not detach without Written"),
    };
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].token, token);
    assert!(
        matches!(&packets[0].event, SessionEvent::TextDelta { text } if text == "READ_BUT_UNFINISHED")
    );
    assert_eq!(
        budget.snapshot().bytes,
        charged,
        "the actual source remains charged"
    );
    drop(packets);
    drop(source_rx);
    assert_eq!(budget.snapshot().bytes, 0);
}

#[tokio::test]
async fn root_held_v2_preserves_stateful_update_suffix() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    let event = SessionEvent::PromptStarted {
        prompt_id: "held-v2-start".into(),
        text: "ROOT_HELD_V2".into(),
        skill_name: None,
    };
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
    gateway.outbox().release_unsent(reserved.pop().unwrap());
    let mut packet = DequeuedEvent::new(event, None, None, None, None);
    assert!(
        !admit_held_root(&cell, &cell.inner, &mut packet).await,
        "one admitted update cannot complete the two-update start envelope"
    );
    assert_eq!(packet.writes.len(), 1);
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    assert!(admit_held_root(&cell, &cell.inner, &mut packet).await);
    let tickets = &packet.writes;
    assert_eq!(
        tickets.len(),
        2,
        "resume only the original running-state suffix"
    );
    gateway.outbox().barrier(tickets).await.unwrap();
    use tokio::io::AsyncBufReadExt;
    let mut updates = Vec::new();
    while updates.len() < 2 {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let update = serde_json::from_str::<Value>(&line).unwrap()["params"]["update"].clone();
        if update["sessionUpdate"] == "user_message" || update["state"] == "running" {
            updates.push(update);
        }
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
    sender.bind_identity(
        &cell.native_id(),
        &cell.native_id(),
        &cell.handle().session_path(),
        0,
    );
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    sender.send(SessionEvent::ImagesOmitted).unwrap();
    let event = source_rx.recv().await.unwrap();
    let token = source_rx.last_write_token();
    let packet = DequeuedEvent::new(
        event,
        token,
        source_rx.processing_workspace(token),
        source_rx.processing_presentation(token),
        source_rx.processing_source(token),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(packet).unwrap();
    let slot = Mutex::new(Some(tx));
    let (pump, mut commands) = mpsc::unbounded_channel();
    let mut hold = EventHold {
        slot: &slot,
        rx: Some(rx),
        pump: Some(pump),
        reads: Vec::new(),
        packets: Vec::new(),
        workspace: None,
        source: None,
        failed: None,
        detached: false,
    };
    {
        let packet = recv_event(&mut hold).await.unwrap();
        let mut operation = Box::pin(admit_root_envelope(&cell.inner, packet));
        assert!(
            futures::poll!(operation.as_mut()).is_pending(),
            "the real native request awaits its actor"
        );
    }
    drop(hold);
    let V1PumpCommand::Returned(packets) = commands.try_recv().unwrap() else {
        panic!("Drop cannot finish an unwritten token")
    };
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].token, token);
    assert!(packets[0].root_prepared);
    cell.handle().history_epoch().await.unwrap();
    let path = cell.handle().session_path();
    assert_eq!(fallback_history_count(&path), 1);
    let stable_id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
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
    *cell.inner.failed_consumer.lock().await = Some((source_rx, Vec::new(), Some(packets.into())));
    cell.inner
        .consumer_transport_pending
        .store(true, Ordering::SeqCst);
    assert!(
        cell.close().await.is_err(),
        "a wire rejection cannot retire the original source"
    );
    let pending = budget.snapshot();
    for _ in 0..4 {
        assert!(cell.close().await.is_err());
        assert_eq!(fallback_history_count(&path), 1);
        assert_eq!(
            cell.inner
                .pending_fallback
                .lock()
                .unwrap()
                .front()
                .unwrap()
                .id,
            stable_id
        );
        assert_eq!(
            budget.snapshot(),
            pending,
            "persistent failure keeps the same paid suffix without new owners"
        );
        let failed = cell.inner.failed_consumer.lock().await;
        let held = failed.as_ref().unwrap().2.as_ref().unwrap();
        assert_eq!(held.front().unwrap().token, token);
        assert!(held.front().unwrap().root_prepared);
    }
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    assert_eq!(fallback_history_count(&path), 1);
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(frame["params"]["update"]["messageId"], stable_id);
    assert_eq!(
        frame["params"]["update"]["content"]["text"],
        "Images omitted for this model."
    );
    assert!(cell.inner.failed_consumer.lock().await.is_none());
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    assert_eq!(
        budget.snapshot().bytes,
        0,
        "all actual root/cache/source owners retire through close while Cell remains alive"
    );
    assert_eq!(budget.snapshot().items, 0);
    driver.abort();
}

#[tokio::test]
async fn root_real_native_fault_drop_wire_pressure_and_close_resume_same_packet_once() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
    // Transfer consumer ownership deterministically before installing the
    // exact returned packet; an unrelated startup pump must not replace it.
    cell.stop_event_pump().await;
    let budget = cell.inner.links.content_budget.clone();
    let (sender, mut source_rx) = shell::session_event_channel();
    sender.bind_identity(
        &cell.native_id(),
        &cell.native_id(),
        &cell.handle().session_path(),
        0,
    );
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    sender.send(SessionEvent::ImagesOmitted).unwrap();
    let event = source_rx.recv().await.unwrap();
    let token = source_rx.last_write_token();
    let packet = DequeuedEvent::new(
        event,
        token,
        source_rx.processing_workspace(token),
        source_rx.processing_presentation(token),
        source_rx.processing_source(token),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(packet).unwrap();
    let slot = Mutex::new(Some(tx));
    let (pump, mut commands) = mpsc::unbounded_channel();
    let mut hold = EventHold {
        slot: &slot,
        rx: Some(rx),
        pump: Some(pump),
        reads: Vec::new(),
        packets: Vec::new(),
        workspace: None,
        source: None,
        failed: None,
        detached: false,
    };
    let path = cell.handle().session_path();
    let prefix = std::fs::read(&path).unwrap();
    chat::persist_fault::fail_short_append_for(path.clone());
    let before_io = chat::arm_writer_pause_for_test(&path, chat::WriterPause::NativeAppend);
    let after_io = chat::arm_writer_pause_for_test(&path, chat::WriterPause::NativeAppendResult);
    {
        let packet = recv_event(&mut hold).await.unwrap();
        let mut operation = Box::pin(admit_root_envelope(&cell.inner, packet));
        assert!(
            futures::poll!(operation.as_mut()).is_pending(),
            "the real native request awaits its actor"
        );
    }
    before_io.wait_entered().await;
    before_io.release();
    after_io.wait_entered().await;
    assert_eq!(std::fs::read(&path).unwrap().len(), prefix.len() + 4);
    assert!(matches!(
        chat::SessionWriteLease::acquire(&path),
        Err(chat::ChatError::WriterActive)
    ));
    drop(hold);
    let V1PumpCommand::Returned(packets) = commands.try_recv().unwrap() else {
        panic!("Drop cannot finish an unwritten token")
    };
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].token, token);
    assert!(packets[0].root_prepared);
    after_io.release();
    assert_eq!(fallback_history_count(&path), 0);
    assert!(matches!(
        cell.inner
            .pending_fallback
            .lock()
            .unwrap()
            .front()
            .unwrap()
            .history,
        FallbackHistory::Pending(_)
    ));
    let stable_id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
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
    *cell.inner.failed_consumer.lock().await = Some((source_rx, Vec::new(), Some(packets.into())));
    cell.inner
        .consumer_transport_pending
        .store(true, Ordering::SeqCst);
    assert!(
        cell.close().await.is_err(),
        "original native IO error cannot retire the source"
    );
    assert!(
        cell.close().await.is_err(),
        "recovered native row still needs its rejected wire suffix"
    );
    assert_eq!(fallback_history_count(&path), 1);
    assert_eq!(&std::fs::read(&path).unwrap()[..prefix.len()], &prefix);
    let pending = budget.snapshot();
    for _ in 0..4 {
        assert!(cell.close().await.is_err());
        assert_eq!(fallback_history_count(&path), 1);
        assert_eq!(
            cell.inner
                .pending_fallback
                .lock()
                .unwrap()
                .front()
                .unwrap()
                .id,
            stable_id
        );
        assert_eq!(
            budget.snapshot(),
            pending,
            "persistent failure keeps the same paid suffix without new owners"
        );
        let failed = cell.inner.failed_consumer.lock().await;
        let held = failed.as_ref().unwrap().2.as_ref().unwrap();
        assert_eq!(held.front().unwrap().token, token);
        assert!(held.front().unwrap().root_prepared);
    }
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    assert_eq!(fallback_history_count(&path), 1);
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let frame: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(frame["params"]["update"]["messageId"], stable_id);
    assert_eq!(
        frame["params"]["update"]["content"]["text"],
        "Images omitted for this model."
    );
    assert!(cell.inner.failed_consumer.lock().await.is_none());
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    assert_eq!(
        budget.snapshot().bytes,
        0,
        "all actual root/cache/source owners retire through close while Cell remains alive"
    );
    assert_eq!(budget.snapshot().items, 0);
    driver.abort();
}

#[tokio::test]
async fn root_pure_control_does_not_contend_for_global_content_budget() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(version).await;
        cell.stop_event_pump().await;
        let budget = cell.inner.links.content_budget.clone();
        let mut packet = DequeuedEvent::new(
            SessionEvent::HistoryPosition {
                before_assistant_ordinal: 19,
            },
            None,
            None,
            None,
            None,
        );
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(
                snapshot.max_items - snapshot.items,
                snapshot.max_bytes - snapshot.bytes,
            )
            .unwrap();
        assert!(
            admit_root_envelope(&cell.inner, &mut packet).await.is_ok(),
            "a scalar no-output control needs no new global content credit"
        );
        assert!(packet.writes.is_empty());
        assert_eq!(
            cell.inner.history_before_assistant.load(Ordering::SeqCst),
            19
        );
        drop(pressure);
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

#[tokio::test]
async fn root_v2_cache_pays_retained_display_identity_before_copy() {
    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    let id = "large-root-display-".repeat(4096);
    let source = protocol::DisplaySource {
        owner: crate::factory::execution_owner(cell.native_id()),
        history_epoch: 0,
    };
    let mut display = DequeuedEvent::new(
        SessionEvent::DisplayStarted {
            id: id.clone(),
            kind: protocol::DisplayKind::Assistant,
            source,
        },
        None,
        None,
        None,
        None,
    );
    admit_root_envelope(&cell.inner, &mut display)
        .await
        .unwrap();
    let mut text = DequeuedEvent::new(
        SessionEvent::TextDelta {
            text: "RETAINED_ROOT_ID".into(),
        },
        None,
        None,
        None,
        None,
    );
    admit_root_envelope(&cell.inner, &mut text).await.unwrap();
    gateway.outbox().barrier(&text.writes).await.unwrap();
    use tokio::io::AsyncBufReadExt;
    loop {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["params"]["update"]["messageId"] == id {
            assert_eq!(frame["params"]["update"]["sessionUpdate"], "agent_message");
            assert_eq!(
                frame["params"]["update"]["content"][0]["text"],
                "RETAINED_ROOT_ID"
            );
            break;
        }
    }
    drop((display, text));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

fn actual_root_channel(
    cell: &SessionCell,
    epoch: u64,
) -> (shell::SessionEventSender, SessionEventReceiver) {
    let (sender, receiver) = shell::session_event_channel();
    let native = cell.native_id();
    sender.bind_identity(&native, &native, &cell.handle().session_path(), epoch);
    let budget = cell.inner.links.content_budget.clone();
    let limit = budget.snapshot().max_bytes;
    let flavor = if cell.inner.protocol_v2.load(Ordering::SeqCst) {
        crate::ProtocolFlavor::V2
    } else {
        crate::ProtocolFlavor::V1
    };
    let admission = shell::EventProcessingAdmission::new(budget.clone(), move |event, retained| {
        crate::processing::estimate(event, retained, None, flavor, false, 0, limit)
    })
    .unwrap();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
        budget, admission,
    ));
    (sender, receiver)
}
async fn actual_root_packet(receiver: &mut SessionEventReceiver) -> DequeuedEvent {
    let event = receiver.recv().await.unwrap();
    let token = receiver.last_write_token();
    assert!(token.is_some());
    DequeuedEvent::new(
        event,
        token,
        receiver.processing_workspace(token),
        receiver.processing_presentation(token),
        receiver.processing_source(token),
    )
}
async fn admit_actual_root(cell: &SessionCell, packet: &mut DequeuedEvent) -> AcpResult<()> {
    protocol::with_content_workspace(
        packet.workspace.clone(),
        admit_root_envelope(&cell.inner, packet),
    )
    .await
}

#[tokio::test]
async fn root_buffer_stays_funded_after_the_source_admission_closes() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    cell.stop_event_pump().await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while cell.handle().processing_admission().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actual source admission stopped");
    let budget = cell.inner.links.content_budget.clone();
    let baseline = budget.snapshot();
    let pressure = budget
        .try_reserve(0, baseline.max_bytes - baseline.bytes)
        .unwrap();
    assert!(
        root_buffer_owner(&cell.inner, 1024).is_err(),
        "a retained root buffer cannot be created without credit after source admission closes"
    );
    drop(pressure);
    let before = budget.snapshot().bytes;
    let mut owner = root_buffer_owner(&cell.inner, 1024).unwrap();
    owner.retained.replace(1024);
    assert_eq!(budget.snapshot().bytes, before + 1024);
    drop(owner);
    assert_eq!(budget.snapshot().bytes, before);
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_route_notice_uses_its_prepaid_source_workspace() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(version).await;
        let admission = cell
            .handle()
            .processing_admission()
            .expect("actual funded source admission");
        cell.stop_event_pump().await;
        let (sender, mut receiver) = actual_root_channel(&cell, 0);
        sender
            .send(SessionEvent::Notice {
                text: "route not in config: local/images".into(),
            })
            .unwrap();
        let mut packet = actual_root_packet(&mut receiver).await;
        assert!(
            admit_actual_root(&cell, &mut packet).await.is_ok(),
            "a real accepted notice must complete from its own prepaid workspace"
        );
        gateway.outbox().barrier(&packet.writes).await.unwrap();
        receiver.finish_write_token(packet.token.unwrap());
        drop((packet, sender, receiver));
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        drop(admission);
        driver.abort();
    }
}

#[tokio::test]
async fn root_actual_source_filters_late_and_mismatched_envelopes() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 1);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    assert!(sender.set_turn_generation("old", 10));
    let old = sender.scoped_turn("old", 10);
    sender.set_history_epoch(2);

    assert!(sender.set_turn_generation("current", 11));
    let current = sender.scoped_turn("current", 11);
    current
        .send(SessionEvent::PromptStarted {
            prompt_id: "current".into(),
            text: "CURRENT".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    for event in [
        SessionEvent::PromptStarted {
            prompt_id: "old".into(),
            text: "LATE_START".into(),
            skill_name: None,
        },
        SessionEvent::TextDelta {
            text: "LATE_BODY".into(),
        },
        SessionEvent::ToolOutputDelta {
            call_id: "unregistered-background".into(),
            name: "bash".into(),
            text: "LATE_TOOL_OUTPUT".into(),
        },
        SessionEvent::TurnEnded {
            prompt_id: "old".into(),
            outcome: TurnOutcome::Cancelled,
        },
    ] {
        old.send(event).unwrap();
        let mut late = actual_root_packet(&mut receiver).await;
        admit_actual_root(&cell, &mut late).await.unwrap();
        assert!(
            late.writes.is_empty(),
            "late source cannot write or relabel the current foreground"
        );
        assert_eq!(
            cell.inner
                .history_turn
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .value,
            "current"
        );
        assert_eq!(cell.inner.history_epoch.load(Ordering::SeqCst), 2);
        receiver.finish_write_token(late.token.unwrap());
    }
    let mut forged = current
        .display_id(protocol::DisplayKind::Assistant)
        .unwrap();
    forged.source.owner.turn_id = Some("other-turn".into());
    forged
        .sender
        .send(SessionEvent::DisplayStarted {
            id: forged.id,
            kind: protocol::DisplayKind::Assistant,
            source: forged.source,
        })
        .unwrap();
    drop(forged.reservation);
    let mut forged = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut forged).await.unwrap();
    assert!(
        cell.inner.history_displays.lock().unwrap().0.is_none(),
        "DTO and actual token source must agree before history mutation"
    );
    receiver.finish_write_token(forged.token.unwrap());
    drop((forged, current, old, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_prepare_retry_does_not_duplicate_neutral_summary() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let display = sender
        .display_id(protocol::DisplayKind::Compaction)
        .unwrap();
    let id = display.id.clone();
    display
        .sender
        .send(SessionEvent::CompactionStarted {
            id: display.id,
            source: display.source,
            epoch: 0,
        })
        .unwrap();
    drop(display.reservation);
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    sender
        .send(SessionEvent::CompactionSummary {
            id: id.clone(),
            text: "EXACT_SUMMARY".into(),
            op: shell::CompactionSummaryOp::Replace,
            epoch: 0,
        })
        .unwrap();
    let mut summary = actual_root_packet(&mut receiver).await;
    sender
        .send(SessionEvent::CompactionSummary {
            id: id.clone(),
            text: "NEXT_SUMMARY".into(),
            op: shell::CompactionSummaryOp::Replace,
            epoch: 0,
        })
        .unwrap();
    let mut second_summary = actual_root_packet(&mut receiver).await;
    let budget = cell.inner.links.content_budget.clone();
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(state.max_items - state.items - 1, 0)
        .unwrap();
    assert!(
        admit_actual_root(&cell, &mut summary).await.is_err(),
        "neutral body succeeds before independent fallback allocation fails"
    );
    assert_eq!(
        cell.inner.pending_neutral.lock().unwrap()[&id].parts.len(),
        1
    );
    drop(pressure);
    assert!(
        admit_actual_root(&cell, &mut second_summary).await.is_err(),
        "another actual token cannot mutate the group while the first prepare substage is pending"
    );
    assert_eq!(
        cell.inner.pending_neutral.lock().unwrap()[&id].parts.len(),
        1
    );
    admit_actual_root(&cell, &mut summary).await.unwrap();
    assert_eq!(
        cell.inner.pending_neutral.lock().unwrap()[&id].parts.len(),
        1,
        "same actual token retry must not push its neutral body a second time"
    );
    receiver.finish_write_token(summary.token.unwrap());
    admit_actual_root(&cell, &mut second_summary).await.unwrap();
    assert_eq!(
        cell.inner.pending_neutral.lock().unwrap()[&id].parts.len(),
        2
    );
    receiver.finish_write_token(second_summary.token.unwrap());
    // This private fixture has a separate admission from the root translator.
    // Use a reliable, globally funded finish; production uses one shared admission.
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    sender
        .send(SessionEvent::CompactionFinished {
            id: id.clone(),
            status: shell::CompactionTerminal::Completed,
            error: None,
            epoch: 0,
        })
        .unwrap();
    let mut finish = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut finish).await.unwrap();
    gateway.outbox().barrier(&finish.writes).await.unwrap();
    receiver.finish_write_token(finish.token.unwrap());
    let journal = chat::ProjectionJournal::open(&cell.handle().session_path()).unwrap();
    let rows = journal.snapshot().await.unwrap();
    assert_eq!(
        rows.iter()
            .filter(|row| row.payload["neutralCompaction"]["text"] == "EXACT_SUMMARY")
            .count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.payload["neutralCompaction"]["text"] == "NEXT_SUMMARY")
            .count(),
        1
    );
    drop((finish, summary, second_summary, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_fallback_drain_is_bound_to_exact_token() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    let display = sender.display_id(protocol::DisplayKind::Assistant).unwrap();
    let sender = display.sender;
    drop(display.reservation);
    sender.send(SessionEvent::ImagesOmitted).unwrap();
    sender.send(SessionEvent::ImagesOmitted).unwrap();
    let mut first = actual_root_packet(&mut receiver).await;
    let mut second = actual_root_packet(&mut receiver).await;
    assert_ne!(first.token, second.token);
    assert_eq!(
        first.source.as_ref().unwrap().display_source(),
        second.source.as_ref().unwrap().display_source()
    );
    crate::projection::fail_next_fallback_commits(&cell.handle().session_path(), 1);
    assert!(admit_actual_root(&cell, &mut first).await.is_err());
    let first_id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    admit_actual_root(&cell, &mut second).await.unwrap();
    assert_eq!(
        second.writes.len(),
        1,
        "a second same-kind/source token owns only its own fallback"
    );
    assert_eq!(
        cell.inner
            .pending_fallback
            .lock()
            .unwrap()
            .front()
            .unwrap()
            .id,
        first_id
    );
    admit_actual_root(&cell, &mut first).await.unwrap();
    assert_eq!(first.writes.len(), 1);
    assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
    let mut writes = first.writes.clone();
    writes.extend_from_slice(&second.writes);
    gateway.outbox().barrier(&writes).await.unwrap();
    receiver.finish_write_token(first.token.unwrap());
    receiver.finish_write_token(second.token.unwrap());
    drop((first, second, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_cursor_commits_only_after_complete_outbound_admission() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 3);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    assert!(sender.set_turn_generation("boundary", 20));
    let scoped = sender.scoped_turn("boundary", 20);
    scoped
        .send(SessionEvent::PromptStarted {
            prompt_id: "boundary".into(),
            text: "BOUNDARY".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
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
    gateway.outbox().release_unsent(reserved.pop().unwrap());
    assert!(admit_actual_root(&cell, &mut start).await.is_err());
    assert_eq!(start.writes.len(), 1);
    assert!(
        cell.inner.root_cursor.lock().unwrap().started.is_none(),
        "a written prefix cannot commit the source start"
    );
    scoped
        .send(SessionEvent::PromptStarted {
            prompt_id: "boundary".into(),
            text: "OTHER_TOKEN".into(),
            skill_name: None,
        })
        .unwrap();
    let mut other = actual_root_packet(&mut receiver).await;
    assert_ne!(start.token, other.token);
    assert!(
        admit_actual_root(&cell, &mut other).await.is_err(),
        "same source/kind cannot borrow an unfinished token's boundary"
    );
    assert!(other.writes.is_empty());
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    admit_actual_root(&cell, &mut start).await.unwrap();
    assert_eq!(
        start.writes.len(),
        2,
        "only the original state-update suffix resumes"
    );
    gateway.outbox().barrier(&start.writes).await.unwrap();
    admit_actual_root(&cell, &mut other).await.unwrap();
    assert!(
        other.writes.is_empty(),
        "a new token cannot replay the committed start"
    );
    receiver.finish_write_token(start.token.unwrap());
    receiver.finish_write_token(other.token.unwrap());
    let mut reserved = Vec::new();
    while let Ok(ticket) = gateway
        .outbox()
        .enqueue(crate::OutboundAction::notification(
            "session/update",
            serde_json::json!({"update":{"sessionUpdate":"state_update","state":"idle"}}),
        ))
    {
        reserved.push(ticket);
    }
    scoped
        .send(SessionEvent::TurnEnded {
            prompt_id: "boundary".into(),
            outcome: TurnOutcome::Cancelled,
        })
        .unwrap();
    let mut terminal = actual_root_packet(&mut receiver).await;
    assert!(admit_actual_root(&cell, &mut terminal).await.is_err());
    assert!(
        !cell.inner.root_cursor.lock().unwrap().closed,
        "rejected terminal output cannot close its source"
    );
    for ticket in reserved {
        gateway.outbox().release_unsent(ticket);
    }
    admit_actual_root(&cell, &mut terminal).await.unwrap();
    assert_eq!(terminal.writes.len(), 1);
    gateway.outbox().barrier(&terminal.writes).await.unwrap();
    assert!(cell.inner.root_cursor.lock().unwrap().closed);
    scoped
        .send(SessionEvent::TextDelta {
            text: "AFTER_CLOSED".into(),
        })
        .unwrap();
    let mut late = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut late).await.unwrap();
    assert!(late.writes.is_empty());
    scoped
        .send(SessionEvent::HistoryPosition {
            before_assistant_ordinal: 999,
        })
        .unwrap();
    let mut position = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut position).await.unwrap();
    assert_eq!(
        cell.inner.history_before_assistant.load(Ordering::SeqCst),
        0,
        "a closed source cannot change the identity of a future history row"
    );
    receiver.finish_write_token(position.token.unwrap());
    receiver.finish_write_token(terminal.token.unwrap());
    receiver.finish_write_token(late.token.unwrap());
    drop((
        position, start, other, terminal, late, scoped, sender, receiver,
    ));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_translation_preflight_failure_can_retry_without_retranslation() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let source = protocol::DisplaySource {
        owner: crate::factory::execution_owner(cell.native_id()),
        history_epoch: 0,
    };
    let mut old = DequeuedEvent::new(
        SessionEvent::DisplayStarted {
            id: "p".repeat(128 * 1024),
            kind: protocol::DisplayKind::Assistant,
            source: source.clone(),
        },
        None,
        None,
        None,
        None,
    );
    admit_root_envelope(&cell.inner, &mut old).await.unwrap();
    drop(old);
    let mut next = DequeuedEvent::new(
        SessionEvent::DisplayStarted {
            id: "tiny-next".into(),
            kind: protocol::DisplayKind::Assistant,
            source,
        },
        None,
        None,
        None,
        None,
    );
    let budget = cell.inner.links.content_budget.clone();
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(0, state.max_bytes - state.bytes - 16 * 1024)
        .unwrap();
    let error = admit_root_envelope(&cell.inner, &mut next)
        .await
        .unwrap_err();
    assert_eq!(
        error.message, "retained projection budget exhausted",
        "target a preflight failure before translator mutation"
    );
    drop(pressure);
    admit_root_envelope(&cell.inner, &mut next)
        .await
        .expect("released quota must permit the original safe preflight to retry");
    let mut text = DequeuedEvent::new(
        SessionEvent::TextDelta {
            text: "AFTER_SAFE_PREFLIGHT".into(),
        },
        None,
        None,
        None,
        None,
    );
    admit_root_envelope(&cell.inner, &mut text).await.unwrap();
    assert_eq!(text.writes.len(), 1);
    gateway.outbox().barrier(&text.writes).await.unwrap();
    drop((next, text));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_operation_epoch_advance_keeps_original_completion_source() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    assert!(sender.set_turn_generation("rewrite", 30));
    let original = sender.scoped_turn("rewrite", 30);
    original
        .send(SessionEvent::PromptStarted {
            prompt_id: "rewrite".into(),
            text: "REWRITE".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    let completion_source = start.source.clone().unwrap();
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    let display = original
        .display_id(protocol::DisplayKind::Compaction)
        .unwrap();
    let id = display.id.clone();
    display
        .sender
        .send(SessionEvent::CompactionStarted {
            id: display.id,
            source: display.source,
            epoch: 0,
        })
        .unwrap();
    drop(display.reservation);
    let mut compact = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut compact).await.unwrap();
    receiver.finish_write_token(compact.token.unwrap());
    drop(compact);
    sender.set_history_epoch(1);
    for event in [
        SessionEvent::CompactionSummary {
            id: id.clone(),
            text: "AFTER_REWRITE".into(),
            op: shell::CompactionSummaryOp::Replace,
            epoch: 1,
        },
        SessionEvent::CompactionFinished {
            id,
            status: shell::CompactionTerminal::Completed,
            error: None,
            epoch: 1,
        },
    ] {
        original.send(event).unwrap();
        let mut packet = actual_root_packet(&mut receiver).await;
        assert_eq!(
            packet
                .source
                .as_ref()
                .unwrap()
                .display_source()
                .history_epoch,
            1
        );
        admit_actual_root(&cell, &mut packet).await.unwrap();
        assert!(
            !packet.root_rejected,
            "same operation compaction crosses its actual rewrite epoch"
        );
        gateway.outbox().barrier(&packet.writes).await.unwrap();
        receiver.finish_write_token(packet.token.unwrap());
    }
    let display = original
        .display_id(protocol::DisplayKind::Assistant)
        .unwrap();
    let display_id = display.id.clone();
    assert_eq!(display.source.history_epoch, 1);
    display
        .sender
        .send(SessionEvent::DisplayStarted {
            id: display.id,
            kind: protocol::DisplayKind::Assistant,
            source: display.source,
        })
        .unwrap();
    drop(display.reservation);
    let mut display = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut display).await.unwrap();
    receiver.finish_write_token(display.token.unwrap());
    drop(display);
    original
        .send(SessionEvent::TurnEnded {
            prompt_id: "rewrite".into(),
            outcome: TurnOutcome::Cancelled,
        })
        .unwrap();
    let mut terminal = actual_root_packet(&mut receiver).await;
    assert_eq!(
        terminal.source.as_ref().unwrap().display_source(),
        completion_source.display_source()
    );
    assert_eq!(
        terminal
            .source
            .as_ref()
            .unwrap()
            .display_source()
            .history_epoch,
        0
    );
    admit_actual_root(&cell, &mut terminal).await.unwrap();
    assert!(
        !terminal.root_rejected,
        "accepted completion retains its original slot epoch"
    );
    assert_eq!(terminal.writes.len(), 1);
    gateway.outbox().barrier(&terminal.writes).await.unwrap();
    assert!(cell.inner.root_cursor.lock().unwrap().closed);
    assert_eq!(cell.inner.history_epoch.load(Ordering::SeqCst), 1);
    assert_eq!(
        cell.inner
            .history_displays
            .lock()
            .unwrap()
            .0
            .as_ref()
            .unwrap()
            .value,
        display_id
    );
    receiver.finish_write_token(terminal.token.unwrap());
    drop(terminal);
    assert!(sender.set_turn_generation("new-running", 31));
    let current = sender.scoped_turn("new-running", 31);
    current
        .send(SessionEvent::PromptStarted {
            prompt_id: "new-running".into(),
            text: "NEW_RUNNING".into(),
            skill_name: None,
        })
        .unwrap();
    let mut new_start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut new_start).await.unwrap();
    gateway.outbox().barrier(&new_start.writes).await.unwrap();
    receiver.finish_write_token(new_start.token.unwrap());
    original
        .send(SessionEvent::TurnEnded {
            prompt_id: "rewrite".into(),
            outcome: TurnOutcome::Cancelled,
        })
        .unwrap();
    let mut old_terminal = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut old_terminal).await.unwrap();
    assert!(old_terminal.writes.is_empty());
    assert!(!cell.inner.root_cursor.lock().unwrap().closed);
    assert_eq!(cell.inner.history_epoch.load(Ordering::SeqCst), 1);
    assert_eq!(
        cell.inner
            .history_turn
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .value,
        "new-running"
    );
    receiver.finish_write_token(old_terminal.token.unwrap());
    drop((
        completion_source,
        new_start,
        old_terminal,
        original,
        current,
        sender,
        receiver,
    ));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_before_start_and_controls_need_no_new_content_credit() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let budget = cell.inner.links.content_budget.clone();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation("queued-before-start", 40));
    let queued = sender.scoped_turn("queued-before-start", 40);
    sender.set_history_epoch(1);
    assert!(sender.set_turn_generation("running", 41));
    let running = sender.scoped_turn("running", 41);
    running
        .send(SessionEvent::PromptStarted {
            prompt_id: "running".into(),
            text: "RUNNING".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    for (bytes_full, items_full) in [(true, false), (false, true), (true, true)] {
        for outcome in [
            TurnOutcome::Error {
                message: "BEFORE_START_ERROR".into(),
            },
            TurnOutcome::Cancelled,
        ] {
            queued
                .send(SessionEvent::PromptCompletedBeforeStart {
                    prompt_id: "queued-before-start".into(),
                    outcome,
                    report_idle: false,
                })
                .unwrap();
            let mut packet = actual_root_packet(&mut receiver).await;
            let state = budget.snapshot();
            let pressure = budget
                .try_reserve(
                    if items_full {
                        state.max_items - state.items
                    } else {
                        0
                    },
                    if bytes_full {
                        state.max_bytes - state.bytes
                    } else {
                        0
                    },
                )
                .unwrap();
            let full = budget.snapshot();
            admit_actual_root(&cell, &mut packet).await.unwrap();
            assert!(
                !packet.root_rejected,
                "an accepted neutral before-start terminal still settles independently"
            );
            assert!(packet.writes.is_empty());
            assert_eq!(budget.snapshot(), full);
            assert_eq!(
                cell.inner
                    .history_turn
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .value,
                "running"
            );
            assert_eq!(cell.inner.history_epoch.load(Ordering::SeqCst), 1);
            assert!(!cell.inner.root_cursor.lock().unwrap().closed);
            drop(pressure);
            receiver.finish_write_token(packet.token.unwrap());
        }
        running
            .send(SessionEvent::HistoryPosition {
                before_assistant_ordinal: 17,
            })
            .unwrap();
        let mut packet = actual_root_packet(&mut receiver).await;
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if items_full {
                    state.max_items - state.items
                } else {
                    0
                },
                if bytes_full {
                    state.max_bytes - state.bytes
                } else {
                    0
                },
            )
            .unwrap();
        let full = budget.snapshot();
        admit_actual_root(&cell, &mut packet).await.unwrap();
        assert_eq!(budget.snapshot(), full);
        assert_eq!(
            cell.inner.history_before_assistant.load(Ordering::SeqCst),
            17
        );
        drop(pressure);
        receiver.finish_write_token(packet.token.unwrap());
    }
    drop((queued, running, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_body_transaction_prevents_new_turn_overtake() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let budget = cell.inner.links.content_budget.clone();
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget.clone()));
    assert!(sender.set_turn_generation("first-body", 50));
    let first = sender.scoped_turn("first-body", 50);
    first
        .send(SessionEvent::PromptStarted {
            prompt_id: "first-body".into(),
            text: "FIRST_BODY".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    first
        .send(SessionEvent::TextDelta {
            text: "ORIGINAL_BODY".into(),
        })
        .unwrap();
    let mut body = actual_root_packet(&mut receiver).await;
    let state = budget.snapshot();
    let pressure = budget
        .try_reserve(0, state.max_bytes - state.bytes)
        .unwrap();
    assert!(admit_actual_root(&cell, &mut body).await.is_err());
    assert!(
        body.root_updates.is_none(),
        "the stateful translator has not run yet"
    );
    drop(pressure);
    sender.set_history_epoch(1);
    assert!(sender.set_turn_generation("next-body", 51));
    let next = sender.scoped_turn("next-body", 51);
    next.send(SessionEvent::PromptStarted {
        prompt_id: "next-body".into(),
        text: "NEXT_BODY".into(),
        skill_name: None,
    })
    .unwrap();
    let mut next_start = actual_root_packet(&mut receiver).await;
    assert!(admit_actual_root(&cell, &mut next_start).await.is_err(),
        "a newer start cannot overtake an exact foreground token waiting before stateful translation");
    assert!(next_start.writes.is_empty());
    admit_actual_root(&cell, &mut body).await.unwrap();
    assert_eq!(body.writes.len(), 1);
    gateway.outbox().barrier(&body.writes).await.unwrap();
    admit_actual_root(&cell, &mut next_start).await.unwrap();
    gateway.outbox().barrier(&next_start.writes).await.unwrap();
    receiver.finish_write_token(body.token.unwrap());
    receiver.finish_write_token(next_start.token.unwrap());
    drop((body, next_start, first, next, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_allocated_source_does_not_roll_back_live_history_epoch() {
    let (_home, gateway, cell, driver, _client) = fixture_for(2).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    assert!(sender.set_turn_generation("allocated", 60));
    let original = sender.scoped_turn("allocated", 60);
    original
        .send(SessionEvent::PromptStarted {
            prompt_id: "allocated".into(),
            text: "ALLOCATED".into(),
            skill_name: None,
        })
        .unwrap();
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    gateway.outbox().barrier(&start.writes).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    drop(start);
    let display = original
        .display_id(protocol::DisplayKind::Assistant)
        .unwrap();
    let display_id = display.id.clone();
    display
        .sender
        .send(SessionEvent::DisplayStarted {
            id: display.id,
            kind: protocol::DisplayKind::Assistant,
            source: display.source,
        })
        .unwrap();
    drop(display.reservation);
    let mut display = actual_root_packet(&mut receiver).await;
    cell.set_history_epoch(1); // Real native rewrite completion publishes its newer epoch.
    admit_actual_root(&cell, &mut display).await.unwrap();
    assert!(
        !display.root_rejected,
        "the allocated DTO keeps its real source"
    );
    assert_eq!(
        cell.inner.history_epoch.load(Ordering::SeqCst),
        1,
        "accepting an original allocated source cannot roll back the live epoch"
    );
    receiver.finish_write_token(display.token.unwrap());
    original
        .send(SessionEvent::TextDelta {
            text: "FROZEN_EPOCH_BODY".into(),
        })
        .unwrap();
    let mut body = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut body).await.unwrap();
    gateway.outbox().barrier(&body.writes).await.unwrap();
    let rows = chat::ProjectionJournal::open(&cell.handle().session_path())
        .unwrap()
        .snapshot()
        .await
        .unwrap();
    let row = rows
        .iter()
        .find(|row| row.payload.to_string().contains("FROZEN_EPOCH_BODY"))
        .unwrap();
    assert_eq!(
        row.source.history_epoch, 0,
        "journal the exact token source, not the latest mutable session epoch"
    );
    assert_eq!(row.source.owner.turn_id.as_deref(), Some("allocated"));
    assert_eq!(row.payload["displayId"], display_id);
    receiver.finish_write_token(body.token.unwrap());
    drop((display, body, original, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_sdk_local_commands_use_distinct_nonzero_generation() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (_home, gateway, cell, driver, mut client) = fixture_for(2).await;
    let mut previous_generation = 0;
    for id in ["first-local", "second-local"] {
        let request = serde_json::json!({"jsonrpc":"2.0","id":id,"method":"session/prompt",
            "params":{"sessionId":cell.native_id(),"prompt":[{"type":"text","text":"/help"}]}});
        client
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let mut line = String::new();
                client.read_line(&mut line).await.unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                if frame["params"]["update"]["state"] == "idle" {
                    break;
                }
            }
        })
        .await
        .expect("actual local command must reach idle through its real token/source");
        let cursor = cell.inner.root_cursor.lock().unwrap();
        let started = cursor.started.as_ref().expect("actual started source");
        assert!(
            started.generation() > previous_generation,
            "local command has its own actual generation, never zero or a prior turn's generation"
        );
        assert!(cursor.closed);
        assert_eq!(started.display_source().owner.session_id, cell.native_id());
        previous_generation = started.generation();
    }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_idle_global_updates_survive_closed_foreground_source() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    for version in [1, 2] {
        let (_home, gateway, cell, driver, mut client) = fixture_for(version).await;
        let request = serde_json::json!({"jsonrpc":"2.0","id":"idle-source","method":"session/prompt",
            "params":{"sessionId":cell.native_id(),"prompt":[{"type":"text","text":"/help"}]}});
        client
            .get_mut()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let mut line = String::new();
                client.read_line(&mut line).await.unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                if (version == 1 && frame["id"] == "idle-source")
                    || (version == 2 && frame["params"]["update"]["state"] == "idle")
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(cell.inner.root_cursor.lock().unwrap().closed);
        let sender = cell.handle().frozen_event_sender_for_test().unwrap();
        let turn = cell
            .inner
            .root_cursor
            .lock()
            .unwrap()
            .started
            .as_ref()
            .unwrap()
            .display_source()
            .owner
            .turn_id
            .clone()
            .unwrap();
        sender
            .send(SessionEvent::Notice {
                text: "IDLE_ROUTE_NOTICE".into(),
            })
            .unwrap();
        sender
            .send(SessionEvent::Error {
                message: "IDLE_ROUTE_ERROR".into(),
            })
            .unwrap();
        sender
            .send(SessionEvent::TextDelta {
                text: "ILLEGAL_CLOSED_BODY".into(),
            })
            .unwrap();
        assert!(
            matches!(
                sender.send(SessionEvent::TurnEnded {
                    prompt_id: turn.clone(),
                    outcome: TurnOutcome::Cancelled
                }),
                Err(shell::session::SessionSendError::Budget(_))
            ),
            "the real retired completion slot cannot publish another terminal"
        );
        // A last producer-ordered marker proves the earlier events were consumed.
        sender
            .send(SessionEvent::Usage { used_tokens: 98765 })
            .unwrap();
        let mut updates = Vec::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let mut line = String::new();
                client.read_line(&mut line).await.unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                let update = frame["params"]["update"].clone();
                let marker = update["sessionUpdate"] == "usage_update" && update["used"] == 98765;
                updates.push(update);
                if marker {
                    break;
                }
            }
        })
        .await
        .expect("actual idle Notice/Error/Usage must survive the last closed foreground source");
        let text = serde_json::to_string(&updates).unwrap();
        assert!(text.contains("IDLE_ROUTE_NOTICE"), "{text}");
        assert!(text.contains("IDLE_ROUTE_ERROR"), "{text}");
        assert!(
            !text.contains("ILLEGAL_CLOSED_BODY"),
            "an old foreground body remains rejected: {text}"
        );
        assert!(cell.inner.root_cursor.lock().unwrap().closed);
        assert_eq!(
            cell.inner
                .history_turn
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .value,
            turn
        );
        if version == 1 {
            let native = std::fs::read_to_string(cell.handle().session_path()).unwrap();
            assert_eq!(
                native.matches("IDLE_ROUTE_NOTICE").count(),
                1,
                "blind v1 notice fallback is committed once to native history"
            );
            assert_eq!(
                native.matches("IDLE_ROUTE_ERROR").count(),
                1,
                "blind v1 error fallback is committed once to native history"
            );
            let ids: Vec<_> = updates
                .iter()
                .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
                .map(|update| update["messageId"].clone())
                .collect();
            assert_eq!(ids.len(), 2);
            assert_ne!(ids[0], ids[1]);
        }
        drop(sender);
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

#[tokio::test]
async fn root_actual_rejected_prepare_token_does_not_poison_original_group() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    let (sender, mut receiver) = actual_root_channel(&cell, 0);
    let display = sender
        .display_id(protocol::DisplayKind::Compaction)
        .unwrap();
    let id = display.id.clone();
    let event = SessionEvent::CompactionStarted {
        id: display.id,
        source: display.source,
        epoch: 0,
    };
    display.sender.send(event.clone()).unwrap();
    drop(display.reservation);
    let mut start = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut start).await.unwrap();
    receiver.finish_write_token(start.token.unwrap());
    sender.send(event).unwrap();
    let mut rejected = actual_root_packet(&mut receiver).await;
    assert!(
        admit_actual_root(&cell, &mut rejected).await.is_err(),
        "a different start token cannot reuse the same operation id"
    );
    let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
        cell.inner.links.content_budget.clone(),
    ));
    sender
        .send(SessionEvent::CompactionFinished {
            id,
            status: shell::CompactionTerminal::Completed,
            error: None,
            epoch: 0,
        })
        .unwrap();
    let mut terminal = actual_root_packet(&mut receiver).await;
    admit_actual_root(&cell, &mut terminal)
        .await
        .expect("rejecting another token cannot steal the original group's prepare ownership");
    gateway.outbox().barrier(&terminal.writes).await.unwrap();
    assert!(cell.inner.pending_neutral.lock().unwrap().is_empty());
    receiver.finish_write_token(rejected.token.unwrap());
    receiver.finish_write_token(terminal.token.unwrap());
    drop((start, rejected, terminal, sender, receiver));
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn root_actual_duplicate_compaction_finish_cannot_repeat_journal_or_fallback() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(version).await;
        let (sender, mut receiver) = actual_root_channel(&cell, 0);
        let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(
            cell.inner.links.content_budget.clone(),
        ));
        assert!(sender.set_turn_generation("active-compactions", 70));
        let scoped = sender.scoped_turn("active-compactions", 70);
        scoped
            .send(SessionEvent::PromptStarted {
                prompt_id: "active-compactions".into(),
                text: "ACTIVE_COMPACTIONS".into(),
                skill_name: None,
            })
            .unwrap();
        let mut start = actual_root_packet(&mut receiver).await;
        admit_actual_root(&cell, &mut start).await.unwrap();
        gateway.outbox().barrier(&start.writes).await.unwrap();
        receiver.finish_write_token(start.token.unwrap());
        drop(start);
        for sequence in [1, 2] {
            let display = scoped
                .display_id(protocol::DisplayKind::Compaction)
                .unwrap();
            let id = display.id.clone();
            display
                .sender
                .send(SessionEvent::CompactionStarted {
                    id: display.id,
                    source: display.source,
                    epoch: 0,
                })
                .unwrap();
            drop(display.reservation);
            let mut begin = actual_root_packet(&mut receiver).await;
            admit_actual_root(&cell, &mut begin).await.unwrap();
            assert!(
                !begin.root_rejected,
                "a different legitimate compaction id remains admissible"
            );
            gateway.outbox().barrier(&begin.writes).await.unwrap();
            receiver.finish_write_token(begin.token.unwrap());
            drop(begin);
            let terminal = SessionEvent::CompactionFinished {
                id: id.clone(),
                status: shell::CompactionTerminal::Completed,
                error: None,
                epoch: 0,
            };
            scoped.send(terminal.clone()).unwrap();
            let mut finish = actual_root_packet(&mut receiver).await;
            if sequence == 1 {
                let mut reserved = Vec::new();
                while let Ok(ticket) =
                    gateway
                        .outbox()
                        .enqueue(crate::OutboundAction::notification(
                            "session/update",
                            serde_json::json!({"update":{"sessionUpdate":"agent_message_chunk"}}),
                        ))
                {
                    reserved.push(ticket);
                }
                assert!(admit_actual_root(&cell, &mut finish).await.is_err(), "save the same packet after its actual journal/history prefix and rejected wire suffix");
                assert!(finish.root_prepared);
                assert!(
                    cell.inner.pending_neutral.lock().unwrap().contains_key(&id),
                    "the original sealed group remains bound until its full envelope admission"
                );
                for ticket in reserved {
                    gateway.outbox().release_unsent(ticket);
                }
            }
            admit_actual_root(&cell, &mut finish).await.unwrap();
            gateway.outbox().barrier(&finish.writes).await.unwrap();
            receiver.finish_write_token(finish.token.unwrap());
            assert!(
                !cell.inner.root_cursor.lock().unwrap().closed,
                "the enclosing operation is still running"
            );
            let path = cell.handle().session_path();
            let before_rows = chat::ProjectionJournal::open(&path)
                .unwrap()
                .snapshot()
                .await
                .unwrap()
                .len();
            let native_before = std::fs::read_to_string(&path)
                .unwrap()
                .matches("Compaction completed.")
                .count();
            if version == 1 {
                assert_eq!(native_before, sequence);
            }
            scoped.send(terminal).unwrap();
            let mut duplicate = actual_root_packet(&mut receiver).await;
            assert_ne!(finish.token, duplicate.token);
            admit_actual_root(&cell, &mut duplicate).await.unwrap();
            assert!(
                duplicate.writes.is_empty(),
                "another token for an already finished compaction cannot repeat fallback output"
            );
            assert_eq!(
                chat::ProjectionJournal::open(&path)
                    .unwrap()
                    .snapshot()
                    .await
                    .unwrap()
                    .len(),
                before_rows
            );
            assert_eq!(
                std::fs::read_to_string(&path)
                    .unwrap()
                    .matches("Compaction completed.")
                    .count(),
                native_before
            );
            assert!(!cell.inner.root_cursor.lock().unwrap().closed);
            assert!(cell.inner.pending_neutral.lock().unwrap().is_empty());
            receiver.finish_write_token(duplicate.token.unwrap());
            drop((finish, duplicate));
        }
        drop((scoped, sender, receiver));
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

#[tokio::test]
async fn native_identity_fallback_live_replay_and_independent_equal_occurrences() {
    for version in [1, 2] {
        let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
        let path = cell.handle().session_path();
        let source = protocol::DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: cell.native_id(),
                executor_id: Some(cell.native_id()),
                turn_id: Some(String::new()),
            },
            history_epoch: 0,
        };
        let item = protocol::ConversationItem::assistant("Images omitted for this model.", vec![]);
        let protocol::ConversationItem::Assistant(assistant) = item else {
            unreachable!()
        };
        chat::ProjectionJournal::open(&path).unwrap().append_public(protocol::DisplayKind::Assistant, source, serde_json::json!({"nativeProjection":{"kind":"assistant","ordinal":0,"displayId":"orphan-equal-body","digest":chat::assistant_projection_digest(&assistant)}})).unwrap();
        let mut ids = Vec::new();
        for _ in 0..2 {
            queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
            ids.push(
                cell.inner
                    .pending_fallback
                    .lock()
                    .unwrap()
                    .front()
                    .unwrap()
                    .id
                    .clone(),
            );
            let mut tickets = Vec::new();
            commit_pending_fallbacks(&cell.inner, &mut tickets)
                .await
                .unwrap();
            gateway.outbox().barrier(&tickets).await.unwrap();
        }
        assert_ne!(ids[0], ids[1]);
        assert_eq!(fallback_history_count(&path), 2);
        let flavor = if version == 1 {
            crate::ProtocolFlavor::V1
        } else {
            crate::ProtocolFlavor::V2
        };
        let (snapshot, cap) = crate::history::HistoryProjector::reserve_snapshot(
            cell.handle(),
            &cell.inner.links.content_budget,
        )
        .await
        .unwrap();
        let (updates, _holds) = crate::history::HistoryProjector::project(
            cell.handle(),
            flavor,
            &cell.inner.links.content_budget,
            cap,
        )
        .await
        .unwrap();
        let replay: Vec<_> = updates
            .iter()
            .filter(|row| {
                matches!(
                    row["sessionUpdate"].as_str(),
                    Some("agent_message" | "agent_message_chunk")
                )
            })
            .map(|row| row["messageId"].clone())
            .collect();
        assert_eq!(
            replay,
            ids.iter()
                .map(|id| serde_json::json!(id))
                .collect::<Vec<_>>(),
            "replay must retain each original live fallback ID"
        );
        drop(snapshot);
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

async fn identity_frames_until(
    client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    id: &str,
) -> Vec<Value> {
    use tokio::io::AsyncBufReadExt;
    let mut frames = Vec::new();
    loop {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        let done = frame["id"] == id;
        if done {
            assert!(frame.get("result").is_some(), "{frame}");
        }
        frames.push(frame);
        if done {
            return frames;
        }
    }
}

async fn identity_rpc(
    client: &mut tokio::io::BufReader<tokio::io::DuplexStream>,
    id: &str,
    method: &str,
    params: Value,
) -> Vec<Value> {
    use tokio::io::AsyncWriteExt;
    let row = serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    client
        .get_mut()
        .write_all(format!("{row}\n").as_bytes())
        .await
        .unwrap();
    identity_frames_until(client, id).await
}

#[tokio::test]
async fn native_identity_actual_provider_interleaving_preserves_wire_native_and_replay_ids() {
    use tokio::io::AsyncWriteExt;
    for version in [1, 2] {
        let started = [Arc::new(Notify::new()), Arc::new(Notify::new())];
        let release = [Arc::new(Notify::new()), Arc::new(Notify::new())];
        let body = "Images omitted for this model.";
        let scripts = (0..2).map(|n| {
            let calls = if n == 0 { vec![protocol::ToolCall { id: "provider-call".into(), name: "todo_write".into(), arguments: r#"{"merge":false,"todos":[{"id":"1","content":"identity","status":"pending"}]}"#.into() }] } else { vec![] };
            let mut response = protocol::ConversationResponse::assistant(body, calls);
            if n == 1 { response.stop_reason = Some(protocol::StopReason::Stop); }
            sampler::ScriptedResponse::Gated { started: started[n].clone(), release: release[n].clone(), events: vec![
                sampler::SamplingEvent::ReasoningDelta { request_id: String::new(), text: format!("public-thought-{n}") },
                sampler::SamplingEvent::TextDelta { request_id: String::new(), text: body.into() },
                sampler::SamplingEvent::Completed { request_id: String::new(), response },
            ] }
        }).collect();
        let (sampler, probe) = sampler::scripted_handle(scripts);
        let (home, gateway, cell, driver, mut client) = fixture_for_sampler(version, sampler).await;
        let prompt = serde_json::json!({"jsonrpc":"2.0","id":"identity-prompt","method":"session/prompt","params":{"sessionId":cell.native_id(),"prompt":[{"type":"text","text":"identity interleaving"}]}});
        client
            .get_mut()
            .write_all(format!("{prompt}\n").as_bytes())
            .await
            .unwrap();
        let mut fallback_ids = Vec::new();
        for n in 0..2 {
            tokio::time::timeout(Duration::from_secs(5), started[n].notified())
                .await
                .unwrap();
            let source = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(source) = cell.inner.root_cursor.lock().unwrap().current.clone() {
                        if source
                            .display_source()
                            .owner
                            .turn_id
                            .as_deref()
                            .is_some_and(|s| !s.is_empty())
                        {
                            break source;
                        }
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let binding = RootBinding {
                token: None,
                source: Some(source),
            };
            let bytes = body.len() + root_buffer_slot();
            let owner = root_buffer_owner(&cell.inner, bytes).unwrap();
            queue_fallback_bound(
                &cell.inner,
                root_buffer(body.to_owned(), owner, bytes),
                &binding,
            )
            .unwrap();
            fallback_ids.push(
                cell.inner
                    .pending_fallback
                    .lock()
                    .unwrap()
                    .front()
                    .unwrap()
                    .id
                    .clone(),
            );
            let mut tickets = Vec::new();
            commit_root_fallbacks(&cell.inner, &binding, &mut tickets)
                .await
                .unwrap();
            gateway.outbox().barrier(&tickets).await.unwrap();
            release[n].notify_one();
        }
        let mut frames = identity_frames_until(&mut client, "identity-prompt").await;
        if version == 2 {
            use tokio::io::AsyncBufReadExt;
            loop {
                let mut line = String::new();
                tokio::time::timeout(Duration::from_secs(5), client.read_line(&mut line))
                    .await
                    .unwrap()
                    .unwrap();
                let frame: Value = serde_json::from_str(&line).unwrap();
                let idle = frame["params"]["update"]["sessionUpdate"] == "state_update"
                    && frame["params"]["update"]["state"] == "idle";
                frames.push(frame);
                if idle {
                    break;
                }
            }
        }
        assert_eq!(
            probe.submits.load(Ordering::SeqCst),
            2,
            "both ordinary scripted samples really ran"
        );
        let live: Vec<_> = frames
            .iter()
            .map(|frame| &frame["params"]["update"])
            .filter(|u| {
                matches!(
                    u["sessionUpdate"].as_str(),
                    Some("agent_message_chunk" | "agent_message")
                )
            })
            .map(|u| u["messageId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(live.len(), 4, "{frames:?}");
        assert_eq!([&live[0], &live[2]], [&fallback_ids[0], &fallback_ids[1]]);
        assert_ne!(live[1], live[3]);
        let path = cell.handle().session_path();
        let native: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| row["type"] == "assistant")
            .collect();
        assert_eq!(
            native
                .iter()
                .map(|row| row["display"]["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
            live
        );
        let turn = native[0]["display"]["source"]["owner"]["turn_id"].clone();
        assert!(native
            .iter()
            .all(|row| row["display"]["source"]["owner"]["turn_id"] == turn));
        assert_eq!(
            cell.inner.history_before_assistant.load(Ordering::SeqCst),
            4,
            "actual actor ordinal includes the two fallbacks"
        );
        for flavor in [crate::ProtocolFlavor::V1, crate::ProtocolFlavor::V2] {
            let (_snapshot, cap) = crate::history::HistoryProjector::reserve_snapshot(
                cell.handle(),
                &cell.inner.links.content_budget,
            )
            .await
            .unwrap();
            let (updates, _holds) = crate::history::HistoryProjector::project(
                cell.handle(),
                flavor,
                &cell.inner.links.content_budget,
                cap,
            )
            .await
            .unwrap();
            let replay: Vec<_> = updates
                .iter()
                .filter(|u| {
                    matches!(
                        u["sessionUpdate"].as_str(),
                        Some("agent_message" | "agent_message_chunk")
                    )
                })
                .map(|u| u["messageId"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(replay, live);
            let order = |rows: Vec<&Value>| {
                rows.into_iter()
                    .filter_map(|u| {
                        let kind = u["sessionUpdate"].as_str()?;
                        matches!(
                            kind,
                            "agent_message"
                                | "agent_message_chunk"
                                | "agent_thought"
                                | "agent_thought_chunk"
                        )
                        .then(|| (kind.contains("thought"), u["messageId"].clone()))
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                order(updates.iter().collect()),
                order(frames.iter().map(|f| &f["params"]["update"]).collect()),
                "public thoughts must keep their actual position after each native fallback"
            );
        }
        let forked = identity_rpc(
            &mut client,
            "identity-fork",
            "session/fork",
            serde_json::json!({"sessionId":cell.native_id(),"cwd":home.path(),"mcpServers":[]}),
        )
        .await;
        let fork_id = forked.last().unwrap()["result"]["sessionId"]
            .as_str()
            .unwrap();
        let fork = gateway.lifecycle().session(fork_id).unwrap();
        let manifest = chat::SessionTransactions::read_fork_identities(
            &fork.handle().session_path(),
            Some(cell.inner.links.content_budget.clone()),
        )
        .unwrap()
        .unwrap();
        let mapped: Vec<_> = live
            .iter()
            .map(|id| {
                manifest
                    .identity_map
                    .iter()
                    .find(|(key, _)| {
                        key.session == cell.native_id()
                            && key.executor.as_deref() == Some(cell.native_id().as_str())
                            && key.epoch == 0
                            && key.turn.as_deref() == turn.as_str()
                            && key.kind == chat::ForkIdentityKind::Display
                            && key.display_kind.as_deref() == Some("assistant")
                            && &key.id == id
                    })
                    .unwrap()
                    .1
                    .clone()
            })
            .collect();
        let branch_native: Vec<Value> = std::fs::read_to_string(fork.handle().session_path())
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| row["type"] == "assistant")
            .collect();
        assert_eq!(
            branch_native
                .iter()
                .map(|row| row["display"]["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
            mapped,
            "native={branch_native:?}; manifest={:?}",
            manifest
                .identity_map
                .iter()
                .filter(|(key, _)| live.contains(&key.id))
                .collect::<Vec<_>>()
        );
        assert!(branch_native
            .iter()
            .all(
                |row| row["display"]["source"]["owner"]["session_id"] == fork_id
                    && row["display"]["source"]["owner"]["turn_id"] != turn
            ));
        let (_snapshot, cap) = crate::history::HistoryProjector::reserve_snapshot(
            fork.handle(),
            &cell.inner.links.content_budget,
        )
        .await
        .unwrap();
        let (updates, _holds) = crate::history::HistoryProjector::project(
            fork.handle(),
            crate::ProtocolFlavor::V2,
            &cell.inner.links.content_budget,
            cap,
        )
        .await
        .unwrap();
        let replay: Vec<_> = updates
            .iter()
            .filter(|u| {
                matches!(
                    u["sessionUpdate"].as_str(),
                    Some("agent_message" | "agent_message_chunk")
                )
            })
            .map(|u| u["messageId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(replay, mapped);
        gateway.lifecycle().close(fork_id).await.unwrap();
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        driver.abort();
    }
}

#[tokio::test]
async fn native_identity_durability_failure_then_real_load_resume_retains_id_and_allocates_new_id()
{
    let (home, gateway, cell, driver, mut client) = fixture_for(1).await;
    queue_notice_fallback(&cell.inner, &SessionEvent::ImagesOmitted).unwrap();
    let id = cell
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    let path = cell.handle().session_path();
    let mut tickets = Vec::new();
    for _ in 0..2 {
        chat::persist_fault::fail_parent_sync_for(path.clone());
        assert!(commit_pending_fallbacks(&cell.inner, &mut tickets)
            .await
            .is_err());
        assert!(
            tickets.is_empty(),
            "a complete but unconfirmed durable identity cannot become visible"
        );
        assert_eq!(
            cell.inner
                .pending_fallback
                .lock()
                .unwrap()
                .front()
                .unwrap()
                .id,
            id
        );
        let rows: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|row| row["type"] == "assistant")
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["display"]["id"], id,
            "identity is part of this exact unconfirmed native occurrence"
        );
    }
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::NativeAppend);
    let mut pending = Box::pin(commit_pending_fallbacks(&cell.inner, &mut tickets));
    assert!(futures::poll!(pending.as_mut()).is_pending());
    gate.wait_entered().await;
    drop(pending);
    gate.release();
    commit_pending_fallbacks(&cell.inner, &mut tickets)
        .await
        .unwrap();
    gateway.outbox().barrier(&tickets).await.unwrap();
    {
        use tokio::io::AsyncBufReadExt;
        loop {
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(5), client.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
                assert_eq!(frame["params"]["update"]["messageId"], id);
                break;
            }
        }
    }
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    let loaded = identity_rpc(
        &mut client,
        "identity-load",
        "session/load",
        serde_json::json!({"sessionId":cell.native_id(),"cwd":home.path(),"mcpServers":[]}),
    )
    .await;
    let replay: Vec<_> = loaded
        .iter()
        .map(|f| &f["params"]["update"])
        .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
        .map(|u| u["messageId"].clone())
        .collect();
    assert_eq!(
        replay,
        [serde_json::json!(id)],
        "the real load must replay exactly the original visible occurrence ID"
    );
    let resumed = identity_rpc(
        &mut client,
        "identity-resume",
        "session/resume",
        serde_json::json!({"sessionId":cell.native_id(),"cwd":home.path(),"mcpServers":[]}),
    )
    .await;
    assert!(resumed
        .iter()
        .all(|f| f["params"]["update"]["sessionUpdate"] != "agent_message_chunk"));
    let restored = gateway.lifecycle().session(&cell.native_id()).unwrap();
    queue_notice_fallback(&restored.inner, &SessionEvent::ImagesOmitted).unwrap();
    let next = restored
        .inner
        .pending_fallback
        .lock()
        .unwrap()
        .front()
        .unwrap()
        .id
        .clone();
    assert_ne!(
        id, next,
        "reload must not restart fallback identity from user sequence"
    );
    let mut tickets = Vec::new();
    commit_pending_fallbacks(&restored.inner, &mut tickets)
        .await
        .unwrap();
    gateway.outbox().barrier(&tickets).await.unwrap();
    assert_eq!(fallback_history_count(&path), 2);
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    driver.abort();
}

#[tokio::test]
async fn native_storage_actual_root_fallback_grows_at_full_byte_item_and_combined_budget() {
    for (bytes_full, items_full) in [(true, false), (false, true), (true, true)] {
        let (_home, gateway, cell, driver, mut client) = fixture_for(1).await;
        cell.stop_event_pump().await;
        let budget = cell.inner.links.content_budget.clone();
        let before = cell.handle().items_owned().await.unwrap();
        let mut len = before.len();
        let (capacity, owner_capacity) = before.origin_capacity();
        assert_eq!(capacity, owner_capacity);
        assert!(capacity > 0);
        drop(before);
        // Observe actual source capacity before applying quota pressure.
        while len < capacity {
            cell.handle()
                .push_item(protocol::ConversationItem::system_reminder(
                    "capacity boundary filler",
                ))
                .await
                .unwrap();
            len += 1;
        }
        let boundary = cell.handle().items_owned().await.unwrap();
        assert_eq!(
            (boundary.len(), boundary.origin_capacity()),
            (capacity, (capacity, capacity))
        );
        drop(boundary);
        let path = cell.handle().session_path();
        let prefix = std::fs::read(&path).unwrap();
        let (sender, mut receiver) = actual_root_channel(&cell, 0);
        sender.send(SessionEvent::ImagesOmitted).unwrap();
        let mut packet = actual_root_packet(&mut receiver).await;
        let source_token = packet.token.unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(
                if items_full {
                    state.max_items - state.items
                } else {
                    0
                },
                if bytes_full {
                    state.max_bytes - state.bytes
                } else {
                    0
                },
            )
            .unwrap();
        admit_actual_root(&cell, &mut packet)
            .await
            .unwrap_or_else(|error| {
                panic!("bytes_full={bytes_full}, items_full={items_full}: {error:?}")
            });
        assert!(packet.root_prepared && !packet.root_rejected);
        assert_eq!(
            packet.writes.len(),
            1,
            "accepted original source emits its required fallback under quota pressure"
        );
        assert!(cell.inner.pending_fallback.lock().unwrap().is_empty());
        assert_eq!(fallback_history_count(&path), 1);
        assert_eq!(&std::fs::read(&path).unwrap()[..prefix.len()], &prefix);
        gateway.outbox().barrier(&packet.writes).await.unwrap();
        use tokio::io::AsyncBufReadExt;
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            frame["params"]["update"]["content"]["text"],
            "Images omitted for this model."
        );
        receiver.finish_write_token(source_token);
        drop((packet, sender, receiver, pressure));
        let after = cell.handle().items_owned().await.unwrap();
        assert_eq!(after.len(), len + 1);
        assert_eq!(
            after.origin_capacity(),
            (2 * capacity, 2 * capacity),
            "the real source buffers crossed C -> 2C under full quota"
        );
        drop(after);
        gateway.lifecycle().close(&cell.native_id()).await.unwrap();
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
        driver.abort();
    }
}

#[tokio::test]
async fn native_snapshots_actual_shell_get_items_reader_survives_close() {
    let (_home, gateway, cell, driver, _client) = fixture_for(1).await;
    cell.stop_event_pump().await;
    let budget = cell.inner.links.content_budget.clone();
    let body = "external shell reader".repeat(512);
    cell.handle()
        .push_item(protocol::ConversationItem::system_reminder(&body))
        .await
        .unwrap();
    let snapshot = cell.handle().items().await.unwrap();
    gateway.lifecycle().close(&cell.native_id()).await.unwrap();
    assert!(
        matches!(snapshot.last(), Some(protocol::ConversationItem::SystemReminder(r)) if r.content == body)
    );
    assert!(
        budget.snapshot().bytes >= body.len(),
        "real GetItems reader escaped its actual claims: {:?}",
        budget.snapshot()
    );
    drop(snapshot);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    driver.abort();
}

#[tokio::test]
async fn accepted_waiting_rewrite_failure_reports_idle_at_full_content_budget() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let question = protocol::ToolCall {
        id: "pending-call".into(),
        name: "ask_user".into(),
        arguments: serde_json::json!({"question":"continue?","schema":{
            "type":"object","properties":{"answer":{"type":"string"}},"required":["answer"]
        }})
        .to_string(),
    };
    let (sampler, probe) = sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
        sampler::SamplingEvent::Completed {
            request_id: String::new(),
            response: protocol::ConversationResponse::assistant("", vec![question]),
        },
    ])]);
    let (_home, gateway, cell, driver, mut client) = fixture_for_sampler(2, sampler).await;
    let session = cell.native_id();
    let first = serde_json::json!({"jsonrpc":"2.0","id":"question","method":"session/prompt",
        "params":{"sessionId":session,"prompt":[{"type":"text","text":"ask first"}]}});
    client
        .get_mut()
        .write_all(format!("{first}\n").as_bytes())
        .await
        .unwrap();
    let mut first_reply = false;
    let mut first_idle = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !(first_reply && first_idle) {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == "question" {
                first_reply = frame["result"]["messageId"].is_string();
            }
            if frame["params"]["update"]["state"] == "idle" {
                first_idle = true;
            }
        }
    })
    .await
    .expect("real waiting question must finish its first turn");
    tokio::time::timeout(Duration::from_secs(3), async {
        while gateway.pending_prompt_leases() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("first foreground receipt must retire");
    let history = cell.handle().items().await.unwrap();
    assert!(history.iter().any(
        |row| matches!(row, protocol::ConversationItem::ToolResult(result)
        if result.control.as_ref().is_some_and(|control| !control.consumed))
    ));
    drop(history);
    let path = cell.handle().session_path();
    let gate = chat::arm_writer_pause_for_test(&path, chat::WriterPause::Rewrite);
    struct ReleaseOnDrop<'a>(&'a chat::WriterPauseGate);
    impl Drop for ReleaseOnDrop<'_> {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(&gate);
    chat::persist_fault::fail_atomic_replace_for(path);
    let answer = serde_json::json!({"jsonrpc":"2.0","id":"answer","method":"session/prompt",
        "params":{"sessionId":session,"prompt":[{"type":"text","text":"actual answer"}]}});
    client
        .get_mut()
        .write_all(format!("{answer}\n").as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), gate.wait_entered())
        .await
        .expect("actual question rewrite must reach the writer");
    let accepted_id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == "answer" {
                break frame["result"]["messageId"].as_str().unwrap().to_owned();
            }
        }
    })
    .await
    .expect("the accepted answer receipt must be physically written");
    let budget = cell.inner.links.content_budget.clone();
    let snapshot = budget.snapshot();
    let pressure = budget
        .try_reserve(
            snapshot.max_items - snapshot.items,
            snapshot.max_bytes - snapshot.bytes,
        )
        .unwrap();
    assert_eq!(budget.snapshot().bytes, snapshot.max_bytes);
    assert_eq!(budget.snapshot().items, snapshot.max_items);
    gate.release();
    let mut echo = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).await.unwrap(), 0);
            let frame: Value = serde_json::from_str(&line).unwrap();
            let update = &frame["params"]["update"];
            if update["sessionUpdate"] == "user_message" && update["messageId"] == accepted_id { echo = true; }
            assert_ne!(update["state"], "running", "a failed rewrite did not start a turn");
            if update["state"] == "idle" {
                assert_eq!(update["stopReason"], "error");
                break;
            }
        }
    }).await.expect("prepaid completion must produce the accepted message and error idle at full content budget");
    assert!(
        echo,
        "the exact accepted message ID must be echoed before its error idle"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    tokio::time::timeout(Duration::from_secs(3), async {
        while gateway.pending_prompt_leases() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the physically written error idle must retire the actual foreground receipt");
    drop(pressure);
    let _ = cell.close().await;
    driver.abort();
}
