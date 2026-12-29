//! Private, real gateway evidence producer. Only fresh fixture credentials and
//! loopback models discovery are used. No auth commit gate/global env is changed.
//! Evidence is intentionally unregistered until an auth/config Observed type can
//! bind these effects; no fixture boolean or free-form N/A marks a matrix row.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{
    AuthError, ConnectionAuth, CredentialSource, CredentialState, ProtocolFlavor, ServerLimits,
    SessionStorageLayout, ShellSessionFactory,
};
use agent_client_protocol::JsonRpcMessage;
use protocol::{ApiBackend, AuthScheme, ProviderScope};
use sampler::{EndpointUpdate, SamplerConfig, SamplingAccess};
use serde_json::{json, Value};
use shell::{CommittedConfig, PermissionMode, RouteSnapshot};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::common::runtime::AcpTestRig;
use crate::method_executor::{
    await_response_written, Direction, LockedMethodSet, MethodKey, RpcId, RpcLedger,
};

const SOURCE_SECRET: &str = "AUTH_CONFIG_SYNTHETIC_SOURCE_CANARY";
const OVERLAY_SECRET: &str = "AUTH_CONFIG_SYNTHETIC_OVERLAY_CANARY";

struct Source {
    state: CredentialState,
    reads: AtomicUsize,
}
impl CredentialSource for Source {
    fn reload(&self, id: &str) -> Result<CredentialState, AuthError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if id == "named" {
            Ok(self.state.clone())
        } else {
            Err(AuthError::InvalidProvider)
        }
    }
    fn known_providers(&self) -> Result<Vec<String>, AuthError> {
        Ok(vec!["named".into()])
    }
}

fn config(base: &str, model: &str) -> SamplerConfig {
    SamplerConfig {
        base_url: base.into(),
        api_key: Some(SOURCE_SECRET.into()),
        model: model.into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: vec![],
        header_values: Default::default(),
        command_cwd: None,
        query_params: vec![],
        context_window: 32_000,
        context_window_overridden: true,
        max_completion_tokens: 4_000,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: false,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        generation: 0,
        provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "named", model),
    }
}
fn route(base: &str, model: &str) -> RouteSnapshot {
    RouteSnapshot {
        route_name: "named".into(),
        model_id: model.into(),
        endpoint: EndpointUpdate {
            base_url: base.into(),
            api_key: Some(SOURCE_SECRET.into()),
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::Bearer,
            headers: vec![],
            header_values: Default::default(),
            command_cwd: None,
            query_params: vec![],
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
            include_stream_options: true,
            accepts_images: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
        },
        reasoning: false,
        parallel_tool_calls: None,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
    }
}

struct Models {
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    job: Option<tokio::task::JoinHandle<()>>,
}
impl Models {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let job = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut input = Vec::new();
                let mut buffer = [0_u8; 2_048];
                while !input.windows(4).any(|window| window == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    input.extend_from_slice(&buffer[..count]);
                    assert!(input.len() <= 32_768, "bounded fixture headers");
                }
                let request = String::from_utf8(input).unwrap();
                let correct_path = request.starts_with("GET /v1/models ");
                captured.lock().unwrap().push(request);
                let body = if correct_path {
                    r#"{"data":[{"id":"model-a"},{"id":"model-b"}]}"#
                } else {
                    r#"{"error":"unexpected path"}"#
                };
                let status = if correct_path {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        Self {
            base,
            requests,
            job: Some(job),
        }
    }
    fn hits(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
    async fn stop(mut self) {
        if let Some(job) = self.job.take() {
            job.abort();
            assert!(job.await.unwrap_err().is_cancelled());
        }
    }
}
impl Drop for Models {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.abort();
        }
    }
}

struct Wire {
    method: MethodKey,
    id: RpcId,
    response: Value,
    connection: acp::ConnectionId,
    flush: u64,
}
struct Record {
    wire: Wire,
    probe: &'static str,
    effects: Value,
}
pub struct Report {
    records: Vec<Record>,
    startup: Vec<Value>,
}
impl Report {
    pub fn method_keys(&self) -> BTreeSet<MethodKey> {
        self.records
            .iter()
            .map(|record| record.wire.method.clone())
            .collect()
    }
    pub fn json(&self) -> Value {
        let rows = self.records.iter().map(|record| json!({
            "version":record.wire.method.version, "side":record.wire.method.side,
            "method":record.wire.method.method, "message":"request",
            "id":record.wire.id.value(), "response":record.wire.response,
            "connection":format!("{:?}",record.wire.connection),
            "physical_flush":record.wire.flush, "probe":record.probe, "effects":record.effects,
            "matrix_registration":"OPEN",
        })).collect::<Vec<_>>();
        json!({
            "complete":false, "matrix_registration":"OPEN", "evidence":rows,
            "unverified":["cancellation","complete capability matrix","security inventory",
                "all remaining applicable method dimensions"],
            "not_applicable":[],"startup_evidence":self.startup,
        })
    }
    fn record(&mut self, wire: Wire, probe: &'static str, effects: Value) {
        assert!(LockedMethodSet.keys().unwrap().contains(&wire.method));
        self.records.push(Record {
            wire,
            probe,
            effects,
        });
    }
}

struct Capture {
    rig: AcpTestRig,
    auth: Arc<ConnectionAuth>,
    source: Arc<Source>,
    ledger: RpcLedger,
    received: usize,
    next: i64,
    flavor: ProtocolFlavor,
    session: Option<String>,
}
impl Capture {
    async fn start(flavor: ProtocolFlavor, base: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let source = Arc::new(Source {
            state: CredentialState::new(
                "named",
                vec![config(base, "model-a"), config(base, "model-b")],
            )
            .unwrap(),
            reads: AtomicUsize::new(0),
        });
        let factory = Arc::new(
            ShellSessionFactory::new(SessionStorageLayout {
                root: home.path().into(),
            })
            .with_route(route(base, "model-a"))
            .with_extra_routes(vec![route(base, "model-b")])
            .with_sampler_factory(|| sampler::scripted_handle(vec![]).0),
        );
        let rig =
            AcpTestRig::start_with_factory(flavor, ServerLimits::default(), factory.clone(), home)
                .await;
        let auth = rig.gateway().install_auth(source.clone(), "named").unwrap();
        factory.install_sampling_access(auth.clone());
        Self {
            rig,
            auth,
            source,
            ledger: RpcLedger::default(),
            received: 0,
            next: 0,
            flavor,
            session: None,
        }
    }
    fn ingest(&mut self) {
        for frame in &self.rig.trace().frames[self.received..] {
            self.ledger.observe(Direction::AgentToClient, frame.clone());
        }
        self.received = self.rig.trace().frames.len();
    }
    async fn exchange(&mut self, method: &str, params: Value) -> (RpcId, Value) {
        self.next += 1;
        let id = if self.next % 2 == 0 {
            RpcId::Number(-self.next)
        } else {
            RpcId::String(format!("auth-cfg-{}", self.next))
        };
        let sent = json!({"jsonrpc":"2.0","id":id.value(),"method":method,"params":params});
        self.rig.send_value(sent.clone()).await;
        self.ledger.observe(Direction::ClientToAgent, sent);
        let response = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(response) = typed_response(&self.rig.trace().frames, &id) {
                    break response;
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
        assert_eq!(response.get("id"), Some(&id.value()), "{response}");
        (id, response)
    }

    async fn call(&mut self, method: &str, params: Value, expected: Option<i32>) -> Wire {
        let (id, response) = self.exchange(method, params).await;
        if let Some(code) = expected {
            assert_eq!(response["error"]["code"], code, "{response}");
            assert!(response.get("result").is_none(), "{response}");
        } else {
            assert!(response.get("result").is_some(), "{response}");
            assert!(response.get("error").is_none(), "{response}");
        }
        await_response_written(&self.rig.gateway(), &id).await.unwrap_or_else(|error| {
            let control = self.rig.gateway().control();
            let typed = serde_json::from_value::<agent_client_protocol_schema::v1::RequestId>(id.value()).unwrap();
            let key = agent_client_protocol::response_admit_key(&typed);
            panic!("normal Written missing: method={method} id={id:?} key={key} response={response} ticket={:?} state={:?} termination={:?} error={error:?}",
                control.admitted_response(&key), control.snapshot(), control.termination());
        });
        let typed: agent_client_protocol_schema::v1::RequestId =
            serde_json::from_value(id.value()).unwrap();
        let control = self.rig.gateway().control();
        let ticket = control
            .admitted_response(&agent_client_protocol::response_admit_key(&typed))
            .unwrap();
        let flush = control
            .ticket_flush(ticket)
            .expect("actual typed Written receipt");
        Wire {
            method: MethodKey::new(self.flavor.version(), "agent", method, "request"),
            id,
            response,
            connection: self.rig.gateway().connection_id(),
            flush,
        }
    }
    async fn startup_rejection(mut self, method: &str, params: Value, code: i32) -> Value {
        let (id, response) = self.exchange(method, params).await;
        assert_eq!(response["error"]["code"], code, "{response}");
        assert_eq!(self.rig.session_count(), 0);
        assert!(!self.auth.has_any_grant());
        assert!(self.rig.gateway().catalog().snapshot().overrides.is_empty());
        self.rig.close_client().await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.rig.trace().closed {
                self.rig.collect().await;
                self.ingest();
            }
        })
        .await
        .expect("startup rejection's real EOF");
        let control = self.rig.gateway().control();
        let termination = tokio::time::timeout(Duration::from_secs(3), control.wait_termination())
            .await
            .expect("startup physical termination");
        assert_eq!(
            termination,
            agent_client_protocol::TransportTermination::Closed
        );
        self.ledger.validate().unwrap();
        let typed =
            serde_json::from_value::<agent_client_protocol_schema::v1::RequestId>(id.value())
                .unwrap();
        let key = agent_client_protocol::response_admit_key(&typed);
        let evidence = json!({
            "version":self.flavor.version(),"method":method,"id":id.value(),"response":response,
            "connection":format!("{:?}",self.rig.gateway().connection_id()),
            "response_admit_key":key,"response_ticket":control.admitted_response(&key).map(|ticket| format!("{ticket:?}")),
            "client_eof":self.rig.trace().closed,"physical_termination":format!("{termination:?}"),
            "matrix_registration":"OPEN","proof_kind":"startup-raw-frame-physical-close",
        });
        println!("UNREGISTERED_AUTH_STARTUP_EVIDENCE={evidence}");
        evidence
    }

    async fn initialize(&mut self, legacy: bool) {
        let caps = if legacy {
            json!({"_meta":{"tandrio":{"version":1,"legacyModelSelection":{}}}})
        } else {
            json!({})
        };
        let params = if self.flavor == ProtocolFlavor::V1 {
            json!({"protocolVersion":1,"clientInfo":{"name":"auth-config-evidence","version":"1"},"clientCapabilities":caps})
        } else {
            json!({"protocolVersion":2,"info":{"name":"auth-config-evidence","version":"1"},"capabilities":caps})
        };
        let response = self.call("initialize", params, None).await.response;
        assert_eq!(response["result"]["protocolVersion"], self.flavor.version());
        let id_field = if self.flavor == ProtocolFlavor::V1 {
            "id"
        } else {
            "methodId"
        };
        assert!(response["result"]["authMethods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|method| method[id_field] == "configured_credentials"));
    }
    async fn open(&mut self) -> Value {
        let response = self
            .call(
                "session/new",
                json!({"cwd":self.rig.cwd(),"mcpServers":[]}),
                None,
            )
            .await
            .response;
        self.session = Some(response["result"]["sessionId"].as_str().unwrap().to_owned());
        response
    }
    async fn state(&self) -> CommittedConfig {
        self.rig
            .gateway()
            .lifecycle()
            .session(self.session.as_ref().unwrap())
            .unwrap()
            .handle()
            .config_snapshot()
            .await
            .unwrap()
    }
    async fn finish(mut self) {
        if let Some(id) = self.session.take() {
            self.call("session/close", json!({"sessionId":id}), None)
                .await;
        }
        self.rig.close_client().await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !self.rig.trace().closed {
                self.rig.collect().await;
                self.ingest();
            }
        })
        .await
        .expect("real EOF");
        self.ledger
            .validate()
            .expect("full actual bidirectional IO");
        for frame in &self.rig.trace().frames {
            let text = frame.to_string();
            assert!(
                !text.contains(SOURCE_SECRET),
                "source credential escaped to agent output"
            );
            assert!(
                !text.contains(OVERLAY_SECRET),
                "overlay credential escaped to agent output"
            );
        }
    }
}

fn typed_response(frames: &[Value], id: &RpcId) -> Option<Value> {
    frames.iter().find_map(|frame| {
        if let Some(entries) = frame.as_array() {
            return typed_response(entries, id);
        }
        (frame.get("id") == Some(&id.value())
            && (frame.get("result").is_some() || frame.get("error").is_some()))
        .then(|| frame.clone())
    })
}
fn login(flavor: ProtocolFlavor) -> &'static str {
    if flavor == ProtocolFlavor::V1 {
        "authenticate"
    } else {
        "auth/login"
    }
}
fn logout(flavor: ProtocolFlavor) -> &'static str {
    if flavor == ProtocolFlavor::V1 {
        "logout"
    } else {
        "auth/logout"
    }
}
fn scope(provider: &str) -> ProviderScope {
    ProviderScope::new(ApiBackend::ChatCompletions, provider, "model-a")
}
fn public_config(state: &CommittedConfig) -> Value {
    json!({
        "revision":state.revision,"mode":format!("{:?}",state.mode),
        "provider":state.route.route_name,"model":state.route.model_id,
        "compact_threshold":state.compact_threshold,
    })
}
fn mode(options: &Value, flavor: ProtocolFlavor) -> &Value {
    let key = if flavor == ProtocolFlavor::V1 {
        "id"
    } else {
        "configId"
    };
    options
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option[key] == "mode")
        .unwrap()
}
fn bad_empty_struct(flavor: ProtocolFlavor, method: &str) -> Value {
    let params = json!([{}, {}]);
    let error = if flavor == ProtocolFlavor::V1 {
        agent_client_protocol_schema::v1::ClientRequest::parse_message(method, &params).unwrap_err()
    } else {
        agent_client_protocol_schema::v2::ClientRequest::parse_message(method, &params).unwrap_err()
    };
    assert_eq!(error.code, agent_client_protocol::ErrorCode::InvalidParams);
    params
}

pub async fn startup_evidence(flavor: ProtocolFlavor) {
    let models = Models::start().await;
    for (method, params) in [
        (login(flavor), json!({"methodId":"configured_credentials"})),
        (logout(flavor), json!({})),
        ("providers/list", json!({})),
        (
            "providers/set",
            json!({"providerId":"overlay","apiType":"openai","baseUrl":models.base}),
        ),
        ("providers/disable", json!({"providerId":"overlay"})),
        (
            "session/set_config_option",
            json!({"sessionId":"missing","configId":"mode","type":"id","value":"default"}),
        ),
    ] {
        let fresh = Capture::start(flavor, &models.base).await;
        fresh.startup_rejection(method, params, -32600).await;
        assert_eq!(models.hits(), 0, "preinit rejection must not discover");
    }
    if flavor == ProtocolFlavor::V1 {
        let fresh = Capture::start(flavor, &models.base).await;
        fresh
            .startup_rejection(
                "session/set_mode",
                json!({"sessionId":"00000000-0000-4000-8000-000000000001","modeId":"default"}),
                -32600,
            )
            .await;
    }
    models.stop().await;
}

pub async fn run(flavor: ProtocolFlavor) -> Report {
    let models = Models::start().await;
    let mut report = Report {
        records: Vec::new(),
        startup: Vec::new(),
    };
    let mut capture = Capture::start(flavor, &models.base).await;
    capture.initialize(flavor == ProtocolFlavor::V1).await;
    let denied = capture.call("session/list", json!({}), Some(-32000)).await;
    assert!(!capture.auth.has_any_grant());
    assert_eq!(denied.response["error"]["code"], -32000);

    let generation = capture.auth.generation();
    let bad = capture
        .call(
            login(flavor),
            json!({"methodId":"not-advertised"}),
            Some(-32602),
        )
        .await;
    assert_eq!(capture.auth.generation(), generation);
    assert!(!capture.auth.has_any_grant());
    report.record(
        bad,
        "InvalidParams/unknown-auth-method",
        json!({"generation":generation,"grants":[]}),
    );
    let reads = capture.source.reads.load(Ordering::SeqCst);
    let good = capture
        .call(
            login(flavor),
            json!({"methodId":"configured_credentials"}),
            None,
        )
        .await;
    assert!(capture.auth.has_grant("named"));
    assert!(capture.auth.generation() > generation);
    assert!(capture.source.reads.load(Ordering::SeqCst) > reads);
    drop(
        capture
            .auth
            .begin_turn(&scope("named"))
            .expect("real authorized permit"),
    );
    capture.call("session/list", json!({}), None).await;
    report.record(
        good,
        "Success/real-credential-grant",
        json!({
            "provider":"named","generation":capture.auth.generation(),"source_reads":capture.source.reads.load(Ordering::SeqCst)
        }),
    );
    let malformed = capture
        .call(
            logout(flavor),
            bad_empty_struct(flavor, logout(flavor)),
            Some(-32602),
        )
        .await;
    assert!(capture.auth.has_grant("named"));
    report.record(
        malformed,
        "InvalidParams/shape-preserves-grant",
        json!({"provider":"named","grant_retained":capture.auth.has_grant("named")}),
    );

    let opened = capture.open().await;
    configuration_cases(&mut capture, &opened, &mut report).await;
    provider_cases(&mut capture, &models, &mut report).await;

    let generation = capture.auth.generation();
    let revoked = capture.call(logout(flavor), json!({}), None).await;
    assert!(!capture.auth.has_any_grant());
    assert!(capture.auth.generation() > generation);
    assert!(capture.auth.begin_turn(&scope("named")).is_err());
    assert!(capture
        .rig
        .gateway()
        .catalog()
        .snapshot()
        .overrides
        .is_empty());
    capture.call("session/list", json!({}), Some(-32000)).await;
    report.record(
        revoked,
        "Success/revokes-future-authorization",
        json!({
            "generation":capture.auth.generation(),"grants":[],"overlays":0
        }),
    );
    capture.finish().await;

    if flavor == ProtocolFlavor::V1 {
        let mut off = Capture::start(flavor, &models.base).await;
        off.initialize(false).await;
        off.call(
            login(flavor),
            json!({"methodId":"configured_credentials"}),
            None,
        )
        .await;
        let opened = off.open().await;
        assert!(opened["result"]["_meta"]["tandrio"].get("models").is_none());
        let before = public_config(&off.state().await);
        let denied = off
            .call(
                "session/set_model",
                json!({"sessionId":off.session,"modelId":"raw-model"}),
                Some(-32601),
            )
            .await;
        let after = public_config(&off.state().await);
        assert_eq!(before, after);
        report.record(
            denied,
            "Capability/legacy-not-negotiated",
            json!({"before":before,"after":after}),
        );
        off.finish().await;
    }
    models.stop().await;
    report
}

async fn provider_cases(capture: &mut Capture, models: &Models, report: &mut Report) {
    let malformed = capture
        .call(
            "providers/list",
            bad_empty_struct(capture.flavor, "providers/list"),
            Some(-32602),
        )
        .await;
    report.record(
        malformed,
        "InvalidParams/list-shape",
        json!({"discovery_requests":models.hits()}),
    );
    let before = capture.rig.gateway().catalog().snapshot();
    let hits = models.hits();
    let bad = capture
        .call(
            "providers/set",
            json!({
                "providerId":"overlay","apiType":"azure","baseUrl":models.base
            }),
            Some(-32602),
        )
        .await;
    let after = capture.rig.gateway().catalog().snapshot();
    assert_eq!(before.overrides.len(), after.overrides.len());
    assert_eq!(before.disabled, after.disabled);
    assert_eq!(before.models, after.models);
    assert_eq!(models.hits(), hits);
    report.record(
        bad,
        "InvalidParams/no-overlay-or-discovery",
        json!({"overlays":after.overrides.len(),"discovery_requests":hits}),
    );

    let installed = capture
        .call(
            "providers/set",
            json!({
                "providerId":"overlay","apiType":"openai","baseUrl":models.base,
                "headers":{"x-overlay-canary":OVERLAY_SECRET}
            }),
            None,
        )
        .await;
    let snapshot = capture.rig.gateway().catalog().snapshot();
    assert_eq!(models.hits(), hits + 1);
    assert_eq!(
        snapshot.models.get("overlay").unwrap(),
        &vec!["model-a".to_owned(), "model-b".to_owned()]
    );
    let selected = snapshot.overrides.get("overlay").unwrap();
    assert_eq!(selected.api_type, "chat_completions");
    assert_eq!(selected.base_url, models.base);
    assert_eq!(
        selected.headers.pairs(),
        &[("x-overlay-canary".to_owned(), OVERLAY_SECRET.to_owned())]
    );
    assert!(capture.auth.has_grant("overlay"));
    drop(
        capture
            .auth
            .begin_turn(&scope("overlay"))
            .expect("discovered provider is really authorized"),
    );
    {
        let requests = models.requests.lock().unwrap();
        let request = requests.last().unwrap().to_lowercase();
        assert!(request.starts_with("get /v1/models "));
        assert!(request.contains(&format!(
            "x-overlay-canary: {}",
            OVERLAY_SECRET.to_lowercase()
        )));
    }
    report.record(installed, "Success/real-models-discovery-and-overlay", json!({
        "provider":"overlay","models":snapshot.models["overlay"],"discovery_requests":models.hits()
    }));

    let listed = capture.call("providers/list", json!({}), None).await;
    let row = listed.response["result"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["providerId"] == "overlay")
        .unwrap();
    assert!(row["current"].is_object());
    assert!(listed.response.to_string().contains(acp::REDACTED_BASE_URL));
    assert!(!listed.response.to_string().contains(&models.base));
    assert!(!listed.response.to_string().contains(OVERLAY_SECRET));
    report.record(
        listed,
        "Success/public-list-redaction-probe",
        json!({"provider":"overlay","current":"redacted"}),
    );

    let bad = capture
        .call("providers/disable", json!({"providerId":""}), Some(-32602))
        .await;
    assert!(!capture.auth.is_disabled("overlay"));
    report.record(
        bad,
        "InvalidParams/empty-provider-preserves-state",
        json!({"provider":"overlay","disabled":capture.auth.is_disabled("overlay")}),
    );
    let disabled = capture
        .call("providers/disable", json!({"providerId":"overlay"}), None)
        .await;
    assert!(capture.auth.is_disabled("overlay"));
    assert!(capture
        .rig
        .gateway()
        .catalog()
        .snapshot()
        .disabled
        .contains("overlay"));
    assert!(capture.auth.begin_turn(&scope("overlay")).is_err());
    drop(
        capture
            .auth
            .begin_turn(&scope("named"))
            .expect("other provider remains authorized"),
    );
    let public = capture
        .call("providers/list", json!({}), None)
        .await
        .response;
    let row = public["result"]["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["providerId"] == "overlay")
        .unwrap();
    assert!(row["current"].is_null());
    report.record(
        disabled,
        "Success/disabled-policy-rejects-next-permit",
        json!({
            "provider":"overlay","current":null,"other_provider":"named"
        }),
    );
}

async fn configuration_cases(capture: &mut Capture, opened: &Value, report: &mut Report) {
    let session = capture.session.clone().unwrap();
    let options = &opened["result"]["configOptions"];
    assert_eq!(mode(options, capture.flavor)["currentValue"], "default");
    let selected = mode(options, capture.flavor)["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["value"] == "accept-edits")
        .unwrap()["value"]
        .clone();
    let before = capture.state().await;
    let changed = capture
        .call(
            "session/set_config_option",
            json!({
                "sessionId":session,"configId":"mode","type":"id","value":selected
            }),
            None,
        )
        .await;
    let after = capture.state().await;
    assert_eq!(after.mode, PermissionMode::AcceptEdits);
    assert!(after.revision > before.revision);
    assert_eq!(
        mode(&changed.response["result"]["configOptions"], capture.flavor)["currentValue"],
        selected
    );
    report.record(
        changed,
        "Success/actor-config-commit-and-readback",
        json!({"before":public_config(&before),"after":public_config(&after)}),
    );
    let before = public_config(&after);
    let invalid = capture
        .call(
            "session/set_config_option",
            json!({
                "sessionId":session,"configId":"not-advertised","type":"id","value":"missing"
            }),
            Some(-32602),
        )
        .await;
    let after = public_config(&capture.state().await);
    assert_eq!(before, after);
    report.record(
        invalid,
        "InvalidParams/no-config-commit",
        json!({"before":before,"after":after}),
    );

    if capture.flavor == ProtocolFlavor::V1 {
        assert!(opened["result"]["modes"]["availableModes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|mode| mode["id"] == "default"));
        let before = capture.state().await;
        let changed = capture
            .call(
                "session/set_mode",
                json!({"sessionId":session,"modeId":"default"}),
                None,
            )
            .await;
        let after = capture.state().await;
        assert_eq!(after.mode, PermissionMode::Default);
        assert!(after.revision > before.revision);
        report.record(
            changed,
            "Success/legacy-mode-commits-shared-state",
            json!({"before":public_config(&before),"after":public_config(&after)}),
        );
        let before = public_config(&after);
        let invalid = capture
            .call(
                "session/set_mode",
                json!({"sessionId":session,"modeId":"not-advertised"}),
                Some(-32602),
            )
            .await;
        assert_eq!(before, public_config(&capture.state().await));
        report.record(
            invalid,
            "InvalidParams/legacy-mode",
            json!({"state":before}),
        );

        let models = &opened["result"]["_meta"]["tandrio"]["models"];
        let current = models["currentModelId"].as_str().unwrap();
        let other = models["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["modelId"].as_str() != Some(current))
            .unwrap()["modelId"]
            .as_str()
            .unwrap();
        assert!(other.starts_with("nb1:"));
        let before = capture.state().await;
        let changed = capture
            .call(
                "session/set_model",
                json!({"sessionId":session,"modelId":other}),
                None,
            )
            .await;
        let after = capture.state().await;
        assert_ne!(before.route.model_id, after.route.model_id);
        assert_eq!(after.route.model_id, "model-b");
        assert!(after.revision > before.revision);
        report.record(
            changed,
            "Success/advertised-legacy-id-commits-model",
            json!({"before":public_config(&before),"after":public_config(&after)}),
        );
        let before = public_config(&after);
        let invalid = capture
            .call(
                "session/set_model",
                json!({"sessionId":session,"modelId":"raw-model"}),
                Some(-32602),
            )
            .await;
        assert_eq!(before, public_config(&capture.state().await));
        report.record(
            invalid,
            "InvalidParams/legacy-model-id",
            json!({"state":before}),
        );
    }
}

/// Isolated spec regression: valid resource syntax, absent identity. This must
/// remain RED if the router returns invalid-params instead of resource-not-found.
pub async fn unknown_session_contract(flavor: ProtocolFlavor, method: &str) {
    let models = Models::start().await;
    let mut capture = Capture::start(flavor, &models.base).await;
    capture.initialize(flavor == ProtocolFlavor::V1).await;
    capture
        .call(
            login(flavor),
            json!({"methodId":"configured_credentials"}),
            None,
        )
        .await;
    let opened = capture.open().await;
    let before = public_config(&capture.state().await);
    let path = capture
        .rig
        .gateway()
        .lifecycle()
        .session(capture.session.as_ref().unwrap())
        .unwrap()
        .handle()
        .session_path();
    let history = std::fs::read(&path).unwrap();
    let missing = "00000000-0000-4000-8000-000000000001";
    let params = match method {
        "session/prompt" => {
            json!({"sessionId":missing,"prompt":[{"type":"text","text":"must-not-insert"}]})
        }
        "session/set_mode" => json!({"sessionId":missing,"modeId":"default"}),
        "session/set_model" => json!({
            "sessionId":missing,"modelId":opened["result"]["_meta"]["tandrio"]["models"]["currentModelId"]
        }),
        "session/set_config_option" => {
            json!({"sessionId":missing,"configId":"mode","type":"id","value":"default"})
        }
        _ => panic!("unsupported isolated regression"),
    };
    capture.call(method, params, Some(-32002)).await;
    assert_eq!(capture.rig.session_count(), 1);
    assert_eq!(before, public_config(&capture.state().await));
    assert_eq!(history, std::fs::read(path).unwrap());
    capture.finish().await;
    models.stop().await;
}
