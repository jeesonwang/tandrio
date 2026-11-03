//! First live executor batch. Passing this target proves only the named cases;
//! the emitted 60-row report and strict completeness check remain OPEN.

use std::collections::BTreeSet;

use acp::ProtocolFlavor;
use serde_json::Value;

mod common;
#[path = "method_cases/lifecycle.rs"]
mod lifecycle_cases;
#[path = "common/method_executor.rs"]
pub mod method_executor;

use method_executor::{CoverageError, Dimension, ExecutionCoverage, LockedMethodSet, MethodKey};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actual_initialize_and_lifecycle_cases_record_partial_evidence() {
    let manifest: Value =
        serde_json::from_str(include_str!("fixtures/method_manifest.json")).unwrap();
    LockedMethodSet.check_manifest(&manifest).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        lifecycle_cases::run(flavor, &mut coverage).await;
    }

    let expected = [1, 2]
        .into_iter()
        .flat_map(|version| {
            [
                "initialize",
                "session/new",
                "session/list",
                "session/close",
                "session/resume",
                "session/fork",
                "session/delete",
            ]
            .into_iter()
            .map(move |method| MethodKey::new(version, "agent", method, "request"))
        })
        .chain([MethodKey::new(1, "agent", "session/load", "request")])
        .collect::<BTreeSet<_>>();
    for method in &expected {
        assert!(
            coverage.has_dimension(method, Dimension::Success),
            "{method:?}"
        );
        // Isolated startup rejections have raw-frame + EOF/Closed evidence,
        // not an admitted normal response ticket. Their formal dimensions stay
        // OPEN until a dedicated startup Observed constructor is implemented.
        if method.method == "initialize" {
            assert!(
                !coverage.has_dimension(method, Dimension::InvalidParams),
                "{method:?}"
            );
            assert!(
                coverage.has_dimension(method, Dimension::IllegalState),
                "{method:?}"
            );
        } else {
            assert!(
                coverage.has_dimension(method, Dimension::InvalidParams),
                "{method:?}"
            );
            assert!(
                !coverage.has_dimension(method, Dimension::IllegalState),
                "{method:?}"
            );
        }
        assert!(
            coverage.has_dimension(method, Dimension::ZeroResponse),
            "{method:?}"
        );
    }
    for method in &expected {
        if matches!(
            method.method.as_str(),
            "session/close" | "session/resume" | "session/load" | "session/fork" | "session/delete"
        ) {
            assert!(
                coverage.has_dimension(method, Dimension::UnknownResource),
                "{method:?}"
            );
        } else {
            assert!(
                !coverage.has_dimension(method, Dimension::UnknownResource),
                "{method:?}"
            );
        }
        for dimension in [
            Dimension::Cancel,
            Dimension::Capability,
            Dimension::Security,
        ] {
            assert!(
                !coverage.has_dimension(method, dimension),
                "{method:?} {dimension:?} stays OPEN"
            );
        }
    }
    assert_eq!(coverage.observed_methods(), expected);
    assert!(
        matches!(
            coverage.validate(),
            Err(CoverageError::MissingRegisteredMethods(_))
        ),
        "remaining declared methods must stay strictly incomplete"
    );
    let report = coverage.report().unwrap();
    assert_eq!(report["complete"], false);
    assert_eq!(report["methods"].as_array().unwrap().len(), 60);
    println!("PARTIAL_METHOD_EXECUTION_REPORT={report}");
}

#[tokio::test]
async fn actual_null_initialize_uses_typed_id_and_written_receipt() {
    lifecycle_cases::isolated_null_initialize().await;
}

#[tokio::test]
async fn v1_startup_lifecycle_rejections_have_real_response_eof_and_termination() {
    lifecycle_cases::startup_evidence(ProtocolFlavor::V1).await;
}

#[tokio::test]
async fn v2_startup_lifecycle_rejections_have_real_response_eof_and_termination() {
    lifecycle_cases::startup_evidence(ProtocolFlavor::V2).await;
}
