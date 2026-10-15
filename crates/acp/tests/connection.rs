//! Gateway connection state, outbound budget, and the real session/new path.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use acp::{
    ConnectionId, ContentBudget, FactoryContext, OutboundAction, ProtocolError, ProtocolFlavor,
    ProviderEndpointOverride, ProviderOverlaySnapshot, SecretHeaders, ServerLimits, SessionFactory,
    ShellSessionFactory, CONNECTION_CONTENT_BYTES,
};
use serde_json::json;
use tokio::time::timeout;

mod common;

use common::runtime::AcpTestRig;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connection_states_and_budget() {
    assert_default_limits();
    assert_secret_headers_and_separate_budgets().await;
    assert_outbox_reserve();

    let before = AcpTestRig::start(ProtocolFlavor::V2).await;
    let before_init = {
        let mut before = before;
        before.call("session/new", json!({"cwd": "/tmp"})).await
    };
    assert_eq!(before_init["error"]["code"], -32600, "{before_init}");

    exercise(ProtocolFlavor::V1).await;
    exercise(ProtocolFlavor::V2).await;
    assert_frame_limit_and_utf8().await;
}

fn assert_default_limits() {
    let limits = ServerLimits::default();
    assert_eq!(limits.frame_bytes, 128 * 1024 * 1024);
    assert_eq!(limits.text_bytes, 2 * 1024 * 1024);
    assert_eq!(limits.metadata_bytes, 4 * 1024 * 1024);
    assert_eq!(limits.max_blocks, 256);
    assert_eq!(limits.image_raw_bytes, 32 * 1024 * 1024);
    assert_eq!(limits.attachment_raw_bytes, 64 * 1024 * 1024);
    assert_eq!(limits.max_images, 20);
    assert_eq!(limits.resident_sessions, 16);
    assert_eq!(limits.parallel_foreground_turns, 4);
    assert_eq!(limits.outbound_items, 1024);
    assert_eq!(limits.outbound_bytes, 128 * 1024 * 1024);
    assert_eq!(limits.outbound_reserved_items, 32);
    assert_eq!(limits.outbound_reserved_bytes, 256 * 1024);
    assert!(limits.outbound_reserved_items < limits.outbound_items);
    assert!(limits.outbound_reserved_bytes < limits.outbound_bytes);
    assert_eq!(limits.permissions_per_session, 16);
    assert_eq!(limits.reverse_rpcs_per_connection, 64);
    assert_eq!(limits.content_resource_bytes, 512 * 1024 * 1024);
    assert_eq!(limits.content_resource_bytes, CONNECTION_CONTENT_BYTES);
    assert_ne!(
        limits.content_resource_bytes + limits.outbound_bytes,
        limits.outbound_bytes
    );
    assert_eq!(limits.short_rpc.as_secs(), 30);
    assert_eq!(limits.output_idle.as_secs(), 30);
    assert_eq!(limits.cleanup_soft.as_secs(), 5);
    assert_eq!(limits.cleanup_hard.as_secs(), 30);
    assert_eq!(ProtocolError::INVALID_REQUEST, -32600);
    assert_eq!(ProtocolError::INVALID_PARAMS, -32602);
}

async fn assert_secret_headers_and_separate_budgets() {
    let headers = SecretHeaders::from_pairs([("authorization".into(), "sk-live-CANARY".into())]);
    let rendered = format!("{headers:?}");
    assert!(!rendered.contains("sk-live-CANARY"), "{rendered}");
    assert!(!rendered.contains("authorization"), "{rendered}");

    let mut overrides = BTreeMap::new();
    overrides.insert(
        "anthropic".into(),
        ProviderEndpointOverride {
            api_type: "messages".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            headers: headers.clone(),
        },
    );
    let mut disabled = BTreeSet::new();
    disabled.insert("hidden".into());
    overrides.insert(
        "hidden".into(),
        ProviderEndpointOverride {
            api_type: "chat_completions".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            headers: SecretHeaders::from_pairs([("x-api-key".into(), "sk-live-CANARY".into())]),
        },
    );
    let factory = ShellSessionFactory::new(acp::SessionStorageLayout {
        root: std::env::temp_dir(),
    });
    let routes = factory
        .catalog(&FactoryContext {
            connection: ConnectionId::fresh(),
            providers: ProviderOverlaySnapshot {
                overrides,
                disabled,
            },
            auth_generation: 7,
        })
        .await
        .expect("catalog");
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].route_name, "anthropic");
    let route_debug = format!("{:?}", routes[0].endpoint);
    assert!(!route_debug.contains("sk-live-CANARY"), "{route_debug}");

    let budget = ContentBudget::new(4, ServerLimits::default().content_resource_bytes);
    let hold = budget.try_reserve(1, 32).expect("content reserve");
    let outbox = AcpTestRig::outbox_probe(ServerLimits::default());
    assert_eq!(outbox.queued_bytes(), 0);
    assert_eq!(budget.snapshot().bytes, 32);
    drop(hold);
    assert_eq!(budget.snapshot().bytes, 0);
    assert_eq!(outbox.queued_bytes(), 0);
}

fn assert_outbox_reserve() {
    let normal = AcpTestRig::notification("session/update", json!({"text": "x".repeat(80)}));
    let nbytes = normal.estimated_bytes();
    let reply = OutboundAction::Reply(AcpTestRig::fresh_token());
    let reply_bytes = reply.estimated_bytes();
    let limits = ServerLimits {
        outbound_items: 4,
        outbound_reserved_items: 2,
        outbound_bytes: nbytes + reply_bytes,
        outbound_reserved_bytes: reply_bytes,
        ..ServerLimits::default()
    };
    let outbox = AcpTestRig::outbox_probe(limits);
    assert!(
        outbox.enqueue(normal).is_ok(),
        "first normal notification fits"
    );
    let second = AcpTestRig::notification("session/update", json!({"text": "x".repeat(80)}));
    let rejected = outbox
        .enqueue(second)
        .expect_err("normal pool excludes the reserve");
    assert_ne!(rejected.code, ProtocolError::INVALID_PARAMS);
    assert!(
        outbox.enqueue(reply).is_ok(),
        "control reply uses the reserve"
    );
    let overflow = outbox
        .enqueue(OutboundAction::Reply(AcpTestRig::fresh_token()))
        .expect_err("total cap still applies to control");
    assert_eq!(overflow.code, rejected.code);

    let mut inbound = acp::InboundBudget::from_limits(&ServerLimits {
        outbound_items: 1,
        outbound_bytes: 64,
        outbound_reserved_items: 0,
        outbound_reserved_bytes: 0,
        ..ServerLimits::default()
    });
    assert!(inbound.try_admit(1, 16).is_ok());
    assert!(inbound.try_admit(1, 16).is_err());
    inbound.release(1, 16);
    assert!(inbound.try_admit(1, 16).is_ok());
    let outbox = AcpTestRig::outbox_probe(ServerLimits {
        outbound_items: 1,
        outbound_bytes: 64,
        outbound_reserved_items: 0,
        outbound_reserved_bytes: 0,
        ..ServerLimits::default()
    });
    assert!(
        outbox
            .enqueue(AcpTestRig::notification("session/update", json!({"n": 1})))
            .is_ok(),
        "inbound admission must not consume the outbox quota"
    );
}

async fn exercise(version: ProtocolFlavor) {
    let mut gateway = AcpTestRig::start(version).await;
    if version == ProtocolFlavor::V1 {
        gateway.set_client_capabilities(json!({"fs": {"readTextFile": true}}));
    } else {
        gateway.set_client_capabilities(json!({"auth": {}}));
    }
    gateway.set_crlf(true);
    let init = gateway.initialize().await;
    assert_eq!(
        init["result"]["protocolVersion"],
        version.version(),
        "{init}"
    );
    let observed = gateway.observed_capabilities();
    if version == ProtocolFlavor::V1 {
        assert_eq!(observed["fs"]["readTextFile"], true, "{observed}");
    } else {
        assert!(observed.get("auth").is_some(), "{observed}");
    }
    assert_eq!(gateway.pending_reverse_requests(), 0);
    assert_eq!(gateway.generation(), 1);
    let init_ticket = gateway.response_ticket("init-1").await;
    gateway.written(init_ticket).await.expect("init flushed");
    assert!(gateway.gateway_ticket_flush(init_ticket).is_some());

    let duplicate_init = gateway
        .call(
            "initialize",
            json!({
                "protocolVersion": version.version(),
                "info": {"name": "again", "version": "0.1.0"},
                "clientInfo": {"name": "again", "version": "0.1.0"},
                "capabilities": {},
                "clientCapabilities": {}
            }),
        )
        .await;
    assert_eq!(duplicate_init["error"]["code"], -32600, "{duplicate_init}");
    assert_eq!(gateway.generation(), 1);
    assert_eq!(gateway.session_count(), 0);

    let bad = gateway.call("session/new", json!({"cwd": 1})).await;
    assert_eq!(bad["error"]["code"], -32602, "{bad}");
    assert_eq!(gateway.session_count(), 0);

    let session = gateway.open_session().await;
    assert!(!session.is_empty(), "{session}");
    assert_eq!(gateway.session_count(), 1);
    assert_eq!(gateway.pending_reverse_requests(), 0);
    assert_eq!(
        gateway.content_bytes(),
        0,
        "content quota is not the outbox"
    );

    let generation = gateway.generation();
    let sessions = gateway.session_count();
    let pending = gateway.pending_reverse_requests();
    gateway.reply("missing-id", json!({})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(gateway.generation(), generation);
    assert_eq!(gateway.session_count(), sessions);
    assert_eq!(gateway.pending_reverse_requests(), pending);
    gateway.reply("init-1", json!({"expired": true})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(gateway.generation(), generation);
    assert_eq!(gateway.session_count(), sessions);
    assert_eq!(gateway.pending_reverse_requests(), pending);

    if version == ProtocolFlavor::V2 {
        same_id_and_batch(&mut gateway, &session).await;
    }

    let written_before = init_ticket;
    gateway.gate().pause();
    gateway
        .begin_call_id(
            "again-1",
            "initialize",
            json!({
                "protocolVersion": version.version(),
                "info": {"name": "paused", "version": "0.1.0"},
                "clientInfo": {"name": "paused", "version": "0.1.0"},
                "capabilities": {},
                "clientCapabilities": {}
            }),
        )
        .await;
    let paused = gateway.response_ticket("again-1").await;
    let queued_while_paused = gateway.queued_bytes();
    assert!(
        queued_while_paused > 0,
        "quota stays until the writer accepts bytes"
    );
    assert!(
        timeout(Duration::from_millis(150), gateway.written(paused))
            .await
            .is_err(),
        "written waits for the real flush"
    );
    assert!(
        timeout(Duration::from_millis(150), gateway.barrier(&[paused]))
            .await
            .is_err(),
        "barrier waits for the explicit ticket"
    );
    assert!(
        timeout(
            Duration::from_millis(200),
            gateway.barrier(&[written_before])
        )
        .await
        .expect("already flushed ticket")
        .is_ok(),
        "barrier does not wait for an unrelated ticket"
    );
    let cancels = gateway.cancel_count();
    gateway
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    timeout(Duration::from_secs(2), async {
        while gateway.cancel_count() == cancels {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cancel was not received while the writer was paused");
    gateway.gate().resume();
    let duplicate = gateway.wait_id("again-1").await;
    assert_eq!(duplicate["error"]["code"], -32600, "{duplicate}");
    gateway.written(paused).await.expect("flush after resume");
    gateway
        .barrier(&[paused])
        .await
        .expect("barrier after resume");
    assert!(
        gateway.queued_bytes() < queued_while_paused,
        "flush returns the outbox reservation"
    );
}

async fn same_id_and_batch(gateway: &mut AcpTestRig, session: &str) {
    let prompt = gateway
        .call(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "permission"}]
            }),
        )
        .await;
    assert!(
        prompt["result"]["messageId"].is_string(),
        "v2 prompt returns messageId before the turn finishes: {prompt}"
    );
    let shared = timeout(Duration::from_secs(3), async {
        loop {
            let id = gateway.trace().frames.iter().find_map(|frame| {
                if frame["method"] == "session/request_permission" {
                    frame["id"].as_str().map(str::to_string)
                } else {
                    None
                }
            });
            if let Some(id) = id {
                return id;
            }
            gateway.collect().await;
        }
    })
    .await
    .expect("permission request was not sent");
    assert_eq!(gateway.pending_reverse_requests(), 1);
    gateway
        .begin_call_id(
            &shared,
            "session/set_config_option",
            json!({
                "sessionId": session,
                "configId": "model",
                "type": "id",
                "value": "model-1"
            }),
        )
        .await;
    gateway
        .reply(
            &shared,
            json!({
                "outcome": {"outcome": "selected", "optionId": "allow-once"}
            }),
        )
        .await;
    let config = gateway.wait_id(&shared).await;
    assert!(
        config.get("result").is_some(),
        "same-id client request still completes: {config}"
    );
    timeout(Duration::from_secs(2), async {
        while gateway.pending_reverse_requests() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("permission reply did not retire the reverse request");
    let generation = gateway.generation();
    let sessions = gateway.session_count();
    gateway
        .reply(&shared, json!({"outcome": {"outcome": "cancelled"}}))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        gateway.generation(),
        generation,
        "expired reply does not change state"
    );
    assert_eq!(gateway.session_count(), sessions);

    let early = gateway.response_ticket("init-1").await;
    gateway
        .send_value(json!([
            {
                "jsonrpc": "2.0",
                "id": "prompt-b",
                "method": "session/prompt",
                "params": {
                    "sessionId": session,
                    "prompt": [{"type": "text", "text": "hello"}]
                }
            },
            {
                "jsonrpc": "2.0",
                "id": "config-b",
                "method": "session/set_config_option",
                "params": {
                    "sessionId": session,
                    "configId": "model",
                    "type": "id",
                    "value": "model-2"
                }
            },
            {
                "jsonrpc": "2.0",
                "id": "close-b",
                "method": "session/close",
                "params": {"sessionId": session}
            }
        ]))
        .await;
    let mut saw_prompt = false;
    let mut saw_config = false;
    let mut saw_close = false;
    let batch = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(frame) = gateway.take_matching("prompt-b") {
                saw_prompt = frame.get("result").is_some();
            }
            if let Some(frame) = gateway.take_matching("config-b") {
                saw_config = frame.get("result").is_some();
            }
            if let Some(frame) = gateway.take_matching("close-b") {
                saw_close = frame.get("result").is_some();
            }
            if saw_prompt && saw_config && saw_close {
                return;
            }
            gateway.collect().await;
        }
    })
    .await;
    assert!(batch.is_ok(), "prompt/config/close batch deadlocked");
    assert!(saw_prompt && saw_config && saw_close);
    let prompt_ticket = gateway.response_ticket("prompt-b").await;
    let config_ticket = gateway.response_ticket("config-b").await;
    let close_ticket = gateway.response_ticket("close-b").await;
    gateway
        .barrier(&[prompt_ticket, config_ticket, close_ticket])
        .await
        .expect("batch barrier waits only those tickets");
    gateway
        .written(early)
        .await
        .expect("earlier ticket was already flushed");
    assert_eq!(gateway.pending_reverse_requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notify_ticket_flushes_with_the_writer() {
    assert_notify_flush(ProtocolFlavor::V1).await;
    assert_notify_flush(ProtocolFlavor::V2).await;
}

async fn assert_notify_flush(version: ProtocolFlavor) {
    let mut gateway = AcpTestRig::start(version).await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = gateway.open_session().await;
    let version = version.version();

    gateway.gate().pause();
    let paused_marker = format!("paused-notify-v{version}");
    let paused = gateway
        .peer_notify("session/update", session_update(&session, &paused_marker))
        .expect("notify reserves a ticket");
    assert!(
        gateway.outbox_queued_bytes() > 0,
        "reservation stays until the notification is flushed"
    );
    assert!(
        timeout(Duration::from_millis(200), gateway.written(paused))
            .await
            .is_err(),
        "paused writer leaves the notify ticket unfinished"
    );
    gateway.collect().await;
    assert!(
        !gateway.trace().contains_text(&paused_marker),
        "paused writer must not emit the notification"
    );
    let held = gateway.outbox_queued_bytes();
    assert!(held > 0, "quota stays until the real flush");
    gateway.gate().resume();
    gateway
        .written(paused)
        .await
        .expect("resume flushes the reserved notify ticket");
    wait_for_notify(&mut gateway, &paused_marker).await;
    assert!(
        gateway.outbox_queued_bytes() < held,
        "flush returns the outbox quota"
    );

    let running_marker = format!("running-notify-v{version}");
    let running = gateway
        .peer_notify("session/update", session_update(&session, &running_marker))
        .expect("notify while the writer is running");
    gateway
        .written(running)
        .await
        .expect("running writer flushes the notify ticket");
    wait_for_notify(&mut gateway, &running_marker).await;
}

fn session_update(session: &str, text: &str) -> serde_json::Value {
    json!({
        "sessionId": session,
        "update": {
            "sessionUpdate": "agent_message_chunk",
            "messageId": "m-notify",
            "content": {"type": "text", "text": text}
        }
    })
}

async fn wait_for_notify(gateway: &mut AcpTestRig, marker: &str) {
    let found = timeout(Duration::from_secs(2), async {
        loop {
            if gateway.trace().contains_text(marker) {
                return;
            }
            gateway.collect().await;
        }
    })
    .await;
    assert!(
        found.is_ok(),
        "notification {marker} was not flushed to the peer"
    );
}

async fn assert_frame_limit_and_utf8() {
    let mut limits = ServerLimits::default();
    limits.frame_bytes = 48;
    let mut gateway = AcpTestRig::start_with(ProtocolFlavor::V2, limits).await;
    let oversized = gateway
        .call(
            "initialize",
            json!({
                "protocolVersion": 2,
                "info": {"name": "nanobuild-client", "version": "0.1.0"},
                "capabilities": {},
                "secret": "sk-live-CANARY"
            }),
        )
        .await;
    assert!(oversized.get("result").is_none(), "{oversized}");
    let rendered = serde_json::to_string(&oversized).unwrap_or_default();
    assert!(!rendered.contains("sk-live-CANARY"), "{rendered}");
    assert!(!gateway.trace().contains_text("sk-live-CANARY"));

    let mut gateway = AcpTestRig::start(ProtocolFlavor::V2).await;
    gateway.set_crlf(false);
    let init = gateway.initialize().await;
    assert_eq!(init["result"]["protocolVersion"], 2, "{init}");
    gateway.write_raw(b"\xff\xfe sk-live-CANARY\n").await;
    let follow = gateway.call("session/new", json!({"cwd": 1})).await;
    let rendered = serde_json::to_string(&follow).unwrap_or_default();
    assert!(!rendered.contains("sk-live-CANARY"), "{rendered}");
    assert!(!gateway.trace().contains_text("sk-live-CANARY"));
}
