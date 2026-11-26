//! Real v1 editor file method evidence; all unexecuted matrix dimensions stay OPEN.
//! This is a scripted protocol client, not a claim of external IDE validation.
mod common;
#[path = "common/method_executor.rs"]
pub mod method_executor;
mod method_file_reverse_support;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_fixture_uses_original_writer_by_default() {
    method_file_reverse_support::default_scene_uses_original_writer().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_both_file_capabilities_use_the_unsaved_buffer_through_real_tools() {
    method_file_reverse_support::both_capabilities().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_read_only_capability_reads_the_unsaved_buffer() {
    method_file_reverse_support::read_only_read().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_read_only_capability_keeps_a_disk_edit_in_one_explicit_source() {
    method_file_reverse_support::disk_edit(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_write_only_capability_keeps_a_disk_edit_in_one_explicit_source() {
    method_file_reverse_support::disk_edit(false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_neither_file_capability_uses_the_shared_native_filesystem() {
    method_file_reverse_support::no_capabilities().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_read_only_capability_keeps_real_binary_image_reads() {
    method_file_reverse_support::binary_image(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_both_file_capabilities_keep_real_binary_image_reads() {
    method_file_reverse_support::binary_image(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_remote_workspace_cannot_borrow_local_binary_image() {
    method_file_reverse_support::remote_namespace_does_not_borrow_local_image().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_remote_workspace_cannot_edit_local_disk_with_partial_caps() {
    method_file_reverse_support::remote_namespace_does_not_edit_local_disk().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_editor_text_with_image_suffix_keeps_unsaved_content() {
    method_file_reverse_support::text_with_image_suffix_still_uses_editor().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_editor_error_never_falls_back_to_local_text() {
    method_file_reverse_support::editor_text_error_never_falls_back_to_disk().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_child_editor_callbacks_use_the_announced_child_session() {
    method_file_reverse_support::child_editor_session().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_file_paths_map_to_the_authorized_root_before_preview_and_commit() {
    method_file_reverse_support::rooted_path_mapping().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_outside_root_read_is_denied_before_editor_callback() {
    method_file_reverse_support::outside_root_is_denied(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_outside_root_write_is_denied_before_editor_callback() {
    method_file_reverse_support::outside_root_is_denied(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_write_only_with_same_namespace_rw_mcp_keeps_single_source_and_editor_isolated() {
    method_file_reverse_support::write_only_with_rw_mcp().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_write_only_ignores_read_only_mcp_in_local_and_remote_namespaces() {
    method_file_reverse_support::write_only_with_read_only_mcp("native").await;
    method_file_reverse_support::write_only_with_read_only_mcp("remote-example").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_write_only_mcp_write_disconnect_keeps_quarantine_and_no_second_write() {
    method_file_reverse_support::write_only_mcp_write_disconnect().await;
}
