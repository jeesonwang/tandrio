//! RED contracts for the executor observer, not 60-method execution evidence.
//!
//! Raw frames below exercise the observer's own parser/ledger. They are never
//! registered as successful production ACP method scenarios.

use std::collections::BTreeSet;

use agent_client_protocol_schema::{v1, v2};
use serde_json::{json, Value};

mod common;
#[path = "common/method_executor.rs"]
pub mod method_executor;

use method_executor::{
    config_mode_response_matches, latest_appended_route_matches, legacy_extension_negotiated,
    legacy_models_match_route, negotiated_protocol, AutomaticErrorMatch, CoverageError, Dimension,
    Direction, EnvelopeFault, ExecutionCoverage, FramePosition, LedgerError, LedgerSummary,
    LockedMethodSet, MethodKey, RegistryError, RpcId, RpcLedger,
};

fn manifest() -> Value {
    serde_json::from_str(include_str!("fixtures/method_manifest.json")).expect("manifest")
}

#[test]
fn legacy_model_requires_server_extension_advertisement() {
    let sent = vec![
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":1,"clientCapabilities":{"_meta":{"nanobuild":{
                "version":1,"legacyModelSelection":{}
            }}}
        }}),
    ];
    let mut response = json!({"jsonrpc":"2.0","id":1,"result":{
        "protocolVersion":1,"agentCapabilities":{"_meta":{"nanobuild":{
            "version":1,"legacyModelSelection":{}
        }}}
    }});
    assert!(legacy_extension_negotiated(&sent, &[response.clone()]));
    response["result"]["agentCapabilities"]["_meta"]["nanobuild"] = json!({"version":1});
    assert!(!legacy_extension_negotiated(&sent, &[response]));
}

#[test]
fn legacy_model_requires_current_advertisement_to_match_actor_route() {
    let selected = "nb1:WyJmaXh0dXJlIiwibW9kZWwtYiJd";
    let models = json!({
        "currentModelId":"nb1:WyJmaXh0dXJlIiwibW9kZWwtYSJd",
        "availableModels":[
            {"modelId":"nb1:WyJmaXh0dXJlIiwibW9kZWwtYSJd","name":"fixture / model-a"},
            {"modelId":selected,"name":"fixture / model-b"}
        ]
    });
    let mut metadata = json!({"version":1, "models":models});
    assert!(legacy_models_match_route(
        &metadata, selected, "fixture", "model-a"
    ));
    metadata["models"]["currentModelId"] = json!("nb1:WyJmaXh0dXJlIiwib3RoZXIiXQ");
    assert!(!legacy_models_match_route(
        &metadata, selected, "fixture", "model-a"
    ));
}

#[test]
fn legacy_model_requires_a_v1_advertisement_version() {
    let selected = "nb1:WyJmaXh0dXJlIiwibW9kZWwtYiJd";
    let mut metadata = json!({"version":1,"models":{
        "currentModelId":"nb1:WyJmaXh0dXJlIiwibW9kZWwtYSJd",
        "availableModels":[
            {"modelId":"nb1:WyJmaXh0dXJlIiwibW9kZWwtYSJd","name":"fixture / model-a"},
            {"modelId":selected,"name":"fixture / model-b"}
        ]
    }});
    assert!(legacy_models_match_route(
        &metadata, selected, "fixture", "model-a"
    ));
    metadata["version"] = json!(2);
    assert!(!legacy_models_match_route(
        &metadata, selected, "fixture", "model-a"
    ));
    metadata.as_object_mut().unwrap().remove("version");
    assert!(!legacy_models_match_route(
        &metadata, selected, "fixture", "model-a"
    ));
}

#[test]
fn legacy_model_requires_last_persisted_route_to_match_actor_state() {
    let old = vec![
        json!({"schema_version":3}),
        json!({"type":"route","provider":"fixture","model":"model-a"}),
    ];
    let target = json!({"type":"route","provider":"fixture","model":"model-b"});
    let mut new = old.clone();
    new.push(target.clone());
    assert!(latest_appended_route_matches(
        &old, &new, "fixture", "model-b", None
    ));
    new.push(json!({"type":"route","provider":"fixture","model":"other"}));
    assert!(!latest_appended_route_matches(
        &old, &new, "fixture", "model-b", None
    ));
}

#[test]
fn legacy_model_requires_a_typed_persisted_route_and_thinking() {
    let old = vec![json!({"schema_version":3})];
    let mut malformed = old.clone();
    malformed.push(json!({"type":"route","provider":"fixture","model":"model-b","thinking":42}));
    assert!(!latest_appended_route_matches(
        &old, &malformed, "fixture", "model-b", None
    ));
    let mut wrong_effort = old.clone();
    wrong_effort
        .push(json!({"type":"route","provider":"fixture","model":"model-b","thinking":"high"}));
    assert!(!latest_appended_route_matches(
        &old,
        &wrong_effort,
        "fixture",
        "model-b",
        None
    ));
}

#[test]
fn legacy_model_requires_a_supported_persisted_history_header() {
    let old = vec![json!({"schema_version":999})];
    let mut new = old.clone();
    new.push(json!({"type":"route","provider":"fixture","model":"model-b"}));
    assert!(!latest_appended_route_matches(
        &old, &new, "fixture", "model-b", None
    ));
    let old = vec![json!({"schema_version":3,"extra":true})];
    let mut new = old.clone();
    new.push(json!({"type":"route","provider":"fixture","model":"model-b"}));
    assert!(!latest_appended_route_matches(
        &old, &new, "fixture", "model-b", None
    ));
}

/// The oracle consumes SDK registries directly, not the manifest or executor.
/// Message kinds are independently pinned to the locked notification types.
fn sdk_keys() -> BTreeSet<MethodKey> {
    let registries = [
        (
            1,
            "agent",
            serde_json::to_value(v1::AGENT_METHOD_NAMES).unwrap(),
        ),
        (
            1,
            "client",
            serde_json::to_value(v1::CLIENT_METHOD_NAMES).unwrap(),
        ),
        (
            1,
            "both",
            serde_json::to_value(v1::PROTOCOL_LEVEL_METHOD_NAMES).unwrap(),
        ),
        (
            2,
            "agent",
            serde_json::to_value(v2::AGENT_METHOD_NAMES).unwrap(),
        ),
        (
            2,
            "client",
            serde_json::to_value(v2::CLIENT_METHOD_NAMES).unwrap(),
        ),
        (
            2,
            "both",
            serde_json::to_value(v2::PROTOCOL_LEVEL_METHOD_NAMES).unwrap(),
        ),
    ];
    let mut expected = BTreeSet::new();
    for (version, side, registry) in registries {
        for method in registry.as_object().expect("SDK registry").values() {
            let method = method.as_str().expect("SDK method name");
            let notification = matches!(
                (side, method),
                ("agent", "session/cancel" | "mcp/message")
                    | ("client", "session/update" | "elicitation/complete")
                    | ("both", "$/cancel_request")
            );
            expected.insert(MethodKey::new(
                version,
                side,
                method,
                if notification {
                    "notification"
                } else {
                    "request"
                },
            ));
        }
    }
    for version in [1, 2] {
        for method in [
            "_nanobuild/queue",
            "_nanobuild/steer",
            "_nanobuild/tasks/kill",
        ] {
            expected.insert(MethodKey::new(version, "agent", method, "request"));
        }
    }
    expected.insert(MethodKey::new(1, "agent", "session/set_model", "request"));
    expected
}

fn key() -> MethodKey {
    MethodKey::new(1, "agent", "initialize", "request")
}

fn request(id: Value, method: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "method":method, "params":{}})
}

fn response(id: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "result":{}})
}

fn ledger(frames: Vec<(Direction, Value)>) -> RpcLedger {
    let mut ledger = RpcLedger::default();
    for (direction, frame) in frames {
        ledger.observe(direction, frame);
    }
    ledger
}

#[test]
fn state_evidence_rejects_a_prefix_with_an_unanswered_request() {
    let observed = ledger(vec![
        (
            Direction::ClientToAgent,
            request(json!("a"), "session/list"),
        ),
        (
            Direction::ClientToAgent,
            request(json!("b"), "session/list"),
        ),
        (Direction::AgentToClient, response(json!("a"))),
        (Direction::AgentToClient, response(json!("b"))),
    ]);
    assert!(observed.validate().is_ok());
    assert!(!observed.prefix_is_settled(1, 0));
    assert!(!observed.prefix_is_settled(2, 1));
    assert!(observed.prefix_is_settled(2, 2));
    assert!(!observed.prefix_is_settled(3, 2));

    let notification = ledger(vec![(
        Direction::ClientToAgent,
        json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"x"}}),
    )]);
    assert!(notification.validate().is_ok());
    assert!(
        !notification.prefix_is_settled(1, 0),
        "an unacknowledged client notification is not a state barrier"
    );
}

#[test]
fn negotiated_protocol_requires_a_matching_initialize_response() {
    let sent = vec![json!({"jsonrpc":"2.0","id":"init","method":"initialize",
        "params":{"protocolVersion":2}})];
    let received = vec![json!({"jsonrpc":"2.0","id":"init",
        "result":{"protocolVersion":2}})];
    assert_eq!(negotiated_protocol(&sent, &received), Some(2));
    let wrong_version = vec![json!({"jsonrpc":"2.0","id":"init",
        "result":{"protocolVersion":1}})];
    assert_eq!(negotiated_protocol(&sent, &wrong_version), None);
    let wrong_id = vec![json!({"jsonrpc":"2.0","id":"other",
        "result":{"protocolVersion":2}})];
    assert_eq!(negotiated_protocol(&sent, &wrong_id), None);
    assert_eq!(negotiated_protocol(&sent, &[]), None);
}

#[test]
fn config_mode_proof_requires_one_unambiguous_result_option() {
    for (version, key) in [(1, "id"), (2, "configId")] {
        let option = json!({
            (key):"mode", "name":"Mode", "type":"select", "currentValue":"accept-edits",
            "options":[{"name":"Accept edits", "value":"accept-edits"}]
        });
        let other = json!({
            (key):"model", "name":"Model", "type":"select", "currentValue":"model-a",
            "options":[{"name":"Model A", "value":"model-a"}]
        });
        let response = |options: Vec<Value>| json!({"result":{"configOptions":options}});
        assert!(config_mode_response_matches(
            &response(vec![other.clone(), option.clone()]),
            version,
            "accept-edits"
        ));
        assert!(!config_mode_response_matches(
            &response(vec![option.clone(), option.clone()]),
            version,
            "accept-edits"
        ));
        assert!(!config_mode_response_matches(
            &response(vec![
                option,
                json!({(key):"mode", "currentValue":"default"})
            ]),
            version,
            "accept-edits"
        ));
        assert!(!config_mode_response_matches(
            &response(vec![other]),
            version,
            "accept-edits"
        ));
    }
    assert!(!config_mode_response_matches(
        &json!({"result":{}}),
        1,
        "accept-edits"
    ));
    assert!(!config_mode_response_matches(
        &json!({"result":{}}),
        3,
        "accept-edits"
    ));
}

#[test]
fn config_mode_proof_rejects_schema_invalid_options() {
    for (version, key) in [(1, "id"), (2, "configId")] {
        let response = json!({"result":{"configOptions":[
            {(key):"mode", "currentValue":"accept-edits"}
        ]}});
        assert!(
            !config_mode_response_matches(&response, version, "accept-edits"),
            "a matching value without the required schema fields is not evidence"
        );
    }
}

#[test]
fn config_mode_proof_rejects_invalid_group_children() {
    for (version, key, group_key) in [(1, "id", "group"), (2, "configId", "groupId")] {
        let response = |children: Value| {
            json!({"result":{"configOptions":[{
                (key):"mode", "name":"Mode", "type":"select", "currentValue":"accept-edits",
                "options":[{(group_key):"group-a", "name":"Group A", "options":children}]
            }]}})
        };
        assert!(config_mode_response_matches(
            &response(json!([{"name":"Accept edits", "value":"accept-edits"}])),
            version,
            "accept-edits"
        ));
        assert!(!config_mode_response_matches(
            &response(json!([{}])),
            version,
            "accept-edits"
        ));
        assert!(!config_mode_response_matches(
            &response(json!({"not":"an array"})),
            version,
            "accept-edits"
        ));
    }
}

#[test]
fn registry_comes_from_locked_sdk_and_explicit_local_extensions() {
    let expected = sdk_keys();
    assert_eq!(expected.len(), 60, "locked selected method surface changed");
    assert_eq!(LockedMethodSet.keys(), Ok(expected));
    assert_eq!(LockedMethodSet.check_manifest(&manifest()), Ok(()));
}

#[test]
fn registry_rejects_missing_method_even_when_other_rows_claim_success() {
    let mut declared = manifest();
    declared["methods"].as_array_mut().unwrap().retain(|row| {
        !(row["version"] == 1 && row["side"] == "agent" && row["method"] == "initialize")
    });
    for row in declared["methods"].as_array_mut().unwrap() {
        row["success"] = json!(true);
    }
    assert_eq!(
        LockedMethodSet.check_manifest(&declared),
        Err(RegistryError::Mismatch {
            missing: vec![key()],
            unexpected: vec![],
            duplicates: vec![],
        })
    );
}

#[test]
fn registry_rejects_undeclared_method_instead_of_accepting_local_self_agreement() {
    let mut declared = manifest();
    declared["methods"].as_array_mut().unwrap().push(json!({
        "version":1, "side":"agent", "method":"invented/fixture_only", "message":"request"
    }));
    assert_eq!(
        LockedMethodSet.check_manifest(&declared),
        Err(RegistryError::Mismatch {
            missing: vec![],
            unexpected: vec![MethodKey::new(
                1,
                "agent",
                "invented/fixture_only",
                "request"
            )],
            duplicates: vec![],
        })
    );
}

#[test]
fn registry_rejects_duplicate_full_method_key() {
    let mut declared = manifest();
    let row = declared["methods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["version"] == 1 && row["side"] == "agent" && row["method"] == "initialize")
        .unwrap()
        .clone();
    declared["methods"].as_array_mut().unwrap().push(row);
    assert_eq!(
        LockedMethodSet.check_manifest(&declared),
        Err(RegistryError::Mismatch {
            missing: vec![],
            unexpected: vec![],
            duplicates: vec![key()],
        })
    );
}

#[test]
fn registry_treats_wrong_message_kind_as_a_missing_and_unexpected_key() {
    let mut declared = manifest();
    let row = declared["methods"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["version"] == 1 && row["side"] == "agent" && row["method"] == "initialize")
        .unwrap();
    row["message"] = json!("notification");
    assert_eq!(
        LockedMethodSet.check_manifest(&declared),
        Err(RegistryError::Mismatch {
            missing: vec![key()],
            unexpected: vec![MethodKey::new(1, "agent", "initialize", "notification")],
            duplicates: vec![],
        })
    );
}

#[test]
fn ledger_accepts_real_response_shape_without_method() {
    let observed = ledger(vec![
        (
            Direction::ClientToAgent,
            request(json!("c-1"), "initialize"),
        ),
        (Direction::AgentToClient, response(json!("c-1"))),
    ]);
    assert_eq!(
        observed.validate(),
        Ok(LedgerSummary {
            requests: 1,
            responses: 1,
            notifications: 0,
            automatic_errors: vec![],
        })
    );
}

#[test]
fn ledger_rejects_ghost_response_that_has_no_method() {
    let observed = ledger(vec![
        (
            Direction::ClientToAgent,
            json!({
                "jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":"s"}
            }),
        ),
        (Direction::AgentToClient, response(json!("ghost"))),
    ]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::UnsolicitedResponse {
            direction: Direction::AgentToClient,
            id: RpcId::String("ghost".into()),
        })
    );
}

#[test]
fn ledger_keeps_numeric_and_string_ids_distinct() {
    let observed = ledger(vec![
        (Direction::ClientToAgent, request(json!(1), "initialize")),
        (
            Direction::ClientToAgent,
            request(json!("1"), "session/list"),
        ),
        (Direction::AgentToClient, response(json!("1"))),
        (Direction::AgentToClient, response(json!(1))),
    ]);
    assert_eq!(
        observed.validate(),
        Ok(LedgerSummary {
            requests: 2,
            responses: 2,
            notifications: 0,
            automatic_errors: vec![],
        })
    );
}

#[test]
fn ledger_keeps_same_id_in_opposite_request_directions_distinct() {
    let observed = ledger(vec![
        (
            Direction::ClientToAgent,
            request(json!("same"), "session/prompt"),
        ),
        (
            Direction::AgentToClient,
            request(json!("same"), "session/request_permission"),
        ),
        (Direction::ClientToAgent, response(json!("same"))),
        (Direction::AgentToClient, response(json!("same"))),
    ]);
    assert_eq!(
        observed.validate(),
        Ok(LedgerSummary {
            requests: 2,
            responses: 2,
            notifications: 0,
            automatic_errors: vec![],
        })
    );
}

#[test]
fn ledger_rejects_response_sent_in_request_direction() {
    let observed = ledger(vec![
        (
            Direction::ClientToAgent,
            request(json!("c-1"), "initialize"),
        ),
        (Direction::ClientToAgent, response(json!("c-1"))),
    ]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::UnsolicitedResponse {
            direction: Direction::ClientToAgent,
            id: RpcId::String("c-1".into()),
        })
    );
}

#[test]
fn ledger_rejects_duplicate_inflight_id_in_one_request_direction() {
    let observed = ledger(vec![
        (
            Direction::ClientToAgent,
            request(json!("c-1"), "initialize"),
        ),
        (
            Direction::ClientToAgent,
            request(json!("c-1"), "session/list"),
        ),
    ]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::DuplicateRequest {
            direction: Direction::ClientToAgent,
            id: RpcId::String("c-1".into()),
        })
    );
}

#[test]
fn ledger_rejects_duplicate_response_after_request_is_completed() {
    let observed = ledger(vec![
        (
            Direction::ClientToAgent,
            request(json!("c-1"), "initialize"),
        ),
        (Direction::AgentToClient, response(json!("c-1"))),
        (Direction::AgentToClient, response(json!("c-1"))),
    ]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::DuplicateResponse {
            direction: Direction::AgentToClient,
            id: RpcId::String("c-1".into()),
        })
    );
}

#[test]
fn ledger_allows_id_reuse_after_previous_exchange_is_completed() {
    let observed = ledger(vec![
        (
            Direction::ClientToAgent,
            request(json!("c-1"), "initialize"),
        ),
        (Direction::AgentToClient, response(json!("c-1"))),
        (
            Direction::ClientToAgent,
            request(json!("c-1"), "session/list"),
        ),
        (Direction::AgentToClient, response(json!("c-1"))),
    ]);
    assert_eq!(
        observed.validate(),
        Ok(LedgerSummary {
            requests: 2,
            responses: 2,
            notifications: 0,
            automatic_errors: vec![],
        })
    );
}

#[test]
fn ledger_flattens_batch_and_counts_notification_without_inventing_response() {
    let observed = ledger(vec![
        (
            Direction::ClientToAgent,
            json!([
                request(json!("a"), "initialize"),
                {"jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":"s"}},
                request(json!("b"), "session/list")
            ]),
        ),
        (
            Direction::AgentToClient,
            json!([response(json!("b")), response(json!("a"))]),
        ),
    ]);
    assert_eq!(
        observed.validate(),
        Ok(LedgerSummary {
            requests: 2,
            responses: 2,
            notifications: 1,
            automatic_errors: vec![],
        })
    );
}

#[test]
fn ledger_rejects_ghost_response_inside_batch() {
    let observed = ledger(vec![
        (Direction::ClientToAgent, request(json!("a"), "initialize")),
        (
            Direction::AgentToClient,
            json!([response(json!("a")), response(json!("ghost"))]),
        ),
    ]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::UnsolicitedResponse {
            direction: Direction::AgentToClient,
            id: RpcId::String("ghost".into()),
        })
    );
}

#[test]
fn ledger_rejects_unanswered_request_at_end_of_capture() {
    let observed = ledger(vec![(
        Direction::AgentToClient,
        request(json!(7), "session/request_permission"),
    )]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::UnansweredRequest {
            direction: Direction::AgentToClient,
            id: RpcId::Number(7),
        })
    );
}

#[test]
fn ledger_does_not_treat_null_error_id_as_a_notification_receipt() {
    let observed = ledger(vec![
        (
            Direction::ClientToAgent,
            json!({
                "jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":"s"}
            }),
        ),
        (
            Direction::AgentToClient,
            json!({
                "jsonrpc":"2.0", "id":null, "error":{"code":-32600,"message":"invalid"}
            }),
        ),
    ]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::UnsolicitedResponse {
            direction: Direction::AgentToClient,
            id: RpcId::Null,
        })
    );
}

#[test]
fn ledger_rejects_mixed_request_response_envelope() {
    let observed = ledger(vec![(
        Direction::AgentToClient,
        json!({
            "jsonrpc":"2.0", "id":"a", "method":"session/cancel", "result":{}
        }),
    )]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::InvalidEnvelope {
            at: 0,
            fault: EnvelopeFault::MixedRequestResponse,
        })
    );
}

#[test]
fn ledger_rejects_response_with_both_result_and_error() {
    let observed = ledger(vec![
        (Direction::ClientToAgent, request(json!("a"), "initialize")),
        (
            Direction::AgentToClient,
            json!({
                "jsonrpc":"2.0", "id":"a", "result":{}, "error":{"code":-32603,"message":"bad"}
            }),
        ),
    ]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::InvalidEnvelope {
            at: 1,
            fault: EnvelopeFault::BothResultAndError,
        })
    );
}

#[test]
fn ledger_rejects_empty_batch_instead_of_recording_no_methods() {
    let observed = ledger(vec![(Direction::ClientToAgent, json!([]))]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::InvalidEnvelope {
            at: 0,
            fault: EnvelopeFault::EmptyBatch,
        })
    );
}

#[test]
fn ledger_rejects_nested_batch_instead_of_silently_dropping_entries() {
    let observed = ledger(vec![(
        Direction::ClientToAgent,
        json!([[request(json!("a"), "initialize")]]),
    )]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::InvalidEnvelope {
            at: 0,
            fault: EnvelopeFault::NestedBatch,
        })
    );
}

#[test]
fn ledger_matches_explicit_null_request_id_to_its_response() {
    assert_eq!(
        serde_json::from_value::<v1::RequestId>(Value::Null).unwrap(),
        v1::RequestId::Null
    );
    let observed = ledger(vec![
        (Direction::ClientToAgent, request(Value::Null, "initialize")),
        (Direction::AgentToClient, response(Value::Null)),
    ]);
    assert_eq!(
        observed.validate(),
        Ok(LedgerSummary {
            requests: 1,
            responses: 1,
            notifications: 0,
            automatic_errors: vec![],
        })
    );
}

#[test]
fn ledger_matches_null_error_to_actual_null_request_without_inventing_automatic_source() {
    let observed = ledger(vec![
        (Direction::ClientToAgent, request(Value::Null, "initialize")),
        (
            Direction::AgentToClient,
            json!({
                "jsonrpc":"2.0", "id":null, "error":{"code":-32600,"message":"state"}
            }),
        ),
    ]);
    assert_eq!(
        observed.validate(),
        Ok(LedgerSummary {
            requests: 1,
            responses: 1,
            notifications: 0,
            automatic_errors: vec![],
        })
    );
}

#[test]
fn ledger_keeps_null_request_ids_in_opposite_directions_distinct() {
    let observed = ledger(vec![
        (
            Direction::ClientToAgent,
            request(Value::Null, "session/prompt"),
        ),
        (
            Direction::AgentToClient,
            request(Value::Null, "session/request_permission"),
        ),
        (Direction::ClientToAgent, response(Value::Null)),
        (Direction::AgentToClient, response(Value::Null)),
    ]);
    assert_eq!(
        observed.validate(),
        Ok(LedgerSummary {
            requests: 2,
            responses: 2,
            notifications: 0,
            automatic_errors: vec![],
        })
    );
}

#[test]
fn ledger_matches_i64_min_and_max_numeric_request_ids() {
    for id in [i64::MIN, i64::MAX] {
        assert_eq!(
            serde_json::from_value::<v2::RequestId>(json!(id)).unwrap(),
            v2::RequestId::Number(id)
        );
        let observed = ledger(vec![
            (Direction::ClientToAgent, request(json!(id), "initialize")),
            (Direction::AgentToClient, response(json!(id))),
        ]);
        assert_eq!(
            observed.validate(),
            Ok(LedgerSummary {
                requests: 1,
                responses: 1,
                notifications: 0,
                automatic_errors: vec![],
            }),
            "i64 request id {id} must match"
        );
    }
}

#[test]
fn ledger_rejects_numeric_request_ids_outside_locked_schema_i64() {
    let below_min: Value = serde_json::from_str("-9223372036854775809").unwrap();
    for id in [
        json!(9223372036854775808_u64),
        json!(u64::MAX),
        below_min,
        json!(1.5),
        json!(1.0),
    ] {
        assert!(serde_json::from_value::<v1::RequestId>(id.clone()).is_err());
        let observed = ledger(vec![(
            Direction::ClientToAgent,
            request(id.clone(), "initialize"),
        )]);
        assert_eq!(
            observed.validate(),
            Err(LedgerError::InvalidEnvelope {
                at: 0,
                fault: EnvelopeFault::InvalidRequestId,
            }),
            "invalid numeric request id {id}"
        );
    }
}

#[test]
fn ledger_rejects_numeric_response_id_outside_locked_schema_i64() {
    let observed = ledger(vec![
        (Direction::ClientToAgent, request(json!(1), "initialize")),
        (
            Direction::AgentToClient,
            response(json!(9223372036854775808_u64)),
        ),
    ]);
    assert_eq!(
        observed.validate(),
        Err(LedgerError::InvalidEnvelope {
            at: 1,
            fault: EnvelopeFault::InvalidResponseId,
        })
    );
}

fn null_error(code: i32) -> Value {
    json!({"jsonrpc":"2.0", "id":null, "error":{"code":code,"message":"synthetic"}})
}

fn malformed_sources_with_interleaved_notification() -> RpcLedger {
    let mut observed = RpcLedger::default();
    observed.observe_raw(Direction::ClientToAgent, b"{");
    observed.observe(
        Direction::ClientToAgent,
        json!({
            "jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":"s"}
        }),
    );
    observed.observe_raw(Direction::ClientToAgent, b"42");
    observed
}

#[test]
fn ledger_reports_multiple_unresolved_automatic_sources_as_ambiguous() {
    let mut observed = malformed_sources_with_interleaved_notification();
    observed.observe(Direction::AgentToClient, null_error(-32700));
    observed.observe(Direction::AgentToClient, null_error(-32600));
    assert_eq!(
        observed.validate(),
        Err(LedgerError::AmbiguousAutomaticSources {
            direction: Direction::AgentToClient,
            response: FramePosition {
                frame: 3,
                entry: None
            },
            sources: vec![
                FramePosition {
                    frame: 0,
                    entry: None
                },
                FramePosition {
                    frame: 2,
                    entry: None
                },
            ],
        })
    );
}

#[test]
fn ledger_does_not_use_error_codes_to_choose_between_automatic_sources() {
    let mut observed = malformed_sources_with_interleaved_notification();
    observed.observe(Direction::AgentToClient, null_error(-32600));
    observed.observe(Direction::AgentToClient, null_error(-32700));
    assert_eq!(
        observed.validate(),
        Err(LedgerError::AmbiguousAutomaticSources {
            direction: Direction::AgentToClient,
            response: FramePosition {
                frame: 3,
                entry: None
            },
            sources: vec![
                FramePosition {
                    frame: 0,
                    entry: None
                },
                FramePosition {
                    frame: 2,
                    entry: None
                },
            ],
        })
    );
}

#[test]
fn ledger_reports_multiple_automatic_sources_in_one_batch_as_ambiguous() {
    let mut observed = RpcLedger::default();
    observed.observe_raw(Direction::ClientToAgent, b"[42,43]");
    observed.observe(
        Direction::AgentToClient,
        json!([null_error(-32600), null_error(-32600)]),
    );
    assert_eq!(
        observed.validate(),
        Err(LedgerError::AmbiguousAutomaticSources {
            direction: Direction::AgentToClient,
            response: FramePosition {
                frame: 1,
                entry: Some(0)
            },
            sources: vec![
                FramePosition {
                    frame: 0,
                    entry: Some(0)
                },
                FramePosition {
                    frame: 0,
                    entry: Some(1)
                },
            ],
        })
    );
}

#[test]
fn ledger_rejects_wrong_error_code_for_the_only_automatic_source() {
    let mut observed = RpcLedger::default();
    observed.observe_raw(Direction::ClientToAgent, b"{");
    observed.observe(Direction::AgentToClient, null_error(-32600));
    assert_eq!(
        observed.validate(),
        Err(LedgerError::AutomaticErrorMismatch {
            source: FramePosition {
                frame: 0,
                entry: None
            },
            response: FramePosition {
                frame: 1,
                entry: None
            },
            expected_code: -32700,
            actual_code: -32600,
        })
    );
}

#[test]
fn ledger_does_not_reuse_one_malformed_source_for_two_automatic_null_errors() {
    let mut observed = RpcLedger::default();
    observed.observe_raw(Direction::ClientToAgent, b"{");
    observed.observe(Direction::AgentToClient, null_error(-32700));
    observed.observe(Direction::AgentToClient, null_error(-32700));
    assert_eq!(
        observed.validate(),
        Err(LedgerError::UnsolicitedResponse {
            direction: Direction::AgentToClient,
            id: RpcId::Null,
        })
    );
}

#[test]
fn ledger_does_not_assign_automatic_null_error_to_source_in_wrong_direction() {
    let mut observed = RpcLedger::default();
    observed.observe_raw(Direction::AgentToClient, b"{");
    observed.observe(Direction::AgentToClient, null_error(-32700));
    assert_eq!(
        observed.validate(),
        Err(LedgerError::UnsolicitedResponse {
            direction: Direction::AgentToClient,
            id: RpcId::Null,
        })
    );
}

#[test]
fn ledger_rejects_ambiguous_null_error_instead_of_guessing_its_owner() {
    let mut observed = RpcLedger::default();
    observed.observe(Direction::ClientToAgent, request(Value::Null, "initialize"));
    observed.observe_raw(Direction::ClientToAgent, b"{");
    observed.observe(Direction::AgentToClient, null_error(-32700));
    assert_eq!(
        observed.validate(),
        Err(LedgerError::AmbiguousNullResponse {
            direction: Direction::AgentToClient,
        })
    );
}

#[test]
fn ledger_rejects_ambiguous_null_error_even_when_code_differs_from_automatic_source() {
    for (request_direction, response_direction, method) in [
        (
            Direction::ClientToAgent,
            Direction::AgentToClient,
            "initialize",
        ),
        (
            Direction::AgentToClient,
            Direction::ClientToAgent,
            "session/request_permission",
        ),
    ] {
        let mut observed = RpcLedger::default();
        observed.observe(request_direction, request(Value::Null, method));
        observed.observe_raw(request_direction, b"{");
        // The wrong first code could be a broken automatic error. Assigning it
        // to the ordinary request would let the later error hide that defect.
        observed.observe(response_direction, null_error(-32603));
        observed.observe(response_direction, null_error(-32700));
        assert_eq!(
            observed.validate(),
            Err(LedgerError::AmbiguousNullResponse {
                direction: response_direction,
            })
        );
    }
}

#[test]
fn ledger_can_match_null_result_then_automatic_error_to_distinct_sources() {
    let mut observed = RpcLedger::default();
    observed.observe(Direction::ClientToAgent, request(Value::Null, "initialize"));
    observed.observe_raw(Direction::ClientToAgent, b"{");
    // An automatic error cannot produce result, so this has one possible owner.
    observed.observe(Direction::AgentToClient, response(Value::Null));
    observed.observe(Direction::AgentToClient, null_error(-32700));
    assert_eq!(
        observed.validate(),
        Ok(LedgerSummary {
            requests: 1,
            responses: 2,
            notifications: 0,
            automatic_errors: vec![AutomaticErrorMatch {
                source: FramePosition {
                    frame: 1,
                    entry: None,
                },
                response: FramePosition {
                    frame: 3,
                    entry: None,
                },
                code: -32700,
            }],
        })
    );
}

#[test]
fn ledger_does_not_confuse_opposite_direction_automatic_source_with_null_request() {
    let mut observed = RpcLedger::default();
    observed.observe(Direction::ClientToAgent, request(Value::Null, "initialize"));
    observed.observe_raw(Direction::AgentToClient, b"{");
    observed.observe(Direction::AgentToClient, null_error(-32700));
    observed.observe(Direction::ClientToAgent, null_error(-32700));
    assert_eq!(
        observed.validate(),
        Ok(LedgerSummary {
            requests: 1,
            responses: 2,
            notifications: 0,
            automatic_errors: vec![AutomaticErrorMatch {
                source: FramePosition {
                    frame: 1,
                    entry: None,
                },
                response: FramePosition {
                    frame: 3,
                    entry: None,
                },
                code: -32700,
            }],
        })
    );
}

#[test]
fn coverage_keeps_all_60_methods_open_without_registered_cases() {
    let coverage = ExecutionCoverage::from_manifest(&manifest());
    assert_eq!(
        coverage.validate(),
        Err(CoverageError::MissingRegisteredMethods(
            sdk_keys().into_iter().collect()
        ))
    );
}

fn unresolved_dimensions() -> Vec<Dimension> {
    vec![
        Dimension::Success,
        Dimension::InvalidParams,
        Dimension::IllegalState,
        Dimension::UnknownResource,
        Dimension::Cancel,
        Dimension::Capability,
        Dimension::Security,
        Dimension::ZeroResponse,
    ]
}

#[test]
fn coverage_registration_does_not_supply_observed_dimensions() {
    let declared = json!({"methods":[{
        "version":1, "side":"agent", "method":"initialize", "message":"request"
    }]});
    let mut coverage = ExecutionCoverage::from_manifest(&declared);
    coverage.register(key());
    assert_eq!(
        coverage.validate(),
        Err(CoverageError::MissingDimensions {
            method: key(),
            dimensions: unresolved_dimensions(),
        })
    );
}

#[test]
fn coverage_fixture_booleans_and_error_codes_do_not_supply_observed_dimensions() {
    let declared = json!({"methods":[{
        "version":1, "side":"agent", "method":"initialize", "message":"request",
        "success":true, "invalid_params":true, "illegal_state":true,
        "unknown_resource":true, "cancel":true, "capability_asserted":true,
        "security_asserted":true, "zero_response":true, "error_codes":[-32602]
    }]});
    let mut coverage = ExecutionCoverage::from_manifest(&declared);
    coverage.register(key());
    assert_eq!(
        coverage.validate(),
        Err(CoverageError::MissingDimensions {
            method: key(),
            dimensions: unresolved_dimensions(),
        })
    );
}

#[test]
fn coverage_rejects_registration_of_undeclared_method() {
    let mut coverage = ExecutionCoverage::from_manifest(&json!({"methods":[]}));
    coverage.register(key());
    assert_eq!(
        coverage.validate(),
        Err(CoverageError::UndeclaredRegisteredMethod(key()))
    );
}

#[test]
fn coverage_rejects_na_without_versioned_contract() {
    use method_executor::{LockedNaContract, NotApplicable};

    assert!(NotApplicable::from_locked_contract(key(), Dimension::UnknownResource, None).is_err());
    for invalid in [
        MethodKey::new(0, "agent", "initialize", "request"),
        MethodKey::new(1, "client", "initialize", "request"),
        MethodKey::new(1, "agent", "session/new", "request"),
        MethodKey::new(1, "agent", "initialize", "notification"),
    ] {
        assert!(NotApplicable::from_locked_contract(
            invalid,
            Dimension::UnknownResource,
            Some(LockedNaContract::V1InitializeNoSession)
        )
        .is_err());
    }
    for dimension in unresolved_dimensions()
        .into_iter()
        .filter(|d| *d != Dimension::UnknownResource)
    {
        assert!(NotApplicable::from_locked_contract(
            key(),
            dimension,
            Some(LockedNaContract::V1InitializeNoSession)
        )
        .is_err());
    }
}

#[test]
fn coverage_rejects_cross_protocol_evidence() {
    use method_executor::{LockedNaContract, NotApplicable};

    for (version, contract) in [
        (2, LockedNaContract::V1InitializeNoSession),
        (1, LockedNaContract::V2InitializeNoSession),
    ] {
        assert!(NotApplicable::from_locked_contract(
            MethodKey::new(version, "agent", "initialize", "request"),
            Dimension::UnknownResource,
            Some(contract),
        )
        .is_err());
    }
}

#[test]
fn coverage_accepts_initialize_unknown_session_na_from_schema() {
    use method_executor::{LockedNaContract, NotApplicable};

    for (version, contract) in [
        (1, LockedNaContract::V1InitializeNoSession),
        (2, LockedNaContract::V2InitializeNoSession),
    ] {
        let method = MethodKey::new(version, "agent", "initialize", "request");
        let manifest = json!({"methods":[{
            "version":version, "side":"agent", "method":"initialize", "message":"request"
        }]});
        let mut coverage = ExecutionCoverage::from_manifest(&manifest);
        coverage.register(method.clone());
        coverage
            .record_not_applicable(
                NotApplicable::from_locked_contract(
                    method.clone(),
                    Dimension::UnknownResource,
                    Some(contract),
                )
                .expect("locked InitializeRequest has no session target"),
            )
            .unwrap();
        assert_eq!(
            coverage.validate(),
            Err(CoverageError::MissingDimensions {
                method: method.clone(),
                dimensions: unresolved_dimensions()
                    .into_iter()
                    .filter(|d| *d != Dimension::UnknownResource)
                    .collect(),
            })
        );
        assert!(
            coverage.observed_methods().is_empty(),
            "schema is not runtime observation"
        );
        let report = coverage.report().unwrap();
        let row = &report["methods"][0]["dimensions"][3];
        assert_eq!(row["evidence"][0]["status"], "N/A");
        assert!(row["evidence"][0]["contract"]
            .as_str()
            .unwrap()
            .contains("InitializeRequest"));
        assert!(row["evidence"][0]["probe"].is_null());
    }
}

#[test]
fn providers_list_unknown_resource_na_is_versioned_and_not_observed() {
    use method_executor::{LockedNaContract, NotApplicable};

    for (version, contract) in [
        (1, LockedNaContract::V1ListProvidersNoResource),
        (2, LockedNaContract::V2ListProvidersNoResource),
    ] {
        let method = MethodKey::new(version, "agent", "providers/list", "request");
        let manifest = json!({"methods":[{
            "version":version, "side":"agent", "method":"providers/list", "message":"request"
        }]});
        let mut coverage = ExecutionCoverage::from_manifest(&manifest);
        coverage.register(method.clone());
        coverage
            .record_not_applicable(
                NotApplicable::from_locked_contract(
                    method.clone(),
                    Dimension::UnknownResource,
                    Some(contract),
                )
                .unwrap(),
            )
            .unwrap();
        assert_eq!(
            coverage.validate(),
            Err(CoverageError::MissingDimensions {
                method: method.clone(),
                dimensions: unresolved_dimensions()
                    .into_iter()
                    .filter(|d| *d != Dimension::UnknownResource)
                    .collect(),
            })
        );
        assert!(coverage.observed_methods().is_empty());
        let report = coverage.report().unwrap();
        let row = &report["methods"][0];
        let unknown = row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["dimension"] == "UnknownResource")
            .unwrap();
        assert_eq!(unknown["status"], "RECORDED");
        let evidence = unknown["evidence"].as_array().unwrap();
        assert_eq!(evidence.len(), 1);
        assert_eq!(evidence[0]["status"], "N/A");
        assert!(evidence[0]["probe"].is_null());
        assert!(evidence[0]["contract"]
            .as_str()
            .unwrap()
            .contains(&format!("src/v{version}/agent.rs::ListProvidersRequest")));
        assert!(evidence[0]["contract"]
            .as_str()
            .unwrap()
            .contains("schema defines no resource selector"));
    }
}

#[test]
fn providers_list_locked_na_rejects_other_contract_coordinates() {
    use method_executor::{LockedNaContract, NotApplicable};

    for (version, contract) in [
        (1, LockedNaContract::V1ListProvidersNoResource),
        (2, LockedNaContract::V2ListProvidersNoResource),
    ] {
        let key = MethodKey::new(version, "agent", "providers/list", "request");
        assert!(
            NotApplicable::from_locked_contract(key.clone(), Dimension::UnknownResource, None)
                .is_err()
        );
        for invalid in [
            MethodKey::new(3 - version, "agent", "providers/list", "request"),
            MethodKey::new(version, "client", "providers/list", "request"),
            MethodKey::new(version, "agent", "providers/set", "request"),
            MethodKey::new(version, "agent", "providers/disable", "request"),
            MethodKey::new(version, "agent", "initialize", "request"),
            MethodKey::new(version, "agent", "providers/list", "notification"),
        ] {
            assert!(NotApplicable::from_locked_contract(
                invalid,
                Dimension::UnknownResource,
                Some(contract.clone()),
            )
            .is_err());
        }
        for dimension in unresolved_dimensions()
            .into_iter()
            .filter(|d| *d != Dimension::UnknownResource)
        {
            assert!(NotApplicable::from_locked_contract(
                key.clone(),
                dimension,
                Some(contract.clone())
            )
            .is_err());
        }
    }
}

#[test]
fn logout_unknown_resource_is_scoped_to_the_locked_agent_request() {
    use method_executor::{LockedNaContract, NotApplicable};

    for (version, method, contract, schema_type) in [
        (
            1,
            "logout",
            LockedNaContract::V1LogoutNoResource,
            "LogoutRequest",
        ),
        (
            2,
            "auth/logout",
            LockedNaContract::V2LogoutNoResource,
            "LogoutAuthRequest",
        ),
    ] {
        let key = MethodKey::new(version, "agent", method, "request");
        for invalid in [
            MethodKey::new(3 - version, "agent", method, "request"),
            MethodKey::new(version, "client", method, "request"),
            MethodKey::new(version, "agent", method, "notification"),
            MethodKey::new(version, "agent", "initialize", "request"),
        ] {
            assert!(NotApplicable::from_locked_contract(
                invalid,
                Dimension::UnknownResource,
                Some(contract.clone())
            )
            .is_err());
        }
        assert!(NotApplicable::from_locked_contract(
            key.clone(),
            Dimension::IllegalState,
            Some(contract.clone())
        )
        .is_err());
        let mut coverage = ExecutionCoverage::from_manifest(&manifest());
        coverage.register(key.clone());
        coverage
            .record_not_applicable(
                NotApplicable::from_locked_contract(
                    key,
                    Dimension::UnknownResource,
                    Some(contract),
                )
                .unwrap(),
            )
            .unwrap();
        let report = coverage.report().unwrap();
        let row = report["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["method"] == method && r["version"] == version)
            .unwrap();
        let dim = row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["dimension"] == "UnknownResource")
            .unwrap();
        let evidence = &dim["evidence"][0];
        assert_eq!(evidence["status"], "N/A");
        assert!(evidence["probe"].is_null());
        assert!(evidence["contract"]
            .as_str()
            .unwrap()
            .contains(&format!("src/v{version}/agent.rs::{schema_type}")));
        assert!(coverage.observed_methods().is_empty());
    }
}

#[test]
fn schema_lock_requires_one_unambiguous_matching_package() {
    use method_executor::has_locked_schema;
    let current = include_str!("../../../Cargo.lock");
    assert!(has_locked_schema(current));
    let package = current
        .split("[[package]]\n")
        .find(|body| body.starts_with("name = \"agent-client-protocol-schema\"\n"))
        .unwrap();
    let old = format!("[[package]]\n{package}");
    let new = old.replace("1.11.0", "1.12.0");
    for (case, candidate) in [
        ("duplicate", format!("{current}\n{old}")),
        (
            "newer version beside retained lock",
            format!("{current}\n{new}"),
        ),
        ("wrong version", current.replace(&old, &new)),
        (
            "wrong registry",
            current.replace(&old, &old.replace("crates.io-index", "different-index")),
        ),
        (
            "wrong checksum",
            current.replace(&old, &old.replace("3d9a84a7", "0d9a84a7")),
        ),
        (
            "old block outside a package",
            format!("{}\n{package}", current.replace(&old, &new)),
        ),
        (
            "noncanonical duplicate header",
            format!("{current}\n{}", new.replace("[[package]]", "[[ package ]]")),
        ),
    ] {
        assert!(!has_locked_schema(&candidate), "{case}");
    }
}

#[test]
fn schema_lock_rejects_duplicate_identity_fields() {
    let lock = include_str!("../../../Cargo.lock");
    let checksum =
        "checksum = \"3d9a84a76a4f44721e0d8dabcd85b219893c43d6171a4a033d84844d85880823\"";
    for key in ["version", "source", "checksum"] {
        let duplicate = lock.replace(checksum, &format!("{checksum}\n{key} = \"other\""));
        assert!(!method_executor::has_locked_schema(&duplicate), "{key}");
    }
}

#[test]
fn schema_lock_ignores_package_text_inside_toml_strings() {
    let lock = include_str!("../../../Cargo.lock");
    let body = lock
        .split("[[package]]\n")
        .find(|body| body.starts_with("name = \"agent-client-protocol-schema\"\n"))
        .unwrap();
    let fake = format!("version = 4\nnote = \"\"\"\n[[package]]\n{body}\"\"\"\n[[package]]\nname = \"other\"\nversion = \"1.0.0\"\n");
    let parsed = fake.parse::<toml::Table>().unwrap();
    let packages = parsed["package"].as_array().unwrap();
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0]["name"].as_str(), Some("other"));
    assert!(!method_executor::has_locked_schema(&fake));
}
