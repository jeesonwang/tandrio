//! Exact item, byte, reserve, and shared content-budget boundaries.

use std::sync::Arc;

use acp::{
    ClientMethod, ConnectionId, ContentBudget, OrderedOutbox, OutboundAction, ProtocolError,
    ResourceOwner, RpcToken, ServerLimits, CONNECTION_CONTENT_BYTES,
};
use agent_client_protocol::{accounted_error_bytes, AdmitKind, Error, TransportBudgetHook};
use serde_json::json;

use crate::common;

use common::matrix::{idle_update, terminal_update};
use common::runtime::AcpTestRig;

#[test]
fn item_and_byte_reserve_keeps_terminal_outcomes() {
    let body = AcpTestRig::notification(
        "session/update",
        json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"x"}}}),
    );
    let body_bytes = body.estimated_bytes();
    let idle = AcpTestRig::notification("session/update", idle_update());
    let completed = AcpTestRig::notification("session/update", terminal_update("completed"));
    let failed = AcpTestRig::notification("session/update", terminal_update("failed"));
    let cancelled = AcpTestRig::notification("session/update", terminal_update("cancelled"));
    let terminal = AcpTestRig::notification(
        "session/update",
        json!({"update":{"sessionUpdate":"terminal_update","terminalId":"t","exitStatus":{"exitCode":0}}}),
    );
    let limits = ServerLimits {
        outbound_items: 2,
        outbound_reserved_items: 1,
        outbound_bytes: body_bytes + idle.estimated_bytes(),
        outbound_reserved_bytes: idle.estimated_bytes(),
        ..ServerLimits::default()
    };
    let outbox = OrderedOutbox::new(limits);
    assert!(outbox.enqueue(body).is_ok());
    let second = AcpTestRig::notification(
        "session/update",
        json!({"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"y"}}}),
    );
    assert!(
        outbox.enqueue(second).is_err(),
        "ordinary traffic stops at the reserve"
    );
    assert!(idle.is_control());
    assert!(completed.is_control());
    assert!(failed.is_control());
    assert!(cancelled.is_control());
    assert!(terminal.is_control());
    assert!(outbox.enqueue(idle).is_ok(), "idle uses the reserve");
    assert!(
        outbox.enqueue(completed).is_err(),
        "total cap still rejects control"
    );

    let kill = OutboundAction::ClientRequest {
        token: RpcToken::fresh(),
        method: ClientMethod::KillTerminal,
        params: json!({}),
        owner: ResourceOwner::new(ConnectionId::fresh(), "s"),
    };
    let release = OutboundAction::ClientRequest {
        token: RpcToken::fresh(),
        method: ClientMethod::ReleaseTerminal,
        params: json!({}),
        owner: ResourceOwner::new(ConnectionId::fresh(), "s"),
    };
    assert!(kill.is_control());
    assert!(release.is_control());
    let cleanup = OrderedOutbox::new(ServerLimits {
        outbound_items: 2,
        outbound_reserved_items: 1,
        outbound_bytes: 1_000_000,
        outbound_reserved_bytes: 100_000,
        ..ServerLimits::default()
    });
    let ordinary = || AcpTestRig::notification("session/update", json!({"n": 1}));
    assert!(cleanup.enqueue(ordinary()).is_ok());
    assert!(
        cleanup.enqueue(kill).is_ok(),
        "terminal/kill uses the reserve after ordinary traffic fills the rest"
    );
    let release_box = OrderedOutbox::new(ServerLimits {
        outbound_items: 2,
        outbound_reserved_items: 1,
        outbound_bytes: 1_000_000,
        outbound_reserved_bytes: 100_000,
        ..ServerLimits::default()
    });
    assert!(release_box.enqueue(ordinary()).is_ok());
    assert!(
        release_box.enqueue(release).is_ok(),
        "terminal/release uses the reserve after ordinary traffic fills the rest"
    );
}

#[test]
fn shared_content_budget_rejects_before_queue_growth_and_refunds() {
    let budget = ContentBudget::new(4, 64);
    let outbox = OrderedOutbox::new(ServerLimits {
        outbound_items: 8,
        outbound_reserved_items: 1,
        outbound_bytes: 1024,
        outbound_reserved_bytes: 128,
        content_resource_bytes: 64,
        ..ServerLimits::default()
    });
    outbox.bind_content_budget(Arc::clone(&budget));
    let hold = budget.try_reserve(1, 64).unwrap();
    let hook: Arc<dyn TransportBudgetHook> = outbox.hook();
    let rejected = hook.charge_raw(32);
    assert!(
        rejected.is_err(),
        "charge_raw rejects when called; the incoming parser does not call it"
    );
    assert_eq!(budget.snapshot().bytes, 64);
    drop(hold);
    let token = hook.charge_raw(32).expect("room returned");
    assert_eq!(budget.snapshot().bytes, 32);
    assert!(budget.snapshot().bytes <= CONNECTION_CONTENT_BYTES);
    hook.release_raw(token);
    assert_eq!(
        budget.snapshot().bytes,
        0,
        "raw hold refunds before the value lives"
    );

    let full = ContentBudget::new(2, CONNECTION_CONTENT_BYTES);
    let peak = full.try_reserve(1, CONNECTION_CONTENT_BYTES).unwrap();
    assert!(full.try_reserve(1, 1).is_err());
    let peak_acp_content_bytes = full.snapshot().bytes;
    assert!(peak_acp_content_bytes <= 512 * 1024 * 1024);
    drop(peak);
    assert_eq!(full.snapshot().bytes, 0);
}

#[test]
fn automatic_error_data_is_part_of_the_byte_count() {
    let small = Error::internal_error();
    let mut large = Error::internal_error();
    large = large.data("x".repeat(4096));
    assert!(accounted_error_bytes(&large) >= accounted_error_bytes(&small) + 4096);
    assert!(accounted_error_bytes(&large) > large.message.len() + 32);
}

#[test]
fn ordinary_other_frames_cannot_consume_the_reserve() {
    let limits = ServerLimits {
        outbound_items: 2,
        outbound_reserved_items: 1,
        outbound_bytes: 128,
        outbound_reserved_bytes: 64,
        ..ServerLimits::default()
    };
    let outbox = OrderedOutbox::new(limits);
    let hook: Arc<dyn TransportBudgetHook> = outbox.hook();
    hook.admit(AdmitKind::Other, 80)
        .expect_err("unclassified frames stay outside the reserve");
    hook.admit(AdmitKind::Response("s:1".into()), 80)
        .expect("responses may use the reserve");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_writer_releases_shared_content_after_flush() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V2).await;
    let gate = rig.gate();
    gate.pause();
    let pending = rig.begin_call(
        "initialize",
        json!({
            "protocolVersion": 2,
            "info": {"name": "tandrio-client", "version": "0.1.0"},
            "capabilities": {}
        }),
    );
    let id = pending.await;
    let ticket = rig.response_ticket(&id).await;
    assert!(
        rig.queued_bytes() > 0,
        "paused writer keeps the SDK frame queued"
    );
    assert!(rig.gateway_ticket_flush(ticket).is_none());
    gate.resume();
    let opened = rig.wait_id(&id).await;
    assert!(opened.get("result").is_some(), "{opened}");
    rig.written(ticket).await.expect("init flushed");
    assert_eq!(
        rig.content_bytes(),
        rig.writer_idle_bytes(),
        "only the live writer's timer credit remains"
    );
    assert_eq!(rig.queued_bytes(), 0);
    rig.close_client().await;
    rig.join_agent().await;
    assert_eq!(rig.content_bytes(), 0);
    let _ = ProtocolError::INTERNAL_ERROR;
}
