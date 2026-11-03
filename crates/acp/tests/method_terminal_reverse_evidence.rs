//! v1 terminal methods through actual agent tools and client-owned OS children.
//! Unregistered stage evidence; this is not an external IDE or helper acceptance.
mod common;
#[path = "common/method_executor.rs"]
pub mod method_executor;
mod method_terminal_reverse_support;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_terminal_methods_execute_a_real_client_process_and_capture_its_result() {
    method_terminal_reverse_support::completed_process(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_real_terminal_wait_outlives_short_control_rpc_timeout() {
    method_terminal_reverse_support::long_waiting_process_outlives_control_rpc_timeout().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_terminal_nonzero_exit_is_a_real_failed_tool_without_native_retry() {
    method_terminal_reverse_support::completed_process(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_terminal_cancel_kills_reaps_and_releases_the_real_waiting_process() {
    method_terminal_reverse_support::cancel_process(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_terminal_cancel_during_create_keeps_and_cleans_the_late_real_owner() {
    method_terminal_reverse_support::cancel_process(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_omitted_terminal_capability_executes_native_without_reverse_terminal_calls() {
    method_terminal_reverse_support::no_capability().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_client_terminal_release_waits_for_the_real_reference_write() {
    method_terminal_reverse_support::paused_reference_retains_the_real_client_terminal().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_cancel_preserves_the_real_terminal_until_reference_write() {
    method_terminal_reverse_support::cancel_while_reference_is_unwritten().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_background_terminal_survives_prompt_until_real_task_kill() {
    method_terminal_reverse_support::background_process().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_failed_terminal_reference_writer_reports_unconfirmed_remote_cleanup() {
    method_terminal_reverse_support::failed_reference_writer().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_child_bash_uses_a_real_client_terminal_and_child_permission() {
    method_terminal_reverse_support::child_terminal_process().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_closing_root_cleans_a_running_child_client_terminal() {
    method_terminal_reverse_support::close_root_with_running_child_terminal().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_generic_client_child_terminal_uses_the_root_session() {
    method_terminal_reverse_support::generic_child_terminal_process().await;
}
