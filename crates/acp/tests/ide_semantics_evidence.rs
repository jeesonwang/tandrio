//! IDE semantics regressions on real Gateway/SDK, sampler, tools and history.
//! These are pending runtime verification, not external IDE/DOM acceptance.

use std::sync::Arc;
use std::time::Duration;

use acp::ProtocolFlavor;
use agent_client_protocol::JsonRpcMessage;
use protocol::{ConversationItem, InvocationOutcome};
use sampler::{SamplingEvent, ScriptedResponse};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

mod common;
mod ide_semantics_support;
#[path = "common/method_executor.rs"]
pub mod method_executor;

use ide_semantics_support::{
    assistant_bodies, denied_batch, done, prompt, text, user_updates, Scene,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_root_live_does_not_echo_client_input_but_history_and_local_identity_survive() {
    let mut scene = Scene::start(
        ProtocolFlavor::V1,
        vec![vec![done("ordinary-answer")]],
        false,
    )
    .await;
    let session = scene.open().await;
    let body = "IDE_ROOT_V1_EXACT_USER_BODY";
    let (_, start) = scene.prompt(&session, body).await;
    let root_live_user_updates = user_updates(
        &scene.rig.trace().frames[start..],
        &session,
        ProtocolFlavor::V1,
    );
    let users = scene.users(&session).await;
    assert_eq!(users.iter().filter(|user| user.content == body).count(), 1);
    let native = users
        .iter()
        .find(|user| user.content == body)
        .unwrap()
        .client_message
        .as_ref()
        .unwrap()
        .message_id
        .clone();
    let before = scene.submits();
    scene.prompt(&session, "/help").await;
    assert_eq!(scene.submits(), before, "local command must not sample");
    let users = scene.users(&session).await;
    let local = users
        .iter()
        .filter(|user| user.content == "/help")
        .collect::<Vec<_>>();
    assert_eq!(local.len(), 1);
    let local_id = local[0].client_message.as_ref().unwrap().message_id.clone();
    assert_ne!(
        local_id, native,
        "local input keeps its own durable identity"
    );
    let path = scene.path(&session);
    scene
        .call("session/close", json!({"sessionId":session}))
        .await;
    let persisted = std::fs::read_to_string(path).unwrap();
    assert_eq!(
        persisted
            .lines()
            .filter(|line| {
                let row: Value = serde_json::from_str(line).unwrap();
                row["type"] == "user" && row["content"] == body
            })
            .count(),
        1
    );
    let replay_start = scene.rig.trace().frames.len();
    let loaded = scene
        .call(
            "session/load",
            json!({"sessionId":session,"cwd":scene.rig.cwd(),"mcpServers":[]}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    scene
        .until(|frames| {
            user_updates(&frames[replay_start..], &session, ProtocolFlavor::V1).len() >= 2
        })
        .await;
    let replayed = user_updates(
        &scene.rig.trace().frames[replay_start..],
        &session,
        ProtocolFlavor::V1,
    );
    assert_eq!(
        replayed.iter().map(text).collect::<Vec<_>>(),
        vec![body.to_owned(), "/help".to_owned()]
    );
    assert_eq!(
        scene.submits(),
        before,
        "history replay must not execute a sampler"
    );
    let restored = scene.users(&session).await;
    assert_eq!(
        restored
            .iter()
            .find(|user| user.content == body)
            .unwrap()
            .client_message
            .as_ref()
            .unwrap()
            .message_id,
        native
    );
    assert_eq!(
        restored
            .iter()
            .find(|user| user.content == "/help")
            .unwrap()
            .client_message
            .as_ref()
            .unwrap()
            .message_id,
        local_id
    );
    scene.finish(&session).await;
    assert!(
        root_live_user_updates.is_empty(),
        "the v1 client already displayed this root live input: {root_live_user_updates:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_live_and_local_echo_use_the_actual_inserted_and_persisted_message_id() {
    let mut scene = Scene::start(
        ProtocolFlavor::V2,
        vec![vec![done("ordinary-answer")]],
        false,
    )
    .await;
    let session = scene.open().await;
    for body in ["IDE_ROOT_V2_EXACT_USER_BODY", "/help"] {
        let before = scene.submits();
        let (reply, start) = scene.prompt(&session, body).await;
        let updates = user_updates(
            &scene.rig.trace().frames[start..],
            &session,
            ProtocolFlavor::V2,
        );
        assert_eq!(
            updates.len(),
            1,
            "one live echo for this exact inserted input"
        );
        assert_eq!(text(&updates[0]), body);
        let message = reply["result"]["messageId"].as_str().unwrap();
        assert_eq!(updates[0]["messageId"], message);
        let users = scene.users(&session).await;
        let rows = users
            .iter()
            .filter(|user| user.content == body)
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].client_message.as_ref().unwrap().message_id, message);
        if body == "/help" {
            assert_eq!(scene.submits(), before);
        }
    }
    scene.finish(&session).await;
}

async fn denial_case(flavor: ProtocolFlavor, decision: &str) {
    let mut scene = Scene::start(
        flavor,
        vec![vec![
            denied_batch("ide-denied-write.ran", "ide-skipped-write.ran"),
            done("follow-up-ok"),
        ]],
        false,
    )
    .await;
    let session = scene.open().await;
    let start = scene.rig.trace().frames.len();
    let id = scene
        .begin(
            "session/prompt",
            prompt(&session, "attempt the guarded writes"),
        )
        .await;
    scene
        .until(|frames| {
            frames[start..].iter().any(|frame| {
                frame["method"] == "session/request_permission"
                    && frame["params"]["sessionId"] == session
            })
        })
        .await;
    let requests = scene.rig.trace().frames[start..]
        .iter()
        .filter(|frame| frame["method"] == "session/request_permission")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        requests.len(),
        1,
        "the denied first tool must gate later work"
    );
    let request = &requests[0];
    let option = request["params"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["kind"] == decision)
        .expect("actual reject option")["optionId"]
        .clone();
    scene
        .send(json!({"jsonrpc":"2.0","id":request["id"],
        "result":{"outcome":{"outcome":"selected","optionId":option}}}))
        .await;
    let rejected_terminal = scene.capture_terminal(&id, &session, start).await;
    println!(
        "IDE_REJECTION_ACTUAL_TERMINAL={}",
        rejected_terminal.terminal
    );
    assert_eq!(scene.rig.pending_reverse_requests(), 0);
    assert!(!scene.rig.cwd().join("ide-denied-write.ran").exists());
    assert!(!scene.rig.cwd().join("ide-skipped-write.ran").exists());
    {
        let cell = scene.rig.gateway().lifecycle().session(&session).unwrap();
        let history = cell.handle().items().await.unwrap();
        for (call, expected) in [
            ("ide-denied-call", InvocationOutcome::Denied),
            ("ide-skipped-call", InvocationOutcome::Skipped),
        ] {
            let results = history
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::ToolResult(result) if result.tool_call_id == call => {
                        Some(result)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].outcome, Some(expected));
            assert_eq!(results[0].ok, Some(false));
        }
    }
    assert_eq!(
        scene.submits(),
        1,
        "denial ends this turn before another model sample"
    );
    let follow_up_start = scene.rig.trace().frames.len();
    scene
        .prompt(&session, "continue with a normal following turn")
        .await;
    assert_eq!(scene.submits(), 2, "same session remains usable");
    let all = scene.finish(&session).await;
    let follow_up = &all[follow_up_start..];
    println!("IDE_FOLLOW_UP_ACTUAL_FRAMES={}", json!(follow_up));
    assert_eq!(
        assistant_bodies(follow_up, &session, flavor),
        vec!["follow-up-ok".to_owned()],
        "follow-up body must use this protocol's actual upsert/chunk semantics",
    );
    assert_eq!(
        rejected_terminal.reason, "end_turn",
        "permission rejection is not protocol cancellation: {}",
        rejected_terminal.terminal
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_reject_once_is_denial_and_skipped_work_without_protocol_cancel() {
    denial_case(ProtocolFlavor::V1, "reject_once").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_reject_always_is_denial_and_skipped_work_without_protocol_cancel() {
    denial_case(ProtocolFlavor::V1, "reject_always").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_reject_once_is_denial_and_skipped_work_without_protocol_cancel() {
    denial_case(ProtocolFlavor::V2, "reject_once").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_reject_always_is_denial_and_skipped_work_without_protocol_cancel() {
    denial_case(ProtocolFlavor::V2, "reject_always").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_child_live_user_input_survives_root_echo_suppression() {
    child_live_case(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_child_live_user_input_preserves_its_own_session_and_history() {
    child_live_case(ProtocolFlavor::V2).await;
}

async fn child_live_case(flavor: ProtocolFlavor) {
    let mut root_v1_user_updates = Vec::new();
    {
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let root = ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: protocol::ConversationResponse::assistant("root-complete", vec![]),
            }],
        };
        let mut scene =
            Scene::start(flavor, vec![vec![root], vec![done("child-complete")]], true).await;
        let session = scene.open().await;
        let start = scene.rig.trace().frames.len();
        let prompt_id = scene
            .begin(
                "session/prompt",
                prompt(&session, "root held for child source"),
            )
            .await;
        tokio::time::timeout(Duration::from_secs(10), started.notified())
            .await
            .unwrap();
        let handle = scene
            .rig
            .gateway()
            .lifecycle()
            .session(&session)
            .unwrap()
            .handle()
            .clone();
        let control = handle.subagent_control().unwrap();
        let spawned = control
            .spawn_agent(
                "worker",
                "IDE_CHILD_EXACT_USER_BODY".into(),
                None,
                Some(tools::ForkTurns::None),
                None,
                None,
                None,
                "call-ide-child",
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let (child_id, child_path) = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                scene.rig.collect().await;
                scene.ingest();
                let rows = control.snapshots().await.unwrap();
                if let Some(row) = rows.iter().find(|row| {
                    row.canonical_path == spawned.task_name
                        && row.status == tools::AgentStatus::Completed
                }) {
                    break (
                        row.session_id.clone(),
                        row.session_path.clone().expect("real child history"),
                    );
                }
            }
        })
        .await
        .unwrap();
        println!(
            "IDE_CHILD_COMPLETED_PROTOCOL_PREFIX={}",
            json!({
                "flavor":format!("{flavor:?}"),"agent_id":child_id,
                "capabilities":scene.rig.observed_capabilities(),
                "frames":scene.rig.trace().frames,
            })
        );
        scene
            .until_named("parent subagent declaration", |frames| {
                frames[start..].iter().any(|frame| {
                    frame["params"]["sessionId"] == session
                        && frame["params"]["update"]["sessionUpdate"] == "subagent_update"
                        && frame["params"]["update"]["sessionId"].is_string()
                })
            })
            .await;
        let child = scene.rig.trace().frames[start..]
            .iter()
            .find(|frame| {
                frame["params"]["sessionId"] == session
                    && frame["params"]["update"]["sessionUpdate"] == "subagent_update"
            })
            .unwrap()["params"]["update"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        scene
            .until_named("native child session_message input", |frames| {
                !native_child_inputs(&frames[start..]).is_empty()
            })
            .await;
        let inputs = native_child_inputs(&scene.rig.trace().frames[start..]);
        assert_eq!(inputs.len(), 1, "native child input body occurs once");
        let input = inputs[0];
        assert_eq!(input["params"]["sessionId"], child);
        let update = &input["params"]["update"];
        assert_eq!(update["senderSessionId"], session);
        assert_eq!(update["recipientSessionId"], child);
        assert!(update["messageId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()));
        if flavor == ProtocolFlavor::V1 {
            agent_client_protocol_schema::v1::AgentNotification::parse_message(
                "session/update",
                &input["params"],
            )
            .expect("locked v1 native session_message schema");
        } else {
            agent_client_protocol_schema::v2::AgentNotification::parse_message(
                "session/update",
                &input["params"],
            )
            .expect("locked v2 native session_message schema");
        }
        let history = std::fs::read_to_string(child_path).unwrap();
        assert_eq!(
            history
                .lines()
                .filter(|line| {
                    let row: Value = serde_json::from_str(line).unwrap();
                    row["type"] == "agent_message" && row["body"] == "IDE_CHILD_EXACT_USER_BODY"
                })
                .count(),
            1
        );
        release.notify_one();
        scene.settle(&prompt_id, &session, start).await;
        if flavor == ProtocolFlavor::V1 {
            root_v1_user_updates.extend(user_updates(
                &scene.rig.trace().frames[start..],
                &session,
                flavor,
            ));
        }
        drop(control);
        drop(handle);
        let all = scene.finish(&session).await;
        assert_eq!(
            native_child_inputs(&all).len(),
            1,
            "no late duplicate native child input"
        );
    }
    assert!(
        root_v1_user_updates.is_empty(),
        "root suppression must preserve child input for {flavor:?}: {root_v1_user_updates:?}"
    );
}

// Native subagents are session-to-session messages in both locked schemas.
// Root live user chunks are a distinct projection and remain checked separately.
fn native_child_inputs(frames: &[Value]) -> Vec<&Value> {
    frames
        .iter()
        .filter(|frame| {
            frame["method"] == "session/update"
                && frame["params"]["update"]["sessionUpdate"] == "session_message"
                && text(&frame["params"]["update"]) == "IDE_CHILD_EXACT_USER_BODY"
        })
        .collect()
}
