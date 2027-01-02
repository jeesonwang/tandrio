//! Exact agent response receipts for the negotiated extension calls.
use super::common::runtime::AcpTestRig;
use super::method_executor::{
    confirm_written, extension_negotiated, EvidenceError, ExecutionCoverage, MethodKey,
    NotApplicable, RpcId,
};
use acp::ProtocolFlavor;
use serde_json::{json, Value};
use std::time::Duration;

pub(super) async fn record_extension_responses(
    coverage: &mut ExecutionCoverage,
    flavor: ProtocolFlavor,
) {
    let mut rig = AcpTestRig::start(flavor).await;
    rig.capture_sent_frames();
    rig.set_client_capabilities(
        json!({"_meta":{"tandrio":{"version":1,"queue":{},"steer":{},"taskKill":{}}}}),
    );
    rig.initialize().await;
    let session = rig.open_session().await;
    let methods = ["_tandrio/steer", "_tandrio/tasks/kill", "_tandrio/queue"];
    let ids = [
        RpcId::String("71".into()),
        RpcId::Number(71),
        RpcId::String("72".into()),
    ];
    let params = [
        json!({"sessionId": session, "promptId":"absent", "generation":1, "text":"unused"}),
        json!({"sessionId": session, "taskId":"absent"}),
        json!({"sessionId": session, "text":"  "}),
    ];
    let mut receipts = Vec::new();
    for i in 0..methods.len() {
        rig.send_value(
            json!({"jsonrpc":"2.0","id":ids[i].value(),"method":methods[i],"params":params[i]}),
        )
        .await;
        let response = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(frame) = rig
                    .trace()
                    .frames
                    .iter()
                    .find(|frame| frame.get("id") == Some(&ids[i].value()))
                {
                    break frame.clone();
                }
                rig.receive_frames().await;
            }
        })
        .await
        .expect("typed extension response");
        match methods[i] {
            "_tandrio/tasks/kill" => assert_eq!(response["result"]["outcome"], "notFound"),
            method => {
                let reason = if method == "_tandrio/queue" {
                    "queue text is empty"
                } else {
                    "steer target is not active"
                };
                assert_eq!(response["error"]["code"], -32602);
                assert_eq!(response["error"]["data"], reason);
            }
        }
        receipts.push(confirm_written(&rig.gateway(), &ids[i]).await.unwrap());
    }
    // Include late duplicate responses in the ledger before certifying the batch.
    tokio::time::timeout(Duration::from_secs(5), rig.collect())
        .await
        .expect("extension responses did not settle");
    assert_advertisement_controls(&rig, flavor);
    let absent = "version = 4\npackage = []";
    let current = include_str!("../../../../Cargo.lock");
    let duplicate = format!(
        "{current}\n[[package]]\nname = \"agent-client-protocol-schema\"\nversion = \"2.0.0\"\n"
    );
    let changed = current.replace(
        "3d9a84a76a4f44721e0d8dabcd85b219893c43d6171a4a033d84844d85880823",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    for i in 0..methods.len() {
        let other = (i + 1) % methods.len();
        let key = MethodKey::new(flavor.version(), "agent", methods[i], "request");
        let certify = |method: &MethodKey, id: &RpcId, receipt| {
            NotApplicable::extension_response(&rig, method, id, receipt)
        };
        assert!(matches!(
            certify(&key, &ids[i], &receipts[other]),
            Err(EvidenceError::WrittenNotConfirmed)
        ));
        assert!(matches!(
            certify(&key, &ids[other], &receipts[i]),
            Err(EvidenceError::MissingOrRepeatedRequest)
        ));
        let wrong_type = match &ids[i] {
            RpcId::String(text) => RpcId::Number(text.parse().unwrap()),
            RpcId::Number(number) => RpcId::String(number.to_string()),
            RpcId::Null => unreachable!(),
        };
        assert!(matches!(
            certify(&key, &wrong_type, &receipts[i]),
            Err(EvidenceError::MissingOrRepeatedRequest)
        ));
        let wrong_method = MethodKey::new(flavor.version(), "agent", methods[other], "request");
        assert!(matches!(
            certify(&wrong_method, &ids[i], &receipts[i]),
            Err(EvidenceError::MissingOrRepeatedRequest)
        ));
        let wrong_version = MethodKey::new(3 - flavor.version(), "agent", methods[i], "request");
        assert!(matches!(
            certify(&wrong_version, &ids[i], &receipts[i]),
            Err(EvidenceError::WrongProtocolFlavor)
        ));
        for wrong in [
            MethodKey::new(flavor.version(), "client", methods[i], "request"),
            MethodKey::new(flavor.version(), "agent", methods[i], "notification"),
        ] {
            assert!(matches!(
                certify(&wrong, &ids[i], &receipts[i]),
                Err(EvidenceError::UnsupportedDirection)
            ));
        }
        for lock in [absent, &duplicate, &changed] {
            NotApplicable::assert_extension_rejects_lock(lock, &rig, &key, &ids[i], &receipts[i]);
        }
        let proof = certify(&key, &ids[i], &receipts[i]).unwrap();
        coverage.register(key);
        coverage.record_not_applicable(proof).unwrap();
    }
    rig.close_client().await;
    tokio::time::timeout(Duration::from_secs(5), rig.join_agent())
        .await
        .unwrap();
}

fn assert_advertisement_controls(rig: &AcpTestRig, flavor: ProtocolFlavor) {
    let sent = rig.captured_sent_frames().unwrap();
    let received = &rig.trace().frames;
    let init_id = &sent[0]["id"];
    let response_index = received
        .iter()
        .position(|frame| frame.get("id") == Some(init_id) && frame.get("result").is_some())
        .unwrap();
    let (client_path, agent_path) = match flavor {
        ProtocolFlavor::V1 => (
            "/params/clientCapabilities/_meta/tandrio",
            "/result/agentCapabilities/_meta/tandrio",
        ),
        ProtocolFlavor::V2 => (
            "/params/capabilities/_meta/tandrio",
            "/result/_meta/tandrio",
        ),
    };
    for capability in ["queue", "steer", "taskKill"] {
        assert!(extension_negotiated(
            &sent,
            received,
            flavor.version(),
            capability
        ));
        let mut missing_client = sent.clone();
        missing_client[0]
            .pointer_mut(client_path)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(capability)
            .unwrap();
        assert!(!extension_negotiated(
            &missing_client,
            received,
            flavor.version(),
            capability
        ));
        let mut missing_agent = received.clone();
        missing_agent[response_index]
            .pointer_mut(agent_path)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(capability)
            .unwrap();
        assert!(!extension_negotiated(
            &sent,
            &missing_agent,
            flavor.version(),
            capability
        ));
        let mut mismatched = received.clone();
        mismatched[response_index]["result"]["protocolVersion"] = json!(3 - flavor.version());
        assert!(!extension_negotiated(
            &sent,
            &mismatched,
            flavor.version(),
            capability
        ));
    }
}

#[tokio::test]
async fn v1_steer_and_kill_only_record_their_own_written_responses() {
    assert_version_report(ProtocolFlavor::V1).await;
}

#[tokio::test]
async fn v2_queue_steer_and_kill_record_their_own_written_responses() {
    assert_version_report(ProtocolFlavor::V2).await;
}

async fn assert_version_report(flavor: ProtocolFlavor) {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    record_extension_responses(&mut coverage, flavor).await;
    assert!(coverage.observed_methods().is_empty());
    let report = coverage.report().unwrap();
    let mut proofs = Vec::new();
    for row in report["methods"].as_array().unwrap() {
        for dim in row["dimensions"].as_array().unwrap() {
            let records = dim["evidence"].as_array().unwrap();
            if records.is_empty() {
                continue;
            }
            assert_eq!(dim["dimension"], "ZeroResponse");
            assert_eq!(row["version"], flavor.version());
            assert_eq!(row["side"], "agent");
            assert_eq!(row["message"], "request");
            assert_eq!(records.len(), 1);
            assert_eq!(records[0]["status"], "N/A");
            let probe = &records[0]["probe"];
            assert_eq!(probe["proof_kind"], "outbox_written");
            assert!(probe["physical_flush"].is_u64() && probe["ticket"].is_string());
            match row["method"].as_str().unwrap() {
                "_tandrio/queue" => assert_eq!(probe["id"], "72"),
                "_tandrio/steer" => assert_eq!(probe["id"], "71"),
                "_tandrio/tasks/kill" => assert_eq!(probe["id"], 71),
                other => panic!("unexpected evidence for {other}"),
            }
            println!(
                "EXTENSION_ZERO_RESPONSE={}",
                json!({"version":row["version"],"side":row["side"],"message":row["message"],"method":row["method"],"dimension":dim})
            );
            proofs.push(probe);
        }
    }
    assert_eq!(proofs.len(), 3);
    for (i, proof) in proofs.iter().enumerate() {
        for other in &proofs[..i] {
            assert_eq!(proof["connection"], other["connection"]);
            assert_ne!(proof["ticket"], other["ticket"]);
            assert_ne!(proof["physical_flush"], other["physical_flush"]);
        }
    }
}
