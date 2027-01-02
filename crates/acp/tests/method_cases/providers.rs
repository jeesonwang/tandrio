//! Fresh network-free provider scenes shared by standalone and combined reports.
//! No raw fixture or synthetic replacement is registered as positive evidence.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use acp::{AuthError, CredentialSource, CredentialState, ProtocolFlavor};
use protocol::{ApiBackend, AuthScheme, ProviderScope};
use sampler::{SamplerConfig, SamplingAccess};
use serde_json::{json, Value};

use crate::common::runtime::AcpTestRig;
use crate::method_executor::{
    await_response_written, Dimension, Direction, ExecutionCoverage, LockedNaContract, MethodKey,
    NotApplicable, Observed, ProviderCase, ProviderSnapshot, RpcId, RpcLedger,
};

const TARGET: &str = "named";
const MODEL: &str = "provider-model";
const BASE: &str = "https://provider-fixture.invalid/v1";
const CANARY: &str = "TASK7AE_SYNTHETIC_CREDENTIAL_CANARY";

struct MemorySource(CredentialState, AtomicUsize);
impl CredentialSource for MemorySource {
    fn reload(&self, id: &str) -> Result<CredentialState, AuthError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        if id == TARGET {
            Ok(self.0.clone())
        } else {
            Err(AuthError::InvalidProvider)
        }
    }
    fn known_providers(&self) -> Result<Vec<String>, AuthError> {
        Ok(vec![TARGET.into()])
    }
}

fn source() -> (Arc<MemorySource>, ProviderScope) {
    let scope = ProviderScope::new(ApiBackend::ChatCompletions, TARGET, MODEL);
    let config = SamplerConfig {
        base_url: BASE.into(),
        api_key: Some(CANARY.into()),
        model: MODEL.into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: vec![],
        header_values: Default::default(),
        command_cwd: None,
        query_params: vec![],
        context_window: 64_000,
        context_window_overridden: true,
        max_completion_tokens: 2_048,
        max_completion_tokens_overridden: true,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: false,
        accepts_images: false,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        generation: 0,
        provider_scope: scope.clone(),
    };
    (
        Arc::new(MemorySource(
            CredentialState::new(TARGET, vec![config]).unwrap(),
            AtomicUsize::new(0),
        )),
        scope,
    )
}

fn actual_ledger(rig: &AcpTestRig) -> RpcLedger {
    let mut ledger = RpcLedger::default();
    for frame in rig.captured_sent_frames().expect("complete real input") {
        ledger.observe(Direction::ClientToAgent, frame);
    }
    for frame in &rig.trace().frames {
        ledger.observe(Direction::AgentToClient, frame.clone());
    }
    ledger
}

async fn exchange(rig: &mut AcpTestRig, id: &RpcId, method: &str, params: Value) -> Value {
    rig.send_value(json!({"jsonrpc":"2.0","id":id.value(),"method":method,"params":params}))
        .await;
    let response = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(frame) = rig.trace().frames.iter().find(|frame| {
                frame.get("id") == Some(&id.value())
                    && (frame.get("result").is_some() || frame.get("error").is_some())
            }) {
                break frame.clone();
            }
            assert!(!rig.trace().closed, "EOF before selected provider response");
            rig.receive_frames().await;
        }
    })
    .await
    .expect("actual provider response deadline");
    await_response_written(&rig.gateway(), id)
        .await
        .expect("own typed Written");
    response
}

fn success(response: &Value) {
    assert!(response.get("error").is_none());
    assert!(response["result"].is_object());
}

fn listed(version: u32, response: &Value, enabled: bool) {
    success(response);
    if version == 1 {
        let _: agent_client_protocol_schema::v1::ListProvidersResponse =
            serde_json::from_value(response["result"].clone()).unwrap();
    } else {
        let _: agent_client_protocol_schema::v2::ListProvidersResponse =
            serde_json::from_value(response["result"].clone()).unwrap();
    }
    let rows = response["result"]["providers"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["providerId"], TARGET);
    assert_eq!(row["required"], false);
    assert_eq!(row["supported"], json!(["openai"]));
    if enabled {
        assert_eq!(
            row["current"],
            json!({"apiType":"openai","baseUrl":acp::REDACTED_BASE_URL})
        );
    } else {
        assert!(row["current"].is_null());
    }
    let serialized = response.to_string();
    assert!(!serialized.contains(BASE));
    assert!(!serialized.contains(CANARY));
}

struct ProviderRequest<'a> {
    id: RpcId,
    method: &'a str,
    params: Value,
    dimension: Dimension,
}

async fn actual_case(
    rig: &mut AcpTestRig,
    scope: &ProviderScope,
    source: &MemorySource,
    previous: &RpcId,
    request: ProviderRequest<'_>,
) -> ProviderCase {
    let ProviderRequest {
        id,
        method,
        params,
        dimension,
    } = request;
    let before = ProviderSnapshot::capture(rig, previous).await.unwrap();
    let reads_before_request = source.1.load(Ordering::SeqCst);
    let response = exchange(rig, &id, method, params).await;
    if method == "providers/set" {
        assert_eq!(source.1.load(Ordering::SeqCst), reads_before_request);
    }
    if dimension == Dimension::InvalidParams {
        assert_eq!(response["error"]["code"], -32602);
        assert!(response.get("result").is_none());
    } else {
        success(&response);
        if method == "providers/list" {
            listed(
                rig.protocol_flavor().version(),
                &response,
                !rig.gateway().catalog().snapshot().disabled.contains(TARGET),
            );
        }
    }
    let after = ProviderSnapshot::capture(rig, &id).await.unwrap();
    let permit = after.probe_permit(rig, scope).unwrap();
    ProviderCase {
        method: MethodKey::new(rig.protocol_flavor().version(), "agent", method, "request"),
        dimension,
        id,
        before,
        after,
        permit,
        followup: None,
    }
}

async fn initialized(flavor: ProtocolFlavor, source: Arc<MemorySource>) -> AcpTestRig {
    let mut rig = AcpTestRig::start(flavor).await;
    rig.gateway().install_auth(source, TARGET).unwrap();
    rig.capture_sent_frames();
    let response = rig.initialize().await;
    assert_eq!(response["result"]["protocolVersion"], flavor.version());
    await_response_written(&rig.gateway(), &RpcId::String("init-1".into()))
        .await
        .unwrap();
    rig
}

async fn finish(mut rig: AcpTestRig) {
    actual_ledger(&rig).validate().unwrap();
    rig.close_client().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !rig.trace().closed {
            rig.collect().await;
        }
    })
    .await
    .expect("actual EOF");
    actual_ledger(&rig)
        .validate()
        .expect("provider exchanges through EOF");
    rig.join_agent().await;
    assert!(rig.observed_clean_eof());
    assert_eq!(
        rig.gateway().control().termination(),
        Some(agent_client_protocol::TransportTermination::Closed)
    );
}

pub async fn record_provider_cases(flavor: ProtocolFlavor, coverage: &mut ExecutionCoverage) {
    let version = flavor.version();
    let contract = match flavor {
        ProtocolFlavor::V1 => LockedNaContract::V1ListProvidersNoResource,
        ProtocolFlavor::V2 => LockedNaContract::V2ListProvidersNoResource,
    };
    let list = MethodKey::new(version, "agent", "providers/list", "request");
    coverage.register(list.clone());
    coverage
        .record_not_applicable(
            NotApplicable::from_locked_contract(list, Dimension::UnknownResource, Some(contract))
                .expect("locked ListProvidersRequest schema defines no resource selector"),
        )
        .unwrap();
    let (source, scope) = source();
    let mut rig = initialized(flavor, source.clone()).await;
    let auth = rig.gateway().auth().unwrap();
    let login = RpcId::String(format!("provider-v{version}-login"));
    let login_method = if version == 1 {
        "authenticate"
    } else {
        "auth/login"
    };
    success(
        &exchange(
            &mut rig,
            &login,
            login_method,
            json!({"methodId":"configured_credentials"}),
        )
        .await,
    );
    drop(
        auth.begin_turn(&scope)
            .expect("real authorized named permit"),
    );
    let mut previous = login;
    let mut cases = Vec::new();
    for (index, (method, params, dimension)) in [
        ("providers/list", json!({}), Dimension::Success),
        ("providers/list", json!([{}, {}]), Dimension::InvalidParams),
        (
            "providers/set",
            json!({"providerId":"overlay","apiType":"azure","baseUrl":BASE}),
            Dimension::InvalidParams,
        ),
        (
            "providers/disable",
            json!({"providerId":""}),
            Dimension::InvalidParams,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = if index % 2 == 0 {
            RpcId::String(format!("provider-v{version}-step-{index}"))
        } else {
            RpcId::Number(-100 - index as i64)
        };
        let case = actual_case(
            &mut rig,
            &scope,
            &source,
            &previous,
            ProviderRequest {
                id,
                method,
                params,
                dimension,
            },
        )
        .await;
        previous = case.id.clone();
        cases.push(case);
    }
    // A real string/number collision pair exercises typed request identity.
    let typed_string = actual_case(
        &mut rig,
        &scope,
        &source,
        &previous,
        ProviderRequest {
            id: RpcId::String("52".into()),
            method: "providers/list",
            params: json!({}),
            dimension: Dimension::Success,
        },
    )
    .await;
    let typed_number = actual_case(
        &mut rig,
        &scope,
        &source,
        &typed_string.id,
        ProviderRequest {
            id: RpcId::Number(52),
            method: "providers/list",
            params: json!({}),
            dimension: Dimension::Success,
        },
    )
    .await;
    let mut disabled = actual_case(
        &mut rig,
        &scope,
        &source,
        &typed_number.id,
        ProviderRequest {
            id: RpcId::String(format!("provider-v{version}-disable")),
            method: "providers/disable",
            params: json!({"providerId":TARGET}),
            dimension: Dimension::Success,
        },
    )
    .await;
    let followup = actual_case(
        &mut rig,
        &scope,
        &source,
        &disabled.id,
        ProviderRequest {
            id: RpcId::Number(-200),
            method: "providers/list",
            params: json!({}),
            dimension: Dimension::Success,
        },
    )
    .await;
    disabled.followup = Some(Box::new(followup));
    cases.push(disabled);
    let ledger = actual_ledger(&rig);

    // Another real rig remains ungranted. Its actual list succeeds but must not
    // prove this batch's grant-preserving or grant-retaining disable contracts.
    let mut ungranted = initialized(flavor, source.clone()).await;
    let foreign = actual_case(
        &mut ungranted,
        &scope,
        &source,
        &RpcId::String("init-1".into()),
        ProviderRequest {
            id: RpcId::String("ungranted-list".into()),
            method: "providers/list",
            params: json!({}),
            dimension: Dimension::Success,
        },
    )
    .await;
    assert!(
        Observed::provider_written(&ungranted, &actual_ledger(&ungranted), foreign.clone())
            .await
            .is_err()
    );
    assert!(
        Observed::provider_written(&rig, &ledger, typed_string.clone())
            .await
            .is_ok()
    );
    assert!(
        Observed::provider_written(&rig, &ledger, typed_number.clone())
            .await
            .is_ok()
    );
    typed_string
        .assert_binding_controls(&rig, &ledger, &typed_number, &foreign)
        .await;
    for case in &cases {
        case.assert_effect_controls(&rig, &ledger, &foreign.permit, &cases[0].permit)
            .await;
    }

    let mut zero_recorded = std::collections::BTreeSet::new();
    for case in cases {
        let key = case.method.clone();
        let proof = Observed::provider_written(&rig, &ledger, case)
            .await
            .expect("own provider state and Written");
        coverage.register(key.clone());
        if zero_recorded.insert(key) {
            coverage
                .record_not_applicable(NotApplicable::request_zero_response(&proof).unwrap())
                .unwrap();
        }
        coverage.record(proof).unwrap();
    }
    finish(ungranted).await;
    finish(rig).await;
}
