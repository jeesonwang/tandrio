//! Private live case producer. No synthetic frame is accepted as a received
//! response, and no quiet timeout is used as a completion/zero-response proof.

use std::collections::BTreeSet;
use std::time::Duration;

use acp::ProtocolFlavor;
use serde_json::{json, Value};

use crate::common::runtime::AcpTestRig;
use crate::method_executor::{
    await_response_written, ConfigInvalidCase, ConfigMethod, ConfigModeCase, ConfigModeSnapshot,
    ConfigModelCase, ConfigUnknownCase, Dimension, Direction, EvidenceError, ExecutionCoverage,
    LegacyRejectCase, LegacyRejectKind, LifecycleEffect, LifecycleSnapshot, MethodKey,
    NotApplicable, Observed, RequestCase, ResponseExpectation, RpcId, RpcLedger, StartupCase,
    StartupSnapshot,
};

struct Live {
    rig: AcpTestRig,
    ledger: RpcLedger,
    received: usize,
    sequence: i64,
    version: u32,
    known: Vec<String>,
}

impl Live {
    async fn start(flavor: ProtocolFlavor) -> Self {
        let mut rig = AcpTestRig::start(flavor).await;
        rig.capture_sent_frames();
        Self {
            rig,
            ledger: RpcLedger::default(),
            received: 0,
            sequence: 0,
            version: if flavor == ProtocolFlavor::V1 { 1 } else { 2 },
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
        LifecycleSnapshot::capture(&self.rig, &self.known)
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
                self.rig.receive_frames().await;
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
        let observed = Observed::request_written(&self.rig, &self.ledger, case)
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

async fn startup_case(
    flavor: ProtocolFlavor,
    method: &str,
    code: i32,
    bad_init: bool,
    coverage: Option<&mut ExecutionCoverage>,
) {
    let mut live = Live::start(flavor).await;
    let before = live.snapshot();
    let before_proof = coverage
        .as_ref()
        .map(|_| StartupSnapshot::capture(&live.rig).unwrap());
    let params = if bad_init {
        json!({"protocolVersion":"invalid"})
    } else if method == "session/set_config_option" {
        json!({
            "sessionId":"00000000-0000-4000-8000-000000000001",
            "configId":"mode", "type":"id", "value":"default"
        })
    } else if method == "session/set_mode" {
        json!({
            "sessionId":"00000000-0000-4000-8000-000000000001", "modeId":"default"
        })
    } else {
        open_params(&live, Some("00000000-0000-4000-8000-000000000001"))
    };
    let (id, response) = live.receive_exchange(method, params, None).await;
    assert_eq!(response["error"]["code"], code, "{response}");
    assert_eq!(response.get("id"), Some(&id.value()));
    let after = live.snapshot();
    let after_proof = coverage
        .as_ref()
        .map(|_| StartupSnapshot::capture(&live.rig).unwrap());
    assert!(
        before.same_state(&after),
        "startup must not create session/history state: {before:?} -> {after:?}"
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
    if let Some(_coverage) = coverage {
        let key = live.key(method);
        let observed = Observed::startup_response(
            &live.rig,
            &live.ledger,
            StartupCase {
                case_id: live.case_id(method),
                method: key.clone(),
                dimension: if bad_init {
                    Dimension::InvalidParams
                } else {
                    Dimension::IllegalState
                },
                id: id.clone(),
                expectation: ResponseExpectation::Error(code),
                before: before_proof.expect("startup state before input"),
                after: after_proof.expect("startup state after response"),
            },
        )
        .await
        .expect("real startup response and transport EOF must be registerable");
        assert!(matches!(
            NotApplicable::request_zero_response(&observed),
            Err(EvidenceError::UnnegotiatedProtocol)
        ));
    }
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
            "matrix_registration":"OPEN",
            "proof_kind":"startup-raw-frame-physical-close",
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
        startup_case(flavor, method, -32600, false, None).await;
    }
    startup_case(flavor, "initialize", -32602, true, None).await;
}

pub async fn register_startup_evidence(flavor: ProtocolFlavor, coverage: &mut ExecutionCoverage) {
    for method in lifecycle_methods(flavor) {
        startup_case(flavor, method, -32600, false, Some(&mut *coverage)).await;
    }
    startup_case(flavor, "initialize", -32602, true, Some(coverage)).await;
}

pub async fn register_config_startup_evidence(
    flavor: ProtocolFlavor,
    coverage: &mut ExecutionCoverage,
) {
    startup_case(
        flavor,
        "session/set_config_option",
        -32600,
        false,
        Some(&mut *coverage),
    )
    .await;
    if flavor == ProtocolFlavor::V1 {
        startup_case(flavor, "session/set_mode", -32600, false, Some(coverage)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_observer_rejects_missing_eof_and_fabricated_frames() {
    let mut live = Live::start(ProtocolFlavor::V1).await;
    let before = StartupSnapshot::capture(&live.rig).unwrap();
    let params = open_params(&live, Some("00000000-0000-4000-8000-000000000001"));
    let id = RpcId::String("startup-provenance".into());
    let frame = json!({"jsonrpc":"2.0", "id":id.value(), "method":"session/new", "params":params});
    live.rig.send_value(frame.clone()).await;
    live.ledger.observe(Direction::ClientToAgent, frame);
    let response = live.rig.wait_id("startup-provenance").await;
    live.ingest();
    assert_eq!(response["error"]["code"], -32600);
    let after = StartupSnapshot::capture(&live.rig).unwrap();
    let case = || StartupCase {
        case_id: "startup-provenance".into(),
        method: MethodKey::new(1, "agent", "session/new", "request"),
        dimension: Dimension::IllegalState,
        id: id.clone(),
        expectation: ResponseExpectation::Error(-32600),
        before: before.clone(),
        after: after.clone(),
    };
    let mut wrong_sequence = case();
    wrong_sequence.before = after.clone();
    assert!(matches!(
        Observed::startup_response(&live.rig, &live.ledger, wrong_sequence).await,
        Err(EvidenceError::StartupSequenceNotProven)
    ));
    let premature = Observed::startup_response(&live.rig, &live.ledger, case()).await;
    assert!(
        matches!(premature, Err(EvidenceError::StartupPeerEofNotProven)),
        "expected missing EOF, got {premature:?}"
    );
    let mut wrong_version = case();
    wrong_version.method.version = 2;
    assert!(matches!(
        Observed::startup_response(&live.rig, &live.ledger, wrong_version).await,
        Err(EvidenceError::WrongProtocolFlavor)
    ));

    let sent: Value = serde_json::from_slice(live.rig.sole_sent_frame().unwrap()).unwrap();
    live.rig.close_client().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !live.rig.trace().closed {
            live.rig.collect().await;
            live.ingest();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(3),
            live.rig.gateway().control().wait_termination(),
        )
        .await
        .unwrap(),
        agent_client_protocol::TransportTermination::Closed
    );

    let mut forged_response = response.clone();
    forged_response["error"]["message"] = json!("fabricated response");
    let mut forged_ledger = RpcLedger::default();
    forged_ledger.observe(Direction::ClientToAgent, sent.clone());
    forged_ledger.observe(Direction::AgentToClient, forged_response);
    assert!(matches!(
        Observed::startup_response(&live.rig, &forged_ledger, case()).await,
        Err(EvidenceError::StartupPeerResponseNotProven)
    ));

    let mut extra_ledger = RpcLedger::default();
    extra_ledger.observe(Direction::ClientToAgent, sent.clone());
    extra_ledger.observe(Direction::AgentToClient, response.clone());
    extra_ledger.observe(
        Direction::AgentToClient,
        json!({"jsonrpc":"2.0","method":"invented/notification","params":{}}),
    );
    assert!(matches!(
        Observed::startup_response(&live.rig, &extra_ledger, case()).await,
        Err(EvidenceError::StartupPeerResponseNotProven)
    ));

    let mut extra_ledger = RpcLedger::default();
    extra_ledger.observe(Direction::ClientToAgent, sent.clone());
    extra_ledger.observe(
        Direction::ClientToAgent,
        json!({"jsonrpc":"2.0","method":"invented/notification","params":{}}),
    );
    extra_ledger.observe(Direction::AgentToClient, response.clone());
    assert!(matches!(
        Observed::startup_response(&live.rig, &extra_ledger, case()).await,
        Err(EvidenceError::StartupInputNotProven)
    ));

    let mut forged_request = sent;
    forged_request["params"]["cwd"] = json!("/fabricated-workspace");
    let mut forged_ledger = RpcLedger::default();
    forged_ledger.observe(Direction::ClientToAgent, forged_request);
    forged_ledger.observe(Direction::AgentToClient, response);
    assert!(matches!(
        Observed::startup_response(&live.rig, &forged_ledger, case()).await,
        Err(EvidenceError::StartupInputNotProven)
    ));

    let late_dir = live.rig.startup_history_root().unwrap().join("late-effect");
    std::fs::create_dir_all(&late_dir).unwrap();
    let late_history = late_dir.join("late.jsonl");
    std::fs::write(&late_history, b"{}\n").unwrap();
    assert!(matches!(
        Observed::startup_response(&live.rig, &live.ledger, case()).await,
        Err(EvidenceError::WrongEffect { .. })
    ));
    std::fs::remove_file(late_history).unwrap();
    std::fs::remove_dir(late_dir).unwrap();
    let shared = Observed::startup_response(&live.rig, &live.ledger, case())
        .await
        .expect("matching real frame, EOF, and Closed termination");
    assert!(
        NotApplicable::request_zero_response(&shared).is_err(),
        "an unnegotiated shared gateway response cannot certify a version-specific row"
    );
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    coverage.register(live.key("session/new"));
    assert!(coverage.record(shared).is_err());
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
    let contract = match flavor {
        ProtocolFlavor::V1 => crate::method_executor::LockedNaContract::V1InitializeNoSession,
        ProtocolFlavor::V2 => crate::method_executor::LockedNaContract::V2InitializeNoSession,
    };
    coverage
        .record_not_applicable(
            NotApplicable::from_locked_contract(
                live.key("initialize"),
                Dimension::UnknownResource,
                Some(contract),
            )
            .expect("locked initialize schema has no session target"),
        )
        .unwrap();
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
    let missing = "00000000-0000-4000-8000-000000000001";
    live.known.push(missing.to_owned());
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
            open_params(&live, Some(missing)),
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

#[tokio::test]
async fn coverage_rejects_cross_protocol_runtime_evidence() {
    let mut live = Live::start(ProtocolFlavor::V1).await;
    let before = live.snapshot();
    let (id, response) = live.exchange("initialize", init_params(1), None).await;
    assert_eq!(response["result"]["protocolVersion"], 1);
    let after = live.snapshot();
    let case = |version| RequestCase {
        case_id: "negotiated-v1-cannot-register-v2".into(),
        method: MethodKey::new(version, "agent", "initialize", "request"),
        dimension: Dimension::Success,
        id: id.clone(),
        expectation: ResponseExpectation::Success,
        before: before.clone(),
        after: after.clone(),
        effect: LifecycleEffect::Unchanged,
    };
    // The same untouched captured exchange is accepted with its actual version:
    // this includes negotiated wire, live snapshots and the real Written ticket.
    let actual = Observed::request_written(&live.rig, &live.ledger, case(1))
        .await
        .expect("actual negotiated v1 exchange and Written receipt");
    let v1 = live.key("initialize");
    let v2 = MethodKey::new(2, "agent", "initialize", "request");
    let mut v2_only = ExecutionCoverage::from_manifest(&json!({"methods":[{
        "version":2,"side":"agent","method":"initialize","message":"request"
    }]}));
    v2_only.register(v2.clone());
    assert_eq!(
        v2_only.record(actual.clone()),
        Err(crate::method_executor::CoverageError::EvidenceForUnregisteredMethod(v1.clone()))
    );
    assert!(!v2_only.has_dimension(&v2, Dimension::Success));
    assert!(v2_only.observed_methods().is_empty());
    // Relabelling only the requested key must also fail before an Observed can
    // be minted. No captured frame, snapshot or existing proof is rewritten.
    assert!(matches!(
        Observed::request_written(&live.rig, &live.ledger, case(2)).await,
        Err(EvidenceError::WrongProtocolFlavor)
    ));
    let mut v1_only = ExecutionCoverage::from_manifest(&json!({"methods":[{
        "version":1,"side":"agent","method":"initialize","message":"request"
    }]}));
    v1_only.register(v1.clone());
    v1_only.record(actual).unwrap();
    assert!(v1_only.has_dimension(&v1, Dimension::Success));
    live.finish().await;
}

pub async fn reject_forged_request_evidence(forge_request: bool) {
    let mut live = Live::start(ProtocolFlavor::V1).await;
    let before = live.snapshot();
    let params = init_params(live.version);
    let (id, response) = live.exchange("initialize", params.clone(), None).await;
    assert_eq!(response["result"]["protocolVersion"], 1);

    let mut forged = RpcLedger::default();
    let (method, sent, received) = if forge_request {
        (
            "session/list",
            json!({
                "jsonrpc":"2.0", "id":id.value(), "method":"session/list", "params":{}
            }),
            response,
        )
    } else {
        (
            "initialize",
            json!({
                "jsonrpc":"2.0", "id":id.value(), "method":"initialize", "params":params
            }),
            json!({
                "jsonrpc":"2.0", "id":id.value(), "result":{"protocolVersion":999}
            }),
        )
    };
    forged.observe(Direction::ClientToAgent, sent);
    forged.observe(Direction::AgentToClient, received);
    let observed = Observed::request_written(
        &live.rig,
        &forged,
        RequestCase {
            case_id: "forged-live-response".into(),
            method: live.key(method),
            dimension: Dimension::Success,
            id,
            expectation: ResponseExpectation::Success,
            before,
            after: live.snapshot(),
            effect: LifecycleEffect::Unchanged,
        },
    )
    .await;
    if forge_request {
        assert!(matches!(observed, Err(EvidenceError::LiveInputNotProven)));
    } else {
        assert!(matches!(
            observed,
            Err(EvidenceError::LivePeerResponseNotProven)
        ));
    }
    live.finish().await;
}

pub async fn reject_late_before_snapshot() {
    let mut live = Live::start(ProtocolFlavor::V1).await;
    live.exchange("initialize", init_params(live.version), None)
        .await;
    let (id, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    let session = created["result"]["sessionId"].as_str().unwrap().to_owned();
    live.known.push(session.clone());
    let late = live.snapshot();
    let observed = Observed::request_written(
        &live.rig,
        &live.ledger,
        RequestCase {
            case_id: "late-before-snapshot".into(),
            method: live.key("session/new"),
            dimension: Dimension::Success,
            id,
            expectation: ResponseExpectation::Success,
            before: late.clone(),
            after: late,
            effect: LifecycleEffect::Unchanged,
        },
    )
    .await;
    assert!(matches!(
        observed,
        Err(EvidenceError::LiveSequenceNotProven)
    ));
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    live.finish().await;
}

pub async fn reject_config_effect_as_lifecycle_evidence() {
    let mut live = Live::start(ProtocolFlavor::V1).await;
    live.exchange("initialize", init_params(live.version), None)
        .await;
    let (_, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    let session = created["result"]["sessionId"].as_str().unwrap().to_owned();
    live.known.push(session.clone());
    let before = live.snapshot();
    let (id, changed) = live
        .exchange(
            "session/set_config_option",
            json!({"sessionId":session,"configId":"mode","type":"id","value":"accept-edits"}),
            None,
        )
        .await;
    assert!(changed.get("result").is_some(), "{changed}");
    let observed = Observed::request_written(
        &live.rig,
        &live.ledger,
        RequestCase {
            case_id: "config-needs-its-own-effect-proof".into(),
            method: live.key("session/set_config_option"),
            dimension: Dimension::Success,
            id,
            expectation: ResponseExpectation::Success,
            before,
            after: live.snapshot(),
            effect: LifecycleEffect::Unchanged,
        },
    )
    .await;
    assert!(matches!(
        observed,
        Err(EvidenceError::UnsupportedEffectProof)
    ));
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    live.finish().await;
}

pub async fn register_real_config_mode_change(
    flavor: ProtocolFlavor,
    coverage: &mut ExecutionCoverage,
) {
    let mut live = Live::start(flavor).await;
    live.exchange("initialize", init_params(live.version), None)
        .await;
    let (_, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    let session = created["result"]["sessionId"].as_str().unwrap().to_owned();
    let before = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let (id, changed) = live
        .exchange(
            "session/set_config_option",
            json!({"sessionId":session,"configId":"mode","type":"id","value":"accept-edits"}),
            None,
        )
        .await;
    assert!(changed.get("result").is_some(), "{changed}");
    let after = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let late = Observed::config_mode_written(
        &live.rig,
        &live.ledger,
        ConfigModeCase {
            method: ConfigMethod::ConfigOption,
            case_id: "late-config-before".into(),
            id: id.clone(),
            before: after.clone(),
            after: after.clone(),
        },
    )
    .await;
    assert!(matches!(late, Err(EvidenceError::LiveSequenceNotProven)));
    let observed = Observed::config_mode_written(
        &live.rig,
        &live.ledger,
        ConfigModeCase {
            method: ConfigMethod::ConfigOption,
            case_id: format!("v{}-config-mode", live.version),
            id,
            before,
            after,
        },
    )
    .await
    .expect("real wire, Written receipt and committed mode change");
    let zero_response = NotApplicable::request_zero_response(&observed).unwrap();
    let key = live.key("session/set_config_option");
    coverage.register(key.clone());
    coverage.record(observed).unwrap();
    if !coverage.has_dimension(&key, Dimension::ZeroResponse) {
        coverage.record_not_applicable(zero_response).unwrap();
    }

    let unchanged_before = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let (unchanged_id, unchanged) = live
        .exchange(
            "session/set_config_option",
            json!({"sessionId":session,"configId":"mode","type":"id","value":"accept-edits"}),
            None,
        )
        .await;
    assert!(unchanged.get("result").is_some(), "{unchanged}");
    let unchanged_after = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let no_transition = Observed::config_mode_written(
        &live.rig,
        &live.ledger,
        ConfigModeCase {
            method: ConfigMethod::ConfigOption,
            case_id: "mode-was-already-selected".into(),
            id: unchanged_id,
            before: unchanged_before,
            after: unchanged_after,
        },
    )
    .await;
    assert!(matches!(no_transition, Err(EvidenceError::WrongOutcome)));

    let invalid_before = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let (invalid_id, invalid) = live
        .exchange("session/set_config_option", json!([{}, {}]), None)
        .await;
    assert_eq!(invalid["error"]["code"], -32602, "{invalid}");
    let invalid_after = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let invalid_proof = Observed::config_invalid_written(
        &live.rig,
        &live.ledger,
        ConfigInvalidCase {
            method: ConfigMethod::ConfigOption,
            case_id: format!("v{}-config-invalid-shape", live.version),
            id: invalid_id,
            before: invalid_before,
            after: invalid_after,
        },
    )
    .await
    .expect("typed invalid params, written error and unchanged actual config");
    coverage.record(invalid_proof).unwrap();

    let missing = "00000000-0000-4000-8000-000000000001";
    let missing_before = ConfigModeSnapshot::capture_with_missing(&live.rig, &session, missing)
        .await
        .unwrap();
    let (missing_id, missing_response) = live
        .exchange(
            "session/set_config_option",
            json!({"sessionId":missing,"configId":"mode","type":"id","value":"default"}),
            None,
        )
        .await;
    assert_eq!(
        missing_response["error"]["code"], -32002,
        "{missing_response}"
    );
    let missing_after = ConfigModeSnapshot::capture_with_missing(&live.rig, &session, missing)
        .await
        .unwrap();
    let missing_proof = Observed::config_unknown_written(
        &live.rig,
        &live.ledger,
        ConfigUnknownCase {
            method: ConfigMethod::ConfigOption,
            case_id: format!("v{}-config-unknown-session", live.version),
            id: missing_id,
            missing_session: missing.to_owned(),
            before: missing_before,
            after: missing_after,
            model_control: None,
        },
    )
    .await
    .expect("valid request, absent target, written error and unchanged actual config");
    coverage.record(missing_proof).unwrap();
    if flavor == ProtocolFlavor::V1 {
        register_legacy_mode(&mut live, coverage, &session).await;
    }
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    live.finish().await;
}

fn model_fixture_route(model: &str) -> shell::RouteSnapshot {
    shell::RouteSnapshot {
        route_name: "fixture".into(),
        model_id: model.into(),
        endpoint: sampler::EndpointUpdate {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key: None,
            api_backend: protocol::ApiBackend::ChatCompletions,
            auth_scheme: protocol::AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: model.into(),
            context_window: 32_000,
            max_completion_tokens: 4_000,
            context_window_overridden: true,
            max_completion_tokens_overridden: true,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: std::collections::BTreeMap::new(),
    }
}

/// This fixture exclusively owns its new rig and sends each request serially.
/// Do not add direct actor writes between the two configuration snapshots.
pub async fn register_legacy_model_selection(coverage: &mut ExecutionCoverage) {
    let mut rig = AcpTestRig::start_with_routes(
        ProtocolFlavor::V1,
        model_fixture_route("model-a"),
        vec![model_fixture_route("model-b")],
    )
    .await;
    rig.capture_sent_frames();
    let mut live = Live {
        rig,
        ledger: RpcLedger::default(),
        received: 0,
        sequence: 0,
        version: 1,
        known: Vec::new(),
    };
    let mut init = init_params(1);
    init["clientCapabilities"] =
        json!({"_meta":{"tandrio":{"version":1,"legacyModelSelection":{}}}});
    let (_, initialized) = live.exchange("initialize", init, None).await;
    assert!(initialized.get("result").is_some(), "{initialized}");
    let (open_id, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    assert!(created.get("result").is_some(), "{created}");
    let session = created["result"]["sessionId"].as_str().unwrap().to_owned();
    let model_id = created["result"]["_meta"]["tandrio"]["models"]["availableModels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "fixture / model-b")
        .unwrap()["modelId"]
        .as_str()
        .unwrap()
        .to_owned();
    let before = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let (id, response) = live
        .exchange(
            "session/set_model",
            json!({"sessionId":session,"modelId":model_id}),
            None,
        )
        .await;
    assert!(response.get("result").is_some(), "{response}");
    let after = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let observed = Observed::config_model_written(
        &live.rig,
        &live.ledger,
        ConfigModelCase {
            case_id: "v1-legacy-model-selection".into(),
            id: id.clone(),
            open_id: open_id.clone(),
            before: before.clone(),
            after: after.clone(),
        },
    )
    .await
    .expect("advertised model changes the actor route and persisted history");
    assert!(Observed::legacy_model_rejection(
        &live.rig,
        &live.ledger,
        LegacyRejectCase {
            kind: LegacyRejectKind::RawModel,
            id,
            open_id: open_id.clone(),
            before,
            after,
        }
    )
    .await
    .is_err());
    let model_control = observed.clone();
    let zero_response = NotApplicable::request_zero_response(&observed).unwrap();
    let key = live.key("session/set_model");
    coverage.register(key);
    coverage.record(observed).unwrap();
    coverage.record_not_applicable(zero_response).unwrap();

    let raw_before = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let (raw_id, _) = live
        .exchange(
            "session/set_model",
            json!({"sessionId":session,"modelId":"raw-model"}),
            None,
        )
        .await;
    let raw_after = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let raw = Observed::legacy_model_rejection(
        &live.rig,
        &live.ledger,
        LegacyRejectCase {
            kind: LegacyRejectKind::RawModel,
            id: raw_id,
            open_id: open_id.clone(),
            before: raw_before,
            after: raw_after,
        },
    )
    .await
    .expect("typed raw model rejected with own written receipt");
    coverage.record(raw).unwrap();

    let invalid_before = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let (invalid_id, invalid) = live
        .exchange("session/set_model", json!([{}, {}]), None)
        .await;
    assert_eq!(invalid["error"]["code"], -32602, "{invalid}");
    let invalid_after = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let invalid_proof = Observed::config_invalid_written(
        &live.rig,
        &live.ledger,
        ConfigInvalidCase {
            method: ConfigMethod::LegacyModel,
            case_id: "v1-legacy-model-invalid-shape".into(),
            id: invalid_id,
            before: invalid_before,
            after: invalid_after,
        },
    )
    .await
    .expect("invalid model parameters and unchanged actual config");
    coverage.record(invalid_proof).unwrap();

    let missing = "00000000-0000-4000-8000-000000000001";
    let unsupported_before = ConfigModeSnapshot::capture_with_missing(&live.rig, &session, missing)
        .await
        .unwrap();
    let (unsupported_id, unsupported) = live
        .exchange(
            "session/set_model",
            json!({"sessionId":missing,"modelId":acp::legacy_model_id("fixture", "unknown-model")}),
            None,
        )
        .await;
    assert_eq!(unsupported["error"]["code"], -32002, "{unsupported}");
    let unsupported_after = ConfigModeSnapshot::capture_with_missing(&live.rig, &session, missing)
        .await
        .unwrap();
    let unsupported_proof = Observed::config_unknown_written(
        &live.rig,
        &live.ledger,
        ConfigUnknownCase {
            method: ConfigMethod::LegacyModel,
            case_id: "v1-legacy-model-unknown-model-and-session".into(),
            id: unsupported_id,
            missing_session: missing.into(),
            before: unsupported_before,
            after: unsupported_after,
            model_control: Some(model_control.clone()),
        },
    )
    .await;
    assert!(
        matches!(unsupported_proof, Err(EvidenceError::WrongOutcome)),
        "an unsupported model must not prove an unknown-session case"
    );
    let missing_before = ConfigModeSnapshot::capture_with_missing(&live.rig, &session, missing)
        .await
        .unwrap();
    let (missing_id, missing_response) = live
        .exchange(
            "session/set_model",
            json!({"sessionId":missing,"modelId":model_id}),
            None,
        )
        .await;
    assert_eq!(
        missing_response["error"]["code"], -32002,
        "{missing_response}"
    );
    let missing_after = ConfigModeSnapshot::capture_with_missing(&live.rig, &session, missing)
        .await
        .unwrap();
    let missing_proof = Observed::config_unknown_written(
        &live.rig,
        &live.ledger,
        ConfigUnknownCase {
            method: ConfigMethod::LegacyModel,
            case_id: "v1-legacy-model-unknown-session".into(),
            id: missing_id,
            missing_session: missing.into(),
            before: missing_before,
            after: missing_after,
            model_control: Some(model_control),
        },
    )
    .await
    .expect("valid known model, absent target and unchanged actual config");
    coverage.record(missing_proof).unwrap();
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    live.finish().await;
    for kind in [
        LegacyRejectKind::Missing,
        LegacyRejectKind::WrongVersion,
        LegacyRejectKind::NonObject,
    ] {
        let mut rig = AcpTestRig::start_with_routes(
            ProtocolFlavor::V1,
            model_fixture_route("model-a"),
            vec![model_fixture_route("model-b")],
        )
        .await;
        rig.capture_sent_frames();
        let mut live = Live {
            rig,
            ledger: RpcLedger::default(),
            received: 0,
            sequence: 0,
            version: 1,
            known: Vec::new(),
        };
        let mut init = init_params(1);
        match kind {
            LegacyRejectKind::Missing => (),
            LegacyRejectKind::WrongVersion => {
                init["clientCapabilities"] =
                    json!({"_meta":{"tandrio":{"version":2,"legacyModelSelection":{}}}})
            }
            LegacyRejectKind::NonObject => {
                init["clientCapabilities"] =
                    json!({"_meta":{"tandrio":{"version":1,"legacyModelSelection":false}}})
            }
            LegacyRejectKind::RawModel => unreachable!(),
        }
        let (_, initialized) = live.exchange("initialize", init, None).await;
        assert!(initialized.get("result").is_some());
        let (open_id, opened) = live
            .exchange("session/new", open_params(&live, None), None)
            .await;
        let session = opened["result"]["sessionId"].as_str().unwrap().to_owned();
        let before = ConfigModeSnapshot::capture(&live.rig, &session)
            .await
            .unwrap();
        let (id, response) = live
            .exchange(
                "session/set_model",
                json!({"sessionId":session,"modelId":acp::legacy_model_id("fixture", "model-b")}),
                Some(RpcId::Number(3)),
            )
            .await;
        assert_eq!(response["error"]["code"], -32601);
        assert!(response.get("result").is_none());
        let after = ConfigModeSnapshot::capture(&live.rig, &session)
            .await
            .unwrap();
        let case = LegacyRejectCase {
            kind,
            id,
            open_id: open_id.clone(),
            before,
            after,
        };
        let observed = Observed::legacy_model_rejection(&live.rig, &live.ledger, case.clone())
            .await
            .expect("typed capability rejection with own written receipt");
        if matches!(kind, LegacyRejectKind::Missing) {
            let foreign_v1 = AcpTestRig::start(ProtocolFlavor::V1).await;
            Observed::reject_legacy_model_mutations(
                &live.rig,
                &live.ledger,
                &case,
                foreign_v1.gateway().connection_id(),
            )
            .await;
            let foreign = AcpTestRig::start(ProtocolFlavor::V2).await;
            assert!(
                Observed::legacy_model_rejection(&foreign, &live.ledger, case.clone())
                    .await
                    .is_err()
            );
            for (params, expected_code) in [
                (json!([{}, {}]), -32602),
                (json!({"sessionId":session,"modelId":"raw-model"}), -32601),
                (
                    json!({"sessionId":"00000000-0000-4000-8000-000000000001","modelId":acp::legacy_model_id("fixture", "model-b")}),
                    -32601,
                ),
                (
                    json!({"sessionId":session,"modelId":acp::legacy_model_id("fixture", "unknown-model")}),
                    -32601,
                ),
                (
                    json!({"sessionId":session,"modelId":acp::legacy_model_id("fixture", "model-a")}),
                    -32601,
                ),
            ] {
                let before = ConfigModeSnapshot::capture(&live.rig, &session)
                    .await
                    .unwrap();
                let (id, response) = live.exchange("session/set_model", params, None).await;
                assert_eq!(response["error"]["code"], expected_code);
                assert!(response.get("result").is_none());
                let after = ConfigModeSnapshot::capture(&live.rig, &session)
                    .await
                    .unwrap();
                assert!(Observed::legacy_model_rejection(
                    &live.rig,
                    &live.ledger,
                    LegacyRejectCase {
                        kind,
                        id,
                        open_id: open_id.clone(),
                        before,
                        after
                    }
                )
                .await
                .is_err());
            }
        }
        coverage.record(observed).unwrap();
        live.exchange("session/close", json!({"sessionId":session}), None)
            .await;
        live.finish().await;
    }
}

pub async fn reject_changed_config_sidecar() {
    let mut live = Live::start(ProtocolFlavor::V1).await;
    live.exchange("initialize", init_params(live.version), None)
        .await;
    let (_, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    let session = created["result"]["sessionId"].as_str().unwrap().to_owned();
    let (_, changed) = live
        .exchange(
            "session/set_config_option",
            json!({"sessionId":session,"configId":"mode","type":"id","value":"accept-edits"}),
            None,
        )
        .await;
    assert!(changed.get("result").is_some(), "{changed}");
    let path = live
        .rig
        .gateway()
        .lifecycle()
        .session(&session)
        .unwrap()
        .handle()
        .session_path()
        .with_extension("config.json");
    let saved = std::fs::read(&path).unwrap();
    let before = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let (id, response) = live
        .exchange("session/set_config_option", json!([{}, {}]), None)
        .await;
    assert_eq!(response["error"]["code"], -32602);
    let mut altered: Value = serde_json::from_slice(&saved).unwrap();
    let threshold = altered["compact_threshold"].as_u64().unwrap();
    altered["compact_threshold"] = json!((threshold + 1) % 100);
    std::fs::write(&path, serde_json::to_vec(&altered).unwrap()).unwrap();
    let after = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let observed = Observed::config_invalid_written(
        &live.rig,
        &live.ledger,
        ConfigInvalidCase {
            method: ConfigMethod::ConfigOption,
            case_id: "changed-config-sidecar".into(),
            id,
            before,
            after,
        },
    )
    .await;
    std::fs::write(&path, saved).unwrap();
    assert!(
        observed.is_err(),
        "changed durable configuration cannot be unchanged evidence"
    );
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    live.finish().await;
}

pub async fn reject_unnegotiated_legacy_model_invalid() {
    let mut live = Live::start(ProtocolFlavor::V1).await;
    live.exchange("initialize", init_params(live.version), None)
        .await;
    let (_, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    let session = created["result"]["sessionId"].as_str().unwrap().to_owned();
    let before = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let (id, response) = live
        .exchange("session/set_model", json!([{}, {}]), None)
        .await;
    assert_eq!(response["error"]["code"], -32602, "{response}");
    let after = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let evidence = Observed::config_invalid_written(
        &live.rig,
        &live.ledger,
        ConfigInvalidCase {
            method: ConfigMethod::LegacyModel,
            case_id: "unnegotiated-legacy-model-invalid".into(),
            id,
            before,
            after,
        },
    )
    .await;
    assert!(matches!(evidence, Err(EvidenceError::WrongOutcome)));
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    live.finish().await;
}

pub async fn reject_unknown_session_with_unusable_model() {
    let mut broken = model_fixture_route("broken-model");
    broken.endpoint.base_url = "not an endpoint URL".into();
    let mut rig = AcpTestRig::start_with_routes(
        ProtocolFlavor::V1,
        model_fixture_route("model-a"),
        vec![model_fixture_route("model-b"), broken],
    )
    .await;
    rig.capture_sent_frames();
    let mut live = Live {
        rig,
        ledger: RpcLedger::default(),
        received: 0,
        sequence: 0,
        version: 1,
        known: Vec::new(),
    };
    let mut init = init_params(1);
    init["clientCapabilities"] =
        json!({"_meta":{"tandrio":{"version":1,"legacyModelSelection":{}}}});
    live.exchange("initialize", init, None).await;
    let (open_id, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    let session = created["result"]["sessionId"].as_str().unwrap().to_owned();
    let control_before = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let (control_id, control_response) = live
        .exchange(
            "session/set_model",
            json!({"sessionId":session,"modelId":acp::legacy_model_id("fixture", "model-b")}),
            None,
        )
        .await;
    assert!(
        control_response.get("result").is_some(),
        "{control_response}"
    );
    let control_after = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let control = Observed::config_model_written(
        &live.rig,
        &live.ledger,
        ConfigModelCase {
            case_id: "different-valid-model-control".into(),
            id: control_id,
            open_id,
            before: control_before,
            after: control_after,
        },
    )
    .await
    .unwrap();
    let missing = "00000000-0000-4000-8000-000000000001";
    let model_id = acp::legacy_model_id("fixture", "broken-model");
    let before = ConfigModeSnapshot::capture_with_missing(&live.rig, &session, missing)
        .await
        .unwrap();
    let (id, response) = live
        .exchange(
            "session/set_model",
            json!({"sessionId":missing,"modelId":model_id}),
            None,
        )
        .await;
    assert_eq!(response["error"]["code"], -32002, "{response}");
    let after = ConfigModeSnapshot::capture_with_missing(&live.rig, &session, missing)
        .await
        .unwrap();
    let evidence = Observed::config_unknown_written(
        &live.rig,
        &live.ledger,
        ConfigUnknownCase {
            method: ConfigMethod::LegacyModel,
            case_id: "unknown-session-with-unusable-model".into(),
            id: id.clone(),
            missing_session: missing.into(),
            before: before.clone(),
            after: after.clone(),
            model_control: None,
        },
    )
    .await;
    let wrong_control = Observed::config_unknown_written(
        &live.rig,
        &live.ledger,
        ConfigUnknownCase {
            method: ConfigMethod::LegacyModel,
            case_id: "unknown-session-with-different-model-control".into(),
            id,
            missing_session: missing.into(),
            before,
            after,
            model_control: Some(control),
        },
    )
    .await;
    let (_, broken_response) = live
        .exchange(
            "session/set_model",
            json!({"sessionId":session,"modelId":model_id}),
            None,
        )
        .await;
    assert_eq!(
        broken_response["error"]["code"], -32602,
        "{broken_response}"
    );
    assert!(matches!(evidence, Err(EvidenceError::WrongOutcome)));
    assert!(matches!(wrong_control, Err(EvidenceError::WrongOutcome)));
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    live.finish().await;
}

pub async fn reject_legacy_model_evidence_for_v2() {
    let mut live = Live::start(ProtocolFlavor::V2).await;
    live.exchange("initialize", init_params(live.version), None)
        .await;
    let (_, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    let session = created["result"]["sessionId"].as_str().unwrap().to_owned();
    let missing = "00000000-0000-4000-8000-000000000001";
    let before = ConfigModeSnapshot::capture_with_missing(&live.rig, &session, missing)
        .await
        .unwrap();
    let invalid = Observed::config_invalid_written(
        &live.rig,
        &live.ledger,
        ConfigInvalidCase {
            method: ConfigMethod::LegacyModel,
            case_id: "v2-legacy-model-invalid".into(),
            id: RpcId::Number(99),
            before: before.clone(),
            after: before.clone(),
        },
    )
    .await;
    assert!(matches!(
        invalid,
        Err(EvidenceError::UnsupportedEffectProof)
    ));
    let unknown = Observed::config_unknown_written(
        &live.rig,
        &live.ledger,
        ConfigUnknownCase {
            method: ConfigMethod::LegacyModel,
            case_id: "v2-legacy-model-unknown".into(),
            id: RpcId::Number(99),
            missing_session: missing.into(),
            before: before.clone(),
            after: before,
            model_control: None,
        },
    )
    .await;
    assert!(matches!(
        unknown,
        Err(EvidenceError::UnsupportedEffectProof)
    ));
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    live.finish().await;
}

pub async fn reject_duplicate_config_sidecar() {
    let mut live = Live::start(ProtocolFlavor::V1).await;
    live.exchange("initialize", init_params(live.version), None)
        .await;
    let (_, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    let session = created["result"]["sessionId"].as_str().unwrap().to_owned();
    let before = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let (id, response) = live
        .exchange(
            "session/set_config_option",
            json!({"sessionId":session,"configId":"mode","type":"id","value":"accept-edits"}),
            None,
        )
        .await;
    assert!(response.get("result").is_some(), "{response}");
    let path = live
        .rig
        .gateway()
        .lifecycle()
        .session(&session)
        .unwrap()
        .handle()
        .session_path()
        .with_extension("config.json");
    let saved = std::fs::read(&path).unwrap();
    let original: Value = serde_json::from_slice(&saved).unwrap();
    let threshold = original["compact_threshold"].as_u64().unwrap();
    let duplicate = format!(
        "{{\"mode\":\"Default\",\"mode\":\"AcceptEdits\",\"compact_threshold\":{threshold}}}"
    );
    std::fs::write(&path, duplicate).unwrap();
    let after = ConfigModeSnapshot::capture(&live.rig, &session)
        .await
        .unwrap();
    let observed = Observed::config_mode_written(
        &live.rig,
        &live.ledger,
        ConfigModeCase {
            method: ConfigMethod::ConfigOption,
            case_id: "duplicate-config-sidecar".into(),
            id,
            before,
            after,
        },
    )
    .await;
    std::fs::write(&path, saved).unwrap();
    assert!(
        observed.is_err(),
        "a sidecar rejected on reload cannot prove success"
    );
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    live.finish().await;
}

pub async fn check_absent_session_snapshots() {
    let mut live = Live::start(ProtocolFlavor::V1).await;
    live.exchange("initialize", init_params(live.version), None)
        .await;
    let (_, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    let session = created["result"]["sessionId"].as_str().unwrap().to_owned();
    live.known.push(session.clone());
    let missing = "00000000-0000-4000-8000-000000000001";
    let before = live.snapshot();
    assert!(!before.absent_session(&session));
    assert!(
        !before.absent_session(missing),
        "an unobserved target is not proof of absence"
    );
    live.known.push(missing.to_owned());
    assert!(live.snapshot().absent_session(missing));
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    let closed = live.snapshot();
    assert!(closed.absent_session(&session));
    assert!(closed.absent_resource("session/close", &session));
    assert!(
        !closed.absent_resource("session/resume", &session),
        "a closed session with persisted history is not a missing resumable resource"
    );
    live.finish().await;
}

pub async fn check_nonempty_history_scope() {
    let mut live = Live::start(ProtocolFlavor::V1).await;
    live.exchange("initialize", init_params(live.version), None)
        .await;
    let missing = "00000000-0000-4000-8000-000000000001";
    live.known.push(missing.to_owned());
    let root = live.rig.startup_history_root().unwrap();
    std::fs::create_dir_all(root).unwrap();
    let marker = root.join("other-history-state");
    std::fs::write(&marker, b"state").unwrap();
    assert!(
        !live.snapshot().absent_resource("session/delete", missing),
        "an uninspected history scope cannot prove a disk resource absent"
    );
    std::fs::remove_file(marker).unwrap();
    live.finish().await;
}

async fn register_legacy_mode(live: &mut Live, coverage: &mut ExecutionCoverage, session: &str) {
    let before = ConfigModeSnapshot::capture(&live.rig, session)
        .await
        .unwrap();
    let (id, response) = live
        .exchange(
            "session/set_mode",
            json!({"sessionId":session,"modeId":"default"}),
            None,
        )
        .await;
    assert!(response.get("result").is_some(), "{response}");
    let after = ConfigModeSnapshot::capture(&live.rig, session)
        .await
        .unwrap();
    let observed = Observed::config_mode_written(
        &live.rig,
        &live.ledger,
        ConfigModeCase {
            method: ConfigMethod::LegacyMode,
            case_id: "v1-legacy-mode".into(),
            id,
            before,
            after,
        },
    )
    .await
    .expect("legacy mode response and committed mode change");
    let zero_response = NotApplicable::request_zero_response(&observed).unwrap();
    let key = live.key("session/set_mode");
    coverage.register(key.clone());
    coverage.record(observed).unwrap();
    if !coverage.has_dimension(&key, Dimension::ZeroResponse) {
        coverage.record_not_applicable(zero_response).unwrap();
    }

    let before = ConfigModeSnapshot::capture(&live.rig, session)
        .await
        .unwrap();
    let (id, invalid) = live
        .exchange("session/set_mode", json!([{}, {}]), None)
        .await;
    assert_eq!(invalid["error"]["code"], -32602, "{invalid}");
    let after = ConfigModeSnapshot::capture(&live.rig, session)
        .await
        .unwrap();
    let invalid = Observed::config_invalid_written(
        &live.rig,
        &live.ledger,
        ConfigInvalidCase {
            method: ConfigMethod::LegacyMode,
            case_id: "v1-legacy-mode-invalid".into(),
            id,
            before,
            after,
        },
    )
    .await
    .expect("legacy typed invalid params leave config unchanged");
    coverage.record(invalid).unwrap();

    let missing = "00000000-0000-4000-8000-000000000001";
    let before = ConfigModeSnapshot::capture_with_missing(&live.rig, session, missing)
        .await
        .unwrap();
    let (id, response) = live
        .exchange(
            "session/set_mode",
            json!({"sessionId":missing,"modeId":"default"}),
            None,
        )
        .await;
    assert_eq!(response["error"]["code"], -32002, "{response}");
    let after = ConfigModeSnapshot::capture_with_missing(&live.rig, session, missing)
        .await
        .unwrap();
    let unknown = Observed::config_unknown_written(
        &live.rig,
        &live.ledger,
        ConfigUnknownCase {
            method: ConfigMethod::LegacyMode,
            case_id: "v1-legacy-mode-unknown".into(),
            id,
            missing_session: missing.to_owned(),
            before,
            after,
            model_control: None,
        },
    )
    .await
    .expect("legacy absent session leaves config unchanged");
    coverage.record(unknown).unwrap();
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
            &live.rig,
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

// Task 7E fixtures retain a real session owner and non-default capabilities.
async fn initialize_with_owner(flavor: ProtocolFlavor) -> (Live, String) {
    let mut live = Live::start(flavor).await;
    let mut params = init_params(live.version);
    if flavor == ProtocolFlavor::V1 {
        params["clientCapabilities"] = json!({"fs":{"readTextFile":true}});
    } else {
        params["capabilities"] = json!({"auth":{}});
    }
    live.exchange("initialize", params, None).await;
    assert_eq!(live.rig.generation(), 1);
    let capabilities = live.rig.observed_capabilities();
    if flavor == ProtocolFlavor::V1 {
        assert_eq!(capabilities["fs"]["readTextFile"], true);
    } else {
        assert!(capabilities["auth"].is_object());
    }
    let (_, created) = live
        .exchange("session/new", open_params(&live, None), None)
        .await;
    let session = created["result"]["sessionId"]
        .as_str()
        .expect("real owner")
        .to_owned();
    live.known.push(session.clone());
    assert_eq!(live.rig.session_count(), 1);
    (live, session)
}

pub async fn negotiated_initialize_changed_owner_is_rejected(flavor: ProtocolFlavor) {
    let (mut live, session) = initialize_with_owner(flavor).await;
    let before = live.snapshot();
    let (id, rejected) = live
        .exchange("initialize", json!({"protocolVersion":"invalid"}), None)
        .await;
    assert_eq!(rejected["error"]["code"], -32602);
    let after = live.snapshot();
    // Close the actual owner through the production lifecycle, without adding
    // a client request or changing the captured error's bracketing snapshots.
    live.rig
        .gateway()
        .lifecycle()
        .close(&session)
        .await
        .unwrap();
    assert_eq!(live.rig.session_count(), 0);
    live.exchange("session/list", json!({"cwd":live.rig.cwd()}), None)
        .await;
    let observed = Observed::request_written(
        &live.rig,
        &live.ledger,
        RequestCase {
            case_id: "negotiated-initialize-stale-state".into(),
            method: live.key("initialize"),
            dimension: Dimension::InvalidParams,
            id,
            expectation: ResponseExpectation::Error(-32602),
            before,
            after,
            effect: LifecycleEffect::Unchanged,
        },
    )
    .await;
    assert!(
        matches!(observed, Err(EvidenceError::WrongEffect { .. })),
        "changed actual owner must invalidate preservation even with a valid next exchange"
    );
    live.finish().await;
}

async fn negotiated_initialize_preserved(flavor: ProtocolFlavor) -> (Live, String, RequestCase) {
    let (mut live, session) = initialize_with_owner(flavor).await;
    let before = live.snapshot();
    let (id, rejected) = live
        .exchange(
            "initialize",
            json!({"protocolVersion":"invalid"}),
            Some(RpcId::Number(17)),
        )
        .await;
    assert_eq!(rejected["error"]["code"], -32602);
    assert!(rejected.get("result").is_none());
    let after = live.snapshot();
    let (_, listed) = live
        .exchange("session/list", json!({"cwd":live.rig.cwd()}), None)
        .await;
    let sessions = listed["result"]["sessions"]
        .as_array()
        .expect("real list result");
    assert!(sessions.iter().any(|row| row["sessionId"] == session));
    assert_eq!(live.rig.session_count(), 1);
    assert_eq!(live.rig.generation(), 1);
    assert_eq!(live.rig.pending_reverse_requests(), 0);
    assert_eq!(live.rig.gateway().pending_prompt_leases(), 0);
    let case = RequestCase {
        case_id: format!("v{}-negotiated-initialize-invalid-params", live.version),
        method: live.key("initialize"),
        dimension: Dimension::InvalidParams,
        id,
        expectation: ResponseExpectation::Error(-32602),
        before,
        after,
        effect: LifecycleEffect::Unchanged,
    };
    (live, session, case)
}

pub async fn register_negotiated_initialize_invalid(
    flavor: ProtocolFlavor,
    coverage: &mut ExecutionCoverage,
) {
    let (mut live, session, case) = negotiated_initialize_preserved(flavor).await;
    let observed = Observed::request_written(&live.rig, &live.ledger, case).await
        .expect("negotiated error, actual unchanged owner/capabilities/history and next operation Written");
    let key = live.key("initialize");
    coverage.register(key.clone());
    coverage.record(observed).unwrap();
    assert!(coverage.has_dimension(&key, Dimension::InvalidParams));
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    live.finish().await;
}

pub async fn negotiated_initialize_identity_controls(flavor: ProtocolFlavor) {
    let (mut live, session, case) = negotiated_initialize_preserved(flavor).await;
    let copied = |version, id| RequestCase {
        case_id: case.case_id.clone(),
        method: MethodKey::new(version, "agent", "initialize", "request"),
        dimension: case.dimension,
        id,
        expectation: case.expectation,
        before: case.before.clone(),
        after: case.after.clone(),
        effect: LifecycleEffect::Unchanged,
    };
    let wrong_version = if live.version == 1 { 2 } else { 1 };
    assert!(matches!(
        Observed::request_written(
            &live.rig,
            &live.ledger,
            copied(wrong_version, case.id.clone())
        )
        .await,
        Err(EvidenceError::WrongProtocolFlavor)
    ));
    assert!(matches!(
        Observed::request_written(
            &live.rig,
            &live.ledger,
            copied(live.version, RpcId::String("17".into()))
        )
        .await,
        Err(EvidenceError::MissingOrRepeatedRequest)
    ));
    let actual = Observed::request_written(&live.rig, &live.ledger, case)
        .await
        .unwrap();
    let wrong = MethodKey::new(wrong_version, "agent", "initialize", "request");
    let mut coverage = ExecutionCoverage::from_manifest(&json!({"methods":[{
        "version":wrong_version,"side":"agent","method":"initialize","message":"request"
    }]}));
    coverage.register(wrong.clone());
    assert!(matches!(
        coverage.record(actual),
        Err(crate::method_executor::CoverageError::EvidenceForUnregisteredMethod(_))
    ));
    assert!(!coverage.has_dimension(&wrong, Dimension::InvalidParams));
    assert!(coverage.observed_methods().is_empty());
    live.exchange("session/close", json!({"sessionId":session}), None)
        .await;
    live.finish().await;
}
