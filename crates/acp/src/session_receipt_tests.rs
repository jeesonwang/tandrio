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

async fn fixture_for(version: u64) -> (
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
            if version == 1 { serde_json::json!({"protocolVersion":1,"clientCapabilities":{}}) } else { serde_json::json!({"protocolVersion":2,"info":{"name":"receipt-phases","version":"1"},"capabilities":{}}) },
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
