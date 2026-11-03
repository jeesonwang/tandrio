//! Unregistered real Gateway prompt/cancellation evidence, not matrix completion.
use acp::ProtocolFlavor;

mod common;
#[path = "common/method_executor.rs"]
pub mod method_executor;
mod method_prompt_cancel_support;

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
