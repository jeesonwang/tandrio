//! Gateway connection state, outbound budget, and the real session/new path.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use acp::{
    AcpServerOptions, ClientMethod, ConnectionId, ContentBudget, FactoryContext, Gateway,
    OutboundAction, ProtocolError, ProtocolFlavor, ProviderEndpointOverride,
    ProviderOverlaySnapshot, ResourceOwner, RuntimeSession, SecretHeaders, ServerLimits,
    SessionBindings, SessionFactory, SessionStart, SessionStorageLayout, ShellSessionFactory,
    WorkspaceProfile, CONNECTION_CONTENT_BYTES,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::common;

use common::runtime::AcpTestRig;

fn spawn_permission(gateway: &AcpTestRig, session: &str) {
    let peer = gateway.gateway().peer();
    let owner = ResourceOwner::new(gateway.gateway().connection_id(), session);
    let cancel = CancellationToken::new();
    let params = json!({"sessionId": session});
    tokio::spawn(async move {
        let _ = peer
            .request(ClientMethod::RequestPermission, params, owner, cancel)
            .await;
    });
}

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
                models: BTreeMap::new(),
                windows: BTreeMap::new(),
                observed: BTreeMap::new(),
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
    let info = if version == ProtocolFlavor::V1 {
        "agentInfo"
    } else {
        "info"
    };
    assert_eq!(
        init["result"][info]["version"],
        env!("CARGO_PKG_VERSION"),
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

    assert_eq!(
        gateway.content_bytes(),
        gateway.writer_idle_bytes(),
        "initial RPCs leave no content owner"
    );
    let session = gateway.open_session().await;
    assert!(!session.is_empty(), "{session}");
    assert_eq!(gateway.session_count(), 1);
    assert_eq!(gateway.pending_reverse_requests(), 0);
    assert!(
        gateway.content_bytes() >= gateway.writer_idle_bytes() + 32768 + 2048,
        "the live root owns its prepaid journal scanner independently of the outbox"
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
        let cell = gateway.gateway().lifecycle().session(&session).unwrap();
        same_id_and_batch(&mut gateway, &session).await;
        assert!(
            gateway.gateway().control().termination().is_none(),
            "closing one session must not close its connection"
        );
        assert!(
            cell.consumer_failure().is_none(),
            "stopping the pump must not invent a failed write"
        );
        assert!(!cell.consumer_connection_cleanup_pending());
        assert_eq!(
            gateway.session_count(),
            0,
            "successful batch close removes the session"
        );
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
    if version == ProtocolFlavor::V1 {
        gateway.gateway().lifecycle().close(&session).await.unwrap();
    }
    assert_eq!(
        gateway.session_count(),
        0,
        "the closed root leaves the lifecycle table"
    );
    gateway.collect().await;
    assert_eq!(
        gateway.content_bytes(),
        gateway.writer_idle_bytes(),
        "actual closed root releases its scanner"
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
    spawn_permission(gateway, session);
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
                "configId": "mode",
                "type": "id",
                "value": "default"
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
        .notify("session/cancel", json!({"sessionId": session}))
        .await;
    timeout(Duration::from_secs(3), async {
        loop {
            if gateway.trace().frames.iter().any(|frame| {
                frame["method"] == "session/update" && frame["params"]["update"]["state"] == "idle"
            }) {
                return;
            }
            gateway.collect().await;
        }
    })
    .await
    .expect("the permission prompt did not go idle before the mixed batch");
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
                    "configId": "mode",
                    "type": "id",
                    "value": "default"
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
                assert!(frame.get("result").is_some(), "prompt-b returned error code {}", frame["error"]["code"]);
                saw_prompt = true;
            }
            if let Some(frame) = gateway.take_matching("config-b") {
                assert!(frame.get("result").is_some(), "config-b returned error code {}", frame["error"]["code"]);
                saw_config = true;
            }
            if let Some(frame) = gateway.take_matching("close-b") {
                let message = frame["error"]["message"].as_str().unwrap_or("");
                assert!(frame.get("result").is_some(), "close-b returned code={}, same_batch_unconfirmed={}, shutdown_unconfirmed={}, close_receipt_unconfirmed={}",
                    frame["error"]["code"], message == "response write unconfirmed; retry close", message == "session shutdown unconfirmed; retry close", message == "session close receipt unconfirmed; retry close");
                saw_close = true;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_releases_outbox_slot() {
    let limits = ServerLimits {
        outbound_items: 1,
        outbound_reserved_items: 0,
        outbound_bytes: 64 * 1024,
        outbound_reserved_bytes: 0,
        ..ServerLimits::default()
    };
    let outbox = AcpTestRig::outbox_probe(limits);
    let first = AcpTestRig::notification("session/update", json!({"text": "held"}));
    assert!(
        outbox.enqueue(first).is_ok(),
        "the only slot can be reserved"
    );
    let token = outbox
        .hook()
        .admit(agent_client_protocol::AdmitKind::Notification, 32)
        .expect("sdk admit marks the reservation");
    outbox.hook().rollback(token);
    let second = AcpTestRig::notification("session/update", json!({"text": "again"}));
    assert!(
        outbox.enqueue(second).is_ok(),
        "rollback must release the outbox item slot and the marked reservation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_notify_releases_outbox_slot() {
    let mut gateway = AcpTestRig::start(ProtocolFlavor::V2).await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let baseline = gateway.outbox_queued_bytes();
    gateway
        .peer_notify("not-a-real-notification", json!({"text": "parse-miss"}))
        .expect("enqueue reserves a slot before the typed send");
    let released = timeout(Duration::from_secs(2), async {
        loop {
            if gateway.outbox_queued_bytes() <= baseline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        released.is_ok(),
        "a failed typed send must release the outbox slot, bytes stayed at {}",
        gateway.outbox_queued_bytes()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reply_and_request_tickets_follow_the_flush() {
    let mut gateway = AcpTestRig::start(ProtocolFlavor::V2).await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = gateway.open_session().await;

    gateway.gate().pause();
    let reply = gateway
        .outbox()
        .enqueue(OutboundAction::Reply(AcpTestRig::fresh_token()))
        .expect("reply reserves a ticket");
    gateway
        .begin_call_id(
            "cfg-ticket",
            "session/set_config_option",
            json!({
                "sessionId": session,
                "configId": "mode",
                "type": "id",
                "value": "default"
            }),
        )
        .await;
    assert!(
        timeout(Duration::from_millis(200), gateway.written(reply))
            .await
            .is_err(),
        "a reply ticket must not complete on an already flushed id"
    );
    gateway.gate().resume();
    gateway
        .written(reply)
        .await
        .expect("reply ticket flushes with its response");
    let config = gateway.wait_id("cfg-ticket").await;
    assert!(config.get("result").is_some(), "{config}");

    gateway.gate().pause();
    let request = gateway
        .outbox()
        .enqueue(OutboundAction::ClientRequest {
            token: AcpTestRig::fresh_token(),
            method: acp::ClientMethod::RequestPermission,
            params: json!({"sessionId": session}),
            owner: ResourceOwner::new(gateway.gateway().connection_id(), &session),
        })
        .expect("client request reserves a ticket");
    gateway
        .begin_call_id(
            "perm-ticket",
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "permission"}]
            }),
        )
        .await;
    spawn_permission(&gateway, &session);
    assert!(
        timeout(Duration::from_millis(200), gateway.written(request))
            .await
            .is_err(),
        "a client request ticket must not complete on an already flushed id"
    );
    gateway.gate().resume();
    gateway
        .written(request)
        .await
        .expect("client request ticket flushes with the permission request");
    timeout(Duration::from_secs(2), async {
        loop {
            if gateway.trace().contains_text("session/request_permission") {
                return;
            }
            gateway.collect().await;
        }
    })
    .await
    .expect("permission request was not flushed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn permission_lease_cancels_inflight_request() {
    let mut gateway = AcpTestRig::start(ProtocolFlavor::V2).await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = gateway.open_session().await;
    gateway
        .begin_call_id(
            "perm-live",
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "permission"}]
            }),
        )
        .await;
    let prompt = gateway.wait_id("perm-live").await;
    assert!(prompt["result"]["messageId"].is_string(), "{prompt}");
    spawn_permission(&gateway, &session);
    timeout(Duration::from_secs(2), async {
        loop {
            if gateway.pending_reverse_requests() == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("permission request did not start");
    let closed = gateway
        .call("session/close", json!({"sessionId": session}))
        .await;
    assert!(closed.get("result").is_some(), "{closed}");
    let cancelled = timeout(Duration::from_secs(2), async {
        loop {
            if gateway.pending_reverse_requests() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        cancelled.is_ok(),
        "dropping the permission lease did not cancel the in-flight session/request_permission"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbound_admission_counts_serialized_bytes() {
    let limits = ServerLimits {
        outbound_bytes: 6 * 1024,
        outbound_reserved_bytes: 512,
        ..ServerLimits::default()
    };
    let mut gateway = AcpTestRig::start_with(ProtocolFlavor::V2, limits).await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = gateway.open_session().await;
    let small = gateway
        .call(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": "hi"}]
            }),
        )
        .await;
    assert!(
        small["result"]["messageId"].is_string(),
        "a small prompt still fits: {small}"
    );
    let huge = "x".repeat(20_000);
    let oversized = gateway
        .call(
            "session/prompt",
            json!({
                "sessionId": session,
                "prompt": [{"type": "text", "text": huge}]
            }),
        )
        .await;
    assert!(
        oversized.get("result").is_none(),
        "inbound admission must count serialized bytes, got {oversized}"
    );
    gateway
        .send_value(json!([{
            "jsonrpc": "2.0",
            "id": "big-batch",
            "method": "session/prompt",
            "params": {
                "sessionId": session,
                "prompt": [{"type": "text", "text": huge}]
            }
        }]))
        .await;
    let batch = gateway.wait_id("big-batch").await;
    assert!(
        batch.get("result").is_none(),
        "a batch entry is admitted by its serialized size, got {batch}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resident_sessions_are_held_during_create() {
    let entered = Arc::new(AtomicUsize::new(0));
    let release = CancellationToken::new();
    let factory = Arc::new(GateFactory {
        entered: Arc::clone(&entered),
        release: release.clone(),
    });
    let home = tempfile::tempdir().expect("temp home");
    let cwd = home.path().join("workspace");
    std::fs::create_dir_all(&cwd).expect("workspace");
    let gateway = Gateway::new(
        factory,
        AcpServerOptions {
            limits: ServerLimits {
                resident_sessions: 16,
                ..ServerLimits::default()
            },
            storage: SessionStorageLayout {
                root: home.path().to_path_buf(),
            },
            workspace: WorkspaceProfile {
                namespace: "test".into(),
                writable_roots: Vec::new(),
            },
            shutdown: CancellationToken::new(),
        },
    );
    let lifecycle = gateway.lifecycle();
    let mut tasks = Vec::new();
    for _ in 0..17 {
        let lifecycle = lifecycle.clone();
        let (start, bindings) = gateway.open_inputs(cwd.clone()).expect("inputs");
        tasks.push(tokio::spawn(async move {
            lifecycle.create(start, bindings).await
        }));
    }
    let observed = timeout(Duration::from_secs(3), async {
        loop {
            let started = entered.load(Ordering::SeqCst);
            let done = tasks.iter().filter(|task| task.is_finished()).count();
            if started > 16 || (started == 16 && done >= 1) {
                return started;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("creates did not reach the factory");
    assert_eq!(
        observed, 16,
        "concurrent session/new exceeded the 16 resident slots"
    );
    assert_eq!(
        gateway.session_count(),
        16,
        "session/new must hold a resident slot before factory.create returns"
    );
    release.cancel();
    for task in tasks {
        let result = task.await.expect("create task");
        assert!(result.is_err(), "gated create should stop");
    }
    assert_eq!(
        gateway.session_count(),
        0,
        "a failed create must release its resident slot"
    );
    let (start, bindings) = gateway.open_inputs(cwd).expect("inputs");
    let before = entered.load(Ordering::SeqCst);
    let again = lifecycle.create(start, bindings).await;
    assert!(again.is_err(), "the follow-up create should stop");
    assert_eq!(
        entered.load(Ordering::SeqCst),
        before + 1,
        "releasing a failed create must free a slot for the next one"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn placeholder_lookup_does_not_free_resident_slot() {
    let entered = Arc::new(AtomicUsize::new(0));
    let release = CancellationToken::new();
    let factory = Arc::new(GateFactory {
        entered: Arc::clone(&entered),
        release: release.clone(),
    });
    let home = tempfile::tempdir().expect("temp home");
    let mut gateway = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        ServerLimits {
            resident_sessions: 16,
            ..ServerLimits::default()
        },
        factory,
        home,
    )
    .await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let cwd = gateway.cwd().to_path_buf();
    let host = gateway.gateway();
    let lifecycle = host.lifecycle();
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let lifecycle = lifecycle.clone();
        let (start, bindings) = host.open_inputs(cwd.clone()).expect("inputs");
        tasks.push(tokio::spawn(async move {
            lifecycle.create(start, bindings).await
        }));
    }
    timeout(Duration::from_secs(3), async {
        loop {
            if entered.load(Ordering::SeqCst) == 16 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sixteen creates did not enter the factory");
    assert_eq!(gateway.session_count(), 16);

    let placeholder = "\u{0}resident-1";
    let prompted = gateway
        .call(
            "session/prompt",
            json!({
                "sessionId": placeholder,
                "prompt": [{"type": "text", "text": "hello"}]
            }),
        )
        .await;
    assert!(
        prompted.get("result").is_none(),
        "prompting the resident placeholder must not see an in-flight slot: {prompted}"
    );
    assert_eq!(
        prompted["error"]["code"],
        ProtocolError::RESOURCE_NOT_FOUND,
        "{prompted}"
    );
    let configured = gateway
        .call(
            "session/set_config_option",
            json!({
                "sessionId": "\u{0}resident-2",
                "configId": "model",
                "type": "id",
                "value": "model-1"
            }),
        )
        .await;
    assert!(
        configured.get("result").is_none(),
        "set_config_option must not see an in-flight slot: {configured}"
    );
    let closed = gateway
        .call("session/close", json!({"sessionId": "\u{0}resident-3"}))
        .await;
    assert!(
        closed.get("result").is_none(),
        "closing the resident placeholder must not succeed: {closed}"
    );
    assert_eq!(
        closed["error"]["code"],
        ProtocolError::RESOURCE_NOT_FOUND,
        "{closed}"
    );
    let direct = lifecycle
        .close("\u{0}resident-4")
        .await
        .expect_err("close of a placeholder must not succeed");
    assert_eq!(direct.code, ProtocolError::RESOURCE_NOT_FOUND);
    assert!(
        !lifecycle.contains(placeholder),
        "external lookup must not recognize a resident placeholder"
    );
    assert_eq!(
        gateway.session_count(),
        16,
        "closing or prompting the placeholder must not free the in-flight slot"
    );
    assert_eq!(entered.load(Ordering::SeqCst), 16);
    let (start, bindings) = host.open_inputs(cwd).expect("inputs");
    let extra = lifecycle.create(start, bindings).await;
    assert!(
        extra.is_err(),
        "a 17th session must not enter while creates are in flight"
    );
    assert_eq!(
        entered.load(Ordering::SeqCst),
        16,
        "closing the placeholder must not let a 17th session into the factory"
    );
    assert_eq!(gateway.session_count(), 16);
    release.cancel();
    for task in tasks {
        let result = task.await.expect("create task");
        assert!(result.is_err(), "gated create should stop");
    }
    assert_eq!(gateway.session_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_create_releases_resident_slot() {
    let entered = Arc::new(AtomicUsize::new(0));
    let release = CancellationToken::new();
    let factory = Arc::new(GateFactory {
        entered: Arc::clone(&entered),
        release: release.clone(),
    });
    let home = tempfile::tempdir().expect("temp home");
    let cwd = home.path().join("workspace");
    std::fs::create_dir_all(&cwd).expect("workspace");
    let gateway = Gateway::new(
        factory,
        AcpServerOptions {
            limits: ServerLimits {
                resident_sessions: 1,
                ..ServerLimits::default()
            },
            storage: SessionStorageLayout {
                root: home.path().to_path_buf(),
            },
            workspace: WorkspaceProfile {
                namespace: "test".into(),
                writable_roots: Vec::new(),
            },
            shutdown: CancellationToken::new(),
        },
    );
    let lifecycle = gateway.lifecycle();
    let (start, bindings) = gateway.open_inputs(cwd.clone()).expect("inputs");
    {
        // `pin!` keeps the future until this block ends. Leaving the block
        // drops it while `factory.create` is still pending.
        let create = lifecycle.create(start, bindings);
        let mut create = std::pin::pin!(create);
        timeout(Duration::from_secs(2), async {
            loop {
                tokio::select! {
                    biased;
                    _ = &mut create => {
                        panic!("gated create finished before it was dropped");
                    }
                    _ = tokio::time::sleep(Duration::from_millis(10)) => {
                        if entered.load(Ordering::SeqCst) == 1 {
                            return;
                        }
                    }
                }
            }
        })
        .await
        .expect("create did not enter the factory");
        assert_eq!(gateway.session_count(), 1);
    }
    assert_eq!(
        gateway.session_count(),
        0,
        "dropping create must release the resident slot"
    );
    let (start, bindings) = gateway.open_inputs(cwd).expect("inputs");
    let again = tokio::spawn({
        let lifecycle = lifecycle.clone();
        async move { lifecycle.create(start, bindings).await }
    });
    timeout(Duration::from_secs(2), async {
        loop {
            if entered.load(Ordering::SeqCst) >= 2 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("dropping create must release the resident slot");
    assert_eq!(gateway.session_count(), 1);
    release.cancel();
    let result = timeout(Duration::from_secs(2), again)
        .await
        .expect("follow-up create did not finish")
        .expect("create task");
    assert!(result.is_err(), "gated create should stop");
    assert_eq!(gateway.session_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_create_cancel_uses_the_same_token() {
    let entered = Arc::new(AtomicUsize::new(0));
    let release = CancellationToken::new();
    let factory = Arc::new(GateFactory {
        entered: Arc::clone(&entered),
        release,
    });
    let home = tempfile::tempdir().expect("temp home");
    let cwd = home.path().join("workspace");
    std::fs::create_dir_all(&cwd).expect("workspace");
    let gateway = Gateway::new(
        factory,
        AcpServerOptions {
            limits: ServerLimits::default(),
            storage: SessionStorageLayout {
                root: home.path().to_path_buf(),
            },
            workspace: WorkspaceProfile {
                namespace: "test".into(),
                writable_roots: Vec::new(),
            },
            shutdown: CancellationToken::new(),
        },
    );
    let lifecycle = gateway.lifecycle();
    let (start, bindings) = gateway.open_inputs(cwd).expect("inputs");
    let create_cancel = bindings.cancel.clone();
    let create = tokio::spawn(async move { lifecycle.create(start, bindings).await });
    timeout(Duration::from_secs(2), async {
        loop {
            if entered.load(Ordering::SeqCst) == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("create did not enter the factory");
    create_cancel.cancel();
    let result = timeout(Duration::from_secs(2), create)
        .await
        .expect("pending create was not cancelled when its resource was dropped")
        .expect("create task");
    assert!(result.is_err(), "cancelled create must fail");
    assert_eq!(gateway.session_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_permission_limit_rejects_excess() {
    let mut gateway = AcpTestRig::start(ProtocolFlavor::V2).await;
    let init = gateway.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = gateway.open_session().await;
    for _ in 0..20 {
        spawn_permission(&gateway, &session);
    }
    let pending = timeout(Duration::from_secs(3), async {
        loop {
            let pending = gateway.pending_reverse_requests();
            if pending > 16 {
                return pending;
            }
            if pending == 16 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                return gateway.pending_reverse_requests();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("permission requests were not admitted");
    gateway.collect().await;
    let sent = count_method_frames(gateway.trace().frames.iter(), "session/request_permission");
    assert_eq!(
        pending, 16,
        "one session admitted {pending} permission requests and sent {sent}"
    );
    assert!(
        sent <= 16,
        "one session sent {sent} permission requests, above the session limit"
    );
    assert!(
        sent >= 1,
        "the session limit must still allow a permission request"
    );
}

struct GateFactory {
    entered: Arc<AtomicUsize>,
    release: CancellationToken,
}

#[async_trait]
impl SessionFactory for GateFactory {
    async fn create(
        &self,
        _start: SessionStart,
        bindings: SessionBindings,
    ) -> acp::AcpResult<RuntimeSession> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        tokio::select! {
            _ = self.release.cancelled() => {}
            _ = bindings.cancel.cancelled() => {}
        }
        Err(ProtocolError::internal("gated create stopped"))
    }

    async fn catalog(
        &self,
        _context: &FactoryContext,
    ) -> acp::AcpResult<Vec<shell::RouteSnapshot>> {
        Ok(Vec::new())
    }
}

fn count_method_frames<'a>(frames: impl Iterator<Item = &'a Value>, method: &str) -> usize {
    frames.map(|frame| count_method(frame, method)).sum()
}

fn count_method(value: &Value, method: &str) -> usize {
    if let Some(entries) = value.as_array() {
        return entries
            .iter()
            .map(|entry| count_method(entry, method))
            .sum();
    }
    usize::from(value.get("method").and_then(Value::as_str) == Some(method))
}

async fn assert_frame_limit_and_utf8() {
    let limits = ServerLimits {
        frame_bytes: 48,
        ..ServerLimits::default()
    };
    let mut gateway = AcpTestRig::start_with(ProtocolFlavor::V2, limits).await;
    let oversized = gateway
        .call_allowing_close(
            "initialize",
            json!({
                "protocolVersion": 2,
                "info": {"name": "tandrio-client", "version": "0.1.0"},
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
    let follow = gateway
        .call_allowing_close("session/new", json!({"cwd": 1}))
        .await;
    let rendered = serde_json::to_string(&follow).unwrap_or_default();
    assert!(!rendered.contains("sk-live-CANARY"), "{rendered}");
    assert!(!gateway.trace().contains_text("sk-live-CANARY"));
}
