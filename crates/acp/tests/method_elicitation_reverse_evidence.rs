//! Real Gateway/runtime elicitation evidence; no fabricated secure URL or matrix PASS.
use acp::ProtocolFlavor;
mod common;
mod method_elicitation_reverse_support;
#[path = "common/method_executor.rs"]
pub mod method_executor;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_form_accept_has_real_typed_reply_and_tool_effect() {
    method_elicitation_reverse_support::form_action(ProtocolFlavor::V1, "accept").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_form_decline_has_real_typed_reply_and_tool_effect() {
    method_elicitation_reverse_support::form_action(ProtocolFlavor::V1, "decline").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_form_cancel_has_real_typed_reply_and_tool_effect() {
    method_elicitation_reverse_support::form_action(ProtocolFlavor::V1, "cancel").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_late_reply_cannot_answer_a_cancelled_turn() {
    method_elicitation_reverse_support::late_reply(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_omitted_form_capability_releases_the_turn_for_followup() {
    method_elicitation_reverse_support::fallback(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_missing_secure_entry_cannot_emit_a_placeholder_url() {
    method_elicitation_reverse_support::missing_secure_entry(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_form_accept_has_real_typed_reply_and_tool_effect() {
    method_elicitation_reverse_support::form_action(ProtocolFlavor::V2, "accept").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_form_decline_has_real_typed_reply_and_tool_effect() {
    method_elicitation_reverse_support::form_action(ProtocolFlavor::V2, "decline").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_form_cancel_has_real_typed_reply_and_tool_effect() {
    method_elicitation_reverse_support::form_action(ProtocolFlavor::V2, "cancel").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_late_reply_cannot_answer_a_cancelled_turn() {
    method_elicitation_reverse_support::late_reply(ProtocolFlavor::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_omitted_form_capability_releases_the_turn_for_followup() {
    method_elicitation_reverse_support::fallback(ProtocolFlavor::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_missing_secure_entry_cannot_emit_a_placeholder_url() {
    method_elicitation_reverse_support::missing_secure_entry(ProtocolFlavor::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_url_only_capability_cannot_enable_form_requests() {
    method_elicitation_reverse_support::url_only_form_fallback(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_url_only_capability_cannot_enable_form_requests() {
    method_elicitation_reverse_support::url_only_form_fallback(ProtocolFlavor::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_consented_real_https_url_cannot_complete_after_session_close() {
    method_elicitation_reverse_support::consent_then_close(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_consented_real_https_url_cannot_complete_after_session_close() {
    method_elicitation_reverse_support::consent_then_close(ProtocolFlavor::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_failed_waiting_rewrite_preserves_the_real_accepted_message() {
    method_elicitation_reverse_support::failed_waiting_rewrite_preserves_v2_accepted_message()
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_revocation_during_waiting_rewrite_preserves_a_retryable_question() {
    method_elicitation_reverse_support::v2_revocation_during_waiting_rewrite_keeps_the_question_retryable().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_revocation_after_guard_before_rename_preserves_a_retryable_question() {
    method_elicitation_reverse_support::v2_revocation_after_guard_before_rename_keeps_the_question_retryable().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_revocation_after_turn_admission_does_not_cancel_the_started_turn() {
    method_elicitation_reverse_support::v2_revocation_after_turn_admission_keeps_the_started_turn()
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_waiting_writer_preparation_failure_preserves_message_and_retry() {
    method_elicitation_reverse_support::v2_waiting_writer_preparation_failure_preserves_accepted_message_and_retry().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_cancel_during_waiting_answer_commit_preserves_question_and_retry() {
    method_elicitation_reverse_support::v2_cancel_during_waiting_answer_commit_keeps_question_retryable().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_cancel_during_waiting_answer_commit_preserves_question_and_retry() {
    method_elicitation_reverse_support::v1_cancel_during_waiting_answer_commit_keeps_question_retryable().await;
}
