use std::path::{Path, PathBuf};

use acp::{AcpResult, ProtocolError, ProtocolFlavor, ServerLimits, WriteTicket};
use agent_client_protocol::schema::{v1, v2, ProtocolVersion};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use crate::sdk_wire;

use sdk_wire::SdkWireRig;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_versions_and_shapes() {
    assert_eq!(ProtocolFlavor::V1.version(), 1);
    assert_eq!(ProtocolFlavor::V2.version(), 2);
    assert_eq!(ProtocolFlavor::V1.protocol_version(), ProtocolVersion::V1);
    assert_eq!(ProtocolFlavor::V2.protocol_version(), ProtocolVersion::V2);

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
    assert_eq!(limits.short_rpc.as_secs(), 30);
    assert_eq!(limits.output_idle.as_secs(), 30);
    assert_eq!(limits.cleanup_soft.as_secs(), 5);
    assert_eq!(limits.cleanup_hard.as_secs(), 30);
    let _: AcpResult<ServerLimits> = Ok(limits);
    assert_eq!(ProtocolError::PARSE_ERROR, -32700);
    assert_eq!(ProtocolError::INVALID_REQUEST, -32600);
    assert_eq!(ProtocolError::METHOD_NOT_FOUND, -32601);
    assert_eq!(ProtocolError::INVALID_PARAMS, -32602);
    assert_eq!(ProtocolError::INTERNAL_ERROR, -32603);
    assert_eq!(ProtocolError::REQUEST_CANCELLED, -32800);
    assert_eq!(ProtocolError::AUTH_REQUIRED, -32000);
    assert_eq!(ProtocolError::RESOURCE_NOT_FOUND, -32002);

    let v1_trace = SdkWireRig::handshake(1).await;
    assert_eq!(v1_trace.version, 1);
    assert_eq!(
        update_kinds(&v1_trace.updates),
        ["user_message_chunk", "agent_message_chunk"]
    );
    assert_eq!(v1_trace.updates[0]["content"]["text"], "hello");
    assert_eq!(v1_trace.updates[1]["content"]["text"], "ok");

    let v2_trace = SdkWireRig::handshake(2).await;
    assert_eq!(v2_trace.version, 2);
    assert_eq!(
        update_kinds(&v2_trace.updates),
        [
            "user_message",
            "state_update",
            "agent_message_chunk",
            "state_update"
        ]
    );
    assert_eq!(v2_trace.updates[0]["messageId"], "user-1");
    assert_eq!(v2_trace.updates[1]["state"], "running");
    assert_eq!(v2_trace.updates[2]["content"]["text"], "ok");
    assert_eq!(v2_trace.updates[3]["state"], "idle");
    assert_eq!(v2_trace.updates[3]["stopReason"], "end_turn");

    assert_v1_shapes();
    assert_v2_shapes();
    experimental_surface_is_enabled();
    assert_method_manifest();

    let batch = fixture("schema/v2/batch.json");
    assert!(
        v2::JsonRpcBatch::<serde_json::Value>::new(Vec::new()).is_err(),
        "official schema rejects an empty JSON-RPC batch"
    );
    assert_eq!(fixture("schema/v2/empty_batch.json"), serde_json::json!([]));
    let exchange = SdkWireRig::v2_batch(batch).await;
    let responses = exchange
        .responses
        .as_array()
        .expect("v2 batch response is one JSON array");
    assert_eq!(responses.len(), 2, "{responses:?}");
    let new_session = responses
        .iter()
        .find(|entry| entry["id"] == "new-1")
        .expect("session/new result");
    assert_eq!(new_session["result"]["sessionId"], "sess-wire");
    let missing = responses
        .iter()
        .find(|entry| entry["id"] == "bad-1")
        .expect("unknown method error");
    assert_eq!(missing["error"]["code"], ProtocolError::METHOD_NOT_FOUND);
    assert!(
        responses.iter().all(|entry| entry["id"] != "cancel"),
        "notification batch entry must not produce a response: {responses:?}"
    );
    assert_eq!(
        exchange.empty_batch["error"]["code"],
        ProtocolError::INVALID_REQUEST
    );
}

fn assert_v1_shapes() {
    let new_session: v1::NewSessionRequest = parse("schema/v1/session_new.json");
    assert_eq!(new_session.cwd, PathBuf::from("/tmp"));
    let prompt: v1::PromptRequest = parse("schema/v1/session_prompt.json");
    assert_eq!(prompt.session_id.to_string(), "sess_789xyz");
    match &prompt.prompt[0] {
        v1::ContentBlock::Text(text) => assert_eq!(text.text, "hello"),
        other => panic!("text prompt, got {other:?}"),
    }
    let cancel: v1::CancelNotification = parse("schema/v1/session_cancel.json");
    assert_eq!(cancel.session_id.to_string(), "sess_789xyz");
    let permission: v1::RequestPermissionRequest = parse("schema/v1/request_permission.json");
    assert_eq!(permission.tool_call.tool_call_id.0.as_ref(), "call_001");
    assert_eq!(permission.options.len(), 2);
    assert_updates::<v1::SessionUpdate>(
        "schema/v1/session_updates.json",
        &[
            "user_message_chunk",
            "agent_message_chunk",
            "agent_thought_chunk",
            "tool_call",
            "tool_call_update",
            "plan",
            "available_commands_update",
            "current_mode_update",
            "config_option_update",
            "session_info_update",
            "usage_update",
            "notice",
            "compaction_update",
            "compaction_summary_chunk",
        ],
    );
    let fork: v1::ForkSessionRequest = parse("schema/v1/fork_session.json");
    assert_eq!(fork.session_id.to_string(), "sess_789xyz");
    let providers: v1::SetProviderRequest = parse("schema/v1/providers_set.json");
    assert_eq!(providers.provider_id.to_string(), "anthropic");
    let _disable: v1::DisableProviderRequest = parse("schema/v1/providers_disable.json");
    let _list: v1::ListProvidersRequest = parse("schema/v1/providers_list.json");
    let mcp: v1::MessageMcpRequest = parse("schema/v1/mcp_message.json");
    assert_eq!(mcp.method, "tools/list");
    assert_updates::<v1::SessionUpdate>(
        "schema/v1/subagents.json",
        &[
            "subagent_update",
            "session_message",
            "session_message_chunk",
        ],
    );
}

fn assert_v2_shapes() {
    let new_session: v2::NewSessionRequest = parse("schema/v2/session_new.json");
    assert_eq!(AsRef::<Path>::as_ref(&new_session.cwd), Path::new("/tmp"));
    let prompt: v2::PromptRequest = parse("schema/v2/session_prompt.json");
    assert_eq!(prompt.session_id.to_string(), "sess_789xyz");
    let cancel: v2::CancelSessionNotification = parse("schema/v2/session_cancel.json");
    assert_eq!(cancel.session_id.to_string(), "sess_789xyz");
    let permission: v2::RequestPermissionRequest = parse("schema/v2/request_permission.json");
    assert_eq!(permission.title, "Read file");
    assert!(permission.subject.is_some());
    assert_updates::<v2::SessionUpdate>(
        "schema/v2/session_updates.json",
        &[
            "user_message_chunk",
            "user_message",
            "agent_message_chunk",
            "agent_message",
            "agent_thought_chunk",
            "agent_thought",
            "state_update",
            "tool_call_content_chunk",
            "tool_call_update",
            "terminal_update",
            "terminal_output_chunk",
            "plan_update",
            "available_commands_update",
            "config_option_update",
            "session_info_update",
            "usage_update",
            "notice",
            "compaction_update",
            "compaction_summary_chunk",
        ],
    );
    let fork: v2::ForkSessionRequest = parse("schema/v2/fork_session.json");
    assert_eq!(AsRef::<Path>::as_ref(&fork.cwd), Path::new("/tmp"));
    let _providers: v2::SetProviderRequest = parse("schema/v2/providers_set.json");
    let _disable: v2::DisableProviderRequest = parse("schema/v2/providers_disable.json");
    let _list: v2::ListProvidersRequest = parse("schema/v2/providers_list.json");
    let _mcp: v2::MessageMcpRequest = parse("schema/v2/mcp_message.json");
    assert_updates::<v2::SessionUpdate>(
        "schema/v2/subagents.json",
        &[
            "subagent_update",
            "session_message",
            "session_message_chunk",
        ],
    );
}

fn experimental_surface_is_enabled() {
    let _ = std::any::type_name::<v1::ForkSessionRequest>();
    let _ = std::any::type_name::<v1::ListProvidersRequest>();
    let _ = std::any::type_name::<v1::SetProviderRequest>();
    let _ = std::any::type_name::<v1::DisableProviderRequest>();
    let _ = std::any::type_name::<v1::MessageMcpRequest>();
    let _ = std::any::type_name::<v1::SubagentUpdate>();
    let _ = std::any::type_name::<v2::ForkSessionRequest>();
    let _ = std::any::type_name::<v2::ListProvidersRequest>();
    let _ = std::any::type_name::<v2::SetProviderRequest>();
    let _ = std::any::type_name::<v2::DisableProviderRequest>();
    let _ = std::any::type_name::<v2::MessageMcpRequest>();
    let _ = std::any::type_name::<v2::SubagentUpdate>();
}

fn assert_updates<T>(rel: &str, expected: &[&str])
where
    T: DeserializeOwned + Serialize,
{
    let value = fixture(rel);
    let updates = value.as_array().expect("update fixture is an array");
    assert_eq!(updates.len(), expected.len(), "{rel}");
    for (update, kind) in updates.iter().zip(expected) {
        let parsed: T = serde_json::from_value(update.clone())
            .unwrap_or_else(|err| panic!("{rel} {kind}: {err}"));
        let back = serde_json::to_value(&parsed).expect("reserialize");
        assert_eq!(back["sessionUpdate"].as_str(), Some(*kind), "{rel}");
    }
}

fn parse<T: DeserializeOwned>(rel: &str) -> T {
    serde_json::from_value(fixture(rel)).unwrap_or_else(|err| panic!("{rel}: {err}"))
}

fn fixture(rel: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("parse {}: {err}", path.display()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_admission_and_write_barrier() {
    let limits = ServerLimits::default();
    let barrier = SdkWireRig::admission_barrier().await;
    let paused_ticket_is_written = barrier
        .snapshot
        .written_tickets
        .contains(&barrier.paused_ticket);
    assert!(!paused_ticket_is_written);
    assert!(barrier.snapshot.internal_queued_bytes > 0);
    assert!(barrier.snapshot.internal_queued_items >= 1);
    assert!(barrier.snapshot.internal_queued_bytes <= limits.frame_bytes);
    assert!(barrier.snapshot.internal_queued_bytes <= 128 * 1024 * 1024);
    assert_eq!(
        barrier.snapshot.wrapper_accepted_bytes, 0,
        "paused bytes must sit in the SDK queues, not the outer writer"
    );
    assert!(barrier.snapshot.active_dispatches >= 1);
    assert!(barrier.overflow_rejected);
    barrier.control.resume_writer();
    barrier
        .control
        .written(barrier.paused_ticket)
        .await
        .unwrap();
    assert!(barrier.prompt_cancel_roundtrip);
    let _: WriteTicket = barrier.paused_ticket;
    barrier.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_batch_does_not_deadlock() {
    let batch = SdkWireRig::prompt_close_batch().await;
    let batch_prompt_and_close_finishes = batch.prompt_message_id == "user-1"
        && batch.close_ok
        && batch.config_ok
        && !batch.replaced_message_id;
    assert!(batch_prompt_and_close_finishes);
    assert_eq!(batch.prompt_flush, batch.close_flush);
    assert_eq!(batch.prompt_flush, batch.config_flush);
    assert!(batch.auto_cancel_sent);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_payload_is_not_logged_or_echoed() {
    // The SDK emits traces from worker threads, so its global TRACE subscriber
    // must live for the entire exchange, but only in this test's process.
    if crate::run_isolated_child_if_parent(
        "TANDRIO_ISOLATED_ACP_SDK_PRIVACY",
        "sdk_compat::sdk_payload_is_not_logged_or_echoed",
    )
    .await
    {
        assert!(
            !sdk_wire::canary_subscriber_active(),
            "TRACE leaked into the parent"
        );
        return;
    }
    let secret_canary = "nb-secret-canary-9f3c1a7e";
    let diagnostics_or_parse_error = SdkWireRig::malformed_secret(secret_canary).await;
    assert!(
        !diagnostics_or_parse_error.contains(secret_canary),
        "parse error or trace leaked the canary: {diagnostics_or_parse_error}"
    );
    sdk_wire::assert_worker_trace_captured().await;
    let prompt_and_notification = SdkWireRig::logged_payload(secret_canary).await;
    assert!(
        !prompt_and_notification.contains(secret_canary),
        "prompt or notification leaked the canary: {prompt_and_notification}"
    );
    sdk_wire::assert_worker_trace_captured().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk_automatic_null_ids_are_all_confirmed() {
    let observed = SdkWireRig::null_error_batch().await;
    assert_eq!(
        observed.null_tickets.len(),
        2,
        "second null-id ticket lost (queued {} bytes, tickets {:?})",
        observed.queued_bytes_while_paused,
        observed.null_tickets
    );
    assert!(
        observed.both_written,
        "second written() timed out: {}",
        observed.write_error
    );
    assert_eq!(observed.flush_a, observed.flush_b);
    assert!(observed.flush_a > 0, "null-id batch was not flushed");
    assert_eq!(
        observed.queued_bytes_after, 0,
        "automatic errors stayed in the budget after flush"
    );
    let entries = observed
        .response
        .as_array()
        .expect("null-id errors were not one batch");
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(
        entries.iter().all(|entry| entry["id"].is_null()),
        "{entries:?}"
    );
}

fn assert_method_manifest() {
    let manifest = fixture("method_manifest.json");
    let methods = manifest["methods"]
        .as_array()
        .expect("method manifest lists methods");
    assert!(
        methods.len() > 20,
        "manifest is missing the locked method set"
    );
    for entry in methods {
        assert!(entry["version"].is_number(), "{entry}");
        assert!(entry["side"].is_string(), "{entry}");
        assert!(entry["method"].is_string(), "{entry}");
        assert!(
            matches!(entry["message"].as_str(), Some("request" | "notification")),
            "{entry}"
        );
        assert!(entry.get("capability_gate").is_some(), "{entry}");
        assert!(
            matches!(entry["stability"].as_str(), Some("stable" | "extension")),
            "{entry}"
        );
        let method = entry["method"].as_str().unwrap();
        assert!(
            !method.starts_with("nes/") && !method.starts_with("document/"),
            "unselected experimental method declared: {method}"
        );
    }
    let has = |version: u64, side: &str, method: &str, message: &str| {
        methods.iter().any(|entry| {
            entry["version"] == version
                && entry["side"] == side
                && entry["method"] == method
                && entry["message"] == message
        })
    };
    assert!(has(1, "agent", "session/prompt", "request"));
    assert!(has(1, "agent", "session/cancel", "notification"));
    assert!(has(1, "agent", "session/fork", "request"));
    assert!(has(2, "agent", "session/prompt", "request"));
    assert!(has(2, "agent", "session/close", "request"));
    assert!(has(2, "agent", "session/set_config_option", "request"));
    assert!(has(2, "client", "session/request_permission", "request"));
    assert!(has(1, "both", "$/cancel_request", "notification"));
    assert!(has(2, "both", "$/cancel_request", "notification"));
    assert!(
        methods.iter().any(|entry| {
            entry["method"] == "session/fork" && entry["stability"] == "extension"
        }),
        "selected extension must stay marked as an extension"
    );
}

fn update_kinds(updates: &[Value]) -> Vec<&str> {
    updates
        .iter()
        .map(|update| update["sessionUpdate"].as_str().expect("sessionUpdate"))
        .collect()
}
