//! Same-test prompt rejection registrations and unregistered cancellation evidence; matrix remains OPEN.
use acp::ProtocolFlavor;

mod common;
#[path = "common/method_executor.rs"]
pub mod method_executor;
mod method_prompt_cancel_support;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_unknown_session_cancel_preserves_the_running_turn_and_followup() {
    method_prompt_cancel_support::unknown_session_cancel(acp::ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_unknown_session_cancel_preserves_the_running_turn_and_followup() {
    method_prompt_cancel_support::unknown_session_cancel(acp::ProtocolFlavor::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_unknown_session_prompt_has_no_sampler_or_history_effect() {
    method_prompt_cancel_support::rejected_prompt(acp::ProtocolFlavor::V1, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_unknown_session_prompt_has_no_sampler_or_history_effect() {
    method_prompt_cancel_support::rejected_prompt(acp::ProtocolFlavor::V2, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_invalid_prompt_has_no_sampler_or_history_effect() {
    method_prompt_cancel_support::rejected_prompt(acp::ProtocolFlavor::V1, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_invalid_prompt_has_no_sampler_or_history_effect() {
    method_prompt_cancel_support::rejected_prompt(acp::ProtocolFlavor::V2, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_overlapping_prompt_preserves_the_first_turn_and_excludes_rejected_input() {
    method_prompt_cancel_support::overlapping_prompt(acp::ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_overlapping_prompt_preserves_the_first_turn_and_excludes_rejected_input() {
    method_prompt_cancel_support::overlapping_prompt(acp::ProtocolFlavor::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_session_cancel_ends_the_accepted_turn_and_preserves_next_turn() {
    method_prompt_cancel_support::accepted_turn_cancel(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_session_cancel_preserves_the_insert_receipt_and_ends_the_turn() {
    method_prompt_cancel_support::accepted_turn_cancel(ProtocolFlavor::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_rpc_cancel_before_insert_has_no_history_or_sampler_effect() {
    method_prompt_cancel_support::before_insert().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_rpc_cancel_after_commit_keeps_receipt_until_explicit_turn_cancel() {
    method_prompt_cancel_support::after_commit().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_rpc_cancel_obeys_request_correlation_and_retires_real_owners() {
    method_prompt_cancel_support::v1_rpc_cancel().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prompt_fixture_does_not_expose_mutable_sampler_probe() {
    method_prompt_cancel_support::probe_is_private().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_successful_prompt_has_written_history_sampler_and_next_turn_evidence() {
    method_prompt_cancel_support::successful_v1_prompt().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_successful_prompt_rejects_wrong_response_session_and_version() {
    method_prompt_cancel_support::successful_v1_identity_controls().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_successful_prompt_rejects_missing_user_history() {
    method_prompt_cancel_support::successful_v1_missing_history_control("user").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_successful_prompt_rejects_missing_assistant_history() {
    method_prompt_cancel_support::successful_v1_missing_history_control("assistant").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_successful_prompt_rejects_actual_no_submit_snapshot() {
    method_prompt_cancel_support::successful_v1_sampler_snapshot_control().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_successful_prompt_rejects_unfinished_actual_owner() {
    method_prompt_cancel_support::successful_v1_unfinished_owner_control().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_successful_prompt_rejects_wrong_typed_id_session_and_connection() {
    method_prompt_cancel_support::successful_v2_prompt_identity_controls().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_successful_prompt_rejects_missing_and_other_response_written() {
    method_prompt_cancel_support::successful_v2_prompt_written_attribution_controls().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_prompt_live_assistant_guard_rejects_actual_gated_boundary() {
    method_prompt_cancel_support::successful_v2_prompt_live_assistant_boundary_control().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_successful_prompt_rejects_actual_unfinished_owner() {
    method_prompt_cancel_support::successful_v2_prompt_unfinished_owner_control().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_busy_fork_preserves_actual_owner_config_history_and_continuation() {
    method_prompt_cancel_support::busy_v2_fork_and_prompt().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_busy_fork_rejects_wrong_typed_id_version_and_connection() {
    method_prompt_cancel_support::busy_v2_fork_identity_controls().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_busy_fork_rejects_actual_completed_owner_at_effect_guard() {
    method_prompt_cancel_support::busy_v2_fork_completed_owner_control().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_busy_fork_rejects_actual_changed_sidecar() {
    method_prompt_cancel_support::busy_v2_fork_changed_sidecar_control().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_busy_fork_rejects_actual_missing_durable_user() {
    method_prompt_cancel_support::busy_v2_fork_missing_durable_user_control().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_busy_fork_rejects_omitted_and_other_real_written_observations() {
    method_prompt_cancel_support::busy_v2_fork_written_attribution_controls().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_busy_fork_rejects_still_owned_private_recorder() {
    method_prompt_cancel_support::busy_v2_fork_live_private_recorder_control().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_busy_fork_real_dimension() {
    method_prompt_cancel_support::busy_v1_fork_real_dimension().await;
}
