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
