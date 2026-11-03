//! Allocation witnesses for the actual Gateway::serve_stdio adapter.
//!
//! Each case runs in its own integration-test subprocess, using real stdin and
//! stdout. This is an auxiliary gateway probe, not a nanobuild CLI acceptance
//! test. See stdio_budget_support/README.md for that remaining seam.

#[cfg(unix)]
#[path = "stdio_budget_support/mod.rs"]
mod support;

#[cfg(unix)]
#[global_allocator]
static ALLOCATOR: support::AllocationWitness = support::AllocationWitness;

#[cfg(unix)]
#[test]
fn stdio_input_pipe_is_charged_before_raw_input_and_after_observer_drop() {
    let cases = [support::Scenario::ReaderEof, support::Scenario::ReaderDrop];
    let observations: Vec<_> = cases.into_iter().map(support::run_case).collect();
    // Check only after both real children have released their IO owners and
    // exited. A genuine accounting RED must not leave a blocked child behind.
    support::assert_pipe_credit(&observations);
}

#[cfg(unix)]
#[test]
fn stdio_output_pipe_stays_charged_through_eof_or_drop_until_real_writer_runs() {
    let cases = [support::Scenario::WriterEof, support::Scenario::WriterDrop];
    let observations: Vec<_> = cases.into_iter().map(support::run_case).collect();
    support::assert_pipe_credit(&observations);
}

#[cfg(unix)]
#[test]
fn stdio_reuses_prepaid_output_capacity_across_physical_flushes() {
    support::assert_pipe_credit(&[support::run_case(support::Scenario::WriterFlush)]);
}

#[cfg(unix)]
#[test]
fn stdio_admission_rejects_insufficient_total_credit_before_either_pipe() {
    support::assert_pipe_credit(&[support::run_case(support::Scenario::InsufficientBudget)]);
}

#[cfg(unix)]
#[test]
fn stdio_output_error_cannot_report_cleanup_while_actual_input_is_blocked() {
    support::assert_pipe_credit(&[support::run_case(support::Scenario::WriterError)]);
}

#[cfg(unix)]
#[test]
#[ignore = "internal subprocess helper; parent cases supply its scenario and sideband directory"]
fn stdio_budget_probe_process() {
    support::run_child();
    // Do not append libtest's result banner to the real ACP stdout stream.
    std::process::exit(0);
}
