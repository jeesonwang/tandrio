//! Private live case producer. No synthetic frame is accepted as a received
//! response, and no quiet timeout is used as a completion/zero-response proof.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use acp::ProtocolFlavor;
use serde_json::{json, Value};

use crate::common::runtime::AcpTestRig;
use crate::method_executor::{
    await_response_written, Dimension, Direction, ExecutionCoverage, LifecycleEffect,
    LifecycleSnapshot, MethodKey, NotApplicable, Observed, RequestCase, ResponseExpectation, RpcId,
    RpcLedger,
};

struct Live {
    rig: AcpTestRig,
    ledger: RpcLedger,
    received: usize,
    sequence: i64,
    version: u32,
    histories: PathBuf,
    known: Vec<String>,
}

impl Live {
    async fn start(flavor: ProtocolFlavor) -> Self {
        let rig = AcpTestRig::start(flavor).await;
        let histories = rig.cwd().parent().unwrap().join(".nanobuild/sessions");
        Self {
            rig,
            ledger: RpcLedger::default(),
            received: 0,
            sequence: 0,
            version: if flavor == ProtocolFlavor::V1 { 1 } else { 2 },
            histories,
            known: Vec::new(),
        }
    }

    fn ingest(&mut self) {
        for frame in &self.rig.trace().frames[self.received..] {
            self.ledger.observe(Direction::AgentToClient, frame.clone());
        }
        self.received = self.rig.trace().frames.len();
    }

    fn snapshot(&self) -> LifecycleSnapshot {
        LifecycleSnapshot::capture(&self.rig.gateway(), &self.histories, &self.known)
            .expect("read actual lifecycle and history state")
    }

    fn key(&self, method: &str) -> MethodKey {
        MethodKey::new(self.version, "agent", method, "request")
    }

    async fn receive_exchange(
        &mut self,
        method: &str,
        params: Value,
        forced: Option<RpcId>,
    ) -> (RpcId, Value) {
        self.sequence += 1;
        let id = forced.unwrap_or_else(|| {
            if self.sequence % 2 == 0 {
                RpcId::Number(-self.sequence)
            } else {
                RpcId::String(format!("v{}-case-{}", self.version, self.sequence))
            }
        });
        let frame = json!({
            "jsonrpc":"2.0", "id":id.value(), "method":method, "params":params
        });
        // The captured outbound Value is exactly the value written to duplex IO.
        self.rig.send_value(frame.clone()).await;
        self.ledger.observe(Direction::ClientToAgent, frame);

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if actual_response(&self.rig.trace().frames, &id).is_some() {
                    break;
                }
                assert!(!self.rig.trace().closed, "EOF before {method} {id:?}");
                self.rig.collect().await;
                self.ingest();
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "typed response timeout method={method} id={id:?} trace={:?}",
                self.rig.trace().frames,
            )
        });
        let response =
            actual_response(&self.rig.trace().frames, &id).expect("response with exact typed ID");
        (id, response)
    }

    async fn exchange(
        &mut self,
        method: &str,
        params: Value,
        forced: Option<RpcId>,
    ) -> (RpcId, Value) {
        let (id, response) = self.receive_exchange(method, params, forced).await;
        await_response_written(&self.rig.gateway(), &id).await.unwrap_or_else(|error| {
            let control = self.rig.gateway().control();
            let typed = serde_json::from_value::<agent_client_protocol_schema::v1::RequestId>(id.value()).unwrap();
            let key = agent_client_protocol::response_admit_key(&typed);
            panic!("normal Written missing: method={method} id={id:?} key={key} response={response} ticket={:?} state={:?} termination={:?} error={error:?}",
                control.admitted_response(&key), control.snapshot(), control.termination());
        });
        (id, response)
    }

    async fn record(
        &mut self,
        coverage: &mut ExecutionCoverage,
        method: &str,
        params: Value,
        dimension: Dimension,
        expectation: ResponseExpectation,
        effect: LifecycleEffect,
    ) -> Value {
        let before = self.snapshot();
        let (id, response) = self.exchange(method, params, None).await;
        let after = self.snapshot();
        self.record_completed(
            coverage,
            RequestCase {
                case_id: self.case_id(method),
                method: self.key(method),
                dimension,
                id,
                expectation,
                before,
                after,
                effect,
            },
        )
        .await;
        response
    }

    fn case_id(&self, method: &str) -> String {
        format!("v{}-{method}-{}", self.version, self.sequence)
    }

    async fn record_completed(&self, coverage: &mut ExecutionCoverage, case: RequestCase) {
        let key = case.method.clone();
        let observed = Observed::request_written(&self.rig.gateway(), &self.ledger, case)
            .await
            .expect("actual request/response, operation effects, and physical Written");
        let request_receipt = NotApplicable::request_zero_response(&observed).unwrap();
        coverage.register(key.clone());
        coverage.record(observed).unwrap();
        if !coverage.has_dimension(&key, Dimension::ZeroResponse) {
            coverage.record_not_applicable(request_receipt).unwrap();
        }
    }

    async fn finish(mut self) {
        self.rig.close_client().await;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                self.rig.collect().await;
                self.ingest();
                if self.rig.trace().closed {
                    break;
                }
            }
        })
        .await
        .expect("real transport EOF after closing all sessions");
        self.ledger
            .validate()
            .expect("complete real bidirectional capture");
        assert_eq!(self.rig.session_count(), 0);
    }
}

fn actual_response(frames: &[Value], id: &RpcId) -> Option<Value> {
    frames.iter().find_map(|frame| {
        if let Some(entries) = frame.as_array() {
            return actual_response(entries, id);
        }
        (frame.get("id") == Some(&id.value())
            && (frame.get("result").is_some() || frame.get("error").is_some()))
        .then(|| frame.clone())
    })
}

fn init_params(version: u32) -> Value {
    if version == 1 {
        json!({
            "protocolVersion":1,
            "clientInfo":{"name":"method-executor","version":"1"},
            "clientCapabilities":{}
        })
    } else {
        json!({
            "protocolVersion":2,
            "info":{"name":"method-executor","version":"1"},
            "capabilities":{}
        })
    }
}

fn open_params(live: &Live, id: Option<&str>) -> Value {
    let mut params = json!({"cwd":live.rig.cwd(),"mcpServers":[]});
    if let Some(id) = id {
        params["sessionId"] = json!(id);
    }
    params
}

async fn startup_case(flavor: ProtocolFlavor, method: &str, code: i32, bad_init: bool) {
    let mut live = Live::start(flavor).await;
    let before = live.snapshot();
    let params = if bad_init {
        json!({"protocolVersion":"invalid"})
    } else {
        open_params(&live, Some("00000000-0000-4000-8000-000000000001"))
    };
    let (id, response) = live.receive_exchange(method, params, None).await;
    assert_eq!(response["error"]["code"], code, "{response}");
    assert_eq!(response.get("id"), Some(&id.value()));
    assert_eq!(
        before,
        live.snapshot(),
        "startup must not create session/history state"
    );
    live.rig.close_client().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !live.rig.trace().closed {
            live.rig.collect().await;
            live.ingest();
        }
    })
    .await
    .expect("startup rejection's real EOF");
    let control = live.rig.gateway().control();
    let termination = tokio::time::timeout(Duration::from_secs(3), control.wait_termination())
        .await
        .expect("startup physical termination");
    assert_eq!(
        termination,
        agent_client_protocol::TransportTermination::Closed
    );
    live.ledger.validate().unwrap();
    let typed =
        serde_json::from_value::<agent_client_protocol_schema::v1::RequestId>(id.value()).unwrap();
    let key = agent_client_protocol::response_admit_key(&typed);
    println!(
        "UNREGISTERED_LIFECYCLE_STARTUP_EVIDENCE={}",
        json!({
            "version":flavor.version(),"method":method,"id":id.value(),"response":response,
            "connection":format!("{:?}",live.rig.gateway().connection_id()),
            "response_admit_key":key,"response_ticket":control.admitted_response(&key).map(|ticket|format!("{ticket:?}")),
            "client_eof":live.rig.trace().closed,"physical_termination":format!("{termination:?}"),
            "matrix_registration":"OPEN","proof_kind":"startup-raw-frame-physical-close",
        })
    );
}

fn lifecycle_methods(flavor: ProtocolFlavor) -> Vec<&'static str> {
    let mut methods = vec![
        "session/new",
        "session/list",
        "session/close",
        "session/resume",
        "session/fork",
        "session/delete",
    ];
    if flavor == ProtocolFlavor::V1 {
        methods.push("session/load");
    }
    methods
}

pub async fn startup_evidence(flavor: ProtocolFlavor) {
    for method in lifecycle_methods(flavor) {
        startup_case(flavor, method, -32600, false).await;
    }
    startup_case(flavor, "initialize", -32602, true).await;
}

pub async fn run(flavor: ProtocolFlavor, coverage: &mut ExecutionCoverage) {
    let methods = lifecycle_methods(flavor);
    let mut live = Live::start(flavor).await;
    let initialized = live
        .record(
            coverage,
            "initialize",
            init_params(live.version),
            Dimension::Success,
            ResponseExpectation::Success,
            LifecycleEffect::Unchanged,
        )
        .await;
    assert_eq!(initialized["result"]["protocolVersion"], live.version);
    if flavor == ProtocolFlavor::V1 {
        serde_json::from_value::<agent_client_protocol_schema::v1::InitializeResponse>(
            initialized["result"].clone(),
        )
        .unwrap();
    } else {
        serde_json::from_value::<agent_client_protocol_schema::v2::InitializeResponse>(
            initialized["result"].clone(),
        )
        .unwrap();
    }
    live.record(
        coverage,
        "initialize",
        init_params(live.version),
        Dimension::IllegalState,
        ResponseExpectation::Error(-32600),
        LifecycleEffect::Unchanged,
    )
    .await;

    for method in &methods {
        let params = match *method {
            "session/new" | "session/list" => json!({"cwd":42,"mcpServers":[]}),
            _ => json!({"sessionId":42,"cwd":live.rig.cwd(),"mcpServers":[]}),
        };
        live.record(
            coverage,
            method,
            params,
            Dimension::InvalidParams,
            ResponseExpectation::Error(-32602),
            LifecycleEffect::Unchanged,
        )
        .await;
    }
    for method in [
        "session/close",
        "session/resume",
        "session/fork",
        "session/delete",
    ]
    .into_iter()
    .chain((flavor == ProtocolFlavor::V1).then_some("session/load"))
    {
        live.record(
            coverage,
            method,
            open_params(&live, Some("00000000-0000-4000-8000-000000000001")),
            Dimension::UnknownResource,
            ResponseExpectation::Error(-32002),
            LifecycleEffect::Unchanged,
        )
        .await;
    }

    let before = live.snapshot();
    let (wire_id, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    let parent = created["result"]["sessionId"]
        .as_str()
        .expect("created ID")
        .to_owned();
    live.known.push(parent.clone());
    assert!(created["result"]["configOptions"].is_array(), "{created}");
    live.record_completed(
        coverage,
        RequestCase {
            case_id: live.case_id("session/new"),
            method: live.key("session/new"),
            dimension: Dimension::Success,
            id: wire_id,
            expectation: ResponseExpectation::Success,
            before,
            after: live.snapshot(),
            effect: LifecycleEffect::Created {
                session_id: parent.clone(),
            },
        },
    )
    .await;
    list(&mut live, coverage, &[&parent]).await;
    close(&mut live, coverage, &parent).await;
    reopen(&mut live, coverage, "session/resume", &parent).await;
    if flavor == ProtocolFlavor::V1 {
        close(&mut live, coverage, &parent).await;
        reopen(&mut live, coverage, "session/load", &parent).await;
    }

    let before = live.snapshot();
    let (wire_id, forked) = live
        .exchange("session/fork", open_params(&live, Some(&parent)), None)
        .await;
    let child = forked["result"]["sessionId"]
        .as_str()
        .expect("fork ID")
        .to_owned();
    assert_ne!(child, parent);
    live.known.push(child.clone());
    assert!(forked["result"]["configOptions"].is_array(), "{forked}");
    live.record_completed(
        coverage,
        RequestCase {
            case_id: live.case_id("session/fork"),
            method: live.key("session/fork"),
            dimension: Dimension::Success,
            id: wire_id,
            expectation: ResponseExpectation::Success,
            before,
            after: live.snapshot(),
            effect: LifecycleEffect::Created {
                session_id: child.clone(),
            },
        },
    )
    .await;
    list(&mut live, coverage, &[&parent, &child]).await;
    delete(&mut live, coverage, &parent).await;
    list(&mut live, coverage, &[&child]).await;
    close(&mut live, coverage, &child).await;
    reopen(&mut live, coverage, "session/resume", &child).await;
    delete(&mut live, coverage, &child).await;
    list(&mut live, coverage, &[]).await;
    live.finish().await;
}

async fn list(live: &mut Live, coverage: &mut ExecutionCoverage, expected: &[&str]) {
    let response = live
        .record(
            coverage,
            "session/list",
            json!({"cwd":live.rig.cwd()}),
            Dimension::Success,
            ResponseExpectation::Success,
            LifecycleEffect::Unchanged,
        )
        .await;
    let actual = response["result"]["sessions"]
        .as_array()
        .expect("sessions")
        .iter()
        .map(|row| row["sessionId"].as_str().unwrap().to_owned())
        .collect::<BTreeSet<_>>();
    assert_eq!(actual, expected.iter().map(|id| (*id).to_owned()).collect());
}

async fn close(live: &mut Live, coverage: &mut ExecutionCoverage, id: &str) {
    live.record(
        coverage,
        "session/close",
        json!({"sessionId":id}),
        Dimension::Success,
        ResponseExpectation::Success,
        LifecycleEffect::Closed {
            session_id: id.to_owned(),
        },
    )
    .await;
}

async fn reopen(live: &mut Live, coverage: &mut ExecutionCoverage, method: &str, id: &str) {
    let response = live
        .record(
            coverage,
            method,
            open_params(live, Some(id)),
            Dimension::Success,
            ResponseExpectation::Success,
            LifecycleEffect::Resumed {
                session_id: id.to_owned(),
            },
        )
        .await;
    assert!(response["result"]["configOptions"].is_array(), "{response}");
}

async fn delete(live: &mut Live, coverage: &mut ExecutionCoverage, id: &str) {
    live.record(
        coverage,
        "session/delete",
        json!({"sessionId":id}),
        Dimension::Success,
        ResponseExpectation::Success,
        LifecycleEffect::Deleted {
            session_id: id.to_owned(),
        },
    )
    .await;
}

pub async fn isolated_null_initialize() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut live = Live::start(flavor).await;
        let before = live.snapshot();
        let (id, response) = live
            .exchange("initialize", init_params(live.version), Some(RpcId::Null))
            .await;
        assert_eq!(response["result"]["protocolVersion"], live.version);
        let observed = Observed::request_written(
            &live.rig.gateway(),
            &live.ledger,
            RequestCase {
                case_id: format!("isolated-null-v{}", live.version),
                method: live.key("initialize"),
                dimension: Dimension::Success,
                id,
                expectation: ResponseExpectation::Success,
                before,
                after: live.snapshot(),
                effect: LifecycleEffect::Unchanged,
            },
        )
        .await
        .expect("null response must have its own typed physical Written");
        assert_eq!(observed.response_id(), &RpcId::Null);
        live.finish().await;
    }
}
