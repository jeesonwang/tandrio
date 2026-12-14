//! Concurrent close, cancel, config, and fork ordered by barriers.

use std::sync::Arc;

use acp::{ProtocolFlavor, ServerLimits};
use serde_json::json;
use tokio::sync::Notify;

use crate::common;

use common::matrix::{FaultScheduler, TurnTrace};
use common::runtime::AcpTestRig;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_cancel_config_and_fork_share_one_outcome() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let home = tempfile::tempdir().unwrap();
    let started_gate = Arc::clone(&started);
    let release_gate = Arc::clone(&release);
    let factory = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(move || {
            sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                started: Arc::clone(&started_gate),
                release: Arc::clone(&release_gate),
                events: vec![sampler::SamplingEvent::Completed {
                    request_id: String::new(),
                    response: protocol::ConversationResponse::assistant("once", vec![]),
                }],
            }])
            .0
        }),
    );
    let mut rig =
        AcpTestRig::start_with_factory(ProtocolFlavor::V2, ServerLimits::default(), factory, home)
            .await;
    rig.initialize().await;
    let session = rig.open_session().await;
    let cwd = rig.cwd().to_path_buf();
    let prompt = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type":"text","text":"hi"}]}),
        )
        .await;
    started.notified().await;
    let barrier = FaultScheduler::barrier(2);
    let release_after = Arc::clone(&release);
    let barrier_after = Arc::clone(&barrier);
    let release_task = tokio::spawn(async move {
        barrier_after.wait().await;
        release_after.notify_one();
    });
    let config_id = "config-race".to_string();
    let fork_id = "fork-race".to_string();
    let close_id = "close-race".to_string();
    rig.notify("session/cancel", json!({"sessionId": &session}))
        .await;
    rig.begin_call_id(
        &config_id,
        "session/set_config_option",
        json!({"sessionId": &session, "configId":"mode","type":"id","value":"accept-edits"}),
    )
    .await;
    rig.begin_call_id(
        &fork_id,
        "session/fork",
        json!({"sessionId": &session, "cwd": cwd, "mcpServers": []}),
    )
    .await;
    rig.begin_call_id(&close_id, "session/close", json!({"sessionId": &session}))
        .await;
    barrier.wait().await;
    release_task.await.unwrap();
    let prompt_done = rig.wait_id(&prompt).await;
    assert!(
        prompt_done["result"]["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "the prompt that was already accepted keeps its message id: {prompt_done}"
    );
    assert!(prompt_done.get("error").is_none(), "{prompt_done}");
    let config = rig.wait_id(&config_id).await;
    assert!(
        config.get("error").is_none() && config["result"].is_object(),
        "mode commits during the running turn: {config}"
    );
    assert!(
        rig.trace().frames.iter().any(|frame| {
            frame.to_string().contains("accept-edits") && frame.to_string().contains(&session)
        }),
        "the committed mode must be the value written for this session: {config} {:?}",
        rig.trace().frames
    );
    let fork = rig.wait_id(&fork_id).await;
    assert_eq!(
        fork["error"]["code"], -32600,
        "fork of a busy source is illegal: {fork}"
    );
    assert!(
        fork["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("active"),
        "{fork}"
    );
    assert!(fork.get("result").is_none(), "{fork}");
    let close = rig.wait_id(&close_id).await;
    assert!(
        close.get("error").is_none() && close.get("result").is_some(),
        "close of the owning session succeeds: {close}"
    );
    let idles = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let idles = rig
                .trace()
                .frames
                .iter()
                .filter(|frame| {
                    let update = &frame["params"]["update"];
                    update["state"] == "idle" && update.get("stopReason").is_some()
                })
                .count();
            if idles >= 1 {
                return idles;
            }
            rig.collect().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("turn did not finish: {:?}", rig.trace().frames));
    assert_eq!(idles, 1, "{:?}", rig.trace().frames);
    let reasons = rig
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["params"]["update"]["state"] == "idle")
        .map(|frame| {
            frame["params"]["update"]["stopReason"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(reasons, vec!["cancelled".to_string()], "{reasons:?}");
    assert_eq!(
        TurnTrace::from_frames(&rig.trace().frames).final_outcomes_per_turn,
        1
    );
    assert_eq!(rig.content_bytes(), rig.writer_idle_bytes());
    assert_eq!(
        rig.outbox_queued_bytes(),
        0,
        "cleanup leaves reserved_bytes and the SDK queue at zero"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn permission_cap_is_exact() {
    use protocol::{ConversationResponse, ToolCall};
    use sampler::{SamplingEvent, ScriptedResponse};
    let tool = |id: &str, command: &str| ToolCall {
        id: id.into(),
        name: "bash".into(),
        arguments: serde_json::json!({"command": command}).to_string(),
    };
    let home = tempfile::tempdir().unwrap();
    let factory = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(move || {
            sampler::scripted_handle(vec![
                ScriptedResponse::Events(vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant(
                        "",
                        vec![
                            tool("a", "touch cap-first.ran"),
                            tool("b", "touch cap-second.ran"),
                        ],
                    ),
                }]),
                ScriptedResponse::Events(vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("done", vec![]),
                }]),
            ])
            .0
        }),
    );
    let limits = ServerLimits {
        permissions_per_session: 1,
        ..ServerLimits::default()
    };
    let mut rig = AcpTestRig::start_with_factory(ProtocolFlavor::V1, limits, factory, home).await;
    rig.initialize().await;
    let session = rig.open_session().await;
    let id = rig
        .begin_call(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type":"text","text":"run"}]}),
        )
        .await;
    let first = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            if let Some(frame) = rig
                .trace()
                .frames
                .iter()
                .find(|frame| frame["method"] == "session/request_permission")
            {
                return frame.clone();
            }
            rig.collect().await;
        }
    })
    .await
    .expect("permission request");
    let peer = rig.gateway().peer();
    let extra = peer.request(
        acp::ClientMethod::RequestPermission,
        json!({"sessionId": &session}),
        acp::ResourceOwner::new(rig.gateway().connection_id(), session.clone()),
        tokio_util::sync::CancellationToken::new(),
    );
    let rejected = tokio::time::timeout(std::time::Duration::from_secs(2), extra)
        .await
        .expect("the cap must reject the second request without waiting for a client reply");
    let rejected = rejected.expect_err("second permission is over the cap");
    assert_eq!(rejected.code, acp::ProtocolError::INTERNAL_ERROR);
    assert!(
        rejected.message.contains("session permission limit"),
        "{}",
        rejected.message
    );
    let request_id = first["id"].as_str().unwrap().to_string();
    rig.reply(
        &request_id,
        json!({"outcome":{"outcome":"selected","optionId":"not-a-real-option"}}),
    )
    .await;
    let done = rig.wait_id(&id).await;
    assert_eq!(
        done["result"]["stopReason"], "end_turn",
        "an unknown option denies the call without cancelling the prompt: {done}"
    );
    let permissions = rig
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["method"] == "session/request_permission")
        .count();
    assert_eq!(permissions, 1, "cap is 1: {:?}", rig.trace().frames);
    assert!(
        !rig.cwd().join("cap-first.ran").exists(),
        "unknown option must not run the first tool"
    );
    assert!(
        !rig.cwd().join("cap-second.ran").exists(),
        "the call over the cap must not run"
    );
    assert_eq!(rig.pending_reverse_requests(), 0);
}
