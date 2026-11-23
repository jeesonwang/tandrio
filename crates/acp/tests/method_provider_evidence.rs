//! Task7AE provider observations remain independently exercised for v1 and v2.

use acp::ProtocolFlavor;
use serde_json::Value;

#[path = "method_cases/auth.rs"]
mod auth_cases;
mod common;
#[path = "common/method_executor.rs"]
pub mod method_executor;
#[path = "method_cases/providers.rs"]
mod provider_cases;

use method_executor::{Dimension, ExecutionCoverage, MethodKey, RpcId};
use provider_cases::record_provider_cases;

async fn provider_dimensions_are_recorded(flavor: ProtocolFlavor) {
    let manifest: Value =
        serde_json::from_str(include_str!("fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    match flavor {
        ProtocolFlavor::V1 => auth_cases::record_v1_auth_successes(&mut coverage).await,
        ProtocolFlavor::V2 => auth_cases::record_v2_auth_successes(&mut coverage).await,
    }
    record_provider_cases(flavor, &mut coverage).await;
    let report = coverage.report().unwrap();
    for (method, dimension, id) in [
        (
            "providers/list",
            Dimension::Success,
            RpcId::String(format!("provider-v{}-step-0", flavor.version())),
        ),
        (
            "providers/list",
            Dimension::InvalidParams,
            RpcId::Number(-101),
        ),
        (
            "providers/set",
            Dimension::InvalidParams,
            RpcId::String(format!("provider-v{}-step-2", flavor.version())),
        ),
        (
            "providers/disable",
            Dimension::InvalidParams,
            RpcId::Number(-103),
        ),
        (
            "providers/disable",
            Dimension::Success,
            RpcId::String(format!("provider-v{}-disable", flavor.version())),
        ),
    ] {
        let key = MethodKey::new(flavor.version(), "agent", method, "request");
        assert!(coverage.has_dimension(&key, dimension));
        let row = report["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["version"] == flavor.version() && row["method"] == method)
            .unwrap();
        let dimension_name = format!("{dimension:?}");
        let evidence = &row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["dimension"] == dimension_name)
            .unwrap()["evidence"];
        assert_eq!(evidence.as_array().unwrap().len(), 1);
        assert_eq!(evidence[0]["status"], "OBSERVED");
        let proof = &evidence[0]["proof"];
        assert_eq!(proof["id"], id.value());
        assert_eq!(proof["proof_kind"], "outbox_written");
        assert!(
            proof["ticket"].is_string()
                && proof["physical_flush"].is_u64()
                && proof["connection"].is_string()
        );
        assert_eq!(proof["sessions_before"], 0);
        assert_eq!(proof["sessions_after"], 0);
        assert_eq!(proof["histories_before"], 0);
        assert_eq!(proof["histories_after"], 0);
        assert_eq!(
            proof["outcome"],
            if dimension == Dimension::Success {
                "Success"
            } else {
                "Error(-32602)"
            }
        );
    }
    for method in ["providers/list", "providers/set", "providers/disable"] {
        let key = MethodKey::new(flavor.version(), "agent", method, "request");
        assert!(coverage.has_dimension(&key, Dimension::ZeroResponse));
        let row = report["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["version"] == flavor.version() && row["method"] == method)
            .unwrap();
        let zero = row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["dimension"] == "ZeroResponse")
            .unwrap();
        assert_eq!(zero["evidence"].as_array().unwrap().len(), 1);
        assert_eq!(zero["evidence"][0]["status"], "N/A");
        let expected_id = match method {
            "providers/list" => RpcId::String(format!("provider-v{}-step-0", flavor.version())),
            "providers/set" => RpcId::String(format!("provider-v{}-step-2", flavor.version())),
            _ => RpcId::Number(-103),
        };
        assert_eq!(zero["evidence"][0]["probe"]["id"], expected_id.value());
        for dimension in [
            Dimension::IllegalState,
            Dimension::Cancel,
            Dimension::Capability,
            Dimension::Security,
        ] {
            assert!(!coverage.has_dimension(&key, dimension));
        }
        let security = row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["dimension"] == "Security")
            .unwrap();
        assert_eq!(security["status"], "OPEN");
        assert!(security["evidence"].as_array().unwrap().is_empty());
        let unknown = row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["dimension"] == "UnknownResource")
            .unwrap();
        if method == "providers/list" {
            assert!(coverage.has_dimension(&key, Dimension::UnknownResource));
            assert_eq!(unknown["status"], "RECORDED");
            assert_eq!(unknown["evidence"].as_array().unwrap().len(), 1);
            assert_eq!(unknown["evidence"][0]["status"], "N/A");
            assert!(unknown["evidence"][0]["probe"].is_null());
            assert!(unknown["evidence"][0]["contract"]
                .as_str()
                .unwrap()
                .contains(&format!(
                    "src/v{}/agent.rs::ListProvidersRequest",
                    flavor.version()
                )));
        } else {
            assert!(!coverage.has_dimension(&key, Dimension::UnknownResource));
            assert_eq!(unknown["status"], "OPEN");
            assert!(unknown["evidence"].as_array().unwrap().is_empty());
        }
        assert!(!coverage.has_dimension(
            &MethodKey::new(3 - flavor.version(), "agent", method, "request"),
            Dimension::UnknownResource
        ));
        assert!(!coverage.has_dimension(
            &MethodKey::new(3 - flavor.version(), "agent", method, "request"),
            Dimension::Success
        ));
    }
    assert!(!coverage.has_dimension(
        &MethodKey::new(flavor.version(), "agent", "providers/set", "request"),
        Dimension::Success
    ));
    assert_eq!(report["complete"], false);
}

#[tokio::test]
async fn v1_provider_dimensions_require_own_real_written_and_state() {
    provider_dimensions_are_recorded(ProtocolFlavor::V1).await;
}
#[tokio::test]
async fn v2_provider_dimensions_require_own_real_written_and_state() {
    provider_dimensions_are_recorded(ProtocolFlavor::V2).await;
}
