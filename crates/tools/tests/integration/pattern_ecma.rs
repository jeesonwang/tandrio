//! ECMA-262 `u` patterns are an unanchored search. Rust regex is not that engine.

use std::path::PathBuf;

use serde_json::json;
use tools::interaction::{
    pattern_is_match, set_pattern_worker, FormSchema, InteractionError, PatternError,
};

#[test]
fn pattern_executor_failure_is_not_an_answer_mismatch() {
    // The worker override is process-global. Test the unavailable-worker
    // branch in its own process so concurrent tests keep their real worker.
    const CHILD: &str = "TANDRIO_PATTERN_FAILURE_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "pattern_ecma::pattern_executor_failure_is_not_an_answer_mismatch",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .expect("run isolated unavailable-worker test");
        assert!(
            output.status.success(),
            "isolated test failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    install_worker();
    let digits = FormSchema::new(json!({
        "type": "object",
        "properties": {"n": {"type": "string", "pattern": "\\d"}}
    }))
    .expect("schema accepted while the worker exists");
    set_pattern_worker("/no/such/pattern-worker");
    let err = digits
        .validate(&json!({"n": "5"}))
        .expect_err("a missing worker must not look like a successful validation");
    assert!(
        matches!(err, InteractionError::ExecutorUnavailable),
        "missing worker became {err:?}"
    );
    install_worker();
}

fn worker_path() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_BIN_EXE_pattern-worker"));
    assert!(
        path.is_file(),
        "build pattern-worker before this test: {path:?}"
    );
    path
}

fn install_worker() {
    set_pattern_worker(worker_path());
}

#[test]
fn worker_fixture_is_the_current_cargo_binary() {
    assert_eq!(
        worker_path().canonicalize().expect("fixture path"),
        PathBuf::from(env!("CARGO_BIN_EXE_pattern-worker"))
            .canonicalize()
            .expect("current Cargo binary"),
        "fixture must use the binary from this Cargo build"
    );
}

#[test]
fn unicode_digit_and_lookahead_follow_ecma_not_rust_regex() {
    install_worker();
    let digits = FormSchema::new(json!({
        "type": "object",
        "properties": {"n": {"type": "string", "pattern": "\\d"}}
    }))
    .expect("\\d is valid ECMA");
    assert!(
        digits.validate(&json!({"n": "١"})).is_err(),
        "Arabic digit must not match ECMA \\d"
    );
    assert!(digits.validate(&json!({"n": "5"})).is_ok());

    let look = FormSchema::new(json!({
        "type": "object",
        "properties": {"n": {"type": "string", "pattern": "(?=a)a"}}
    }))
    .expect("lookahead is valid ECMA");
    assert!(
        look.validate(&json!({"n": "xa"})).is_ok(),
        "unanchored search must find a"
    );
}

#[test]
fn catastrophic_pattern_does_not_outrun_the_worker_deadline() {
    install_worker();
    // The JS interrupt and the parent's hard stop both report cancellation.
    // A separate stalled-worker test verifies the deadline and actual reap.
    let result = pattern_is_match("^(a+)+$", &format!("{}!", "a".repeat(40)));
    assert!(matches!(result, Err(PatternError::Cancelled)), "{result:?}");
}
