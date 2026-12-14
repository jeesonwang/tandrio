mod common;
#[path = "method_cases/auth.rs"]
mod method_cases_auth;
#[path = "method_cases/config_control.rs"]
mod method_cases_config_control;
#[path = "method_cases/extensions.rs"]
mod method_cases_extensions;
#[path = "method_cases/lifecycle.rs"]
mod method_cases_lifecycle;
#[path = "method_cases/providers.rs"]
mod method_cases_providers;
#[path = "common/method_executor.rs"]
pub mod method_executor;
mod method_prompt_cancel_support;
#[path = "common/sdk_wire.rs"]
mod sdk_wire;

pub(crate) async fn run_isolated_child_if_parent(env_var: &str, exact_test_name: &str) -> bool {
    if std::env::var_os("NEXTEST").is_some() || std::env::var_os(env_var).is_some() {
        return false;
    }
    let output = tokio::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", exact_test_name, "--nocapture"])
        .env(env_var, "1")
        .kill_on_drop(true)
        .output()
        .await
        .expect("spawn isolated test child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "isolated test `{exact_test_name}` failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("1 passed"),
        "isolated test `{exact_test_name}` did not execute exactly 1 test:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    true
}

#[path = "integration/auth.rs"]
mod auth;
#[path = "integration/auth_config_method_evidence.rs"]
mod auth_config_method_evidence;
#[path = "integration/auto_and_small_model.rs"]
mod auto_and_small_model;
#[path = "integration/backpressure.rs"]
mod backpressure;
#[path = "integration/client_fs.rs"]
mod client_fs;
#[path = "integration/client_terminal.rs"]
mod client_terminal;
#[path = "integration/commands.rs"]
mod commands;
#[path = "integration/concurrency.rs"]
mod concurrency;
#[path = "integration/config_options.rs"]
mod config_options;
#[path = "integration/connection.rs"]
mod connection;
#[path = "integration/connection_owner_accounting.rs"]
mod connection_owner_accounting;
#[path = "integration/content.rs"]
mod content;
#[path = "integration/elicitation.rs"]
mod elicitation;
#[path = "integration/elicitation_url_budget.rs"]
mod elicitation_url_budget;
#[path = "integration/faults.rs"]
mod faults;
#[path = "integration/ide_semantics_evidence.rs"]
mod ide_semantics_evidence;
#[path = "integration/mcp_tunnel.rs"]
mod mcp_tunnel;
#[path = "integration/mcp_url_completion.rs"]
mod mcp_url_completion;
#[path = "integration/mcp_write_admission_wrapper.rs"]
mod mcp_write_admission_wrapper;
#[path = "integration/method_elicitation_reverse_evidence.rs"]
mod method_elicitation_reverse_evidence;
#[path = "integration/method_executor_contract.rs"]
mod method_executor_contract;
#[path = "integration/method_executor_live.rs"]
mod method_executor_live;
#[path = "integration/method_file_reverse_evidence.rs"]
mod method_file_reverse_evidence;
#[path = "integration/method_matrix.rs"]
mod method_matrix;
#[path = "integration/method_prompt_cancel_evidence.rs"]
mod method_prompt_cancel_evidence;
#[path = "integration/method_provider_evidence.rs"]
mod method_provider_evidence;
#[path = "integration/method_reverse_observer.rs"]
mod method_reverse_observer;
#[path = "integration/method_terminal_reverse_evidence.rs"]
mod method_terminal_reverse_evidence;
#[path = "integration/observability.rs"]
mod observability;
#[path = "integration/output_deadline.rs"]
mod output_deadline;
#[path = "integration/permission.rs"]
mod permission;
#[path = "integration/provider_replay_auth.rs"]
mod provider_replay_auth;
#[path = "integration/providers.rs"]
mod providers;
#[path = "integration/receipt_lifecycle.rs"]
mod receipt_lifecycle;
#[path = "integration/reload_status_cleanup.rs"]
mod reload_status_cleanup;
#[cfg(unix)]
#[path = "integration/remote_client_path.rs"]
mod remote_client_path;
#[path = "integration/replay.rs"]
mod replay;
#[path = "integration/reverse_method_evidence.rs"]
mod reverse_method_evidence;
#[path = "integration/sdk_compat.rs"]
mod sdk_compat;
#[path = "integration/secure_entry_configuration.rs"]
mod secure_entry_configuration;
#[path = "integration/session_transaction_faults.rs"]
mod session_transaction_faults;
#[path = "integration/session_transaction_fix1.rs"]
mod session_transaction_fix1;
#[path = "integration/session_transactions.rs"]
mod session_transactions;
#[path = "integration/sessions.rs"]
mod sessions;
#[path = "integration/setup_early_receipts.rs"]
mod setup_early_receipts;
#[path = "integration/subagents.rs"]
mod subagents;
#[path = "integration/v1_terminal_reference_release.rs"]
mod v1_terminal_reference_release;
#[path = "integration/v1_turn.rs"]
mod v1_turn;
#[path = "integration/v2_turn.rs"]
mod v2_turn;
#[path = "integration/v2_updates.rs"]
mod v2_updates;
