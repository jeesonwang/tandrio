//! Same-connection v1 auth evidence using only an in-memory credential source.

use std::sync::Arc;
use std::time::Duration;

use acp::{AuthError, CredentialSource, CredentialState, ProtocolFlavor};
use agent_client_protocol::JsonRpcMessage;
use protocol::{ApiBackend, AuthScheme, ProviderScope};
use sampler::SamplerConfig;
use serde_json::{json, Value};

use crate::common::runtime::AcpTestRig;
use crate::method_executor::{
    await_response_written, AuthCase, AuthSnapshot, Dimension, Direction, EvidenceError,
    ExecutionCoverage, LockedNaContract, LogoutInvalidControls, MethodKey, NotApplicable, Observed,
    RpcId, RpcLedger,
};

const TARGET: &str = "auth-fixture";
const MODEL: &str = "fixture-model";

struct MemorySource(CredentialState);

impl CredentialSource for MemorySource {
    fn reload(&self, id: &str) -> Result<CredentialState, AuthError> {
        if id == TARGET {
            Ok(self.0.clone())
        } else {
            Err(AuthError::InvalidProvider)
        }
    }

    fn known_providers(&self) -> Result<Vec<String>, AuthError> {
        Ok(vec![TARGET.to_owned()])
    }
}

fn source() -> (Arc<MemorySource>, ProviderScope) {
    let scope = ProviderScope::new(ApiBackend::ChatCompletions, TARGET, MODEL);
    let config = SamplerConfig {
        base_url: "https://configured.example/v1".into(),
        api_key: None,
        model: MODEL.into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::None,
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
        )),
        scope,
    )
}

async fn start_rig(source: Arc<MemorySource>) -> AcpTestRig {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    let auth = rig.gateway().install_auth(source, TARGET).unwrap();
    assert!(Arc::ptr_eq(&auth, &rig.gateway().auth().unwrap()));
    rig.capture_sent_frames();
    let initialized = rig.initialize().await;
    assert_eq!(initialized["result"]["protocolVersion"], 1);
    rig
}

fn actual_ledger(rig: &AcpTestRig) -> RpcLedger {
    let mut ledger = RpcLedger::default();
    for frame in rig
        .captured_sent_frames()
        .expect("complete real input capture")
    {
        ledger.observe(Direction::ClientToAgent, frame);
    }
    for frame in &rig.trace().frames {
        ledger.observe(Direction::AgentToClient, frame.clone());
    }
    ledger
}

async fn received_exchange(rig: &mut AcpTestRig, id: &RpcId, method: &str, params: Value) -> Value {
    rig.send_value(json!({"jsonrpc":"2.0", "id": id.value(), "method":method, "params":params}))
        .await;
    let response = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(response) = rig.trace().frames.iter().find(|frame| {
                frame.get("id") == Some(&id.value())
                    && (frame.get("result").is_some() || frame.get("error").is_some())
            }) {
                break response.clone();
            }
            rig.receive_frames().await;
            assert!(
                !rig.trace().closed,
                "connection closed before auth response"
            );
        }
    })
    .await
    .expect("actual auth response deadline");
    await_response_written(&rig.gateway(), id)
        .await
        .expect("actual response Written");
    response
}

async fn exchange(rig: &mut AcpTestRig, id: &RpcId, method: &str, params: Value) {
    let response = received_exchange(rig, id, method, params).await;
    assert!(response.get("error").is_none() && response["result"].is_object());
}

// The protocol parser and real peer must agree on this precise malformed
// empty-struct shape. null and tolerant _meta values are valid, not candidates.
async fn malformed_logout_case(
    rig: &mut AcpTestRig,
    scope: &ProviderScope,
    previous: &RpcId,
    id: RpcId,
) -> (AuthCase, AuthSnapshot) {
    let version = rig.protocol_flavor().version();
    let method = if version == 1 {
        "logout"
    } else {
        "auth/logout"
    };
    let params = json!([{}, {}]);
    let error = if version == 1 {
        agent_client_protocol_schema::v1::ClientRequest::parse_message(method, &params).unwrap_err()
    } else {
        agent_client_protocol_schema::v2::ClientRequest::parse_message(method, &params).unwrap_err()
    };
    assert_eq!(error.code, agent_client_protocol::ErrorCode::InvalidParams);
    let before = AuthSnapshot::capture(rig, Some(previous)).await.unwrap();
    let response = received_exchange(rig, &id, method, params).await;
    assert_eq!(response["id"], id.value());
    assert_eq!(response["error"]["code"], -32602);
    assert!(response.get("result").is_none());
    let after = AuthSnapshot::capture(rig, Some(&id)).await.unwrap();
    let alternate = AuthSnapshot::capture(rig, Some(previous)).await.unwrap();
    let permit = after.probe_permit(rig, scope).unwrap();
    (
        AuthCase {
            method: MethodKey::new(version, "agent", method, "request"),
            id,
            before,
            after,
            permit,
        },
        alternate,
    )
}

struct LogoutCases {
    rejected: AuthCase,
    alternate: AuthSnapshot,
    active_login: AuthCase,
    typed_string: AuthCase,
    typed_number: AuthCase,
}

async fn authenticated_logout_cases(
    rig: &mut AcpTestRig,
    scope: &ProviderScope,
    previous: &RpcId,
) -> (Observed, LogoutCases) {
    let version = rig.protocol_flavor().version();
    let login = if version == 1 {
        "authenticate"
    } else {
        "auth/login"
    };
    let id = RpcId::String(format!("active-unadvertised-v{version}-login"));
    let before = AuthSnapshot::capture(rig, Some(previous)).await.unwrap();
    let response = received_exchange(rig, &id, login, json!({"methodId":"not-advertised"})).await;
    assert_eq!(response["error"]["code"], -32602);
    let after = AuthSnapshot::capture(rig, Some(&id)).await.unwrap();
    let permit = after.probe_permit(rig, scope).unwrap();
    let active_login = AuthCase {
        method: MethodKey::new(version, "agent", login, "request"),
        id,
        before,
        after,
        permit,
    };
    let (rejected, alternate) = malformed_logout_case(
        rig,
        scope,
        &active_login.id,
        RpcId::String(format!("malformed-v{version}-logout")),
    )
    .await;
    let observed = Observed::logout_invalid_params(rig, &actual_ledger(rig), rejected.clone())
        .await
        .expect("actual malformed logout preserves active grant and issues next permit");
    // These same-method, same-code actual exchanges are rejection controls only.
    let (typed_string, _) =
        malformed_logout_case(rig, scope, &rejected.id, RpcId::String("52".into())).await;
    let (typed_number, _) =
        malformed_logout_case(rig, scope, &typed_string.id, RpcId::Number(52)).await;
    (
        observed,
        LogoutCases {
            rejected,
            alternate,
            active_login,
            typed_string,
            typed_number,
        },
    )
}

struct LogoutExistingCases<'a> {
    login: &'a AuthCase,
    logout: &'a AuthCase,
    unadvertised_login: &'a AuthCase,
}

async fn logout_invalid_with_controls(
    rig: &mut AcpTestRig,
    source: &Arc<MemorySource>,
    scope: &ProviderScope,
    cases: &LogoutCases,
    existing: LogoutExistingCases<'_>,
) {
    let version = rig.protocol_flavor().version();
    let mut other = if version == 1 {
        start_rig(Arc::clone(source)).await
    } else {
        start_v2_rig(Arc::clone(source)).await
    };
    let login = RpcId::String("foreign-logout-login".into());
    exchange(
        &mut other,
        &login,
        &existing.login.method.method,
        json!({"methodId":"configured_credentials"}),
    )
    .await;
    let (foreign, _) = malformed_logout_case(
        &mut other,
        scope,
        &login,
        RpcId::String("foreign-malformed-logout".into()),
    )
    .await;
    let (ungranted, _) = malformed_logout_case(
        rig,
        scope,
        &existing.unadvertised_login.id,
        RpcId::String(format!("ungranted-v{version}-logout")),
    )
    .await;
    cases
        .rejected
        .assert_logout_invalid_params_controls(
            rig,
            &actual_ledger(rig),
            LogoutInvalidControls {
                alternate: &cases.alternate,
                foreign: &foreign,
                successful_login: existing.login,
                successful_logout: existing.logout,
                ungranted_logout: &ungranted,
                unadvertised_login: existing.unadvertised_login,
                active_login: &cases.active_login,
                typed_string_logout: &cases.typed_string,
                typed_number_logout: &cases.typed_number,
            },
        )
        .await;
    close(other).await;
}

async fn close(mut rig: AcpTestRig) {
    rig.close_client().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !rig.trace().closed {
            rig.collect().await;
        }
    })
    .await
    .expect("auth test EOF");
    assert!(rig.observed_clean_eof());
    actual_ledger(&rig)
        .validate()
        .expect("auth exchanges through EOF");
    rig.join_agent().await;
}

async fn missing_initialize_is_not_an_advertisement(source: Arc<MemorySource>) {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V1).await;
    rig.gateway().install_auth(source, TARGET).unwrap();
    rig.capture_sent_frames();
    let before = AuthSnapshot::capture(&rig, None).await.unwrap();
    let id = RpcId::String("without-initialize".into());
    rig.send_value(json!({
        "jsonrpc":"2.0", "id":id.value(), "method":"authenticate",
        "params":{"methodId":"configured_credentials"}
    }))
    .await;
    let response =
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(response) = rig.trace().frames.iter().find(|frame| {
                    frame.get("id") == Some(&id.value()) && frame.get("error").is_some()
                }) {
                    break response.clone();
                }
                assert!(!rig.trace().closed, "closed before startup rejection");
                rig.receive_frames().await;
            }
        })
        .await
        .expect("actual startup rejection deadline");
    assert_eq!(response["error"]["code"], -32600);
    assert!(matches!(
        before
            .require_v1_advertised_method(&rig, &actual_ledger(&rig), &id)
            .await,
        Err(EvidenceError::UnnegotiatedProtocol)
    ));
    // Startup errors may not have a normal response ticket; the actual frame
    // and clean EOF are the only things asserted for this negative control.
    close(rig).await;
}

/// One real v1 batch retains two Success observations and a separate rejected
/// login proof. Rejection controls never enter the returned observations.
async fn v1_auth_evidence() -> (Vec<Observed>, Observed, Observed) {
    let (source, scope) = source();
    let mut rig = start_rig(Arc::clone(&source)).await;
    let init = RpcId::String("init-1".into());
    let login = RpcId::String("41".into());
    let before_login = AuthSnapshot::capture(&rig, None).await.unwrap();
    exchange(
        &mut rig,
        &login,
        "authenticate",
        json!({"methodId":"configured_credentials"}),
    )
    .await;
    let after_login = AuthSnapshot::capture(&rig, Some(&login)).await.unwrap();
    let after_wrong_ticket = AuthSnapshot::capture(&rig, Some(&init)).await.unwrap();
    let granted = after_login.probe_permit(&rig, &scope).unwrap();
    let login_case = AuthCase {
        method: MethodKey::new(1, "agent", "authenticate", "request"),
        id: login.clone(),
        before: before_login,
        after: after_login,
        permit: granted,
    };
    let ledger = actual_ledger(&rig);
    let mut wrong_version = login_case.clone();
    wrong_version.method.version = 2;
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_version).await,
        Err(EvidenceError::WrongProtocolFlavor)
    ));
    let mut wrong_id = login_case.clone();
    wrong_id.id = RpcId::Number(41);
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_id).await,
        Err(EvidenceError::MissingOrRepeatedRequest)
    ));
    let mut wrong_ticket = login_case.clone();
    wrong_ticket.after = after_wrong_ticket;
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_ticket).await,
        Err(EvidenceError::WrittenNotConfirmed)
    ));
    let other = start_rig(Arc::clone(&source)).await;
    let other_snapshot = AuthSnapshot::capture(&other, Some(&init)).await.unwrap();
    let mut wrong_connection = login_case.clone();
    wrong_connection.after = other_snapshot;
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_connection).await,
        Err(EvidenceError::WrongConnection)
    ));
    close(other).await;
    let login_observed = Observed::auth_success(&rig, &ledger, login_case.clone())
        .await
        .expect("real v1 login exchange and grant");

    // A second real login succeeds on wire but does not newly grant anything.
    let repeat = RpcId::String("repeat-login".into());
    let before_repeat = AuthSnapshot::capture(&rig, Some(&login)).await.unwrap();
    exchange(
        &mut rig,
        &repeat,
        "authenticate",
        json!({"methodId":"configured_credentials"}),
    )
    .await;
    let after_repeat = AuthSnapshot::capture(&rig, Some(&repeat)).await.unwrap();
    let repeat_permit = after_repeat.probe_permit(&rig, &scope).unwrap();
    let repeat_case = AuthCase {
        method: MethodKey::new(1, "agent", "authenticate", "request"),
        id: repeat.clone(),
        before: before_repeat,
        after: after_repeat,
        permit: repeat_permit,
    };
    assert!(matches!(
        Observed::auth_success(&rig, &actual_ledger(&rig), repeat_case).await,
        Err(EvidenceError::WrongEffect { ref effect, .. }) if effect == "AuthTransition"
    ));

    let (logout_invalid, logout_cases) =
        authenticated_logout_cases(&mut rig, &scope, &repeat).await;
    let logout = RpcId::Number(41);
    let before_logout = AuthSnapshot::capture(&rig, Some(&repeat)).await.unwrap();
    exchange(&mut rig, &logout, "logout", json!({})).await;
    let after_logout = AuthSnapshot::capture(&rig, Some(&logout)).await.unwrap();
    let denied = after_logout.probe_permit(&rig, &scope).unwrap();
    let logout_case = AuthCase {
        method: MethodKey::new(1, "agent", "logout", "request"),
        id: logout.clone(),
        before: before_logout,
        after: after_logout,
        permit: denied,
    };
    let logout_observed = Observed::auth_success(&rig, &actual_ledger(&rig), logout_case.clone())
        .await
        .expect("real v1 logout exchange and revoked new permit");

    // A second real logout succeeds on wire but no target grant was revoked.
    let repeat_logout = RpcId::String("repeat-logout".into());
    let before_repeat = AuthSnapshot::capture(&rig, Some(&logout)).await.unwrap();
    exchange(&mut rig, &repeat_logout, "logout", json!({})).await;
    let after_repeat = AuthSnapshot::capture(&rig, Some(&repeat_logout))
        .await
        .unwrap();
    let repeat_permit = after_repeat.probe_permit(&rig, &scope).unwrap();
    let repeat_case = AuthCase {
        method: MethodKey::new(1, "agent", "logout", "request"),
        id: repeat_logout,
        before: before_repeat,
        after: after_repeat,
        permit: repeat_permit,
    };
    assert!(matches!(
        Observed::auth_success(&rig, &actual_ledger(&rig), repeat_case).await,
        Err(EvidenceError::WrongEffect { ref effect, .. }) if effect == "AuthTransition"
    ));
    // This is a real rejected request for a method absent from the actual
    // initialize advertisement. It exercises the validator directly; it is
    // not a forged successful exchange or a recorded Success observation.
    let unlisted = RpcId::String("unlisted-auth-method".into());
    let before_unlisted = AuthSnapshot::capture(&rig, None).await.unwrap();
    let denied = received_exchange(
        &mut rig,
        &unlisted,
        "authenticate",
        json!({"methodId":"not-advertised"}),
    )
    .await;
    assert_eq!(denied["error"]["code"], -32602);
    assert!(matches!(
        before_unlisted
            .require_v1_advertised_method(&rig, &actual_ledger(&rig), &unlisted)
            .await,
        Err(EvidenceError::AuthMethodNotAdvertised)
    ));
    let after_unlisted = AuthSnapshot::capture(&rig, Some(&unlisted)).await.unwrap();
    let alternate = AuthSnapshot::capture(&rig, Some(&logout)).await.unwrap();
    let permit = after_unlisted.probe_permit(&rig, &scope).unwrap();
    let invalid_case = AuthCase {
        method: MethodKey::new(1, "agent", "authenticate", "request"),
        id: unlisted,
        before: before_unlisted,
        after: after_unlisted,
        permit,
    };
    let invalid = auth_invalid_with_controls(
        &mut rig,
        &source,
        &scope,
        invalid_case.clone(),
        alternate,
        &login_case,
    )
    .await;
    logout_invalid_with_controls(
        &mut rig,
        &source,
        &scope,
        &logout_cases,
        LogoutExistingCases {
            login: &login_case,
            logout: &logout_case,
            unadvertised_login: &invalid_case,
        },
    )
    .await;
    close(rig).await;
    missing_initialize_is_not_an_advertisement(source).await;
    (
        vec![login_observed, logout_observed],
        invalid,
        logout_invalid,
    )
}

pub async fn v1_auth_successes() -> Vec<Observed> {
    v1_auth_evidence().await.0
}

pub async fn record_v1_auth_successes(coverage: &mut ExecutionCoverage) {
    let (observed, invalid, logout_invalid) = v1_auth_evidence().await;
    coverage.register(MethodKey::new(1, "agent", "authenticate", "request"));
    coverage.record(invalid).unwrap();
    assert_eq!(observed.len(), 2);
    for (method, proof) in ["authenticate", "logout"].into_iter().zip(observed) {
        let key = MethodKey::new(1, "agent", method, "request");
        coverage.register(key.clone());
        let zero_response = NotApplicable::request_zero_response(&proof).unwrap();
        coverage.record_not_applicable(zero_response).unwrap();
        coverage.record(proof).unwrap();
        assert!(coverage.has_dimension(&key, Dimension::Success));
        assert!(coverage.has_dimension(&key, Dimension::ZeroResponse));
    }
    coverage
        .record_not_applicable(
            NotApplicable::from_locked_contract(
                MethodKey::new(1, "agent", "logout", "request"),
                Dimension::UnknownResource,
                Some(LockedNaContract::V1LogoutNoResource),
            )
            .unwrap(),
        )
        .unwrap();
    coverage.record(logout_invalid).unwrap();
}

#[tokio::test]
async fn auth_successes_require_real_identity_state_and_written_controls() {
    assert_eq!(v1_auth_successes().await.len(), 2);
}

async fn start_v2_rig(source: Arc<MemorySource>) -> AcpTestRig {
    let mut rig = AcpTestRig::start(ProtocolFlavor::V2).await;
    let auth = rig.gateway().install_auth(source, TARGET).unwrap();
    assert!(Arc::ptr_eq(&auth, &rig.gateway().auth().unwrap()));
    rig.capture_sent_frames();
    let initialized = rig.initialize().await;
    assert_eq!(initialized["result"]["protocolVersion"], 2);
    rig
}

/// Uses actual v2 exchanges and the same private state/receipt measurements as
/// v1. Rejected cases use real alternate IDs, connections and no-op exchanges;
/// receipt-component controls are synthetic substitutions from real receipts.
/// None of the rejected cases is admitted as an observation.
async fn v2_auth_evidence() -> (Vec<Observed>, Observed, Observed) {
    let (source, scope) = source();
    let mut rig = start_v2_rig(Arc::clone(&source)).await;
    let init = RpcId::String("init-1".into());
    let login = RpcId::String("41".into());
    let before_login = AuthSnapshot::capture(&rig, None).await.unwrap();
    exchange(
        &mut rig,
        &login,
        "auth/login",
        json!({"methodId":"configured_credentials"}),
    )
    .await;
    let after_login = AuthSnapshot::capture(&rig, Some(&login)).await.unwrap();
    let after_wrong_ticket = AuthSnapshot::capture(&rig, Some(&init)).await.unwrap();
    let granted = after_login.probe_permit(&rig, &scope).unwrap();
    let login_case = AuthCase {
        method: MethodKey::new(2, "agent", "auth/login", "request"),
        id: login.clone(),
        before: before_login,
        after: after_login,
        permit: granted,
    };
    let ledger = actual_ledger(&rig);
    let login_observed = Observed::auth_success(&rig, &ledger, login_case.clone())
        .await
        .expect("real v2 login exchange and grant");
    let mut wrong_version = login_case.clone();
    wrong_version.method.version = 1;
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_version).await,
        Err(EvidenceError::WrongProtocolFlavor)
    ));
    let mut wrong_id = login_case.clone();
    wrong_id.id = RpcId::Number(41);
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_id).await,
        Err(EvidenceError::MissingOrRepeatedRequest)
    ));
    let (ticket_only, flush_only) = login_case
        .after
        .synthetic_mismatched_written_components(&after_wrong_ticket);
    let mut wrong_ticket = login_case.clone();
    wrong_ticket.after = ticket_only;
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_ticket).await,
        Err(EvidenceError::WrittenNotConfirmed)
    ));
    let mut wrong_flush = login_case.clone();
    wrong_flush.after = flush_only;
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_flush).await,
        Err(EvidenceError::WrittenNotConfirmed)
    ));
    let mut wrong_response_id = login_case.clone();
    wrong_response_id.after = after_wrong_ticket;
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_response_id).await,
        Err(EvidenceError::WrittenNotConfirmed)
    ));
    let other = start_v2_rig(Arc::clone(&source)).await;
    let other_snapshot = AuthSnapshot::capture(&other, Some(&init)).await.unwrap();
    let mut wrong_connection = login_case.clone();
    wrong_connection.after = other_snapshot;
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_connection).await,
        Err(EvidenceError::WrongConnection)
    ));
    close(other).await;

    let repeat = RpcId::String("repeat-v2-login".into());
    let before_repeat = AuthSnapshot::capture(&rig, Some(&login)).await.unwrap();
    exchange(
        &mut rig,
        &repeat,
        "auth/login",
        json!({"methodId":"configured_credentials"}),
    )
    .await;
    let after_repeat = AuthSnapshot::capture(&rig, Some(&repeat)).await.unwrap();
    let repeat_permit = after_repeat.probe_permit(&rig, &scope).unwrap();
    let repeat_case = AuthCase {
        method: MethodKey::new(2, "agent", "auth/login", "request"),
        id: repeat.clone(),
        before: before_repeat,
        after: after_repeat,
        permit: repeat_permit,
    };
    assert!(matches!(
        Observed::auth_success(&rig, &actual_ledger(&rig), repeat_case).await,
        Err(EvidenceError::WrongEffect { ref effect, .. }) if effect == "AuthTransition"
    ));

    let (logout_invalid, logout_cases) =
        authenticated_logout_cases(&mut rig, &scope, &repeat).await;
    let logout = RpcId::Number(41);
    let before_logout = AuthSnapshot::capture(&rig, Some(&repeat)).await.unwrap();
    exchange(&mut rig, &logout, "auth/logout", json!({})).await;
    let after_logout = AuthSnapshot::capture(&rig, Some(&logout)).await.unwrap();
    let after_wrong_logout_ticket = AuthSnapshot::capture(&rig, Some(&repeat)).await.unwrap();
    let denied = after_logout.probe_permit(&rig, &scope).unwrap();
    let logout_case = AuthCase {
        method: MethodKey::new(2, "agent", "auth/logout", "request"),
        id: logout.clone(),
        before: before_logout,
        after: after_logout,
        permit: denied,
    };
    let ledger = actual_ledger(&rig);
    let mut wrong_logout_id = logout_case.clone();
    wrong_logout_id.id = RpcId::String("41".into());
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_logout_id).await,
        Err(EvidenceError::MissingOrRepeatedRequest)
    ));
    let (ticket_only, flush_only) = logout_case
        .after
        .synthetic_mismatched_written_components(&after_wrong_logout_ticket);
    let mut wrong_logout_ticket = logout_case.clone();
    wrong_logout_ticket.after = ticket_only;
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_logout_ticket).await,
        Err(EvidenceError::WrittenNotConfirmed)
    ));
    let mut wrong_logout_flush = logout_case.clone();
    wrong_logout_flush.after = flush_only;
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_logout_flush).await,
        Err(EvidenceError::WrittenNotConfirmed)
    ));
    let mut wrong_logout_response_id = logout_case.clone();
    wrong_logout_response_id.after = after_wrong_logout_ticket;
    assert!(matches!(
        Observed::auth_success(&rig, &ledger, wrong_logout_response_id).await,
        Err(EvidenceError::WrittenNotConfirmed)
    ));
    let logout_observed = Observed::auth_success(&rig, &ledger, logout_case.clone())
        .await
        .expect("real v2 logout exchange and revoked new permit");

    let repeat_logout = RpcId::String("repeat-v2-logout".into());
    let before_repeat = AuthSnapshot::capture(&rig, Some(&logout)).await.unwrap();
    exchange(&mut rig, &repeat_logout, "auth/logout", json!({})).await;
    let after_repeat = AuthSnapshot::capture(&rig, Some(&repeat_logout))
        .await
        .unwrap();
    let repeat_permit = after_repeat.probe_permit(&rig, &scope).unwrap();
    let repeat_case = AuthCase {
        method: MethodKey::new(2, "agent", "auth/logout", "request"),
        id: repeat_logout,
        before: before_repeat,
        after: after_repeat,
        permit: repeat_permit,
    };
    assert!(matches!(
        Observed::auth_success(&rig, &actual_ledger(&rig), repeat_case).await,
        Err(EvidenceError::WrongEffect { ref effect, .. }) if effect == "AuthTransition"
    ));

    let unlisted = RpcId::String("unlisted-v2-auth-method".into());
    let before_unlisted = AuthSnapshot::capture(&rig, None).await.unwrap();
    let response = received_exchange(
        &mut rig,
        &unlisted,
        "auth/login",
        json!({"methodId":"not-advertised"}),
    )
    .await;
    assert_eq!(response["error"]["code"], -32602);
    let after_unlisted = AuthSnapshot::capture(&rig, Some(&unlisted)).await.unwrap();
    let alternate = AuthSnapshot::capture(&rig, Some(&logout)).await.unwrap();
    let permit = after_unlisted.probe_permit(&rig, &scope).unwrap();
    let case = AuthCase {
        method: MethodKey::new(2, "agent", "auth/login", "request"),
        id: unlisted,
        before: before_unlisted,
        after: after_unlisted,
        permit,
    };
    assert!(matches!(
        Observed::auth_success(&rig, &actual_ledger(&rig), case.clone()).await,
        Err(EvidenceError::AuthMethodNotAdvertised)
    ));
    let invalid = auth_invalid_with_controls(
        &mut rig,
        &source,
        &scope,
        case.clone(),
        alternate,
        &login_case,
    )
    .await;
    logout_invalid_with_controls(
        &mut rig,
        &source,
        &scope,
        &logout_cases,
        LogoutExistingCases {
            login: &login_case,
            logout: &logout_case,
            unadvertised_login: &case,
        },
    )
    .await;
    close(rig).await;
    (
        vec![login_observed, logout_observed],
        invalid,
        logout_invalid,
    )
}

pub async fn v2_auth_successes() -> Vec<Observed> {
    v2_auth_evidence().await.0
}

pub async fn record_v2_auth_successes(coverage: &mut ExecutionCoverage) {
    let (observed, invalid, logout_invalid) = v2_auth_evidence().await;
    coverage.register(MethodKey::new(2, "agent", "auth/login", "request"));
    coverage.record(invalid).unwrap();
    assert_eq!(observed.len(), 2);
    for (method, proof) in ["auth/login", "auth/logout"].into_iter().zip(observed) {
        let key = MethodKey::new(2, "agent", method, "request");
        coverage.register(key.clone());
        let zero_response = NotApplicable::request_zero_response(&proof).unwrap();
        coverage.record_not_applicable(zero_response).unwrap();
        coverage.record(proof).unwrap();
        assert!(coverage.has_dimension(&key, Dimension::Success));
        assert!(coverage.has_dimension(&key, Dimension::ZeroResponse));
    }
    coverage
        .record_not_applicable(
            NotApplicable::from_locked_contract(
                MethodKey::new(2, "agent", "auth/logout", "request"),
                Dimension::UnknownResource,
                Some(LockedNaContract::V2LogoutNoResource),
            )
            .unwrap(),
        )
        .unwrap();
    coverage.record(logout_invalid).unwrap();
}

#[tokio::test]
async fn v2_auth_successes_require_real_identity_state_and_written_controls() {
    assert_eq!(v2_auth_successes().await.len(), 2);
}

// Every positive observation comes from the real existing rejected request.
// Alternate rigs and malformed requests below provide only refusal controls.
async fn auth_invalid_with_controls(
    rig: &mut AcpTestRig,
    source: &Arc<MemorySource>,
    scope: &ProviderScope,
    case: AuthCase,
    alternate: AuthSnapshot,
    successful_login: &AuthCase,
) -> Observed {
    let mut other = if rig.protocol_flavor() == ProtocolFlavor::V1 {
        start_rig(Arc::clone(source)).await
    } else {
        start_v2_rig(Arc::clone(source)).await
    };
    let before = AuthSnapshot::capture(&other, None).await.unwrap();
    let foreign_id = RpcId::String("foreign-unlisted-auth".into());
    let rejected = received_exchange(
        &mut other,
        &foreign_id,
        &case.method.method,
        json!({"methodId":"not-advertised"}),
    )
    .await;
    assert_eq!(rejected["error"]["code"], -32602);
    let after = AuthSnapshot::capture(&other, Some(&foreign_id))
        .await
        .unwrap();
    let permit = after.probe_permit(&other, scope).unwrap();
    let foreign = AuthCase {
        method: case.method.clone(),
        id: foreign_id,
        before,
        after,
        permit,
    };
    let ledger = actual_ledger(rig);
    case.assert_invalid_params_controls(rig, &ledger, &alternate, &foreign, successful_login)
        .await;
    close(other).await;
    let observed = Observed::auth_invalid_params(rig, &ledger, case.clone())
        .await
        .expect("real typed unadvertised auth preserves state and denies permit");

    // This real -32602 is a schema type error, not an unadvertised typed method.
    // Its unchanged state and actual Written cannot bypass the typed guard.
    let id = RpcId::String("type-invalid-auth-method".into());
    let before = AuthSnapshot::capture(rig, None).await.unwrap();
    let response = received_exchange(rig, &id, &case.method.method, json!({"methodId":7})).await;
    assert_eq!(response["error"]["code"], -32602);
    let after = AuthSnapshot::capture(rig, Some(&id)).await.unwrap();
    let permit = after.probe_permit(rig, scope).unwrap();
    assert!(matches!(
        Observed::auth_invalid_params(
            rig,
            &actual_ledger(rig),
            AuthCase {
                method: case.method,
                id,
                before,
                after,
                permit
            }
        )
        .await,
        Err(EvidenceError::WrongOutcome)
    ));
    observed
}
