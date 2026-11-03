//! Controlled factory errors cross the real ACP SDK response and logging path.
//! This is an error-boundary probe, not a real MCP server failure or IDE test.

use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{AcpResult, ProtocolError, ProtocolFlavor, ServerLimits, SessionFactory};
use serde_json::json;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

mod common;
use common::runtime::AcpTestRig;

const CANARY: &str = "SYNTHETIC_ACP_MCP_ENV_PRIVATE_3164";

struct Capture {
    next: AtomicU64,
    events: Arc<Mutex<Vec<String>>>,
}
impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn max_level_hint(&self) -> Option<tracing::metadata::LevelFilter> {
        Some(tracing::metadata::LevelFilter::TRACE)
    }
    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let mut fields = Fields(String::new());
        attrs.record(&mut fields);
        self.events
            .lock()
            .unwrap()
            .push(format!("SPAN {}{}", attrs.metadata().target(), fields.0));
        Id::from_u64(self.next.fetch_add(1, Ordering::Relaxed))
    }
    fn record(&self, _: &Id, values: &Record<'_>) {
        let mut fields = Fields(String::new());
        values.record(&mut fields);
        self.events
            .lock()
            .unwrap()
            .push(format!("SPAN_RECORD{}", fields.0));
    }
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.events.lock().unwrap().push(format!(
            "{} {}{}",
            event.metadata().level(),
            event.metadata().target(),
            fields.0
        ));
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}
struct Fields(String);
impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailurePoint {
    Prepare,
    Create,
}

struct EchoingFailure {
    point: FailurePoint,
    observed: Arc<AtomicUsize>,
}
impl EchoingFailure {
    fn failure(&self, start: &acp::SessionStart) -> ProtocolError {
        let value = start
            .mcp_servers
            .get("probe")
            .and_then(|server| server.env.get("PRIVATE_TEST_SECRET"))
            .expect("real typed session setup supplied the MCP env value");
        assert!(
            value == CANARY,
            "factory must receive the actual configured canary"
        );
        self.observed.fetch_add(1, Ordering::SeqCst);
        ProtocolError::internal(format!("controlled backend failure: {value}"))
            .with_data(json!({"detail": format!("controlled error data: {value}")}))
    }
}
#[async_trait::async_trait]
impl SessionFactory for EchoingFailure {
    async fn prepare(&self, start: &acp::SessionStart, _: &acp::SessionBindings) -> AcpResult<()> {
        if self.point == FailurePoint::Prepare {
            return Err(self.failure(start));
        }
        Ok(())
    }
    async fn create(
        &self,
        start: acp::SessionStart,
        _: acp::SessionBindings,
    ) -> AcpResult<acp::RuntimeSession> {
        assert_eq!(
            self.point,
            FailurePoint::Create,
            "prepare failure must not enter create"
        );
        Err(self.failure(&start))
    }
    async fn catalog(&self, _: &acp::FactoryContext) -> AcpResult<Vec<shell::RouteSnapshot>> {
        Ok(Vec::new())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn controlled_setup_error_cannot_disclose_mcp_env_in_wire_or_tracing() {
    let events = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::set_global_default(Capture {
        next: AtomicU64::new(1),
        events: Arc::clone(&events),
    })
    .expect("isolated test-process subscriber");
    tracing::trace!(target: "acp_sdk_privacy_test", marker = "TRACE_PUBLIC_POSITIVE_CONTROL");
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|event| event.contains("TRACE_PUBLIC_POSITIVE_CONTROL")));
    let observed = Arc::new(AtomicUsize::new(0));
    let mut reports = Vec::new();
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        for point in [FailurePoint::Prepare, FailurePoint::Create] {
            let before = events.lock().unwrap().len();
            let home = tempfile::tempdir().expect("isolated home");
            let factory = Arc::new(EchoingFailure {
                point,
                observed: Arc::clone(&observed),
            });
            let mut rig =
                AcpTestRig::start_with_factory(flavor, ServerLimits::default(), factory, home)
                    .await;
            let init = rig.initialize().await;
            assert_eq!(init["result"]["protocolVersion"], flavor.version());
            let response = rig.call("session/new", json!({
                "cwd": rig.cwd(),
                "mcpServers": [{
                    "type": "stdio", "name": "probe", "command": rig.cwd().join("unused-mcp-binary"), "args": [],
                    "env": [{"name": "PRIVATE_TEST_SECRET", "value": CANARY}]
                }]
            })).await;
            assert_eq!(
                response["error"]["code"], -32603,
                "the internal error category must survive"
            );
            assert_eq!(
                rig.session_count(),
                0,
                "a failed setup must not publish a session"
            );
            assert!(
                rig.trace().frames.iter().any(|frame| frame == &response),
                "the response must be a real received frame, not a synthetic EOF error"
            );
            rig.close_client().await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while !rig.trace().closed {
                    rig.collect().await;
                }
            })
            .await
            .expect("real connection EOF");
            let wire_leaked = serde_json::to_string(&rig.trace().frames)
                .unwrap()
                .contains(CANARY);
            let captured = events.lock().unwrap();
            let trace_leaked = captured[before..]
                .iter()
                .any(|event| event.contains(CANARY));
            let error_logged = captured[before..]
                .iter()
                .any(|event| event.contains("Sending error response"));
            reports.push((
                flavor.version(),
                point,
                wire_leaked,
                trace_leaked,
                error_logged,
            ));
        }
    }
    assert_eq!(
        observed.load(Ordering::SeqCst),
        4,
        "both factory failure points must receive each version's actual MCP env"
    );
    assert!(
        reports.iter().all(|(_, _, _, _, logged)| *logged),
        "SDK error-response diagnostic path must run for each case"
    );
    println!("acp_sdk_privacy_observation cases={reports:?}");
    assert!(
        reports
            .into_iter()
            .all(|(_, _, wire, trace, _)| !wire && !trace),
        "controlled MCP env secret reached an ACP error response or tracing subscriber"
    );
}
