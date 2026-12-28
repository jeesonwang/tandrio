//! Compaction lifecycle, notices, usage, and session info through the real session actor.

use crate::common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use acp::ProtocolFlavor;
use common::runtime::AcpTestRig;
use protocol::ConversationResponse;
use sampler::{
    scripted_handle, scripted_handle_with_limits, SamplingError, SamplingEvent, ScriptedResponse,
};
use serde_json::{json, Value};
use tokio::sync::Notify;

const SENTINEL_USER: &str = "SENTINEL_USER_PROMPT";
const SENTINEL_AGENTS: &str = "SENTINEL_AGENTS_MD";
const SENTINEL_HIDDEN: &str = "SENTINEL_PROVIDER_HIDDEN";
const SAFE_SUMMARY: &str = "SAFE_SUMMARY_RETAINED";

fn summary_text(marker: &str) -> String {
    format!(
        "<summary>\n{marker}\n{}\n</summary>",
        sampler::scripted::summary_body(520)
    )
}

fn completed(text: impl Into<String>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

// Leave enough real history to exercise the manual compaction lifecycle.
fn compaction_seed() -> ScriptedResponse {
    completed(sampler::scripted::summary_body(640))
}

fn updates(rig: &AcpTestRig) -> Vec<Value> {
    rig.trace()
        .frames
        .iter()
        .filter(|frame| frame["method"] == "session/update")
        .map(|frame| frame["params"]["update"].clone())
        .collect()
}

fn kind<'a>(updates: &'a [Value], kind: &str) -> Vec<&'a Value> {
    updates
        .iter()
        .filter(|update| update["sessionUpdate"] == kind)
        .collect()
}

async fn wait_update(rig: &mut AcpTestRig, kind_name: &str, needle: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let _ = rig.collect().await;
        if let Some(update) = updates(rig).into_iter().find(|update| {
            update["sessionUpdate"] == kind_name && update.to_string().contains(needle)
        }) {
            return update;
        }
        if Instant::now() > deadline {
            panic!(
                "missing {kind_name} {needle} in {}",
                serde_json::to_string(&updates(rig)).unwrap_or_default()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn factory(root: &std::path::Path, scripts: Vec<ScriptedResponse>) -> Arc<dyn acp::SessionFactory> {
    let scripts = Arc::new(std::sync::Mutex::new(Some(scripts)));
    Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: root.to_path_buf(),
        })
        .with_sampler_factory(move || {
            let queued = scripts.lock().expect("scripts").take().unwrap_or_default();
            scripted_handle(queued).0
        }),
    )
}

fn limited_factory(
    root: &std::path::Path,
    window: u64,
    scripts: Vec<ScriptedResponse>,
) -> Arc<dyn acp::SessionFactory> {
    let scripts = Arc::new(std::sync::Mutex::new(Some(scripts)));
    Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: root.to_path_buf(),
        })
        .with_sampler_factory(move || {
            let queued = scripts.lock().expect("scripts").take().unwrap_or_default();
            scripted_handle_with_limits(queued, window, 256).0
        }),
    )
}

async fn start(
    version: ProtocolFlavor,
    capabilities: Value,
    scripts: Vec<ScriptedResponse>,
) -> AcpTestRig {
    let home = tempfile::tempdir().expect("home");
    let root = home.path().to_path_buf();
    let mut rig = AcpTestRig::start_with_factory(
        version,
        acp::ServerLimits::default(),
        factory(&root, scripts),
        home,
    )
    .await;
    rig.set_client_capabilities(capabilities);
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    rig
}

fn prompt(session: &str, text: &str) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]})
}

fn idle_count(rig: &AcpTestRig) -> usize {
    updates(rig)
        .iter()
        .filter(|update| update["sessionUpdate"] == "state_update" && update["state"] == "idle")
        .count()
}

async fn wait_new_idle(rig: &mut AcpTestRig, before: usize) {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let _ = rig.collect().await;
        if idle_count(rig) > before {
            return;
        }
        if Instant::now() > deadline {
            panic!(
                "missing idle after {before}: {}",
                serde_json::to_string(&updates(rig)).unwrap_or_default()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn prompt_turn(rig: &mut AcpTestRig, session: &str, text: &str) -> Value {
    let before = idle_count(rig);
    let response = rig.call("session/prompt", prompt(session, text)).await;
    // v2 accepts the prompt before the turn is idle. v1 includes stopReason.
    if response.get("result").is_some() && response["result"].get("stopReason").is_none() {
        wait_new_idle(rig, before).await;
    }
    response
}

fn assert_summary_private(wire: &str) {
    assert!(wire.contains(SAFE_SUMMARY), "{wire}");
    assert!(!wire.contains(SENTINEL_USER), "{wire}");
    assert!(!wire.contains(SENTINEL_AGENTS), "{wire}");
    assert!(!wire.contains(SENTINEL_HIDDEN), "{wire}");
    assert!(
        !wire.contains("This session is being continued from a previous conversation"),
        "{wire}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compaction_notices_and_usage() {
    assert!(acp::BOOLEAN_PRODUCT_SETTING.is_none());
    v2_manual_and_replay().await;
    v1_capability_matrix().await;
    cancelled_compaction_is_a_terminal().await;
    failed_compaction_is_a_terminal().await;
    auto_compact_uses_a_fresh_id().await;
    rename_matches_the_catalog_snapshot().await;
}

async fn v2_manual_and_replay() {
    let mut rig = start(
        ProtocolFlavor::V2,
        json!({}),
        vec![
            completed(format!(
                "seed assistant {SENTINEL_HIDDEN} {}",
                sampler::scripted::summary_body(640)
            )),
            completed(summary_text(SAFE_SUMMARY)),
            completed("after compact"),
            completed(summary_text("SAFE_SUMMARY_SECOND")),
        ],
    )
    .await;
    std::fs::write(rig.cwd().join("AGENTS.md"), SENTINEL_AGENTS).expect("agents");
    let id = rig.open_session().await;
    let seeded = prompt_turn(
        &mut rig,
        &id,
        &format!("{SENTINEL_USER} <summary>not the retained summary</summary> This session is being continued from a previous conversation"),
    )
    .await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let compacted = prompt_turn(&mut rig, &id, "/compact").await;
    assert!(compacted.get("result").is_some(), "{compacted}");
    let _ = rig.collect().await;
    let live = updates(&rig);
    let compactions = kind(&live, "compaction_update");
    assert!(
        compactions
            .iter()
            .any(|update| update["status"] == "in_progress"),
        "{live:?}"
    );
    let completed = compactions
        .iter()
        .rev()
        .find(|update| update["status"] == "completed")
        .expect("completed compaction");
    let compaction_live_id = completed["compactionId"].as_str().unwrap().to_string();
    let summary_wire = live
        .iter()
        .filter(|update| {
            update["compactionId"] == compaction_live_id
                && (update["sessionUpdate"] == "compaction_summary_chunk"
                    || update.get("summary").is_some())
        })
        .map(|update| update.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert_summary_private(&summary_wire);
    let usage = kind(&live, "usage_update")
        .into_iter()
        .next_back()
        .cloned()
        .expect("usage");
    assert!(usage.get("cost").is_none(), "{usage}");
    let cell = rig.gateway().lifecycle().session(&id).expect("session");
    let items = cell.handle().items().await.expect("items");
    // With no provider baseline, the post-compaction estimate includes tool
    // definitions in the projected request as well as retained items.
    let report = cell.handle().context_snapshot().await.expect("context");
    assert!(!report.provider);
    let projected = report.estimate.expect("post-compaction estimate");
    assert!(projected > chat::estimate_items_tokens(&items));
    assert_eq!(usage["used"], projected, "{usage}");
    assert!(usage["size"].as_u64().unwrap_or(0) > 0, "{usage}");
    let again = prompt_turn(&mut rig, &id, "continue").await;
    assert!(again.get("result").is_some(), "{again}");
    let second = prompt_turn(&mut rig, &id, "/compact").await;
    assert!(second.get("result").is_some(), "{second}");
    let _ = rig.collect().await;
    let ids: Vec<_> = kind(&updates(&rig), "compaction_update")
        .into_iter()
        .filter(|update| update["status"] == "in_progress")
        .map(|update| update["compactionId"].as_str().unwrap().to_string())
        .collect();
    let texts: Vec<_> = updates(&rig)
        .iter()
        .filter(|update| {
            update["sessionUpdate"] == "agent_message"
                || update["sessionUpdate"] == "agent_message_chunk"
        })
        .map(|update| update.to_string())
        .collect();
    assert!(ids.len() >= 2, "ids={ids:?} texts={texts:?}");
    assert_ne!(ids[0], ids[ids.len() - 1], "ids={ids:?} texts={texts:?}");
}

async fn v1_capability_matrix() {
    let caps =
        json!({"session": {"compaction": {}, "notices": {}, "configOptions": {"boolean": {}}}});
    let mut rig = start(
        ProtocolFlavor::V1,
        caps,
        vec![compaction_seed(), completed(summary_text(SAFE_SUMMARY))],
    )
    .await;
    let id = rig.open_session().await;
    let _ = rig.collect().await;
    let live_now = updates(&rig);
    let options = kind(&live_now, "config_option_update");
    let wire = serde_json::to_string(&options).unwrap_or_default();
    assert!(!wire.contains("\"type\":\"boolean\""), "{wire}");
    assert!(acp::BOOLEAN_PRODUCT_SETTING.is_none());
    let rejected = rig
        .call(
            "session/set_config_option",
            json!({"sessionId": id, "configId": "invented", "type": "boolean", "value": true}),
        )
        .await;
    assert!(rejected.get("error").is_some(), "{rejected}");
    let seeded = prompt_turn(&mut rig, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let compacted = prompt_turn(&mut rig, &id, "/compact").await;
    assert!(compacted.get("result").is_some(), "{compacted}");
    let _ = rig.collect().await;
    let live = updates(&rig);
    assert!(
        kind(&live, "compaction_update")
            .iter()
            .any(|update| update["status"] == "completed"),
        "{live:?}"
    );
    let summary = live
        .iter()
        .filter(|update| update["sessionUpdate"] == "compaction_summary_chunk")
        .map(|update| update.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(summary.contains(SAFE_SUMMARY), "{summary}");
    let compaction_live_id = kind(&live, "compaction_update")
        .into_iter()
        .rev()
        .find(|update| update["status"] == "completed")
        .expect("completed")["compactionId"]
        .as_str()
        .unwrap()
        .to_string();
    let cwd = rig.cwd().to_path_buf();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let _ = rig.collect().await;
    let replayed = &updates(&rig)[live.len()..];
    let replayed_notice_count = replayed
        .iter()
        .filter(|update| update["sessionUpdate"] == "notice")
        .count();
    assert_eq!(replayed_notice_count, 0, "{replayed:?}");
    let compaction_replay_id = replayed
        .iter()
        .rev()
        .find(|update| {
            update["sessionUpdate"] == "compaction_update" && update["status"] == "completed"
        })
        .expect("replayed compaction")["compactionId"]
        .as_str()
        .unwrap();
    assert_eq!(compaction_replay_id, compaction_live_id);

    let mut blind = start(
        ProtocolFlavor::V1,
        json!({}),
        vec![compaction_seed(), completed(summary_text(SAFE_SUMMARY))],
    )
    .await;
    let id = blind.open_session().await;
    let seeded = prompt_turn(&mut blind, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let before = updates(&blind).len();
    let compacted = prompt_turn(&mut blind, &id, "/compact").await;
    assert!(compacted.get("result").is_some(), "{compacted}");
    let _ = blind.collect().await;
    let live = updates(&blind);
    let during = &live[before..];
    assert!(
        !during.iter().any(|update| {
            update["sessionUpdate"] == "compaction_update"
                || update["sessionUpdate"] == "compaction_summary_chunk"
                || update["sessionUpdate"] == "notice"
        }),
        "{during:?}"
    );
    let fallback = during
        .iter()
        .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
        .map(|update| update.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(fallback.contains(SAFE_SUMMARY), "{fallback}");
    let cwd = blind.cwd().to_path_buf();
    let loaded = blind
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let _ = blind.collect().await;
    let replayed = &updates(&blind)[live.len()..];
    let replayed_notice_count = replayed
        .iter()
        .filter(|update| update["sessionUpdate"] == "notice")
        .count();
    assert_eq!(replayed_notice_count, 0, "{replayed:?}");
    assert!(!replayed.iter().any(|update| {
        update["sessionUpdate"] == "compaction_update"
            || update["sessionUpdate"] == "compaction_summary_chunk"
    }));
    let summary_hits = replayed
        .iter()
        .filter(|update| update.to_string().contains(SAFE_SUMMARY))
        .count();
    assert_eq!(summary_hits, 1, "{replayed:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_only_answer_has_one_live_display_and_one_durable_identity() {
    const FINAL: &str = "terminal-only ✓";
    const PROGRESS: &str = "进度…";
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        for earlier in ["", PROGRESS, "进度…terminal-only ✓"] {
            let mut response = ConversationResponse::with_items(vec![
                protocol::ConversationItem::assistant_with_phase(
                    FINAL,
                    vec![],
                    (!earlier.is_empty()).then_some(protocol::AssistantPhase::FinalAnswer),
                ),
            ]);
            response.stop_reason = Some(protocol::StopReason::Stop);
            let mut events = vec![SamplingEvent::StreamStarted {
                request_id: String::new(),
            }];
            if !earlier.is_empty() {
                events.push(SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: earlier.into(),
                });
            }
            events.push(SamplingEvent::Completed {
                request_id: String::new(),
                response,
            });
            let mut rig = start(version, json!({}), vec![ScriptedResponse::Events(events)]).await;
            let id = rig.open_session().await;
            let result = prompt_turn(&mut rig, &id, "send once").await;
            assert!(result.get("result").is_some(), "{result}");
            let _ = rig.collect().await;
            let live = updates(&rig);
            let displayed = |rows: &[Value]| {
                rows.iter()
                    .filter(|u| {
                        matches!(
                            u["sessionUpdate"].as_str(),
                            Some("agent_message" | "agent_message_chunk")
                        )
                    })
                    .map(|u| {
                        let text = if u["sessionUpdate"] == "agent_message" {
                            &u["content"][0]["text"]
                        } else {
                            &u["content"]["text"]
                        };
                        (
                            u["messageId"].as_str().unwrap().to_owned(),
                            text.as_str().unwrap().to_owned(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let messages = displayed(&live);
            if earlier == PROGRESS {
                assert_eq!(messages.len(), 2);
                assert_ne!(messages[0].0, messages[1].0);
                assert_eq!(messages[0].1, PROGRESS);
                assert_eq!(messages[1].1, FINAL);
            } else {
                assert_eq!(messages.len(), 1);
                assert_eq!(
                    messages[0].1,
                    if earlier.is_empty() { FINAL } else { earlier }
                );
            }
            let cell = rig.gateway().lifecycle().session(&id).unwrap();
            let items = cell.handle().items().await.unwrap();
            let native: Vec<_> = items
                .iter()
                .filter_map(|row| match row {
                    protocol::ConversationItem::Assistant(a) => Some(a),
                    _ => None,
                })
                .collect();
            assert_eq!(native.len(), 1);
            assert_eq!(native[0].content, FINAL);
            let display = native[0].display.as_ref().unwrap();
            assert_eq!(display.id, messages.last().unwrap().0);
            if earlier.ends_with(FINAL) {
                let span = display.stream.as_ref().unwrap();
                assert_eq!(span.byte_offset, PROGRESS.len());
                assert_eq!(span.message_id, display.id);
            }
            drop(cell);
            if version == ProtocolFlavor::V1 {
                let cwd = rig.cwd().to_path_buf();
                let loaded = rig
                    .call(
                        "session/load",
                        json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
                    )
                    .await;
                assert!(loaded.get("result").is_some(), "{loaded}");
                let _ = rig.collect().await;
                assert_eq!(displayed(&updates(&rig)[live.len()..]), messages);
                if earlier.ends_with(FINAL) {
                    let fork = rig
                        .call(
                            "session/fork",
                            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
                        )
                        .await;
                    let branch = fork["result"]["sessionId"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{fork}"));
                    let _ = rig.collect().await;
                    let start = updates(&rig).len();
                    let replay = rig
                        .call(
                            "session/load",
                            json!({"sessionId":branch,"cwd":cwd,"mcpServers":[]}),
                        )
                        .await;
                    assert!(replay.get("result").is_some(), "{replay}");
                    let _ = rig.collect().await;
                    let copy = displayed(&updates(&rig)[start..]);
                    assert_eq!(copy.len(), 1);
                    assert_eq!(copy[0].1, earlier);
                    assert_ne!(copy[0].0, display.id);
                    let branch = rig.gateway().lifecycle().session(branch).unwrap();
                    let rows = branch.handle().items().await.unwrap();
                    let mapped = rows
                        .iter()
                        .find_map(|row| match row {
                            protocol::ConversationItem::Assistant(a) => a.display.as_ref(),
                            _ => None,
                        })
                        .unwrap();
                    assert_eq!(copy[0].0, mapped.id);
                    assert_eq!(mapped.stream.as_ref().unwrap().message_id, mapped.id);
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn short_plain_session_skips_manual_compaction_and_keeps_the_next_answer() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        let mut rig = start(
            version,
            caps_on(),
            vec![completed("你好"), completed("第二次回答")],
        )
        .await;
        let id = rig.open_session().await;
        for text in ["问好", "/compact", "再问一次"] {
            let result = prompt_turn(&mut rig, &id, text).await;
            assert!(result.get("result").is_some(), "{result}");
        }
        let _ = rig.collect().await;
        let live = updates(&rig);
        assert!(kind(&live, "compaction_update").is_empty());
        let cell = rig.gateway().lifecycle().session(&id).unwrap();
        let items = cell.handle().items().await.unwrap();
        assert!(chat::retained_compaction_summary(&items).is_none());
        for expected in ["你好", "第二次回答"] {
            assert_eq!(
                items
                    .iter()
                    .filter(|item| matches!(
                        item, protocol::ConversationItem::Assistant(a) if a.content == expected
                    ))
                    .count(),
                1
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fallback_summary_is_replayed_but_not_resubmitted() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().to_path_buf();
    let (sampler, probe) = scripted_handle(vec![
        compaction_seed(),
        completed(summary_text(SAFE_SUMMARY)),
        completed("continue after compact"),
        completed(summary_text("SECOND_RETAINED")),
    ]);
    let factory = acp::ShellSessionFactory::new(acp::SessionStorageLayout { root })
        .with_sampler_factory(move || sampler.clone());
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        Arc::new(factory),
        home,
    )
    .await;
    rig.set_client_capabilities(json!({}));
    rig.initialize().await;
    let id = rig.open_session().await;
    for prompt in ["remember this", "/compact"] {
        let response = prompt_turn(&mut rig, &id, prompt).await;
        assert!(response.get("result").is_some(), "{response}");
    }
    let _ = rig.collect().await;
    let live = updates(&rig);
    let copies = |events: &[Value]| {
        events
            .iter()
            .filter(|e| {
                e["sessionUpdate"] == "agent_message_chunk" && e.to_string().contains(SAFE_SUMMARY)
            })
            .count()
    };
    assert_eq!(copies(&live), 1);
    let cell = rig.gateway().lifecycle().session(&id).unwrap();
    let items = cell.handle().items().await.unwrap();
    assert_eq!(history_text(&items).matches(SAFE_SUMMARY).count(), 2);
    drop(cell);
    let cwd = rig.cwd().to_path_buf();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let _ = rig.collect().await;
    assert_eq!(copies(&updates(&rig)[live.len()..]), 1);
    for prompt in ["continue", "/compact"] {
        let response = prompt_turn(&mut rig, &id, prompt).await;
        assert!(response.get("result").is_some(), "{response}");
    }
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 4);
    for request in &requests[2..] {
        let text = history_text(&request.items);
        assert_eq!(text.matches(SAFE_SUMMARY).count(), 1);
        assert!(!text.contains("Compaction completed."));
    }
}

async fn cancelled_compaction_is_a_terminal() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut rig = start(
        ProtocolFlavor::V2,
        json!({}),
        vec![
            compaction_seed(),
            ScriptedResponse::Gated {
                started: Arc::clone(&started),
                release,
                events: vec![],
            },
        ],
    )
    .await;
    let id = rig.open_session().await;
    let seeded = prompt_turn(&mut rig, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    rig.begin_call_id("compact-cancel", "session/prompt", prompt(&id, "/compact"))
        .await;
    let _ = started.notified().await;
    let _ = wait_update(&mut rig, "compaction_update", "in_progress").await;
    rig.notify("session/cancel", json!({"sessionId": id})).await;
    let ended = rig.wait_id("compact-cancel").await;
    assert!(
        ended.get("result").is_some() || ended.get("error").is_some(),
        "{ended}"
    );
    // A v2 prompt response acknowledges acceptance. The cancellation terminal
    // is a separate update and can arrive after the first quiet read interval.
    tokio::time::timeout(
        Duration::from_secs(5),
        wait_update(&mut rig, "compaction_update", "cancelled"),
    )
    .await
    .expect("missing compaction cancellation update");
    let statuses: Vec<_> = kind(&updates(&rig), "compaction_update")
        .into_iter()
        .map(|update| update["status"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        statuses.iter().any(|status| status == "cancelled"),
        "{statuses:?}"
    );
    assert!(!statuses.iter().any(|status| status == "completed"));
}

async fn failed_compaction_is_a_terminal() {
    let mut rig = start(
        ProtocolFlavor::V2,
        json!({}),
        vec![
            compaction_seed(),
            completed("too short"),
            completed("too short"),
            completed("too short"),
            completed("too short"),
            completed("too short"),
            completed("too short"),
            completed("too short"),
            completed("too short"),
            completed("too short"),
        ],
    )
    .await;
    let id = rig.open_session().await;
    let seeded = prompt_turn(&mut rig, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let failed = prompt_turn(&mut rig, &id, "/compact").await;
    assert!(
        failed.get("error").is_some() || failed.get("result").is_some(),
        "{failed}"
    );
    let _ = rig.collect().await;
    let statuses: Vec<_> = kind(&updates(&rig), "compaction_update")
        .into_iter()
        .map(|update| update["status"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(
        statuses.iter().any(|status| status == "failed"),
        "{statuses:?}"
    );
    assert!(!statuses.iter().any(|status| status == "completed"));
    let wire = serde_json::to_string(&updates(&rig)).unwrap_or_default();
    assert!(!wire.contains(SAFE_SUMMARY));
}

async fn auto_compact_uses_a_fresh_id() {
    let home = tempfile::tempdir().expect("home");
    let root = home.path().to_path_buf();
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        limited_factory(
            &root,
            // Leave room for the model tools, system and summary (~5k),
            // while the seeded conversation (~7.7k) still triggers compaction.
            6_500,
            vec![
                completed(summary_text("SAFE_SUMMARY_AUTO")),
                completed("after auto"),
            ],
        ),
        home,
    )
    .await;
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let id = rig.open_session().await;
    let cell = rig.gateway().lifecycle().session(&id).expect("session");
    cell.handle()
        .push_item(protocol::ConversationItem::user("earlier user"))
        .await
        .unwrap();
    cell.handle()
        .push_item(protocol::ConversationItem::assistant(
            "x".repeat(12_000),
            vec![],
        ))
        .await
        .unwrap();
    drop(cell);
    let prompted = prompt_turn(&mut rig, &id, "continue the work").await;
    assert!(prompted.get("result").is_some(), "{prompted}");
    let _ = rig.collect().await;
    let live_now = updates(&rig);
    let auto = kind(&live_now, "compaction_update");
    assert!(
        auto.iter().any(|update| update["status"] == "completed"),
        "{auto:?} all={}",
        serde_json::to_string(&updates(&rig)).unwrap_or_default()
    );
    let wire = serde_json::to_string(&updates(&rig)).unwrap_or_default();
    assert!(wire.contains("SAFE_SUMMARY_AUTO"), "{wire}");
}

async fn rename_matches_the_catalog_snapshot() {
    let mut rig = start(ProtocolFlavor::V2, json!({}), vec![completed("seed")]).await;
    let id = rig.open_session().await;
    let seeded = prompt_turn(&mut rig, &id, "name me").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let renamed = prompt_turn(&mut rig, &id, "/rename Catalog Title").await;
    assert!(renamed.get("result").is_some(), "{renamed}");
    let _ = rig.collect().await;
    let info = kind(&updates(&rig), "session_info_update")
        .into_iter()
        .next_back()
        .cloned()
        .expect("session info");
    let cwd = rig.cwd().to_path_buf();
    let listed = rig.call("session/list", json!({"cwd": cwd})).await;
    let row = listed["result"]["sessions"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["sessionId"] == id))
        .cloned()
        .unwrap_or_else(|| panic!("{listed}"));
    assert_eq!(info["title"], row["title"], "{info} {row}");
    assert_eq!(info["updatedAt"], row["updatedAt"], "{info} {row}");
    assert_eq!(info["title"], "Catalog Title");
}

fn caps_on() -> Value {
    json!({"session": {"compaction": {}, "notices": {}}})
}

fn history_text(items: &[protocol::ConversationItem]) -> String {
    items
        .iter()
        .map(|item| match item {
            protocol::ConversationItem::User(user) => user.content.clone(),
            protocol::ConversationItem::Assistant(assistant) => assistant.content.clone(),
            protocol::ConversationItem::SystemReminder(reminder) => reminder.content.clone(),
            _ => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn compaction_statuses(rig: &AcpTestRig) -> Vec<(String, String)> {
    kind(&updates(rig), "compaction_update")
        .into_iter()
        .map(|update| {
            (
                update["compactionId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                update["status"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn chunk_texts(rig: &AcpTestRig) -> String {
    updates(rig)
        .iter()
        .filter_map(|update| {
            update["content"]["text"]
                .as_str()
                .map(str::to_string)
                .or_else(|| update["content"].as_str().map(str::to_string))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn rewind_choice(menu: &str, preview: &str) -> (String, u64) {
    let mut index = None;
    for line in menu.lines() {
        if let Some((raw, rest)) = line.split_once(' ') {
            if rest.contains(preview) {
                index = raw.parse().ok();
            }
        }
    }
    let index = index.unwrap_or_else(|| panic!("menu has no {preview}: {menu}"));
    for line in menu.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() != Some("select") {
            continue;
        }
        let Some(token) = parts.next() else { continue };
        let Some(choice) = parts.next().and_then(|raw| raw.parse::<u64>().ok()) else {
            continue;
        };
        if choice == index && parts.next().is_none() {
            return (token.to_string(), index);
        }
    }
    panic!("menu has no choice for {index}: {menu}");
}

fn identity_file(session: &std::path::Path) -> std::path::PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".identity");
    session.with_file_name(name)
}

struct ClearNotifyFaults;

impl Drop for ClearNotifyFaults {
    fn drop(&mut self) {
        acp::fail_next_compaction_identity(0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn post_commit_notify_failure_keeps_a_terminal() {
    if crate::run_isolated_child_if_parent(
        "TANDRIO_ISOLATED_ACP_COMPACT_FAULT",
        "observability::post_commit_notify_failure_keeps_a_terminal",
    )
    .await
    {
        return;
    }
    let _clear = ClearNotifyFaults;
    budget_summary_send_is_not_a_clean_compact().await;
    closed_summary_send_is_not_content_budget().await;
    identity_failure_does_not_report_compacted().await;
    failed_terminal_send_is_not_dropped().await;
    cancelled_terminal_send_is_not_dropped().await;
}

async fn budget_summary_send_is_not_a_clean_compact() {
    let marker = "BUDGET_SUMMARY_RETAINED";
    let mut rig = start(
        ProtocolFlavor::V1,
        caps_on(),
        vec![compaction_seed(), completed(summary_text(marker))],
    )
    .await;
    let id = rig.open_session().await;
    acp::script_compaction_notify_faults(&id, vec![None, Some(acp::CompactionNotifyFault::Budget)]);
    let seeded = prompt_turn(&mut rig, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let compacted = prompt_turn(&mut rig, &id, "/compact").await;
    let _ = rig.collect().await;
    let statuses = compaction_statuses(&rig);
    assert!(
        statuses.iter().any(|(_, status)| status != "in_progress"),
        "client left on in_progress: {statuses:?}"
    );
    assert!(
        !statuses.iter().any(|(_, status)| status == "completed"),
        "unconfirmed compact reported completed: {statuses:?} {compacted}"
    );
    let error = compacted.to_string();
    assert!(compacted.get("error").is_some(), "{compacted}");
    assert!(error.contains("unconfirmed"), "{compacted}");
    assert!(error.contains("content budget exceeded"), "{compacted}");
    let started = statuses.iter().find(|(_, status)| status == "in_progress");
    let terminal = statuses.iter().find(|(_, status)| status != "in_progress");
    assert_eq!(
        started.map(|(id, _)| id),
        terminal.map(|(id, _)| id),
        "{statuses:?}"
    );
    let cell = rig.gateway().lifecycle().session(&id).expect("session");
    let items = cell.handle().items().await.expect("items");
    assert!(
        history_text(&items).contains(marker),
        "commit must stay visible when only the receipt failed: {items:?}"
    );
}

async fn closed_summary_send_is_not_content_budget() {
    let mut rig = start(
        ProtocolFlavor::V1,
        caps_on(),
        vec![compaction_seed(), completed(summary_text(SAFE_SUMMARY))],
    )
    .await;
    let id = rig.open_session().await;
    acp::script_compaction_notify_faults(&id, vec![None, Some(acp::CompactionNotifyFault::Closed)]);
    let seeded = prompt_turn(&mut rig, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let compacted = prompt_turn(&mut rig, &id, "/compact").await;
    let _ = rig.collect().await;
    let statuses = compaction_statuses(&rig);
    let error = compacted.to_string();
    assert!(compacted.get("error").is_some(), "{compacted}");
    assert!(error.contains("unconfirmed"), "{compacted}");
    assert!(error.contains("notification closed"), "{compacted}");
    assert!(!error.contains("content budget exceeded"), "{compacted}");
    assert!(
        statuses.iter().any(|(_, status)| status != "in_progress"),
        "client left on in_progress: {statuses:?}"
    );
    assert!(
        !statuses.iter().any(|(_, status)| status == "completed"),
        "{statuses:?}"
    );
}

async fn identity_failure_does_not_report_compacted() {
    let mut rig = start(
        ProtocolFlavor::V1,
        caps_on(),
        vec![compaction_seed(), completed(summary_text(SAFE_SUMMARY))],
    )
    .await;
    let id = rig.open_session().await;
    let seeded = prompt_turn(&mut rig, &id, "IDENTITY_SEED").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let cell = rig.gateway().lifecycle().session(&id).expect("session");
    let identity = identity_file(&cell.handle().session_path());
    drop(cell);
    if identity.exists() {
        std::fs::remove_file(&identity).expect("remove identity");
    }
    std::fs::create_dir(&identity).expect("block identity");
    let compacted = prompt_turn(&mut rig, &id, "/compact").await;
    let _ = rig.collect().await;
    assert!(compacted.get("error").is_some(), "{compacted}");
    assert!(compacted.get("result").is_none(), "{compacted}");
    assert!(!compaction_statuses(&rig)
        .iter()
        .any(|(_, status)| status == "completed"));
    let cell = rig.gateway().lifecycle().session(&id).expect("session");
    let items = cell.handle().items().await.expect("items");
    let history = history_text(&items);
    assert!(history.contains("IDENTITY_SEED"), "{history}");
    assert!(
        !history.contains("This session is being continued"),
        "{history}"
    );
}

async fn failed_terminal_send_is_not_dropped() {
    let overflow = || {
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::ContextWindowExceeded,
        }])
    };
    let mut rig = start(
        ProtocolFlavor::V1,
        caps_on(),
        vec![compaction_seed(), overflow(), overflow(), overflow()],
    )
    .await;
    let id = rig.open_session().await;
    acp::script_compaction_notify_faults(&id, vec![None, Some(acp::CompactionNotifyFault::Closed)]);
    let seeded = prompt_turn(&mut rig, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let failed = prompt_turn(&mut rig, &id, "/compact").await;
    let _ = rig.collect().await;
    let error = failed.to_string();
    assert!(error.contains("notification closed"), "{failed}");
    assert!(!compaction_statuses(&rig)
        .iter()
        .any(|(_, status)| status == "completed"));
    assert!(
        compaction_statuses(&rig)
            .iter()
            .any(|(_, status)| status == "in_progress"),
        "operation id must stay with the attempt"
    );
}

async fn cancelled_terminal_send_is_not_dropped() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut rig = start(
        ProtocolFlavor::V1,
        caps_on(),
        vec![
            compaction_seed(),
            ScriptedResponse::Gated {
                started: Arc::clone(&started),
                release,
                events: vec![],
            },
        ],
    )
    .await;
    let id = rig.open_session().await;
    acp::script_compaction_notify_faults(&id, vec![None, Some(acp::CompactionNotifyFault::Closed)]);
    let seeded = prompt_turn(&mut rig, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    rig.begin_call_id(
        "compact-cancel-send",
        "session/prompt",
        prompt(&id, "/compact"),
    )
    .await;
    // v1 holds lifecycle events until the local command returns, so the gate is
    // the signal that start was already queued. Cancel before that command ends.
    let _ = started.notified().await;
    rig.notify("session/cancel", json!({"sessionId": id})).await;
    let ended = rig.wait_id("compact-cancel-send").await;
    let _ = rig.collect().await;
    let error = ended.to_string();
    assert!(error.contains("notification closed"), "{ended}");
    assert!(!compaction_statuses(&rig)
        .iter()
        .any(|(_, status)| status == "completed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compaction_replay_shares_one_epoch() {
    let mut rig = start(
        ProtocolFlavor::V1,
        caps_on(),
        vec![compaction_seed(), completed(summary_text(SAFE_SUMMARY))],
    )
    .await;
    let id = rig.open_session().await;
    let seeded = prompt_turn(&mut rig, &id, "EPOCH_SEED_USER").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let compacted = prompt_turn(&mut rig, &id, "/compact").await;
    assert!(compacted.get("result").is_some(), "{compacted}");
    let _ = rig.collect().await;
    let cell = rig.gateway().lifecycle().session(&id).expect("session");
    let path = cell.handle().session_path();
    let rows = chat::ProjectionJournal::open(&path)
        .expect("journal")
        .snapshot()
        .await
        .expect("snapshot");
    drop(cell);
    let mut by_id: std::collections::HashMap<String, Vec<(u64, String)>> =
        std::collections::HashMap::new();
    for row in &rows {
        let Some(body) = row.payload.get("neutralCompaction") else {
            continue;
        };
        let op_id = body["id"].as_str().unwrap_or_default().to_string();
        let op = body["op"].as_str().unwrap_or_default().to_string();
        if op_id.is_empty() {
            continue;
        }
        by_id
            .entry(op_id)
            .or_default()
            .push((row.source.history_epoch, op));
    }
    assert!(!by_id.is_empty(), "neutral compaction rows missing");
    for (op_id, ops) in &by_id {
        let epochs: std::collections::BTreeSet<u64> = ops.iter().map(|(epoch, _)| *epoch).collect();
        assert_eq!(epochs.len(), 1, "{op_id} split across epochs: {ops:?}");
        assert!(
            ops.iter().any(|(_, op)| op == "finish"),
            "{op_id} has no terminal: {ops:?}"
        );
        assert!(
            ops.iter().any(|(_, op)| op == "start"),
            "{op_id} has no start: {ops:?}"
        );
    }
    let menu = prompt_turn(&mut rig, &id, "/rewind").await;
    assert!(menu.get("error").is_none(), "{menu}");
    let _ = rig.collect().await;
    let menu_text = chunk_texts(&rig);
    let (token, index) = rewind_choice(&menu_text, "EPOCH_SEED_USER");
    let rewound = prompt_turn(&mut rig, &id, &format!("select {token} {index}")).await;
    assert!(rewound.get("error").is_none(), "{rewound}");
    let _ = rig.collect().await;
    let before_load = updates(&rig).len();
    let cwd = rig.cwd().to_path_buf();
    let loaded = rig
        .call(
            "session/load",
            json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
        )
        .await;
    assert!(loaded.get("result").is_some(), "{loaded}");
    let _ = rig.collect().await;
    let replayed = &updates(&rig)[before_load..];
    let mut seen: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for update in replayed {
        if update["sessionUpdate"] != "compaction_update" {
            continue;
        }
        seen.entry(
            update["compactionId"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
        .or_default()
        .push(update["status"].as_str().unwrap_or_default().to_string());
    }
    for (op_id, statuses) in &seen {
        let terminal = statuses
            .iter()
            .any(|status| matches!(status.as_str(), "completed" | "failed" | "cancelled"));
        assert!(
            terminal,
            "rewind replayed a lone in_progress for {op_id}: {statuses:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn journal_and_fallback_failure_fails_the_turn() {
    let mut rig = start(
        ProtocolFlavor::V1,
        caps_on(),
        vec![compaction_seed(), completed(summary_text(SAFE_SUMMARY))],
    )
    .await;
    let id = rig.open_session().await;
    let seeded = prompt_turn(&mut rig, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let cell = rig.gateway().lifecycle().session(&id).expect("session");
    let path = cell.handle().session_path();
    drop(cell);
    acp::fail_next_journal_appends(&path, 1);
    let compacted = prompt_turn(&mut rig, &id, "/compact").await;
    assert!(compacted.get("error").is_some(), "{compacted}");
    assert!(compacted.get("result").is_none(), "{compacted}");

    let mut blind = start(
        ProtocolFlavor::V1,
        json!({}),
        vec![compaction_seed(), completed(summary_text(SAFE_SUMMARY))],
    )
    .await;
    let id = blind.open_session().await;
    let seeded = prompt_turn(&mut blind, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let cell = blind.gateway().lifecycle().session(&id).expect("session");
    let path = cell.handle().session_path();
    drop(cell);
    acp::fail_next_fallback_commits(&path, 1);
    let compacted = prompt_turn(&mut blind, &id, "/compact").await;
    assert!(compacted.get("error").is_some(), "{compacted}");
    assert!(compacted.get("result").is_none(), "{compacted}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undelivered_terminal_closes_the_connection() {
    let _clear = ClearNotifyFaults;
    replacement_terminal_close().await;
    failed_terminal_close().await;
}

async fn replacement_terminal_close() {
    let mut rig = start(
        ProtocolFlavor::V1,
        caps_on(),
        vec![compaction_seed(), completed(summary_text(SAFE_SUMMARY))],
    )
    .await;
    let id = rig.open_session().await;
    acp::script_compaction_notify_faults(
        &id,
        vec![
            None,
            Some(acp::CompactionNotifyFault::Closed),
            Some(acp::CompactionNotifyFault::Closed),
        ],
    );
    let seeded = prompt_turn(&mut rig, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let compacted = prompt_turn(&mut rig, &id, "/compact").await;
    let _ = rig.collect().await;
    let error = compacted.to_string();
    assert!(
        error.contains("operation compaction:"),
        "operation id missing from the undelivered receipt: {compacted}"
    );
    assert!(
        !compaction_statuses(&rig)
            .iter()
            .any(|(_, status)| status == "completed"),
        "{error}"
    );
    assert!(
        rig.trace().closed,
        "undelivered terminal left the connection open: {error}"
    );
}

async fn failed_terminal_close() {
    let overflow = || {
        ScriptedResponse::Events(vec![SamplingEvent::Error {
            request_id: String::new(),
            error: SamplingError::ContextWindowExceeded,
        }])
    };
    let mut rig = start(
        ProtocolFlavor::V1,
        caps_on(),
        vec![compaction_seed(), overflow(), overflow(), overflow()],
    )
    .await;
    let id = rig.open_session().await;
    acp::script_compaction_notify_faults(&id, vec![None, Some(acp::CompactionNotifyFault::Closed)]);
    let seeded = prompt_turn(&mut rig, &id, "remember this").await;
    assert!(seeded.get("result").is_some(), "{seeded}");
    let failed = prompt_turn(&mut rig, &id, "/compact").await;
    let error = failed.to_string();
    assert!(error.contains("operation compaction:"), "{failed}");
    assert!(
        !compaction_statuses(&rig)
            .iter()
            .any(|(_, status)| status == "completed"),
        "{error}"
    );
    let _ = rig.collect().await;
    assert!(
        rig.trace().closed,
        "undelivered failed terminal left the connection open: {error}"
    );
}
