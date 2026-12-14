use crate::common;

use serde_json::{json, Value};
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

struct InfoGate {
    blocked: AtomicBool,
    failed: AtomicBool,
    replay: bool,
    entered: tokio::sync::Notify,
    waker: futures::task::AtomicWaker,
}
struct InfoWriter<W> {
    writer: W,
    gate: Arc<InfoGate>,
}
impl<W: futures::io::AsyncWrite + Unpin> futures::io::AsyncWrite for InfoWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.gate.waker.register(cx.waker());
        if self.gate.failed.load(Ordering::SeqCst) {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "actual setup writer failed",
            )));
        }
        if self.gate.blocked.load(Ordering::SeqCst)
            && serde_json::from_slice::<Value>(bytes).is_ok_and(|v| {
                let update = &v["params"]["update"];
                if self.gate.replay {
                    update["sessionUpdate"]
                        .as_str()
                        .is_some_and(|kind| kind.starts_with("user_message"))
                        && update.to_string().contains("historical-input")
                } else {
                    update["sessionUpdate"] == "session_info_update"
                }
            })
        {
            self.gate.entered.notify_one();
            return Poll::Pending;
        }
        Pin::new(&mut self.writer).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_flush(cx)
    }
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.writer).poll_close(cx)
    }
}

// Missing registration before publish_session_info loses the real lifecycle
// authority when its caller deadline returns, admitting a new actor operation.
#[tokio::test]
async fn setup_info_deadline_keeps_authority_until_explicit_close() {
    setup_gate(false, "deadline").await;
}

#[tokio::test]
async fn setup_replay_deadline_keeps_authority_until_explicit_close() {
    setup_gate(true, "deadline").await;
}

#[tokio::test]
async fn setup_replay_written_precedes_response_and_next_actor_operation() {
    setup_gate(true, "written").await;
}

#[tokio::test]
async fn setup_info_physical_failure_stops_actor_without_success_receipt() {
    setup_gate(false, "failed").await;
}

async fn setup_gate(replay: bool, outcome: &str) {
    for version in [1, 2] {
        let home = tempfile::tempdir().unwrap();
        let storage = acp::SessionStorageLayout {
            root: home.path().into(),
        };
        let factory = acp::ShellSessionFactory::new(storage.clone()).with_sampler_factory(|| {
            let mut response =
                protocol::ConversationResponse::assistant("historical-answer", vec![]);
            response.stop_reason = Some(protocol::StopReason::Stop);
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Events(vec![
                sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response,
                },
            ])])
            .0
        });
        let gateway = acp::Gateway::new(
            Arc::new(factory),
            acp::AcpServerOptions {
                storage,
                limits: acp::ServerLimits::default(),
                workspace: acp::WorkspaceProfile {
                    namespace: "early-setup".into(),
                    writable_roots: vec![],
                },
                shutdown: tokio_util::sync::CancellationToken::new(),
            },
        );
        let gate = Arc::new(InfoGate {
            blocked: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            replay,
            entered: tokio::sync::Notify::new(),
            waker: futures::task::AtomicWaker::new(),
        });
        let (client, agent) = tokio::io::duplex(256 * 1024);
        let (read, write) = tokio::io::split(agent);
        let serving = gateway.clone();
        let output = InfoWriter {
            writer: write.compat_write(),
            gate: gate.clone(),
        };
        let driver =
            tokio::spawn(async move { serving.serve_streams(read.compat(), output).await });
        let (read, write) = tokio::io::split(client);
        let mut peer = common::peer::Peer::spawn(read, write);
        let initialize = if version == 1 {
            json!({"protocolVersion":1,"clientCapabilities":{}})
        } else {
            json!({"protocolVersion":2,"info":{"name":"early-setup","version":"1"},"capabilities":{}})
        };
        assert!(peer.call("initialize", initialize).await["result"].is_object());
        let opened = peer
            .call("session/new", json!({"cwd":home.path(),"mcpServers":[]}))
            .await;
        let id = opened["result"]["sessionId"].as_str().unwrap().to_owned();
        if replay {
            let prompt = peer
                .call(
                    "session/prompt",
                    json!({"sessionId":id,"prompt":[{"type":"text","text":"historical-input"}]}),
                )
                .await;
            assert!(prompt["result"].is_object(), "{prompt}");
            let source = gateway.lifecycle().session(&id).unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while source.is_busy() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        assert!(peer.call("session/close", json!({"sessionId":id})).await["result"].is_object());
        let trace_start = peer.trace().frames.len();
        gate.blocked.store(true, Ordering::SeqCst);
        let method = if replay && version == 1 {
            "session/load"
        } else {
            "session/resume"
        };
        let mut params = json!({"sessionId":id,"cwd":home.path(),"mcpServers":[]});
        if replay && version == 2 {
            params["replayFrom"] = json!({"type":"start"});
        }
        peer.begin_call_id("early-setup", method, params).await;
        tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
            .await
            .unwrap();
        assert!(
            gateway.response_ticket("early-setup").is_none(),
            "gate must precede final response publication"
        );
        if outcome == "deadline" {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(11)).await;
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            tokio::time::resume();
        }
        let cell = gateway.lifecycle().session(&id).unwrap();
        peer.begin_call_id(
            "early-mutation",
            "session/prompt",
            json!({"sessionId":id,"prompt":[{"type":"text","text":"/help"}]}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(3), async {
            while gateway.response_ticket("early-mutation").is_none() && !cell.is_busy() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            !cell.is_busy(),
            "v{version}: setup-info timeout released authority and admitted an actor operation"
        );
        gate.failed.store(outcome == "failed", Ordering::SeqCst);
        gate.blocked.store(false, Ordering::SeqCst);
        gate.waker.wake();
        if outcome == "failed" {
            let ended =
                tokio::time::timeout(Duration::from_secs(3), gateway.control().wait_termination())
                    .await
                    .unwrap();
            assert_eq!(ended, agent_client_protocol::TransportTermination::Failed);
            assert!(
                gateway.response_ticket("early-setup").is_none(),
                "failed setup must never acquire a successful response receipt"
            );
            tokio::time::timeout(Duration::from_secs(3), async {
                while cell.handle().config_snapshot().await.is_ok() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("real termination must stop the actor before releasing setup");
            gateway.lifecycle().close(&id).await.unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(3), driver)
                .await
                .unwrap()
                .unwrap()
                .is_err());
            continue;
        }
        let result = peer.wait_id("early-setup", Duration::from_secs(3)).await;
        if outcome == "deadline" {
            assert!(result["error"].is_object(), "{result}");
        } else {
            assert!(result["result"].is_object(), "{result}");
            let frames = &peer.trace().frames[trace_start..];
            let history = frames
                .iter()
                .position(|frame| {
                    frame["params"]["update"]
                        .to_string()
                        .contains("historical-input")
                })
                .expect("replayed historical user input");
            let response = frames
                .iter()
                .position(|frame| frame["id"] == "early-setup")
                .unwrap();
            assert!(
                history < response,
                "load history must physically precede its response"
            );
        }
        let denied = peer.wait_id("early-mutation", Duration::from_secs(3)).await;
        assert!(denied["error"].is_object(), "{denied}");
        if outcome == "written" {
            let next = peer
                .call(
                    "session/prompt",
                    json!({"sessionId":id,"prompt":[{"type":"text","text":"/help"}]}),
                )
                .await;
            assert!(
                next["result"].is_object(),
                "Written must release setup authority for actual next work: {next}"
            );
        }
        gateway
            .lifecycle()
            .close(&id)
            .await
            .expect("explicit close must reuse the retained setup authority after early failure");
        assert!(gateway.lifecycle().session(&id).is_none());
        peer.shutdown().await;
        tokio::time::timeout(Duration::from_secs(3), driver)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
