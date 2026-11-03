//! Actual nanobuild CLI close receipts. Empty connections: no in-flight session
//! or helper is claimed by these subprocess cases.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct Process {
    child: Option<Child>,
    input: Option<ChildStdin>,
    stdout: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<String>>,
}

impl Drop for Process {
    fn drop(&mut self) {
        drop(self.input.take());
        if let Some(mut child) = self.child.take() {
            // Only this exact Child from our spawn is ever terminated/reaped.
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(thread) = self.stdout.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.stderr.take() {
            let _ = thread.join();
        }
    }
}

fn exercise(default_limits: bool) {
    let state = tempfile::tempdir().unwrap();
    let config = state.path().join(".nanobuild");
    std::fs::create_dir_all(&config).unwrap();
    let mut text = String::from("api = \"chat_completions\"\nbase_url = \"http://127.0.0.1:9/v1\"\napi_key = \"stdio-cleanup-fixture-canary\"\nauth_scheme = \"bearer\"\nmodel = \"stdio-model\"\nmodel_discovery = false\ncontext_window = 8000\nmax_completion_tokens = 512\n");
    if !default_limits {
        text.push_str("\n[acp.limits]\ncleanup_soft_ms = 50\ncleanup_hard_ms = 200\n");
    }
    std::fs::write(config.join("config.toml"), text).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_nanobuild"))
        .args(["--acp", "--acp-state-dir"])
        .arg(state.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", state.path())
        .env("TMPDIR", std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = child.stdin.take();
    let stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    // Establish kill/wait ownership before creating any capture threads.
    let mut process = Process {
        child: Some(child),
        input,
        stdout: None,
        stderr: None,
    };
    let (ready, received) = std::sync::mpsc::sync_channel::<(BufReader<ChildStdout>, String)>(1);
    process.stdout = Some(std::thread::spawn(move || {
        let mut stdout = BufReader::new(stdout);
        let mut line = String::new();
        let _ = stdout.read_line(&mut line);
        let _ = ready.send((stdout, line));
    }));
    process.stderr = Some(std::thread::spawn(move || {
        let mut text = String::new();
        stderr.read_to_string(&mut text).unwrap();
        text
    }));
    process.input.as_mut().unwrap().write_all(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2,"info":{"name":"stdio-cleanup-cli","version":"0"},"capabilities":{}}}
"#).unwrap();
    process.input.as_mut().unwrap().flush().unwrap();
    let (actual_stdout, line) = received
        .recv_timeout(Duration::from_secs(15))
        .expect("actual CLI initialize reply");
    process.stdout.take().unwrap().join().unwrap();
    let response: serde_json::Value =
        serde_json::from_str(&line).expect("actual CLI stdout must be ACP JSON");
    assert_eq!(response["id"], 1);
    assert!(response.get("result").is_some(), "{response}");
    // Close the actual stdout reader AFTER successful CLI initialization, then
    // cause a second real response. Stdin remains open through process exit.
    drop(actual_stdout);
    let began = Instant::now();
    process
        .input
        .as_mut()
        .unwrap()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"unknown-after-output-close\"}\n")
        .unwrap();
    process.input.as_mut().unwrap().flush().unwrap();
    let hard = if default_limits {
        Duration::from_secs(30)
    } else {
        Duration::from_millis(200)
    };
    let deadline = began + hard + Duration::from_secs(3);
    let status = loop {
        if let Some(status) = process.child.as_mut().unwrap().try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "actual CLI exceeded its original total hard cleanup bound"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    let elapsed = began.elapsed();
    let mut child = process.child.take().unwrap();
    assert_eq!(child.wait().unwrap(), status);
    drop(process.input.take());
    let stderr = process.stderr.take().unwrap().join().unwrap();
    eprintln!("actual_stdio_cleanup default={default_limits} elapsed_ms={} status={status}\nstdout={line}stderr={stderr}", elapsed.as_millis());
    assert_eq!(
        status.code(),
        Some(1),
        "unconfirmed actual stdin must never become CLI success: {stderr}"
    );
    assert!(
        elapsed >= hard,
        "hard deadline cannot be reset or skipped while actual stdin is blocked: {elapsed:?}"
    );
    assert!(
        stderr.contains("stdio_unconfirmed=stdio:stdin"),
        "report the actual unconfirmed direction: {stderr}"
    );
    assert!(
        stderr.contains("soft_deadline_exceeded=true"),
        "the real soft deadline must remain visible: {stderr}"
    );
    assert!(!stderr.contains("stdio-cleanup-fixture-canary"));
}

#[test]
fn cli_reports_actual_input_unconfirmed_after_output_epipe() {
    exercise(false);
}

#[test]
fn cli_default_five_thirty_deadlines_bound_actual_blocked_input() {
    exercise(true);
}
