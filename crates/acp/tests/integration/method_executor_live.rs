//! First live executor batch. Passing this target proves only the named cases;
//! the emitted 60-row report and strict completeness check remain OPEN.

use std::collections::BTreeSet;

use acp::ProtocolFlavor;
use serde_json::Value;

use crate::common;
use crate::method_cases_auth as auth_cases;
use crate::method_cases_extensions as extension_cases;
use crate::method_cases_lifecycle as lifecycle_cases;
use crate::method_cases_providers as provider_cases;
use crate::method_executor;
use crate::method_prompt_cancel_support::shared as method_prompt_cancel_support;

use method_executor::{
    CoverageError, Dimension, ExecutionCoverage, LockedMethodSet, MethodKey, NotApplicable,
};

#[tokio::test]
async fn dropping_an_idle_peer_closes_the_agent_stream() {
    use tokio::io::AsyncReadExt;

    let (client, mut agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let peer = common::peer::Peer::spawn(read, write);
    tokio::task::yield_now().await;
    drop(peer);

    let mut byte = [0];
    let read = tokio::time::timeout(std::time::Duration::from_secs(1), agent.read(&mut byte))
        .await
        .expect("the peer reader kept the client stream open")
        .unwrap();
    assert_eq!(read, 0);
}

#[tokio::test]
async fn dropping_an_idle_rig_releases_the_registry_and_home() {
    use std::{sync::Arc, time::Duration};

    let mut rig = common::runtime::AcpTestRig::start(ProtocolFlavor::V1).await;
    assert!(rig.initialize().await.get("result").is_some());
    rig.open_session().await;
    let registry = Arc::downgrade(&rig.gateway().lifecycle().registry());
    let home = rig.cwd().parent().unwrap().to_owned();
    drop(rig);

    tokio::time::timeout(Duration::from_secs(5), async {
        while registry.upgrade().is_some() || home.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("idle test server retained its session or temporary home");
}

#[tokio::test]
async fn peer_sent_evidence_is_opt_in_complete_and_bounded() {
    let (client, _agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    assert!(peer.captured_sent_frames().is_none());
    peer.capture_sent_frames();
    let first = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize"});
    let second = serde_json::json!({"jsonrpc":"2.0","id":2,"method":"session/list"});
    peer.send_value(first.clone()).await;
    peer.send_value(second.clone()).await;
    assert_eq!(peer.captured_sent_frames(), Some(vec![first, second]));
    peer.write_raw(br#"{"jsonrpc":"2.0"}"#).await;
    assert!(peer.captured_sent_frames().is_none());

    let (client, _agent) = tokio::io::duplex(2 * 1024 * 1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    peer.capture_sent_frames();
    peer.write_raw(&vec![b' '; 1024 * 1024 + 1]).await;
    assert!(peer.captured_sent_frames().is_none());
}

#[tokio::test]
async fn peer_wait_id_observes_queued_incomplete_eof_without_collecting() {
    use tokio::io::AsyncWriteExt;

    let (client, mut agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    agent
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"one\",\"result\":{}}\n\r")
        .await
        .unwrap();
    agent.shutdown().await.unwrap();
    let response = peer.wait_id("one", std::time::Duration::from_secs(2)).await;
    assert!(response.get("result").is_some());
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while peer.observed_complete_frames() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reader must publish its incomplete EOF without consuming the event");
    assert!(!peer.trace().closed, "the queued close was not consumed");
}

#[tokio::test(start_paused = true)]
async fn event_wait_dispatches_batches_without_waiting_for_silence() {
    use tokio::io::AsyncWriteExt;
    use tokio::time::{timeout, Duration, Instant};

    let (client, mut agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    peer.capture_sent_frames();
    peer.begin_call_id("1", "probe", serde_json::json!({}))
        .await;
    let frame = serde_json::json!([
        {"jsonrpc":"2.0","id":1,"result":"numeric"},
        {"jsonrpc":"2.0","id":"1","result":"string"}
    ]);
    let notice = serde_json::json!({"jsonrpc":"2.0","method":"notice"});
    agent
        .write_all(format!("{frame}\n{notice}\n").as_bytes())
        .await
        .unwrap();
    let start = Instant::now();
    assert!(timeout(Duration::from_millis(50), peer.receive_batch())
        .await
        .unwrap());
    assert!(Instant::now() - start < Duration::from_millis(50));
    assert_eq!(peer.trace().frames, [frame, notice]);
    assert!(peer.complete_frame_received(0).is_some());
    assert!(peer.complete_frame_received(1).is_some());
    assert_eq!(peer.take_id("1").unwrap()["result"], "string");
    assert!(peer.take_id("1").is_none());

    // A cancelled wait must leave the next message and EOF observable.
    assert!(timeout(Duration::from_millis(50), peer.receive_batch())
        .await
        .is_err());
    agent.write_all(b"{\"method\":\"late\"}\n").await.unwrap();
    assert!(peer.receive_batch().await);
    assert_eq!(peer.trace().frames[2]["method"], "late");
    peer.try_shutdown().await.unwrap();
    agent.shutdown().await.unwrap();
    assert!(!peer.receive_batch().await);
    assert!(!peer.receive_batch().await);
    assert!(peer.observed_clean_eof());
    assert_eq!(peer.sealed_dispatch_counts(), Some(&[1, 1, 1][..]));
}

#[tokio::test(start_paused = true)]
async fn quiet_collection_still_observes_late_frames_and_restarts_the_idle_window() {
    use tokio::io::AsyncWriteExt;
    use tokio::time::{sleep, Duration, Instant};

    let (client, mut agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    agent.write_all(b"{\"id\":\"first\"}\n").await.unwrap();
    let start = Instant::now();
    let (frames, ()) = tokio::join!(peer.collect(), async {
        sleep(Duration::from_millis(150)).await;
        agent.write_all(b"{\"id\":\"late\"}\n").await.unwrap();
    });
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[1]["id"], "late");
    assert!(start.elapsed() >= Duration::from_millis(350));
}

#[tokio::test]
async fn peer_distinguishes_clean_eof_from_a_read_error() {
    use tokio::io::AsyncWriteExt;

    let (client, mut agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    agent.write_all(b"\xff\n").await.unwrap();
    peer.collect().await;
    assert!(peer.trace().closed);
    assert!(!peer.observed_clean_eof());

    let (client, mut agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    agent.shutdown().await.unwrap();
    peer.collect().await;
    assert!(peer.trace().closed);
    assert!(
        peer.observed_clean_eof(),
        "clean EOF must be positively observed"
    );

    let (client, mut agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    agent
        .write_all(br#"{"jsonrpc":"2.0","id":"one","result":{}}"#)
        .await
        .unwrap();
    agent.shutdown().await.unwrap();
    peer.collect().await;
    assert!(peer.trace().closed);
    assert!(
        !peer.observed_clean_eof(),
        "a JSON value without its frame delimiter is not a clean frame boundary"
    );
    assert!(
        !peer.observed_complete_frames(),
        "a parsed value without its delimiter is not a complete response frame"
    );

    let (client, mut agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    agent
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"one\",\"result\":{}}\n\r")
        .await
        .unwrap();
    agent.shutdown().await.unwrap();
    peer.collect().await;
    assert_eq!(peer.trace().frames.len(), 1);
    assert!(!peer.observed_clean_eof());
    assert!(
        !peer.observed_complete_frames(),
        "an unterminated trailing CR is not a complete response stream"
    );

    let (client, mut agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    agent
        .write_all(b"\r\n{\"jsonrpc\":\"2.0\",\"id\":\"one\",\"result\":{}}\r\n")
        .await
        .unwrap();
    agent.shutdown().await.unwrap();
    peer.collect().await;
    assert!(peer.observed_clean_eof());
    assert!(peer.observed_complete_frames());
    assert_eq!(peer.trace().frames.len(), 1);
    assert_eq!(peer.trace().frames[0]["id"], "one");
}

#[tokio::test]
async fn startup_provenance_rejects_unbound_factory_and_multiple_inputs() {
    use std::sync::Arc;

    let home = tempfile::tempdir().unwrap();
    let factory = Arc::new(acp::ShellSessionFactory::new(acp::SessionStorageLayout {
        root: home.path().to_path_buf(),
    }));
    let rig = common::runtime::AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    assert!(method_executor::StartupSnapshot::capture(&rig).is_err());

    let (client, _agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    peer.send_value(serde_json::json!({"id": 1})).await;
    assert!(peer.sole_sent_frame().is_some());
    peer.send_value(serde_json::json!({"id": 2})).await;
    assert_eq!(peer.sent_frame_count(), 2);
    assert!(peer.sole_sent_frame().is_none());

    let (client, _agent) = tokio::io::duplex(1024);
    let (read, write) = tokio::io::split(client);
    let mut peer = common::peer::Peer::spawn(read, write);
    peer.write_raw(br#"{"jsonrpc":"2.0","id":1}"#).await;
    assert_eq!(peer.sent_frame_count(), 1);
    assert!(peer.sole_sent_frame().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actual_initialize_and_lifecycle_cases_record_partial_evidence() {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    LockedMethodSet.check_manifest(&manifest).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        lifecycle_cases::run(flavor, &mut coverage).await;
        lifecycle_cases::register_negotiated_initialize_invalid(flavor, &mut coverage).await;
        lifecycle_cases::register_startup_evidence(flavor, &mut coverage).await;
        lifecycle_cases::register_config_startup_evidence(flavor, &mut coverage).await;
        lifecycle_cases::register_real_config_mode_change(flavor, &mut coverage).await;
    }
    lifecycle_cases::register_legacy_model_selection(&mut coverage).await;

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
        assert!(
            coverage.has_dimension(method, Dimension::InvalidParams),
            "{method:?}"
        );
        assert_eq!(
            coverage.has_dimension(method, Dimension::IllegalState),
            method.method == "initialize",
            "{method:?}"
        );
        assert!(
            coverage.has_dimension(method, Dimension::ZeroResponse),
            "{method:?}"
        );
    }
    for method in &expected {
        if matches!(
            method.method.as_str(),
            "initialize"
                | "session/close"
                | "session/resume"
                | "session/load"
                | "session/fork"
                | "session/delete"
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
    let config_keys = [1, 2]
        .into_iter()
        .map(|version| MethodKey::new(version, "agent", "session/set_config_option", "request"))
        .chain([MethodKey::new(1, "agent", "session/set_mode", "request")])
        .collect::<BTreeSet<_>>();
    for key in &config_keys {
        assert!(
            coverage.has_dimension(key, Dimension::Success),
            "real config mode proof must appear in the combined report: {key:?}"
        );
        assert!(coverage.has_dimension(key, Dimension::ZeroResponse));
        assert!(!coverage.has_dimension(key, Dimension::IllegalState));
        assert!(coverage.has_dimension(key, Dimension::InvalidParams));
        assert!(coverage.has_dimension(key, Dimension::UnknownResource));
        for dimension in [
            Dimension::Cancel,
            Dimension::Capability,
            Dimension::Security,
        ] {
            assert!(!coverage.has_dimension(key, dimension));
        }
    }
    let model_key = MethodKey::new(1, "agent", "session/set_model", "request");
    assert!(coverage.has_dimension(&model_key, Dimension::Success));
    assert!(coverage.has_dimension(&model_key, Dimension::ZeroResponse));
    assert!(coverage.has_dimension(&model_key, Dimension::InvalidParams));
    assert!(coverage.has_dimension(&model_key, Dimension::UnknownResource));
    assert!(coverage.has_dimension(&model_key, Dimension::Capability));
    for dimension in [
        Dimension::IllegalState,
        Dimension::Cancel,
        Dimension::Security,
    ] {
        assert!(!coverage.has_dimension(&model_key, dimension));
    }
    let mut observed = expected.clone();
    observed.extend(config_keys.iter().cloned());
    observed.insert(model_key);
    assert_eq!(coverage.observed_methods(), observed);
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let key = MethodKey::new(flavor.version(), "agent", "session/prompt", "request");
        coverage.register(key.clone());
        coverage
            .record(method_prompt_cancel_support::rejected_prompt(flavor, false).await)
            .unwrap();
        coverage
            .record(method_prompt_cancel_support::rejected_prompt(flavor, true).await)
            .unwrap();
        coverage
            .record(method_prompt_cancel_support::overlapping_prompt(flavor).await)
            .unwrap();
        if flavor == ProtocolFlavor::V1 {
            record_v1_prompt_success(&mut coverage).await;
        }
        assert_eq!(
            coverage.has_dimension(&key, Dimension::Success),
            flavor == ProtocolFlavor::V1
        );
        for dimension in [
            Dimension::UnknownResource,
            Dimension::InvalidParams,
            Dimension::IllegalState,
        ] {
            assert!(coverage.has_dimension(&key, dimension));
        }
        for dimension in [
            Dimension::Cancel,
            Dimension::Capability,
            Dimension::Security,
        ] {
            assert!(!coverage.has_dimension(&key, dimension));
        }
        assert_eq!(
            coverage.has_dimension(&key, Dimension::ZeroResponse),
            flavor == ProtocolFlavor::V1
        );
        observed.insert(key);
    }
    record_v1_busy_fork(&mut coverage).await;
    record_v2_busy_fork_and_prompt(&mut coverage).await;
    record_v2_prompt_cancel_pair(&mut coverage).await;
    assert!(coverage.has_dimension(
        &MethodKey::new(2, "agent", "session/prompt", "request"),
        Dimension::Success
    ));
    assert!(coverage.has_dimension(
        &MethodKey::new(2, "agent", "session/prompt", "request"),
        Dimension::ZeroResponse
    ));
    assert!(coverage.has_dimension(
        &MethodKey::new(2, "agent", "session/fork", "request"),
        Dimension::IllegalState
    ));
    assert!(coverage.has_dimension(
        &MethodKey::new(1, "agent", "session/fork", "request"),
        Dimension::IllegalState
    ));
    assert_eq!(coverage.observed_methods(), observed);
    auth_cases::record_v1_auth_successes(&mut coverage).await;
    for method in ["authenticate", "logout"] {
        let key = MethodKey::new(1, "agent", method, "request");
        assert!(coverage.has_dimension(&key, Dimension::Success));
        assert!(coverage.has_dimension(&key, Dimension::ZeroResponse));
        assert!(
            coverage.has_dimension(&key, Dimension::InvalidParams),
            "each login/logout row requires its own actual InvalidParams proof: {key:?}"
        );
        assert_eq!(
            coverage.has_dimension(&key, Dimension::UnknownResource),
            method == "logout"
        );
        for dimension in [
            Dimension::IllegalState,
            Dimension::Cancel,
            Dimension::Capability,
            Dimension::Security,
        ] {
            assert!(!coverage.has_dimension(&key, dimension));
        }
        observed.insert(key);
    }
    auth_cases::record_v2_auth_successes(&mut coverage).await;
    for method in ["auth/login", "auth/logout"] {
        let key = MethodKey::new(2, "agent", method, "request");
        assert!(coverage.has_dimension(&key, Dimension::Success));
        assert!(coverage.has_dimension(&key, Dimension::ZeroResponse));
        assert!(
            coverage.has_dimension(&key, Dimension::InvalidParams),
            "each login/logout row requires its own actual InvalidParams proof: {key:?}"
        );
        assert_eq!(
            coverage.has_dimension(&key, Dimension::UnknownResource),
            method == "auth/logout"
        );
        for dimension in [
            Dimension::IllegalState,
            Dimension::Cancel,
            Dimension::Capability,
            Dimension::Security,
        ] {
            assert!(!coverage.has_dimension(&key, dimension));
        }
        observed.insert(key);
    }
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        provider_cases::record_provider_cases(flavor, &mut coverage).await;
        for method in ["providers/list", "providers/set", "providers/disable"] {
            let key = MethodKey::new(flavor.version(), "agent", method, "request");
            assert!(coverage.has_dimension(&key, Dimension::InvalidParams));
            assert!(coverage.has_dimension(&key, Dimension::ZeroResponse));
            assert_eq!(
                coverage.has_dimension(&key, Dimension::Success),
                method != "providers/set"
            );
            for dimension in [
                Dimension::IllegalState,
                Dimension::Cancel,
                Dimension::Capability,
                Dimension::Security,
            ] {
                assert!(!coverage.has_dimension(&key, dimension));
            }
            assert_eq!(
                coverage.has_dimension(&key, Dimension::UnknownResource),
                method == "providers/list"
            );
            observed.insert(key);
        }
    }
    assert_eq!(coverage.observed_methods(), observed);
    assert!(
        matches!(
            coverage.validate(),
            Err(CoverageError::MissingRegisteredMethods(_))
        ),
        "remaining declared methods must stay strictly incomplete"
    );
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        extension_cases::record_extension_responses(&mut coverage, flavor).await;
    }
    let report = coverage.report().unwrap();
    assert_eq!(report["complete"], false);
    assert_eq!(report["methods"].as_array().unwrap().len(), 60);
    assert_v2_prompt_cancel_report(&report);
    for (version, method) in [
        (1, "session/set_config_option"),
        (2, "session/set_config_option"),
        (1, "session/set_mode"),
    ] {
        let row = report["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["version"] == version && row["method"] == method)
            .unwrap();
        let success = row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dimension| dimension["dimension"] == "Success")
            .unwrap();
        assert_eq!(success["status"], "RECORDED");
        assert!(success["evidence"][0]["proof"]["effect"]
            .as_str()
            .unwrap()
            .starts_with("ConfigMode "));
        let invalid = row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dimension| dimension["dimension"] == "InvalidParams")
            .unwrap();
        assert_eq!(invalid["status"], "RECORDED");
        assert!(invalid["evidence"][0]["proof"]["effect"]
            .as_str()
            .unwrap()
            .starts_with("ConfigUnchanged "));
        let missing = row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dimension| dimension["dimension"] == "UnknownResource")
            .unwrap();
        assert_eq!(missing["status"], "RECORDED");
        assert!(missing["evidence"][0]["proof"]["effect"]
            .as_str()
            .unwrap()
            .starts_with("ConfigResourceAbsent "));
    }
    let model = report["methods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["version"] == 1 && row["method"] == "session/set_model")
        .unwrap();
    let model_success = model["dimensions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["dimension"] == "Success")
        .unwrap();
    assert_eq!(model_success["status"], "RECORDED");
    assert!(model_success["evidence"][0]["proof"]["effect"]
        .as_str()
        .unwrap()
        .starts_with("ConfigModel "));
    for (dimension, effect) in [
        ("InvalidParams", "ConfigUnchanged "),
        ("UnknownResource", "ConfigResourceAbsent "),
    ] {
        let result = model["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["dimension"] == dimension)
            .unwrap();
        assert_eq!(result["status"], "RECORDED");
        assert!(result["evidence"][0]["proof"]["effect"]
            .as_str()
            .unwrap()
            .starts_with(effect));
        if dimension == "UnknownResource" {
            assert!(result["evidence"][0]["proof"]["effect"]
                .as_str()
                .unwrap()
                .contains("model_control: { id:"));
        }
    }
    let model_zero_response = model["dimensions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["dimension"] == "ZeroResponse")
        .unwrap();
    assert_eq!(model_zero_response["evidence"][0]["status"], "N/A");
    for (version, method, effect) in [
        (1, "authenticate", "AuthGranted "),
        (1, "logout", "AuthRevoked "),
        (2, "auth/login", "AuthGranted "),
        (2, "auth/logout", "AuthRevoked "),
    ] {
        let row = report["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["version"] == version && row["method"] == method)
            .unwrap();
        let success = row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dimension| dimension["dimension"] == "Success")
            .unwrap();
        assert_eq!(success["status"], "RECORDED");
        assert!(success["evidence"][0]["proof"]["effect"]
            .as_str()
            .unwrap()
            .starts_with(effect));
        let zero = row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dimension| dimension["dimension"] == "ZeroResponse")
            .unwrap();
        assert!(zero["status"] == "RECORDED");
        let evidence = zero["evidence"].as_array().unwrap();
        assert!(evidence.len() == 1 && evidence[0]["status"] == "N/A");
        assert!(evidence[0]["probe"] == success["evidence"][0]["proof"]);
    }
    for version in [1, 2] {
        let row = report["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| {
                row["version"] == version
                    && row["side"] == "agent"
                    && row["method"] == "session/prompt"
                    && row["message"] == "request"
            })
            .unwrap();
        let dimension = |name: &str| {
            row["dimensions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["dimension"] == name)
                .unwrap()
        };
        let zero = dimension("ZeroResponse");
        let success = dimension("Success");
        let zero_evidence = zero["evidence"].as_array().unwrap();
        let success_evidence = success["evidence"].as_array().unwrap();
        assert!(zero["status"] == "RECORDED" && success["status"] == "RECORDED");
        assert!(zero_evidence.len() == 1 && zero_evidence[0]["status"] == "N/A");
        assert!(
            success_evidence.len() == 1
                && zero_evidence[0]["probe"] == success_evidence[0]["proof"]
        );
        let expected_id = if version == 1 { 701 } else { 1701 };
        assert_eq!(
            success_evidence[0]["proof"]["id"].as_u64(),
            Some(expected_id)
        );
    }
    let mut provider_connections = BTreeSet::new();
    for version in [1, 2] {
        let mut connections = BTreeSet::new();
        let mut tickets = BTreeSet::new();
        let mut flushes = BTreeSet::new();
        for (method, dimension, id) in [
            (
                "providers/list",
                "Success",
                serde_json::json!(format!("provider-v{version}-step-0")),
            ),
            ("providers/list", "InvalidParams", serde_json::json!(-101)),
            (
                "providers/set",
                "InvalidParams",
                serde_json::json!(format!("provider-v{version}-step-2")),
            ),
            (
                "providers/disable",
                "InvalidParams",
                serde_json::json!(-103),
            ),
            (
                "providers/disable",
                "Success",
                serde_json::json!(format!("provider-v{version}-disable")),
            ),
        ] {
            let row = report["methods"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| {
                    row["version"] == version
                        && row["side"] == "agent"
                        && row["method"] == method
                        && row["message"] == "request"
                })
                .unwrap();
            let selected = row["dimensions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["dimension"] == dimension)
                .unwrap();
            assert!(selected["status"] == "RECORDED");
            let evidence = selected["evidence"].as_array().unwrap();
            assert!(evidence.len() == 1 && evidence[0]["status"] == "OBSERVED");
            let proof = &evidence[0]["proof"];
            assert!(proof["id"] == id && proof["proof_kind"] == "outbox_written");
            assert!(
                proof["outcome"]
                    == if dimension == "Success" {
                        "Success"
                    } else {
                        "Error(-32602)"
                    }
            );
            for field in [
                "sessions_before",
                "sessions_after",
                "histories_before",
                "histories_after",
            ] {
                assert!(proof[field] == 0);
            }
            connections.insert(proof["connection"].as_str().unwrap().to_owned());
            assert!(tickets.insert(proof["ticket"].as_str().unwrap().to_owned()));
            assert!(flushes.insert(proof["physical_flush"].as_u64().unwrap()));
        }
        assert!(connections.len() == 1 && tickets.len() == 5 && flushes.len() == 5);
        assert!(provider_connections.insert(connections.into_iter().next().unwrap()));
        for (method, own_dimension) in [
            ("providers/list", "Success"),
            ("providers/set", "InvalidParams"),
            ("providers/disable", "InvalidParams"),
        ] {
            let row = report["methods"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| {
                    row["version"] == version
                        && row["side"] == "agent"
                        && row["method"] == method
                        && row["message"] == "request"
                })
                .unwrap();
            let dimension = |name: &str| {
                row["dimensions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|item| item["dimension"] == name)
                    .unwrap()
            };
            let zero = dimension("ZeroResponse");
            let own = dimension(own_dimension);
            let zero_evidence = zero["evidence"].as_array().unwrap();
            assert!(zero["status"] == "RECORDED");
            assert!(zero_evidence.len() == 1 && zero_evidence[0]["status"] == "N/A");
            assert!(zero_evidence[0]["probe"] == own["evidence"][0]["proof"]);
            for name in ["IllegalState", "Cancel", "Capability", "Security"] {
                assert!(dimension(name)["status"] == "OPEN");
                assert!(dimension(name)["evidence"].as_array().unwrap().is_empty());
            }
            let unknown = dimension("UnknownResource");
            if method == "providers/list" {
                assert_eq!(unknown["status"], "RECORDED");
                let evidence = unknown["evidence"].as_array().unwrap();
                assert_eq!(evidence.len(), 1);
                assert_eq!(evidence[0]["status"], "N/A");
                assert!(evidence[0]["probe"].is_null());
                assert!(evidence[0]["contract"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("src/v{version}/agent.rs::ListProvidersRequest")));
            } else {
                assert_eq!(unknown["status"], "OPEN");
                assert!(unknown["evidence"].as_array().unwrap().is_empty());
            }
            if method == "providers/set" {
                assert!(dimension("Success")["status"] == "OPEN");
                assert!(dimension("Success")["evidence"]
                    .as_array()
                    .unwrap()
                    .is_empty());
            }
        }
    }
    assert!(provider_connections.len() == 2);
    // Both negotiated versions must contribute their own provider evidence to
    // this invocation's report; another target's coverage cannot satisfy it.
    let provider_dimensions_recorded = [1, 2].into_iter().all(|version| {
        [
            ("providers/list", "Success", "OBSERVED"),
            ("providers/list", "UnknownResource", "N/A"),
            ("providers/list", "InvalidParams", "OBSERVED"),
            ("providers/set", "InvalidParams", "OBSERVED"),
            ("providers/disable", "InvalidParams", "OBSERVED"),
            ("providers/disable", "Success", "OBSERVED"),
            ("providers/list", "ZeroResponse", "N/A"),
            ("providers/set", "ZeroResponse", "N/A"),
            ("providers/disable", "ZeroResponse", "N/A"),
        ]
        .into_iter()
        .all(|(method, dimension, evidence_status)| {
            report["methods"].as_array().unwrap().iter().any(|row| {
                row["version"] == version
                    && row["side"] == "agent"
                    && row["method"] == method
                    && row["message"] == "request"
                    && row["dimensions"].as_array().unwrap().iter().any(|item| {
                        item["dimension"] == dimension
                            && item["status"] == "RECORDED"
                            && item["evidence"].as_array().is_some_and(|evidence| {
                                evidence.len() == 1 && evidence[0]["status"] == evidence_status
                            })
                    })
            })
        })
    });
    assert!(
        provider_dimensions_recorded,
        "TASK7AF_PROVIDER_REPORT_DIMENSIONS_MISSING"
    );
    println!("PARTIAL_METHOD_EXECUTION_REPORT={report}");
}

#[tokio::test]
async fn actual_null_initialize_uses_typed_id_and_written_receipt() {
    lifecycle_cases::isolated_null_initialize().await;
}

#[tokio::test]
async fn live_evidence_rejects_a_forged_response_with_a_real_written_ticket() {
    lifecycle_cases::reject_forged_request_evidence(false).await;
}

#[tokio::test]
async fn live_evidence_rejects_a_forged_request_with_a_real_written_ticket() {
    lifecycle_cases::reject_forged_request_evidence(true).await;
}

#[tokio::test]
async fn live_evidence_rejects_a_before_snapshot_taken_after_the_request() {
    lifecycle_cases::reject_late_before_snapshot().await;
}

#[tokio::test]
async fn lifecycle_evidence_cannot_certify_a_config_change() {
    lifecycle_cases::reject_config_effect_as_lifecycle_evidence().await;
}

#[tokio::test]
async fn config_invalid_evidence_rejects_a_changed_persisted_sidecar() {
    lifecycle_cases::reject_changed_config_sidecar().await;
}

#[tokio::test]
async fn config_success_evidence_rejects_an_unreadable_sidecar() {
    lifecycle_cases::reject_duplicate_config_sidecar().await;
}

#[tokio::test]
async fn unknown_resource_proof_requires_an_observed_absent_target() {
    lifecycle_cases::check_absent_session_snapshots().await;
}

#[tokio::test]
async fn disk_resource_absence_requires_an_empty_history_scope() {
    lifecycle_cases::check_nonempty_history_scope().await;
}

#[tokio::test]
async fn actual_config_mode_change_registers_partial_evidence() {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        lifecycle_cases::register_real_config_mode_change(flavor, &mut coverage).await;
        let key = MethodKey::new(
            flavor.version(),
            "agent",
            "session/set_config_option",
            "request",
        );
        assert!(coverage.has_dimension(&key, Dimension::Success));
        assert!(coverage.has_dimension(&key, Dimension::InvalidParams));
        assert!(coverage.has_dimension(&key, Dimension::UnknownResource));
    }
    let legacy = MethodKey::new(1, "agent", "session/set_mode", "request");
    assert!(coverage.has_dimension(&legacy, Dimension::Success));
    assert!(coverage.has_dimension(&legacy, Dimension::InvalidParams));
    assert!(coverage.has_dimension(&legacy, Dimension::UnknownResource));
    assert!(coverage.has_dimension(&legacy, Dimension::ZeroResponse));
    assert_eq!(coverage.report().unwrap()["complete"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actual_v1_legacy_model_change_registers_partial_evidence() {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    lifecycle_cases::register_legacy_model_selection(&mut coverage).await;
    let key = MethodKey::new(1, "agent", "session/set_model", "request");
    assert!(coverage.has_dimension(&key, Dimension::Success));
    assert!(coverage.has_dimension(&key, Dimension::ZeroResponse));
    assert!(coverage.has_dimension(&key, Dimension::InvalidParams));
    assert!(coverage.has_dimension(&key, Dimension::UnknownResource));
    assert!(coverage.has_dimension(&key, Dimension::Capability));
    for dimension in [
        Dimension::IllegalState,
        Dimension::Cancel,
        Dimension::Security,
    ] {
        assert!(!coverage.has_dimension(&key, dimension));
    }
    assert_eq!(coverage.report().unwrap()["complete"], false);
}

#[tokio::test]
async fn legacy_model_invalid_requires_negotiated_extension() {
    lifecycle_cases::reject_unnegotiated_legacy_model_invalid().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_model_unknown_requires_a_usable_control_model() {
    lifecycle_cases::reject_unknown_session_with_unusable_model().await;
}

#[tokio::test]
async fn legacy_model_error_evidence_is_not_attributed_to_v2() {
    lifecycle_cases::reject_legacy_model_evidence_for_v2().await;
}

#[tokio::test]
async fn config_before_initialize_remains_shared_gateway_evidence() {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        lifecycle_cases::register_config_startup_evidence(flavor, &mut coverage).await;
        let key = MethodKey::new(
            flavor.version(),
            "agent",
            "session/set_config_option",
            "request",
        );
        assert!(!coverage.has_dimension(&key, Dimension::IllegalState));
        assert!(!coverage.has_dimension(&key, Dimension::ZeroResponse));
        assert!(!coverage.has_dimension(&key, Dimension::Success));
    }
    let legacy = MethodKey::new(1, "agent", "session/set_mode", "request");
    assert!(!coverage.has_dimension(&legacy, Dimension::IllegalState));
    assert!(!coverage.has_dimension(&legacy, Dimension::ZeroResponse));
}

#[tokio::test]
async fn v1_startup_lifecycle_rejections_have_real_response_eof_and_termination() {
    lifecycle_cases::startup_evidence(ProtocolFlavor::V1).await;
}

#[tokio::test]
async fn v2_startup_lifecycle_rejections_have_real_response_eof_and_termination() {
    lifecycle_cases::startup_evidence(ProtocolFlavor::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_rejections_do_not_claim_a_negotiated_protocol() {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        lifecycle_cases::register_startup_evidence(flavor, &mut coverage).await;
        let version = flavor.version();
        let init = MethodKey::new(version, "agent", "initialize", "request");
        assert!(!coverage.has_dimension(&init, Dimension::InvalidParams));
        for method in [
            "session/new",
            "session/list",
            "session/close",
            "session/resume",
            "session/fork",
            "session/delete",
        ]
        .into_iter()
        .chain((flavor == ProtocolFlavor::V1).then_some("session/load"))
        {
            let key = MethodKey::new(version, "agent", method, "request");
            assert!(
                !coverage.has_dimension(&key, Dimension::IllegalState),
                "{key:?}"
            );
            assert!(
                !coverage.has_dimension(&key, Dimension::ZeroResponse),
                "{key:?}"
            );
            assert!(!coverage.has_dimension(&key, Dimension::Success), "{key:?}");
        }
    }
    let report = coverage.report().unwrap();
    assert_eq!(report["complete"], false);
    let rows = report["methods"].as_array().unwrap();
    for version in [1, 2] {
        let row = rows
            .iter()
            .find(|row| row["version"] == version && row["method"] == "session/new")
            .unwrap();
        let illegal = row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|dimension| dimension["dimension"] == "IllegalState")
            .unwrap();
        assert_eq!(illegal["status"], "OPEN");
        assert!(illegal["evidence"].as_array().unwrap().is_empty());
    }
}

#[tokio::test]
async fn v1_negotiated_initialize_rejects_changed_owner_state() {
    lifecycle_cases::negotiated_initialize_changed_owner_is_rejected(ProtocolFlavor::V1).await;
}

#[tokio::test]
async fn v2_negotiated_initialize_rejects_changed_owner_state() {
    lifecycle_cases::negotiated_initialize_changed_owner_is_rejected(ProtocolFlavor::V2).await;
}

async fn assert_only_negotiated_initialize_invalid(flavor: ProtocolFlavor) {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    lifecycle_cases::register_negotiated_initialize_invalid(flavor, &mut coverage).await;
    let report = coverage.report().unwrap();
    assert_eq!(report["complete"], false);
    let mut recorded = Vec::new();
    for row in report["methods"].as_array().unwrap() {
        for dimension in row["dimensions"].as_array().unwrap() {
            if dimension["status"] == "RECORDED" {
                recorded.push((
                    row["version"].as_u64().unwrap(),
                    row["method"].as_str().unwrap(),
                    dimension["dimension"].as_str().unwrap(),
                ));
            }
        }
    }
    assert_eq!(
        recorded,
        vec![(u64::from(flavor.version()), "initialize", "InvalidParams")]
    );
}

#[tokio::test]
async fn v1_negotiated_initialize_invalid_params_preserves_real_owner_and_continues() {
    assert_only_negotiated_initialize_invalid(ProtocolFlavor::V1).await;
}

#[tokio::test]
async fn v2_negotiated_initialize_invalid_params_preserves_real_owner_and_continues() {
    assert_only_negotiated_initialize_invalid(ProtocolFlavor::V2).await;
}

#[tokio::test]
async fn negotiated_initialize_rejects_wrong_version_and_typed_request_id() {
    for flavor in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        lifecycle_cases::negotiated_initialize_identity_controls(flavor).await;
    }
}

async fn assert_auth_zero_response_same_written(version: u32, method: &str, expected_id: Value) {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    if version == 1 {
        auth_cases::record_v1_auth_successes(&mut coverage).await;
    } else {
        assert!(version == 2);
        auth_cases::record_v2_auth_successes(&mut coverage).await;
    }
    let report = coverage.report().unwrap();
    let row = report["methods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["version"] == version
                && row["side"] == "agent"
                && row["method"] == method
                && row["message"] == "request"
        })
        .unwrap();
    let dimension = |name: &str| {
        row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["dimension"] == name)
            .unwrap()
    };
    let zero = dimension("ZeroResponse");
    assert!(zero["status"] == "RECORDED", "AUTH_ZERO_RESPONSE_MISSING");
    let zero_evidence = zero["evidence"].as_array().unwrap();
    let success = dimension("Success");
    let success_evidence = success["evidence"].as_array().unwrap();
    assert!(success["status"] == "RECORDED" && success_evidence.len() == 1);
    assert!(zero_evidence.len() == 1 && zero_evidence[0]["status"] == "N/A");
    assert!(zero_evidence[0]["contract"] ==
        "schema 1.11.0 rpc.rs::Request/RequestId versus Notification: present id requires a response");
    let proof = &success_evidence[0]["proof"];
    assert!(
        zero_evidence[0]["probe"] == *proof,
        "AUTH_ZERO_RESPONSE_PROOF_MISMATCH"
    );
    assert!(proof["id"] == expected_id && proof["proof_kind"] == "outbox_written");
    assert!(proof["ticket"].as_str().is_some());
    assert!(proof["physical_flush"]
        .as_u64()
        .is_some_and(|flush| flush > 0));
}

#[tokio::test]
async fn auth_zero_v1_authenticate_same_written() {
    assert_auth_zero_response_same_written(1, "authenticate", serde_json::json!("41")).await;
}

#[tokio::test]
async fn auth_zero_v1_logout_same_written() {
    assert_auth_zero_response_same_written(1, "logout", serde_json::json!(41)).await;
}

#[tokio::test]
async fn auth_zero_v2_login_same_written() {
    assert_auth_zero_response_same_written(2, "auth/login", serde_json::json!("41")).await;
}

#[tokio::test]
async fn auth_zero_v2_logout_same_written() {
    assert_auth_zero_response_same_written(2, "auth/logout", serde_json::json!(41)).await;
}

// Kept shared with the report-producing test so these targeted cases exercise
// the same registration path, using each scene's actual Observed values.
async fn record_v1_prompt_success(coverage: &mut ExecutionCoverage) {
    let prompt = method_prompt_cancel_support::successful_v1_prompt().await;
    let zero = NotApplicable::request_zero_response(&prompt).unwrap();
    coverage.record_not_applicable(zero).unwrap();
    coverage.record(prompt).unwrap();
}

async fn record_v1_busy_fork(coverage: &mut ExecutionCoverage) {
    coverage
        .record(method_prompt_cancel_support::busy_v1_fork().await)
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_busy_fork_report_uses_actual_written_evidence() {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    for version in [1, 2] {
        coverage.register(MethodKey::new(version, "agent", "session/fork", "request"));
    }
    record_v1_busy_fork(&mut coverage).await;
    let report = coverage.report().unwrap();
    assert_eq!(report["complete"], false);
    let row = |version| {
        report["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| {
                row["version"] == version
                    && row["side"] == "agent"
                    && row["method"] == "session/fork"
                    && row["message"] == "request"
            })
            .unwrap()
    };
    let illegal = |version| {
        row(version)["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["dimension"] == "IllegalState")
            .unwrap()
    };
    let v1 = illegal(1);
    assert!(v1["status"] == "RECORDED", "V1_BUSY_FORK_REPORT_MISSING");
    let evidence = v1["evidence"].as_array().unwrap();
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0]["status"], "OBSERVED");
    let proof = &evidence[0]["proof"];
    assert_eq!(proof["case"], "same-rig-v1-busy-fork");
    assert_eq!(proof["id"], 1702);
    assert_eq!(proof["outcome"], "Error(-32600)");
    assert_eq!(proof["proof_kind"], "outbox_written");
    assert!(proof["ticket"].as_str().is_some());
    assert!(proof["physical_flush"].as_u64().is_some());
    assert!(proof["effect"]
        .as_str()
        .unwrap()
        .contains("BusyV1ForkRejected"));
    assert_eq!(illegal(2)["status"], "OPEN");
    assert!(illegal(2)["evidence"].as_array().unwrap().is_empty());
}

async fn record_v2_busy_fork_and_prompt(coverage: &mut ExecutionCoverage) {
    let (fork, prompt) = method_prompt_cancel_support::busy_v2_fork_and_prompt().await;
    coverage.record(fork).unwrap();
    let zero = NotApplicable::request_zero_response(&prompt).unwrap();
    coverage.record_not_applicable(zero).unwrap();
    coverage.record(prompt).unwrap();
}

async fn record_v2_prompt_cancel_pair(coverage: &mut ExecutionCoverage) {
    let before = method_prompt_cancel_support::before_insert().await;
    let after = method_prompt_cancel_support::after_commit().await;
    let unchanged = coverage.report().unwrap();
    assert!(matches!(
        coverage.record_v2_prompt_cancel_pair(Some(&before), None),
        Err(CoverageError::PromptCancelPairIncomplete)
    ));
    assert!(matches!(
        coverage.record_v2_prompt_cancel_pair(None, Some(&after)),
        Err(CoverageError::PromptCancelPairIncomplete)
    ));
    assert!(coverage.v2_prompt_cancel_pair_rejects_identity_controls(&before, &after));
    assert!(coverage.v2_prompt_cancel_single_record_is_rejected(&before));
    assert!(coverage.report().unwrap() == unchanged);

    let manifest = serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut unregistered = ExecutionCoverage::from_manifest(&manifest);
    let unregistered_before = unregistered.report().unwrap();
    assert!(matches!(
        unregistered.record_v2_prompt_cancel_pair(Some(&before), Some(&after)),
        Err(CoverageError::EvidenceForUnregisteredMethod(_))
    ));
    assert!(unregistered.report().unwrap() == unregistered_before);

    coverage
        .record_v2_prompt_cancel_pair(Some(&before), Some(&after))
        .unwrap();
    let registered = coverage.report().unwrap();
    let mut expected = unchanged;
    let expected_row = expected["methods"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| {
            row["version"] == 2
                && row["side"] == "agent"
                && row["method"] == "session/prompt"
                && row["message"] == "request"
        })
        .unwrap();
    let actual_row = registered["methods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["version"] == 2
                && row["side"] == "agent"
                && row["method"] == "session/prompt"
                && row["message"] == "request"
        })
        .unwrap();
    let expected_cancel = expected_row["dimensions"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|item| item["dimension"] == "Cancel")
        .unwrap();
    let actual_cancel = actual_row["dimensions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["dimension"] == "Cancel")
        .unwrap();
    *expected_cancel = actual_cancel.clone();
    assert!(registered == expected, "TASK7AS_UNRELATED_REPORT_CHANGED");
    assert!(matches!(
        coverage.record_v2_prompt_cancel_pair(Some(&before), Some(&after)),
        Err(CoverageError::PromptCancelPairAlreadyRecorded)
    ));
    assert!(coverage.report().unwrap() == registered);
}

async fn assert_prompt_zero_response_same_written(flavor: ProtocolFlavor) {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    let version = flavor.version();
    let prompt = MethodKey::new(version, "agent", "session/prompt", "request");
    coverage.register(prompt);
    if flavor == ProtocolFlavor::V1 {
        record_v1_prompt_success(&mut coverage).await;
    } else {
        coverage.register(MethodKey::new(2, "agent", "session/fork", "request"));
        record_v2_busy_fork_and_prompt(&mut coverage).await;
    }
    let report = coverage.report().unwrap();
    let row = report["methods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["version"] == version
                && row["side"] == "agent"
                && row["method"] == "session/prompt"
                && row["message"] == "request"
        })
        .unwrap();
    let dimension = |name: &str| {
        row["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["dimension"] == name)
            .unwrap()
    };
    let zero = dimension("ZeroResponse");
    assert!(zero["status"] == "RECORDED", "PROMPT_ZERO_RESPONSE_MISSING");
    let zero_evidence = zero["evidence"].as_array().unwrap();
    let success = dimension("Success");
    let success_evidence = success["evidence"].as_array().unwrap();
    assert!(success["status"] == "RECORDED" && success_evidence.len() == 1);
    assert!(zero_evidence.len() == 1 && zero_evidence[0]["status"] == "N/A");
    assert!(zero_evidence[0]["contract"] ==
        "schema 1.11.0 rpc.rs::Request/RequestId versus Notification: present id requires a response");
    let proof = &success_evidence[0]["proof"];
    assert!(
        zero_evidence[0]["probe"] == *proof,
        "PROMPT_ZERO_RESPONSE_PROOF_MISMATCH"
    );
    let expected_id = if flavor == ProtocolFlavor::V1 {
        701
    } else {
        1701
    };
    assert!(proof["id"].as_u64() == Some(expected_id) && proof["proof_kind"] == "outbox_written");
    assert!(proof["ticket"].as_str().is_some());
    assert!(proof["physical_flush"]
        .as_u64()
        .is_some_and(|flush| flush > 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prompt_zero_v1_same_written() {
    assert_prompt_zero_response_same_written(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prompt_zero_v2_same_written() {
    assert_prompt_zero_response_same_written(ProtocolFlavor::V2).await;
}

// Task7X: an actual rejected login must be recorded with its own unchanged-auth
// and Written proof. Existing successes alone leave this applicable dimension open.
async fn assert_unadvertised_auth_invalid_params_is_recorded(version: u32, method: &str) {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    if version == 1 {
        auth_cases::record_v1_auth_successes(&mut coverage).await;
    } else {
        assert_eq!(version, 2);
        auth_cases::record_v2_auth_successes(&mut coverage).await;
    }
    let report = coverage.report().unwrap();
    let row = report["methods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["version"] == version
                && row["method"] == method
                && row["side"] == "agent"
                && row["message"] == "request"
        })
        .unwrap();
    let invalid = row["dimensions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dimension| dimension["dimension"] == "InvalidParams")
        .unwrap();
    assert_eq!(
        invalid["status"], "RECORDED",
        "AUTH_INVALID_PARAMS_NOT_RUN version={version} method={method}: {invalid}"
    );
    let records = invalid["evidence"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["status"], "OBSERVED");
    let proof = &records[0]["proof"];
    assert_eq!(
        proof["id"],
        if version == 1 {
            serde_json::json!("unlisted-auth-method")
        } else {
            serde_json::json!("unlisted-v2-auth-method")
        }
    );
    assert_eq!(proof["outcome"], "Error(-32602)");
    assert_eq!(proof["proof_kind"], "outbox_written");
    assert!(proof["ticket"].is_string());
    assert!(proof["physical_flush"].is_u64());
    assert!(proof["effect"]
        .as_str()
        .unwrap()
        .starts_with("AuthUnchanged "));
    println!(
        "AUTH_INVALID_PARAMS_EVIDENCE={}",
        serde_json::json!({
            "version": version, "method": method, "proof": proof,
        })
    );
    // A rejected login supplies no locked logout contract for the login method.
    let key = MethodKey::new(version, "agent", method, "request");
    assert!(!coverage.has_dimension(&key, Dimension::UnknownResource));
}

#[tokio::test]
async fn v1_unadvertised_authenticate_invalid_params_records_real_unchanged_auth() {
    assert_unadvertised_auth_invalid_params_is_recorded(1, "authenticate").await;
}

#[tokio::test]
async fn v2_unadvertised_login_invalid_params_records_real_unchanged_auth() {
    assert_unadvertised_auth_invalid_params_is_recorded(2, "auth/login").await;
}

// Task7AA: malformed logout keeps an existing grant usable. This contract is
// intentionally separate from the unadvertised-login no-grant contract above.
async fn assert_logout_invalid_params_is_recorded(version: u32, method: &str) {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    match version {
        1 => auth_cases::record_v1_auth_successes(&mut coverage).await,
        2 => auth_cases::record_v2_auth_successes(&mut coverage).await,
        _ => panic!("only locked v1/v2 logout contracts are supported"),
    }
    let key = MethodKey::new(version, "agent", method, "request");
    assert!(coverage.has_dimension(&key, Dimension::Success));
    assert!(coverage.has_dimension(&key, Dimension::ZeroResponse));
    let report = coverage.report().unwrap();
    let row = report["methods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["version"] == version
                && row["method"] == method
                && row["side"] == "agent"
                && row["message"] == "request"
        })
        .unwrap();
    let invalid = row["dimensions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dimension| dimension["dimension"] == "InvalidParams")
        .unwrap();
    assert_eq!(
        invalid["status"], "RECORDED",
        "LOGOUT_INVALID_PARAMS_NOT_RUN version={version} method={method}: {invalid}"
    );
    let records = invalid["evidence"].as_array().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["status"], "OBSERVED");
    let proof = &records[0]["proof"];
    assert_eq!(
        proof["id"],
        if version == 1 {
            serde_json::json!("malformed-v1-logout")
        } else {
            serde_json::json!("malformed-v2-logout")
        }
    );
    assert_eq!(proof["outcome"], "Error(-32602)");
    assert_eq!(proof["proof_kind"], "outbox_written");
    assert!(proof["ticket"].is_string());
    assert!(proof["physical_flush"].is_u64());
    let effect = proof["effect"].as_str().unwrap();
    assert!(effect.starts_with("AuthGrantPreserved "));
    assert!(effect.contains("target_grant: true"));
    assert!(effect.contains("any_grant: true"));
    assert!(effect.contains("permit: issued"));
    println!(
        "LOGOUT_INVALID_PARAMS_EVIDENCE={}",
        serde_json::json!({"version":version, "method":method, "proof":proof})
    );
    let other_version = if version == 1 { 2 } else { 1 };
    let other_method = if version == 1 {
        "auth/logout"
    } else {
        "logout"
    };
    assert!(!coverage.has_dimension(
        &MethodKey::new(other_version, "agent", other_method, "request"),
        Dimension::InvalidParams
    ));
    let unknown = row["dimensions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|dimension| dimension["dimension"] == "UnknownResource")
        .unwrap();
    assert_eq!(unknown["status"], "RECORDED");
    let exemptions = unknown["evidence"].as_array().unwrap();
    assert_eq!(exemptions.len(), 1);
    assert_eq!(exemptions[0]["status"], "N/A");
    assert!(exemptions[0]["probe"].is_null());
    let schema_type = if version == 1 {
        "LogoutRequest"
    } else {
        "LogoutAuthRequest"
    };
    assert!(exemptions[0]["contract"]
        .as_str()
        .unwrap()
        .contains(&format!("src/v{version}/agent.rs::{schema_type}")));
    println!(
        "LOGOUT_UNKNOWN_RESOURCE_EVIDENCE={}",
        serde_json::json!({
            "version":version, "side":row["side"], "method":method, "message":row["message"],
            "dimension":unknown["dimension"], "evidence":exemptions
        })
    );
}

#[tokio::test]
async fn v1_malformed_logout_invalid_params_records_real_preserved_grant() {
    assert_logout_invalid_params_is_recorded(1, "logout").await;
}

#[tokio::test]
async fn v2_malformed_logout_invalid_params_records_real_preserved_grant() {
    assert_logout_invalid_params_is_recorded(2, "auth/logout").await;
}

// Task7AJ RED: catches omission of real M-12 capability registration.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task7aj_v1_set_model_capability_requires_actual_registration() {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    lifecycle_cases::register_legacy_model_selection(&mut coverage).await;
    let key = MethodKey::new(1, "agent", "session/set_model", "request");
    assert!(coverage.has_dimension(&key, Dimension::Success));
    assert!(coverage.has_dimension(&key, Dimension::InvalidParams));
    assert!(
        coverage.has_dimension(&key, Dimension::Capability),
        "TASK7AJ_M12_CAPABILITY_UNREGISTERED"
    );
    assert_eq!(coverage.report().unwrap()["complete"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_prompt_cancel_report_requires_both_original_writes() {
    let manifest = serde_json::from_str(include_str!("../fixtures/method_manifest.json")).unwrap();
    let mut coverage = ExecutionCoverage::from_manifest(&manifest);
    let prompt = MethodKey::new(2, "agent", "session/prompt", "request");
    coverage.register(prompt);
    coverage.register(MethodKey::new(2, "agent", "session/fork", "request"));
    record_v2_busy_fork_and_prompt(&mut coverage).await;
    record_v2_prompt_cancel_pair(&mut coverage).await;
    let report = coverage.report().unwrap();
    assert_v2_prompt_cancel_report(&report);
}

fn assert_v2_prompt_cancel_report(report: &Value) {
    let dimension = |version| {
        report["methods"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| {
                row["version"] == version
                    && row["side"] == "agent"
                    && row["method"] == "session/prompt"
                    && row["message"] == "request"
            })
            .unwrap()["dimensions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["dimension"] == "Cancel")
            .unwrap()
    };
    assert_eq!(dimension(1)["status"], "OPEN");
    let cancel = dimension(2);
    assert!(
        cancel["status"] == "RECORDED",
        "V2_PROMPT_CANCEL_PAIR_MISSING"
    );
    let proofs = cancel["evidence"].as_array().unwrap();
    assert_eq!(proofs.len(), 2);
    for (entry, (case, id, outcome)) in proofs.iter().zip([
        ("v2-prompt-cancel-before-insert", i64::MIN, "Error(-32800)"),
        ("v2-prompt-cancel-after-commit", i64::MAX, "Success"),
    ]) {
        let proof = &entry["proof"];
        assert!(entry["status"] == "OBSERVED" && proof["case"] == case && proof["id"] == id);
        assert!(proof["outcome"] == outcome && proof["proof_kind"] == "outbox_written");
        assert!(
            proof["ticket"].is_string() && proof["physical_flush"].as_u64().is_some_and(|v| v > 0)
        );
        for field in [
            "sessions_before",
            "sessions_after",
            "histories_before",
            "histories_after",
        ] {
            assert_eq!(proof[field], 1);
        }
    }
    assert_eq!(
        proofs[0]["proof"]["effect"],
        "PromptCancelBeforeInsert { sampler_submits: [0, 0, 1], history_unchanged_before_followup: true, followup_and_close_written: true, observable_owners_retired: true }"
    );
    assert_eq!(
        proofs[1]["proof"]["effect"],
        "PromptCancelAfterCommit { sampler_submits: [0, 1, 1, 2], durable_message_matches_reply: true, explicit_turn_cancel_and_idle_observed: true, followup_and_close_written: true, observable_owners_retired: true }"
    );
    assert_ne!(
        proofs[0]["proof"]["connection"],
        proofs[1]["proof"]["connection"]
    );
}
