//! Real auth/config/provider evidence. This target does not register matrix PASS:
//! dedicated auth/config Observed proofs and all remaining dimensions stay OPEN.

use std::collections::BTreeSet;

use acp::ProtocolFlavor;

mod common;
#[path = "method_cases/config_control.rs"]
mod config_control;
#[path = "common/method_executor.rs"]
pub mod method_executor;

use method_executor::MethodKey;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actual_auth_config_and_provider_effects_for_both_protocols() {
    let mut actual = BTreeSet::new();
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let report = config_control::run(flavor).await;
        actual.extend(report.method_keys());
        println!("UNREGISTERED_AUTH_CONFIG_EVIDENCE={}", report.json());
    }
    let mut expected = BTreeSet::new();
    for (version, login, logout) in [
        (1, "authenticate", "logout"),
        (2, "auth/login", "auth/logout"),
    ] {
        for method in [
            login,
            logout,
            "providers/list",
            "providers/set",
            "providers/disable",
            "session/set_config_option",
        ] {
            expected.insert(MethodKey::new(version, "agent", method, "request"));
        }
    }
    expected.insert(MethodKey::new(1, "agent", "session/set_mode", "request"));
    expected.insert(MethodKey::new(1, "agent", "session/set_model", "request"));
    assert_eq!(
        actual, expected,
        "every listed key requires actual captured IO"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_unknown_config_session_is_resource_not_found_without_mutation() {
    config_control::unknown_session_contract(ProtocolFlavor::V1, "session/set_config_option").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_unknown_config_session_is_resource_not_found_without_mutation() {
    config_control::unknown_session_contract(ProtocolFlavor::V2, "session/set_config_option").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_unknown_mode_session_is_resource_not_found_without_mutation() {
    config_control::unknown_session_contract(ProtocolFlavor::V1, "session/set_mode").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_unknown_legacy_model_session_is_resource_not_found_without_mutation() {
    config_control::unknown_session_contract(ProtocolFlavor::V1, "session/set_model").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_unknown_prompt_session_is_resource_not_found_without_insertion() {
    config_control::unknown_session_contract(ProtocolFlavor::V1, "session/prompt").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_unknown_prompt_session_is_resource_not_found_without_insertion() {
    config_control::unknown_session_contract(ProtocolFlavor::V2, "session/prompt").await;
}

#[tokio::test]
async fn v1_auth_startup_rejections_have_real_response_eof_and_termination() {
    config_control::startup_evidence(ProtocolFlavor::V1).await;
}

#[tokio::test]
async fn v2_auth_startup_rejections_have_real_response_eof_and_termination() {
    config_control::startup_evidence(ProtocolFlavor::V2).await;
}
