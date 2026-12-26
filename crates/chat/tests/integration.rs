#[path = "integration/blank_eof_boundary.rs"]
mod blank_eof_boundary;
#[path = "integration/client_history.rs"]
mod client_history;
#[path = "integration/extension_context.rs"]
mod extension_context;
#[path = "integration/history_shutdown.rs"]
mod history_shutdown;
#[path = "integration/history_writer_lifecycle.rs"]
mod history_writer_lifecycle;
#[cfg(unix)]
#[path = "integration/history_writer_torn_tail.rs"]
mod history_writer_torn_tail;
#[cfg(unix)]
#[path = "integration/history_writer_torn_tail_stage.rs"]
mod history_writer_torn_tail_stage;
#[cfg(unix)]
#[path = "integration/image_restart_recovery.rs"]
mod image_restart_recovery;
#[path = "integration/native_append_recovery.rs"]
mod native_append_recovery;
#[path = "integration/native_history_storage.rs"]
mod native_history_storage;
#[path = "integration/native_request_storage.rs"]
mod native_request_storage;
#[path = "integration/native_sample_turn_identity.rs"]
mod native_sample_turn_identity;
#[path = "integration/persist.rs"]
mod persist;
#[path = "integration/readonly_results.rs"]
mod readonly_results;
#[path = "integration/refusal_usage.rs"]
mod refusal_usage;
#[path = "integration/session_catalog.rs"]
mod session_catalog;
#[path = "integration/session_lease.rs"]
mod session_lease;
#[path = "integration/session_transactions.rs"]
mod session_transactions;
#[path = "integration/tool_wait.rs"]
mod tool_wait;
#[path = "integration/waiting_question_atomic.rs"]
mod waiting_question_atomic;
