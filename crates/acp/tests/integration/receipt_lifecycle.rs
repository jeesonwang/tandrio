use crate::common;

use std::time::Duration;

use acp::ProtocolFlavor;
use common::runtime::AcpTestRig;
use common::write_gate::{FinalGate, ResponseWriter};
use serde_json::json;

#[tokio::test]
async fn v2_rejected_preparation_releases_only_the_unstarted_foreground() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V2).await;
    rig.initialize().await;
    let session = rig.open_session().await;
    let rejected = rig
        .call(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"unknown-content"}]}),
        )
        .await;
    assert!(rejected["error"].is_object(), "{rejected}");
    let accepted = rig
        .call(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"/help"}]}),
        )
        .await;
    assert!(
        accepted["result"]["messageId"].is_string(),
        "a rejected preparation must not strand the foreground: {accepted}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_v1_two_prompt_responses_in_one_batch_do_not_hold_the_flush_gate() {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    rig.initialize().await;
    let first = rig.open_session().await;
    let second = rig.open_session().await;
    rig.send_value(json!([
        {"jsonrpc":"2.0","id":"batch-a","method":"session/prompt","params":{"sessionId":first,"prompt":[{"type":"text","text":"/help"}]}},
        {"jsonrpc":"2.0","id":"batch-b","method":"session/prompt","params":{"sessionId":second,"prompt":[{"type":"text","text":"/help"}]}}
    ])).await;
    let (a, b) = tokio::time::timeout(Duration::from_secs(3), async {
        let a = rig.wait_id("batch-a").await;
        let b = rig.wait_id("batch-b").await;
        (a, b)
    })
    .await
    .expect("both batch slots must submit before waiting for the physical batch flush");
    assert!(a["result"].is_object(), "{a}");
    assert!(b["result"].is_object(), "{b}");
    let a = rig.gateway().response_ticket("batch-a").unwrap();
    let b = rig.gateway().response_ticket("batch-b").unwrap();
    assert_ne!(a, b);
    assert!(rig.gateway_ticket_flush(a).is_some());
    assert_eq!(rig.gateway_ticket_flush(a), rig.gateway_ticket_flush(b));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_prompt_and_close_share_a_batch_without_waiting_for_its_flush() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut rig = AcpTestRig::start(version).await;
        rig.initialize().await;
        let session = rig.open_session().await;
        let cell = rig.gateway().lifecycle().session(&session).unwrap();
        rig.send_value(json!([
            {"jsonrpc":"2.0","id":"prompt-slot","method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"/help"}]}},
            {"jsonrpc":"2.0","id":"close-slot","method":"session/close","params":{"sessionId":session}}
        ])).await;
        let (prompt, close) = tokio::time::timeout(Duration::from_secs(3), async {
            (
                rig.wait_id("prompt-slot").await,
                rig.wait_id("close-slot").await,
            )
        })
        .await
        .unwrap_or_else(|_| panic!("batch deadlock for {version:?}: prompt_ticket={:?}, close_ticket={:?}, busy={}, consumer_failure={:?}, shutdown_requested={}, content={}, queued={}, frames={:?}", rig.gateway().response_ticket("prompt-slot"), rig.gateway().response_ticket("close-slot"), cell.is_busy(), cell.consumer_failure(), cell.consumer_shutdown_requested(), rig.content_bytes(), rig.queued_bytes(), rig.trace().frames));
        assert!(
            prompt["result"].is_object() || prompt["error"].is_object(),
            "{prompt}"
        );
        assert!(
            close["result"].is_object() || close["error"].is_object(),
            "{close}"
        );
        let prompt = rig.gateway().response_ticket("prompt-slot").unwrap();
        let close = rig.gateway().response_ticket("close-slot").unwrap();
        assert_ne!(prompt, close);
        assert!(rig.gateway_ticket_flush(prompt).is_some());
        assert_eq!(
            rig.gateway_ticket_flush(prompt),
            rig.gateway_ticket_flush(close)
        );
        if rig.gateway().lifecycle().session(&session).is_some() {
            tokio::time::timeout(
                Duration::from_secs(3),
                rig.gateway().lifecycle().close(&session),
            )
            .await
            .expect("retry after batch flush must complete")
            .expect("retry must reclaim the pending owner");
        }
    }
}

#[test]
fn read_error_waits_for_physical_writer_close_confirmation() {
    use futures::FutureExt;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    struct CloseGate(Arc<AtomicBool>);
    impl futures::Sink<String> for CloseGate {
        type Error = std::io::Error;
        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn start_send(self: std::pin::Pin<&mut Self>, _: String) -> Result<(), Self::Error> {
            Ok(())
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            if self.0.load(Ordering::Acquire) {
                std::task::Poll::Ready(Ok(()))
            } else {
                std::task::Poll::Pending
            }
        }
    }
    let closed = Arc::new(AtomicBool::new(false));
    let incoming = futures::stream::iter([Err(std::io::Error::other("read failed"))]);
    let lines = agent_client_protocol::Lines::new(CloseGate(closed.clone()), incoming);
    let (_channel, driver) =
        agent_client_protocol::ConnectTo::<agent_client_protocol::Agent>::into_channel_and_future(
            lines,
        );
    let mut driver = driver.unwrap();
    assert!(
        (&mut driver).now_or_never().is_none(),
        "incoming failure is not a physical writer close receipt"
    );
    closed.store(true, Ordering::Release);
    let result = (&mut driver)
        .now_or_never()
        .expect("close is now confirmed");
    assert!(result.is_err(), "original input failure remains visible");
}

#[tokio::test]
async fn a_different_batch_can_close_an_active_turn() {
    use std::sync::Arc;
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let home = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let signal = started.clone();
        let gate = release.clone();
        let factory = acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(move || {
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                started: signal.clone(),
                release: gate.clone(),
                events: vec![],
            }])
            .0
        });
        let mut rig = AcpTestRig::start_with_factory(
            version,
            acp::ServerLimits::default(),
            Arc::new(factory),
            home,
        )
        .await;
        rig.initialize().await;
        let session = rig.open_session().await;
        let cell = rig.gateway().lifecycle().session(&session).unwrap();
        rig.send_value(json!([{"jsonrpc":"2.0","id":"first-group","method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"hello"}]}}])).await;
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        rig.send_value(json!([{"jsonrpc":"2.0","id":"second-group","method":"session/close","params":{"sessionId":session}}])).await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while !cell.consumer_shutdown_requested()
                && rig.gateway().response_ticket("second-group").is_none()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a different batch must enter actual actor cleanup or return a response");
        release.notify_waiters();
        let closed = rig.wait_id("second-group").await;
        assert!(
            closed["result"].is_object(),
            "different batch must not be rejected as self-dependent: {closed}"
        );
        let prompt = rig.wait_id("first-group").await;
        assert!(
            prompt["result"].is_object() || prompt["error"].is_object(),
            "{prompt}"
        );
        assert!(!cell.is_busy());
    }
}

#[tokio::test]
async fn physical_write_failure_settles_pending_receipt_without_claiming_written() {
    use agent_client_protocol::{AdmitKind, ConnectTo, TransportFrame};
    let outbox = acp::OrderedOutbox::new(acp::ServerLimits::default());
    let ticket = outbox
        .enqueue(acp::OutboundAction::notification("test/update", json!({})))
        .unwrap();
    outbox.hook().admit(AdmitKind::Notification, 64).unwrap();
    let outgoing = futures::sink::unfold((), |(), _line: String| async {
        Err::<(), _>(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "physical writer failed",
        ))
    });
    let incoming = futures::stream::pending::<std::io::Result<String>>();
    let lines =
        agent_client_protocol::Lines::new(outgoing, incoming).with_budget_hook(outbox.hook());
    let (channel, driver) =
        ConnectTo::<agent_client_protocol::Agent>::into_channel_and_future(lines);
    channel
        .tx
        .unbounded_send(TransportFrame::parse_json(
            r#"{"jsonrpc":"2.0","method":"test/update","params":{}}"#,
        ))
        .unwrap();
    assert!(driver.unwrap().await.is_err());
    let receipt = tokio::time::timeout(Duration::from_millis(100), outbox.written(ticket))
        .await
        .expect("physical writer completion must wake pending receipt waiters");
    assert!(
        receipt.is_err(),
        "failed writing must never report a successful flush"
    );
    assert!(outbox.control().ticket_flush(ticket).is_none());
}

#[tokio::test]
async fn final_response_timeout_keeps_the_actual_foreground_guard_until_written() {
    final_response_completion(false).await;
}

#[tokio::test]
async fn v1_failed_final_response_stops_the_actor_before_releasing_the_turn() {
    final_response_completion(true).await;
}

async fn final_response_completion(fail: bool) {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
    let home = tempfile::tempdir().unwrap();
    let storage = acp::SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let probe = Arc::new(std::sync::Mutex::new(None));
    let capture = probe.clone();
    let factory = acp::ShellSessionFactory::new(storage.clone()).with_sampler_factory(move || {
        let scripts = (0..2)
            .map(|_| {
                let mut response = protocol::ConversationResponse::assistant("done", vec![]);
                response.stop_reason = Some(protocol::StopReason::Stop);
                sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response,
                }])
            })
            .collect();
        let (handle, observed) = sampler::scripted_handle(scripts);
        *capture.lock().unwrap() = Some(observed);
        handle
    });
    let gateway = acp::Gateway::new(
        Arc::new(factory),
        acp::AcpServerOptions {
            limits: acp::ServerLimits::default(),
            storage,
            workspace: acp::WorkspaceProfile {
                namespace: "final-receipt".into(),
                writable_roots: vec![],
            },
            shutdown: tokio_util::sync::CancellationToken::new(),
        },
    );
    let gate = Arc::new(FinalGate {
        text: None,
        update: None,
        idle: false,
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let (client, agent) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(agent);
    let serve_gateway = gateway.clone();
    let output = ResponseWriter {
        writer: write.compat_write(),
        gate: gate.clone(),
    };
    let serve =
        tokio::spawn(async move { serve_gateway.serve_streams(read.compat(), output).await });
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    let initialized = peer
        .call(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
        )
        .await;
    assert!(initialized["result"].is_object(), "{initialized}");
    let opened = peer
        .call("session/new", json!({"cwd":home.path(),"mcpServers":[]}))
        .await;
    let id = opened["result"]["sessionId"].as_str().unwrap();
    let cell = gateway.lifecycle().session(id).unwrap();
    peer.begin_call_id(
        "held-final",
        "session/prompt",
        json!({"sessionId":id,"prompt":[{"type":"text","text":"hello"}]}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .unwrap();
    assert!(cell.is_busy());
    let submits = probe.lock().unwrap().as_ref().unwrap().submits.clone();
    let (outcome, _done) = tokio::sync::oneshot::channel();
    cell.handle().send(shell::SessionCommand::Prompt {
        prompt_id: "held-queue".into(),
        text: "queued after final".into(),
        image_spans: vec![],
        route: shell::FollowUpRoute::Queue,
        respond_to: outcome,
        accepted_to: None,
        client_submission: None,
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while cell.handle().queued_previews().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actor processed the queued prompt while draining the first turn");
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        cell.is_busy(),
        "a final response deadline is not a release receipt for TurnGuard"
    );
    assert_eq!(
        submits.load(Ordering::SeqCst),
        1,
        "a deadline must not ReleaseTurn and start queued sampling"
    );
    tokio::time::resume();
    gate.failed.store(fail, Ordering::SeqCst);
    gate.blocked.store(false, Ordering::SeqCst);
    gate.waker.wake();
    if fail {
        let ended =
            tokio::time::timeout(Duration::from_secs(3), gateway.control().wait_termination())
                .await
                .unwrap();
        assert_eq!(ended, agent_client_protocol::TransportTermination::Failed);
        tokio::time::timeout(Duration::from_secs(3), async {
            while cell.is_busy() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            submits.load(Ordering::SeqCst),
            1,
            "failure cleanup must stop the actor before ReleaseTurn can start queued sampling"
        );
        gateway.lifecycle().close(id).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(3), serve)
            .await
            .unwrap()
            .unwrap()
            .is_err());
        return;
    }
    let response = peer.wait_id("held-final", Duration::from_secs(3)).await;
    assert!(response["result"].is_object(), "{response}");
    tokio::time::timeout(Duration::from_secs(3), async {
        while cell.is_busy() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while submits.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actual final flush releases the queued actor turn");
    peer.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), serve).await;
}

#[tokio::test]
async fn setup_response_deadline_keeps_target_authority_and_close_is_retryable() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
    for version in [1, 2] {
        for method in ["session/new", "session/fork", "session/resume"] {
            let home = tempfile::tempdir().unwrap();
            let storage = acp::SessionStorageLayout {
                root: home.path().to_path_buf(),
            };
            let factory = acp::ShellSessionFactory::new(storage.clone())
                .with_sampler_factory(|| sampler::scripted_handle(vec![]).0);
            let gateway = acp::Gateway::new(
                Arc::new(factory),
                acp::AcpServerOptions {
                    limits: acp::ServerLimits::default(),
                    storage,
                    workspace: acp::WorkspaceProfile {
                        namespace: "setup-receipt".into(),
                        writable_roots: vec![],
                    },
                    shutdown: tokio_util::sync::CancellationToken::new(),
                },
            );
            let gate = Arc::new(FinalGate {
                text: None,
                update: None,
                idle: false,
                blocked: AtomicBool::new(true),
                failed: AtomicBool::new(false),
                entered: tokio::sync::Notify::new(),
                waker: futures::task::AtomicWaker::new(),
            });
            let (client, agent) = tokio::io::duplex(256 * 1024);
            let (read, write) = tokio::io::split(agent);
            let serve_gateway = gateway.clone();
            let output = ResponseWriter {
                writer: write.compat_write(),
                gate: gate.clone(),
            };
            let serve =
                tokio::spawn(
                    async move { serve_gateway.serve_streams(read.compat(), output).await },
                );
            let (read, write) = tokio::io::split(client);
            let mut peer = common::peer::Peer::spawn(read, write);
            let params = if version == 1 {
                json!({"protocolVersion":1,"clientCapabilities":{}})
            } else {
                json!({"protocolVersion":2,"info":{"name":"receipt-test","version":"1"},"capabilities":{}})
            };
            assert!(peer.call("initialize", params).await["result"].is_object());
            let opened = peer
                .call("session/new", json!({"cwd":home.path(),"mcpServers":[]}))
                .await;
            let source = opened["result"]["sessionId"].as_str().unwrap().to_string();
            if method == "session/resume" {
                assert!(peer
                    .call("session/close", json!({"sessionId":source}))
                    .await["result"]
                    .is_object());
            }
            peer.begin_call_id(
                "held-final",
                method,
                json!({"sessionId":source,"cwd":home.path(),"mcpServers":[]}),
            )
            .await;
            tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
                .await
                .unwrap();
            let target = gateway
                .lifecycle()
                .resident_cells()
                .into_iter()
                .find(|cell| method == "session/resume" || cell.handle().session_id() != source)
                .unwrap()
                .handle()
                .session_id();
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(11)).await;
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            tokio::time::resume();
            peer.begin_call_id(
                "early-mutation",
                "session/prompt",
                json!({"sessionId":target,"prompt":[{"type":"text","text":"/help"}]}),
            )
            .await;
            let target_cell = gateway.lifecycle().session(&target).unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while gateway.response_ticket("early-mutation").is_none() && !target_cell.is_busy()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(
                !target_cell.is_busy(),
                "{method} v{version} admitted a prompt after the setup response deadline"
            );
            let close = tokio::time::timeout(
                Duration::from_millis(100),
                gateway.lifecycle().close(&target),
            )
            .await
            .expect("pending response close must not await its own batch slot");
            assert!(
                close.is_err(),
                "unwritten setup cannot be closed as confirmed"
            );
            gate.blocked.store(false, Ordering::SeqCst);
            gate.waker.wake();
            let setup = peer.wait_id("held-final", Duration::from_secs(3)).await;
            assert!(setup["result"].is_object(), "{method} v{version}: {setup}");
            if method != "session/resume" {
                assert_eq!(
                    setup["result"]["sessionId"], target,
                    "{method} v{version}: {setup}"
                );
            }
            let early = peer.wait_id("early-mutation", Duration::from_secs(3)).await;
            assert!(
                early["error"].is_object(),
                "{method} v{version} released setup authority on deadline: {early}"
            );
            gateway
                .lifecycle()
                .close(&target)
                .await
                .expect("retry must reuse the retained operation authority");
            peer.shutdown().await;
            let _ = tokio::time::timeout(Duration::from_secs(3), serve).await;
        }
    }
}

#[tokio::test]
async fn v2_idle_timeout_retains_then_releases_foreground_after_actual_flush() {
    v2_idle_completion(false).await;
}

#[tokio::test]
async fn v2_actual_write_failure_allows_owned_source_and_foreground_cleanup() {
    v2_idle_completion(true).await;
}

async fn v2_idle_completion(fail: bool) {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
    let home = tempfile::tempdir().unwrap();
    let storage = acp::SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let factory = acp::ShellSessionFactory::new(storage.clone())
        .with_sampler_factory(|| sampler::scripted_handle(vec![]).0);
    let gateway = acp::Gateway::new(
        Arc::new(factory),
        acp::AcpServerOptions {
            limits: acp::ServerLimits::default(),
            storage,
            workspace: acp::WorkspaceProfile {
                namespace: "idle-receipt".into(),
                writable_roots: vec![],
            },
            shutdown: tokio_util::sync::CancellationToken::new(),
        },
    );
    let gate = Arc::new(FinalGate {
        text: None,
        update: None,
        idle: true,
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let (client, agent) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(agent);
    let serve_gateway = gateway.clone();
    let output = ResponseWriter {
        writer: write.compat_write(),
        gate: gate.clone(),
    };
    let serve =
        tokio::spawn(async move { serve_gateway.serve_streams(read.compat(), output).await });
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    assert!(peer.call("initialize", json!({"protocolVersion":2,"info":{"name":"receipt-test","version":"1"},"capabilities":{}})).await["result"].is_object());
    let opened = peer
        .call("session/new", json!({"cwd":home.path(),"mcpServers":[]}))
        .await;
    let id = opened["result"]["sessionId"].as_str().unwrap();
    let cell = gateway.lifecycle().session(id).unwrap();
    let accepted = peer
        .call(
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"/help"}]}),
        )
        .await;
    assert!(accepted["result"]["messageId"].is_string(), "{accepted}");
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(cell.is_busy());
    tokio::time::resume();
    gate.failed.store(fail, Ordering::SeqCst);
    gate.blocked.store(false, Ordering::SeqCst);
    gate.waker.wake();
    tokio::time::timeout(Duration::from_secs(3), async {
        while cell.is_busy() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("actual idle flush must reclaim the retained foreground share instead of leaking it");
    tokio::time::timeout(Duration::from_secs(3), gateway.lifecycle().close(id))
        .await
        .expect("physical completion must allow bounded close")
        .expect("actual termination must reclaim the retained source receiver");
    if fail {
        assert_eq!(
            gateway.outbox().control().termination(),
            Some(agent_client_protocol::TransportTermination::Failed)
        );
    }
    peer.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), serve).await;
}

#[tokio::test]
async fn independent_close_drop_retains_unwritten_terminal_owner() {
    for version in [1, 2] {
        close_retained_receipt(version, "drop", false).await;
    }
}

#[tokio::test]
async fn independent_and_other_batch_close_deadlines_keep_terminal_authority() {
    for version in [1, 2] {
        for context in ["frame", "batch"] {
            close_retained_receipt(version, context, false).await;
        }
    }
}

#[tokio::test]
async fn pending_close_physical_failure_cleans_only_after_actor_stops() {
    for version in [1, 2] {
        for context in ["drop", "batch"] {
            close_retained_receipt(version, context, true).await;
        }
    }
}

async fn close_retained_receipt(version: u64, context: &str, fail: bool) {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
    let home = tempfile::tempdir().unwrap();
    let storage = acp::SessionStorageLayout {
        root: home.path().into(),
    };
    let factory = acp::ShellSessionFactory::new(storage.clone())
        .with_sampler_factory(|| sampler::scripted_handle(vec![]).0);
    let gateway = acp::Gateway::new(
        Arc::new(factory),
        acp::AcpServerOptions {
            limits: acp::ServerLimits {
                parallel_foreground_turns: 1,
                // This fixture advances beyond the cleanup deadline while
                // deliberately keeping the physical writer alive.
                output_idle: Duration::from_secs(120),
                ..Default::default()
            },
            storage,
            workspace: acp::WorkspaceProfile {
                namespace: "close-terminal-receipt".into(),
                writable_roots: vec![],
            },
            shutdown: tokio_util::sync::CancellationToken::new(),
        },
    );
    let gate = Arc::new(FinalGate {
        text: None,
        update: None,
        idle: version == 2,
        blocked: AtomicBool::new(false),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let (client, agent) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(agent);
    let serving = gateway.clone();
    let output = ResponseWriter {
        writer: write.compat_write(),
        gate: gate.clone(),
    };
    let driver = tokio::spawn(async move { serving.serve_streams(read.compat(), output).await });
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    let initialize = if version == 1 {
        json!({"protocolVersion":1,"clientCapabilities":{}})
    } else {
        json!({"protocolVersion":2,"info":{"name":"close-receipt","version":"1"},"capabilities":{}})
    };
    assert!(peer.call("initialize", initialize).await["result"].is_object());
    let opened = peer
        .call("session/new", json!({"cwd":home.path(),"mcpServers":[]}))
        .await;
    let id = opened["result"]["sessionId"].as_str().unwrap().to_owned();
    let other = peer
        .call("session/new", json!({"cwd":home.path(),"mcpServers":[]}))
        .await;
    let other_id = other["result"]["sessionId"].as_str().unwrap().to_owned();
    let cell = gateway.lifecycle().session(&id).unwrap();
    let other_cell = gateway.lifecycle().session(&other_id).unwrap();
    gate.blocked.store(true, Ordering::SeqCst);
    let prompt = json!({"jsonrpc":"2.0","id":"held-final","method":"session/prompt","params":{"sessionId":id,"prompt":[{"type":"text","text":"/help"}]}});
    peer.send_value(if context == "batch" {
        json!([prompt])
    } else {
        prompt
    })
    .await;
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .unwrap();
    let ticket = if version == 1 {
        Some(gateway.response_ticket("held-final").unwrap())
    } else {
        None
    };
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    tokio::time::resume();
    if context == "drop" {
        let closing = gateway.clone();
        let close_id = id.clone();
        let close = tokio::spawn(async move { closing.lifecycle().close(&close_id).await });
        if version == 1 {
            tokio::time::timeout(Duration::from_secs(3), async {
                while gateway
                    .lifecycle()
                    .registry()
                    .live_identities()
                    .iter()
                    .any(|key| key.ends_with(&format!(":{id}")))
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("close must confirm real cleanup before waiting for the final response");
        } else {
            tokio::time::timeout(Duration::from_secs(3), async {
                while !cell.consumer_shutdown_requested() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("close must enter the idle consumer barrier");
        }
        // Consume the resource supervisor's ready receipt before cancelling close.
        tokio::task::yield_now().await;
        assert!(
            !close.is_finished(),
            "close returned without a terminal receipt"
        );
        close.abort();
        assert!(close.await.unwrap_err().is_cancelled());
    } else {
        let close = json!({"jsonrpc":"2.0","id":"close-before-write","method":"session/close","params":{"sessionId":id}});
        peer.send_value(if context == "batch" {
            json!([close])
        } else {
            close
        })
        .await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while if version == 1 {
                gateway
                    .lifecycle()
                    .registry()
                    .live_identities()
                    .iter()
                    .any(|key| key.ends_with(&format!(":{id}")))
            } else {
                !cell.consumer_shutdown_requested()
            } {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("independent close must enter real actor cleanup");
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        for _ in 0..30 {
            tokio::task::yield_now().await;
        }
        tokio::time::resume();
    }
    assert!(
        cell.is_busy(),
        "v{version}/{context}: stopping actor released an unwritten terminal owner"
    );
    assert!(
        gateway.lifecycle().contains(&id),
        "unconfirmed close must preserve its registry entry for retry"
    );
    assert!(
        gateway.control().termination().is_none(),
        "this stage must still have a live physical writer"
    );
    if let Some(ticket) = ticket {
        assert!(gateway.control().ticket_flush(ticket).is_none());
    }
    assert!(
        cell.handle().config_snapshot().await.is_err(),
        "close actually stopped the actor, not merely rejected admission"
    );
    peer.begin_call_id(
        "quota-held",
        "session/prompt",
        json!({"sessionId":other_id,"prompt":[{"type":"text","text":"/help"}]}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while gateway.response_ticket("quota-held").is_none() && !other_cell.is_busy() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        !other_cell.is_busy(),
        "pending close must retain the real connection foreground slot"
    );
    gate.failed.store(fail, Ordering::SeqCst);
    gate.blocked.store(false, Ordering::SeqCst);
    gate.waker.wake();
    if fail {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), gateway.control().wait_termination())
                .await
                .unwrap(),
            agent_client_protocol::TransportTermination::Failed
        );
        if let Some(ticket) = ticket {
            assert!(
                gateway.control().ticket_flush(ticket).is_none(),
                "Failed is never Written"
            );
        }
    } else {
        let final_response = peer.wait_id("held-final", Duration::from_secs(3)).await;
        assert!(final_response["result"].is_object(), "{final_response}");
        if context != "drop" {
            let close = peer
                .wait_id("close-before-write", Duration::from_secs(3))
                .await;
            assert!(
                close["error"].is_object(),
                "hard deadline must report retry, not premature success: {close}"
            );
            if version == 1 {
                assert!(
                    close
                        .to_string()
                        .contains("session close receipt unconfirmed"),
                    "v1 deadline must be in the receipt phase after confirmed quiescence: {close}"
                );
            }
        }
        let denied = peer.wait_id("quota-held", Duration::from_secs(3)).await;
        assert!(denied["error"].is_object(), "{denied}");
    }
    tokio::time::timeout(Duration::from_secs(3), gateway.lifecycle().close(&id)).await.unwrap().unwrap_or_else(|error| panic!("v{version}/{context}/failed={fail}: physical completion must allow close to reuse retained authority: {error:?}"));
    assert!(!cell.is_busy());
    assert!(!gateway.lifecycle().contains(&id));
    assert!(
        gateway.lifecycle().close(&id).await.is_err(),
        "cleanup is not repeated after registry removal"
    );
    if !fail {
        let next = peer
            .call(
                "session/prompt",
                json!({"sessionId":other_id,"prompt":[{"type":"text","text":"/help"}]}),
            )
            .await;
        assert!(
            next["result"].is_object(),
            "the slot must be returned exactly once: {next}"
        );
        peer.shutdown().await;
    }
    let result = tokio::time::timeout(Duration::from_secs(3), driver)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.is_err(), fail);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_batch_prompt_keeps_foreground_until_its_real_reply_is_written() {
    use std::sync::Arc;
    let home = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            let scripts = (0..3)
                .map(|_| {
                    let mut response =
                        protocol::ConversationResponse::assistant("real batch answer", vec![]);
                    response.stop_reason = Some(protocol::StopReason::Stop);
                    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
                        request_id: String::new(),
                        response,
                    }])
                })
                .collect();
            sampler::scripted_handle(scripts).0
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.initialize().await;
    let first = rig.open_session().await;
    let held = rig.open_session().await;
    let held_cell = rig.gateway().lifecycle().session(&held).unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    held_cell
        .handle()
        .set_shutdown_test_hold(Some(shell::session::ShutdownTestHold {
            started: started.clone(),
            release: release.clone(),
            fail_with: None,
        }));
    rig.send_value(json!([
        {"jsonrpc":"2.0","id":"pending-prompt","method":"session/prompt","params":{"sessionId":first,"prompt":[{"type":"text","text":"first batch prompt"}]}},
        {"jsonrpc":"2.0","id":"held-close","method":"session/close","params":{"sessionId":held}}
    ])).await;
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .expect("other batch response really waits for shutdown");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if rig.trace().frames.iter().any(|frame| {
                frame["params"]["sessionId"] == first
                    && frame["params"]["update"]["state"] == "idle"
            }) {
                break;
            }
            rig.collect().await;
        }
    })
    .await
    .expect("first session idle was actually written");
    assert!(!rig
        .trace()
        .frames
        .iter()
        .any(|frame| frame["id"] == "pending-prompt"));
    for _ in 0..8 {
        let second = rig.call("session/prompt", json!({"sessionId":first,"prompt":[{"type":"text","text":"must wait for batch reply"}]})).await;
        assert_eq!(
            second["error"]["code"], -32600,
            "foreground retired before its response was written: {second}"
        );
    }
    release.notify_one();
    let prompt = rig.wait_id("pending-prompt").await;
    let closed = rig.wait_id("held-close").await;
    assert!(prompt["result"]["messageId"].is_string(), "{prompt}");
    assert!(closed.get("result").is_some(), "{closed}");
    let next = rig
        .call(
            "session/prompt",
            json!({"sessionId":first,"prompt":[{"type":"text","text":"after batch reply"}]}),
        )
        .await;
    assert!(
        next["result"]["messageId"].is_string(),
        "confirmed batch reply must release the foreground: {next}"
    );
    let closed = rig.call("session/close", json!({"sessionId":first})).await;
    assert!(closed.get("result").is_some(), "{closed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_same_batch_close_retains_owners_until_the_batch_is_written() {
    same_batch_close(ProtocolFlavor::V1, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_same_batch_close_retains_owners_until_the_batch_is_written() {
    same_batch_close(ProtocolFlavor::V2, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_batch_writer_failure_retires_owners_only_after_transport_end() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        same_batch_close(version, true).await;
    }
}

async fn same_batch_close(version: ProtocolFlavor, fail: bool) {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let home = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().into(),
        })
        .with_sampler_factory(|| {
            sampler::scripted_handle(vec![sampler::ScriptedResponse::HangUntilCancel]).0
        }),
    );
    let gate = Arc::new(FinalGate {
        text: None,
        update: None,
        idle: false,
        blocked: AtomicBool::new(true),
        failed: AtomicBool::new(false),
        entered: tokio::sync::Notify::new(),
        waker: futures::task::AtomicWaker::new(),
    });
    let mut rig = AcpTestRig::start_with_write_gate(
        version,
        acp::ServerLimits::default(),
        factory,
        home,
        "native",
        Some(gate.clone()),
    )
    .await;
    rig.initialize().await;
    let session = rig.open_session().await;
    let cell = rig.gateway().lifecycle().session(&session).unwrap();
    rig.send_value(json!([
        {"jsonrpc":"2.0","id":"batch-prompt","method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"same batch"}]}},
        {"jsonrpc":"2.0","id":"held-final","method":"session/close","params":{"sessionId":session}}
    ])).await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("both actual responses must reach the paused batch writer");
    let prompt_ticket = rig.response_ticket("batch-prompt").await;
    let close_ticket = rig.response_ticket("held-final").await;
    assert!(rig.gateway_ticket_flush(prompt_ticket).is_none());
    assert!(rig.gateway_ticket_flush(close_ticket).is_none());
    assert!(
        cell.is_busy(),
        "the unconfirmed batch must still own its foreground turn"
    );
    assert!(
        rig.outbox_queued_bytes() > 0,
        "the unconfirmed batch must retain its real outbound reservation"
    );
    gate.failed.store(fail, Ordering::SeqCst);
    gate.blocked.store(false, Ordering::SeqCst);
    gate.waker.wake();
    if fail {
        let termination = tokio::time::timeout(
            Duration::from_secs(3),
            rig.gateway().control().wait_termination(),
        )
        .await
        .expect("physical writer failure must terminate the transport");
        assert_eq!(
            termination,
            agent_client_protocol::TransportTermination::Failed
        );
        assert!(
            rig.gateway_ticket_flush(prompt_ticket).is_none(),
            "failed write must not invent a prompt receipt"
        );
        assert!(
            rig.gateway_ticket_flush(close_ticket).is_none(),
            "failed write must not invent a close receipt"
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            while cell.is_busy() || rig.content_bytes() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("physical termination and quiescence must retire retained owners");
        return;
    }
    let prompt = rig.wait_id("batch-prompt").await;
    let close = rig.wait_id("held-final").await;
    if version == ProtocolFlavor::V2 {
        assert!(
            prompt["result"]["messageId"].is_string(),
            "accepted prompt must retain its real message id: {prompt}"
        );
    } else {
        assert!(
            matches!(
                prompt["result"]["stopReason"].as_str(),
                Some("cancelled" | "end_turn")
            ),
            "v1 prompt must have a real terminal result: {prompt}"
        );
    }
    assert!(
        close.get("result").is_some(),
        "same-batch close must complete: {close}"
    );
    assert_eq!(
        rig.gateway_ticket_flush(prompt_ticket),
        rig.gateway_ticket_flush(close_ticket)
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        while cell.is_busy() || rig.content_bytes() != rig.writer_idle_bytes() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("physical batch completion must retire all retained session owners");
    assert_eq!(rig.session_count(), 0);
}
