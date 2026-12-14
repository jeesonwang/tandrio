//! Private shell-state helper. Starts the real `tandrio-acp-helper` binary.
//! No public network.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use mcp::{HelperClient, McpRuntime, McpServerConfig, McpServerRole};
use tandrio::{
    helper_reap_recorded_job, helper_recorded_pid, helper_release_token, helper_signal_targets,
};
use tools::{
    CommandSpec, ExecutionOwner, OutputCursor, SandboxRequirement, ShellStateSnapshot,
    HEARTBEAT_INTERVAL, LEASE_TIMEOUT,
};

fn owner() -> ExecutionOwner {
    ExecutionOwner {
        session_id: "sess-helper".into(),
        executor_id: Some("exec-helper".into()),
        turn_id: Some("turn-1".into()),
    }
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn short_root(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("nbh{}-{label}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn job_count(root: &Path) -> usize {
    let jobs = root.join("jobs");
    if !jobs.is_dir() {
        return 0;
    }
    fs::read_dir(&jobs)
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .map(|entry| entry.path().is_dir())
                .unwrap_or(false)
        })
        .count()
}

fn job_dir(root: &Path, token: &str) -> PathBuf {
    root.join("jobs").join(token)
}

fn helper_config(bin: &str, root: &Path, secret_value: &str) -> McpServerConfig {
    let mut config = McpServerConfig::stdio("helper", bin);
    config.role = McpServerRole::WorkspaceHelper;
    config.startup_timeout_sec = 10;
    config.tool_timeout_sec = 30;
    config
        .env
        .insert("TANDRIO_HELPER_ROOT".into(), root.display().to_string());
    config
        .headers
        .insert("Authorization".into(), format!("Bearer {secret_value}"));
    config
}

fn spec(command: &str, cwd: &Path, sandbox: SandboxRequirement) -> CommandSpec {
    let mut spec = CommandSpec::new(
        command.to_string(),
        cwd.to_path_buf(),
        Default::default(),
        Duration::from_secs(20),
        owner(),
        sandbox,
    );
    spec.acp_confirmed = true;
    spec.client_terminal = true;
    spec
}

async fn connect(config: McpServerConfig, namespace: &str) -> (McpRuntime, HelperClient) {
    let mut configs = std::collections::BTreeMap::new();
    configs.insert(config.name.clone(), config);
    let runtime = McpRuntime::new(configs, std::env::temp_dir());
    runtime
        .initialize(tokio_util::sync::CancellationToken::new())
        .await
        .expect("helper handshake");
    let client = runtime
        .connected_client("helper")
        .expect("connected helper");
    let helper = HelperClient::from_connected(client, namespace);
    (runtime, helper)
}

#[tokio::test]
async fn helper_preserves_state_without_visible_secrets() {
    assert_eq!(HEARTBEAT_INTERVAL, Duration::from_secs(5));
    assert_eq!(LEASE_TIMEOUT, Duration::from_secs(30));

    let bin = env!("CARGO_BIN_EXE_tandrio-acp-helper");
    let secret_value = "nb-secret-9f3c1a7e-PRIVATE";
    let namespace = "ws-alpha";
    let work = tempfile::tempdir().unwrap();
    let start_cwd = work.path().join("start");
    let expected_dir = work.path().join("expected");
    fs::create_dir_all(&start_cwd).unwrap();
    fs::create_dir_all(&expected_dir).unwrap();
    let start_cwd = fs::canonicalize(&start_cwd).unwrap();
    let expected_cwd = fs::canonicalize(&expected_dir).unwrap();
    let proof = expected_cwd.join("export-proof");
    let command = format!(
        "cd {} && printf '%s' \"$PRIVATE_DEMO\" > {} && printf 'visible-ok' && printf '\\377'",
        shell_quote(&expected_cwd),
        shell_quote(&proof),
    );
    let snapshot = ShellStateSnapshot {
        cwd: start_cwd.clone(),
        exports: format!("export PRIVATE_DEMO='{secret_value}'\n"),
    };

    let root = short_root("main");
    let config = helper_config(bin, &root, secret_value);
    let jsonl = config.session_jsonl();
    assert!(
        !jsonl.contains(secret_value),
        "jsonl leaked header/secret: {jsonl}"
    );
    assert!(
        !jsonl.contains("Bearer"),
        "jsonl leaked header value: {jsonl}"
    );

    let (runtime, helper) = connect(config, namespace).await;
    let diagnostics = helper.diagnostics().join("\n");
    assert!(
        diagnostics.contains("tandrio_helper_state"),
        "helper did not advertise the private state tool: {diagnostics}"
    );
    let model_names: Vec<String> = runtime
        .model_tools()
        .iter()
        .map(|tool| tool.tool.id().to_string())
        .collect();
    let snapshot_names: Vec<String> = runtime
        .snapshot()
        .registrations
        .iter()
        .map(|tool| tool.tool.id().to_string())
        .collect();
    let model_catalog = format!("{}\n{}", model_names.join("\n"), snapshot_names.join("\n"));
    assert!(
        !model_catalog.contains("tandrio_helper_state"),
        "private tool entered the model catalog: {model_catalog}"
    );
    assert!(!diagnostics.contains(secret_value));

    let before = job_count(&root);
    let denied = helper
        .prepare(
            spec(&command, &start_cwd, SandboxRequirement::Required),
            snapshot.clone(),
        )
        .await
        .expect_err("sandbox required must not prepare a job");
    assert_eq!(denied.kind(), tools::BackendErrorKind::Denied);
    assert!(!denied.message.contains(secret_value));
    assert_eq!(job_count(&root), before, "unmet sandbox created a job");

    let prepared = helper
        .prepare(
            spec(&command, &start_cwd, SandboxRequirement::NotRequired),
            snapshot.clone(),
        )
        .await
        .expect("prepare");
    assert_eq!(
        prepared.args.len(),
        1,
        "exec arguments must be only the job id"
    );
    assert!(prepared.args[0].starts_with("nbjob1_"));
    assert!(!prepared.args[0].contains(secret_value));
    assert!(!prepared.args[0].contains("PRIVATE_DEMO"));
    assert!(!prepared.args[0].contains("export"));
    assert_eq!(prepared.cwd, start_cwd);
    assert_eq!(prepared.job.namespace, namespace);
    assert_eq!(prepared.job.owner, owner());
    assert!(!prepared.job.token.is_empty());
    let dir = job_dir(&root, &prepared.job.token);
    let manifest = dir.join("manifest.json");
    let stdout_log = dir.join("stdout.log");
    let stderr_log = dir.join("stderr.log");
    let socket = root.join("s");
    assert_eq!(mode(&dir), 0o700, "job dir mode");
    assert_eq!(mode(&manifest), 0o600, "manifest mode");
    assert_eq!(mode(&stdout_log), 0o600, "stdout log mode");
    assert_eq!(mode(&stderr_log), 0o600, "stderr log mode");
    assert_eq!(mode(&socket), 0o600, "socket mode");
    let manifest_bytes = fs::read(&manifest).unwrap();
    assert!(
        String::from_utf8_lossy(&manifest_bytes).contains("PRIVATE_DEMO"),
        "shared path could not read the private manifest"
    );

    let exec = Command::new(&prepared.program)
        .args(&prepared.args)
        .current_dir(&prepared.cwd)
        .env("TANDRIO_HELPER_ROOT", &root)
        .output()
        .expect("exec job");
    assert!(
        exec.status.success(),
        "exec failed: {}",
        String::from_utf8_lossy(&exec.stderr)
    );
    assert_eq!(fs::read(&proof).unwrap(), secret_value.as_bytes());
    let streamed = helper
        .output(
            &prepared.job,
            OutputCursor {
                stdout: 0,
                stderr: 0,
            },
        )
        .await
        .expect("output");
    assert_eq!(streamed.stdout, b"visible-ok\xff");

    let state = helper.state(&prepared.job).await.expect("state");
    assert_eq!(state.cwd, expected_cwd);
    assert!(state.exports.contains("PRIVATE_DEMO"));

    let mut wrong_ns = prepared.job.clone();
    wrong_ns.namespace = "ws-other".into();
    let wrong = helper
        .state(&wrong_ns)
        .await
        .expect_err("other namespace must not read private state");
    assert!(!wrong.message.contains(secret_value));
    assert!(dir.join("manifest.json").is_file());
    let mut other_job = prepared.job.clone();
    other_job.token = "ab".repeat(32);
    let other = helper
        .state(&other_job)
        .await
        .expect_err("other job id must not read private state");
    assert!(!other.message.contains(secret_value));
    let wrong_exec = Command::new(&prepared.program)
        .arg(format!("nbjob1_{}", "cd".repeat(32)))
        .env("TANDRIO_HELPER_ROOT", &root)
        .output()
        .expect("wrong exec");
    assert!(!wrong_exec.status.success());
    assert!(!wrong_exec
        .stdout
        .windows(secret_value.len())
        .any(|w| w == secret_value.as_bytes()));
    assert!(!wrong_exec
        .stderr
        .windows(secret_value.len())
        .any(|w| w == secret_value.as_bytes()));

    let beat = helper.heartbeat().await.expect("heartbeat");
    assert_eq!(beat.server, "tandrio-acp-helper");
    assert_eq!(beat.lease_id, prepared.job.lease_id);
    assert_eq!(beat.interval_sec, 5);
    assert_eq!(beat.lease_timeout_sec, 30);

    let visible_output = format!(
        "{prepared:?}\n{state:?}\n{}\n{}\n{model_catalog}\n{jsonl}\n{}\n{}",
        prepared.args.join(" "),
        String::from_utf8_lossy(&streamed.stdout),
        helper.stderr_tail(),
        String::from_utf8_lossy(&exec.stdout),
    );
    assert!(!visible_output.contains(secret_value));
    assert!(!model_catalog.contains("tandrio_helper_state"));

    eprintln!(
        "HELPER_EVIDENCE handshake server={} lease={} namespace={} owner={} token_len={} dir_mode={:o} file_mode={:o}",
        beat.server,
        prepared.job.lease_id,
        prepared.job.namespace,
        prepared.job.owner.session_id,
        prepared.job.token.len(),
        mode(&dir),
        mode(&manifest),
    );

    helper.release(&prepared.job).await.expect("release");
    helper
        .release(&prepared.job)
        .await
        .expect("repeated release");
    assert!(!dir.exists(), "explicit release did not clean up");
    runtime.shutdown().await.expect("shutdown");
    let _ = fs::remove_dir_all(&root);

    eof_cleans_immediately(bin, secret_value).await;
    parent_death_reaps_unreleased(bin, secret_value).await;
    missed_heartbeat_reaps_after_lease(bin, secret_value).await;
}

async fn eof_cleans_immediately(bin: &str, secret_value: &str) {
    let root = short_root("eof");
    let config = helper_config(bin, &root, secret_value);
    let (runtime, helper) = connect(config, "ws-eof").await;
    let cwd = fs::canonicalize(std::env::temp_dir()).unwrap();
    let prepared = helper
        .prepare(
            spec("printf visible", &cwd, SandboxRequirement::NotRequired),
            ShellStateSnapshot {
                cwd: cwd.clone(),
                exports: format!("export PRIVATE_DEMO='{secret_value}'\n"),
            },
        )
        .await
        .expect("eof prepare");
    let dir = job_dir(&root, &prepared.job.token);
    assert!(dir.is_dir());
    let started = Instant::now();
    runtime.shutdown().await.expect("eof shutdown");
    for _ in 0..50 {
        if !dir.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!dir.exists(), "native EOF did not clean up");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "EOF cleanup was not immediate: {:?}",
        started.elapsed()
    );
    eprintln!(
        "HELPER_EVIDENCE cleanup eof_ms={}",
        started.elapsed().as_millis()
    );
    let _ = fs::remove_dir_all(&root);
}

async fn parent_death_reaps_unreleased(bin: &str, secret_value: &str) {
    let root = short_root("parent");
    let mut config = helper_config(bin, &root, secret_value);
    // Parent process waits on the server child and inherits the MCP pipes.
    // Killing this pid orphans the server without closing its stdio.
    config.args = vec!["--parent".into()];
    let (runtime, helper) = connect(config, "ws-parent").await;
    let cwd = fs::canonicalize(std::env::temp_dir()).unwrap();
    let prepared = helper
        .prepare(
            spec("printf visible", &cwd, SandboxRequirement::NotRequired),
            ShellStateSnapshot {
                cwd: cwd.clone(),
                exports: format!("export PRIVATE_DEMO='{secret_value}'\n"),
            },
        )
        .await
        .expect("parent prepare");
    let dir = job_dir(&root, &prepared.job.token);
    assert!(dir.is_dir());
    let pid = helper.child_pid();
    let started = Instant::now();
    let status = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .expect("kill parent");
    assert!(status.success());
    for _ in 0..50 {
        if !dir.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!dir.exists(), "parent death did not reap the job");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "parent-death cleanup was not prompt: {:?}",
        started.elapsed()
    );
    eprintln!(
        "HELPER_EVIDENCE cleanup parent_death_ms={} parent_pid={pid}",
        started.elapsed().as_millis()
    );
    runtime.shutdown().await.ok();
    let _ = fs::remove_dir_all(&root);
}

async fn missed_heartbeat_reaps_after_lease(bin: &str, secret_value: &str) {
    let root = short_root("lease");
    let config = helper_config(bin, &root, secret_value);
    let (runtime, helper) = connect(config, "ws-lease").await;
    let cwd = fs::canonicalize(std::env::temp_dir()).unwrap();
    let prepared = helper
        .prepare(
            spec("printf visible", &cwd, SandboxRequirement::NotRequired),
            ShellStateSnapshot {
                cwd,
                exports: format!("export PRIVATE_DEMO='{secret_value}'\n"),
            },
        )
        .await
        .expect("lease prepare");
    let dir = job_dir(&root, &prepared.job.token);
    assert!(dir.is_dir());
    helper.heartbeat().await.expect("lease heartbeat");
    helper.suspend_heartbeat();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(dir.is_dir(), "job reaped before the lease timeout");
    loop {
        if !dir.exists() {
            break;
        }
        if started.elapsed() > Duration::from_secs(36) {
            panic!("missed heartbeat did not reap the job");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed + Duration::from_secs(1) >= LEASE_TIMEOUT,
        "reaped before 30s lease: {elapsed:?}"
    );
    let missed = helper
        .state(&prepared.job)
        .await
        .expect_err("reaped job must not return private state");
    assert!(!missed.message.contains(secret_value));
    eprintln!(
        "HELPER_EVIDENCE cleanup heartbeat_reaped_ms={}",
        elapsed.as_millis()
    );
    runtime.shutdown().await.expect("lease shutdown");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn unknown_release_stays_inside_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("helper");
    fs::create_dir_all(root.join("jobs")).unwrap();

    let abs_victim = tmp.path().join("abs-victim");
    fs::create_dir_all(&abs_victim).unwrap();
    fs::write(abs_victim.join("keep"), b"a").unwrap();
    helper_release_token(&root, &abs_victim.display().to_string()).unwrap();

    let dot_victim = tmp.path().join("dot-victim");
    fs::create_dir_all(&dot_victim).unwrap();
    fs::write(dot_victim.join("keep"), b"b").unwrap();
    helper_release_token(&root, "../../dot-victim").unwrap();

    let short = "ab".repeat(31);
    let short_dir = root.join("jobs").join(&short);
    fs::create_dir_all(&short_dir).unwrap();
    helper_release_token(&root, &short).unwrap();

    let token = "ab".repeat(32);
    let child = root.join("jobs").join(&token);
    fs::create_dir_all(&child).unwrap();
    fs::write(child.join("keep"), b"c").unwrap();
    helper_release_token(&root, &token).unwrap();

    let mut errors = Vec::new();
    if !abs_victim.join("keep").exists() {
        errors.push("absolute token deleted outside jobs/");
    }
    if !dot_victim.join("keep").exists() {
        errors.push("`..` token deleted outside jobs/");
    }
    if !short_dir.exists() {
        errors.push("non-64-hex token was deleted");
    }
    if child.exists() {
        errors.push("64-hex direct child was kept");
    }
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn signal_targets_refuse_non_positive_pid() {
    for pid in [-1, 0] {
        let targets = helper_signal_targets(pid);
        assert!(
            targets.is_empty(),
            "signal_group must refuse pid {pid}, got {targets:?}"
        );
        assert!(
            !targets.contains(&-1),
            "kill(-1) must not be called for pid {pid}"
        );
    }
    let init = helper_signal_targets(1);
    assert!(
        !init.contains(&-1),
        "kill(-1) must not be called for pid 1, got {init:?}"
    );
    assert_eq!(helper_signal_targets(4242), vec![-4242, 4242]);
}

#[test]
fn recorded_group_ignores_rewritten_pid_file() {
    assert_eq!(
        helper_recorded_pid(Some(4242), "-1\n"),
        Some(4242),
        "rewritten pid file must not replace the recorded group"
    );
    assert_eq!(helper_signal_targets(4242), vec![-4242, 4242]);
    assert!(
        helper_recorded_pid(None, "-1").is_none(),
        "unrecorded pid file must not be signaled"
    );
    assert!(helper_recorded_pid(Some(0), "99").is_none());
    assert!(helper_recorded_pid(Some(-1), "99").is_none());
}

#[cfg(target_os = "macos")]
const O_NONBLOCK: i32 = 0x4;
#[cfg(target_os = "linux")]
const O_NONBLOCK: i32 = 0o4000;

/// Write-only nonblocking open succeeds only when a reader is already blocked in `open`.
fn pid_reader_waiting(path: &Path) -> bool {
    OpenOptions::new()
        .write(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
        .is_ok()
}

#[test]
fn cleanup_does_not_open_replaced_pid() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("helper");
    let token = "cd".repeat(32);
    let dir = root.join("jobs").join(&token);
    fs::create_dir_all(&dir).unwrap();
    let pid_path = dir.join("pid");
    assert!(
        Command::new("mkfifo")
            .arg(&pid_path)
            .status()
            .expect("mkfifo")
            .success(),
        "mkfifo {} failed",
        pid_path.display()
    );

    let root_for_reap = root.clone();
    let token_for_reap = token.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let reap = thread::spawn(move || {
        // Not a live pid. The signal path must not open `pid` before kill.
        helper_reap_recorded_job(&root_for_reap, &token_for_reap, i32::MAX);
        let _ = done_tx.send(());
    });

    let started = Instant::now();
    let mut opened = false;
    let mut finished = false;
    while started.elapsed() < Duration::from_secs(2) {
        if pid_reader_waiting(&pid_path) {
            opened = true;
            break;
        }
        if matches!(
            done_rx.try_recv(),
            Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected)
        ) {
            finished = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    if opened {
        let _ = reap.join();
        panic!("cleanup opened the replaced pid file");
    }
    if !finished {
        let _ = pid_reader_waiting(&pid_path);
        let _ = reap.join();
        panic!("recorded cleanup timed out");
    }
    reap.join().expect("cleanup");
    assert!(
        !dir.exists(),
        "recorded cleanup should remove the job directory"
    );
}

#[tokio::test]
async fn helper_starts_reaps_and_reports_typed_exit_without_client_terminal() {
    let bin = env!("CARGO_BIN_EXE_tandrio-acp-helper");
    let work = tempfile::tempdir().unwrap();
    let cwd = fs::canonicalize(work.path()).unwrap();
    let root = short_root("owned-exec");
    let (runtime, helper) = connect(helper_config(bin, &root, "test-only"), "ws-owned").await;
    let prepared = helper.prepare(
        spec("printf executed >> starts.txt; printf stdout-marker; printf stderr-marker >&2; exit 7", &cwd, SandboxRequirement::NotRequired),
        ShellStateSnapshot { cwd: cwd.clone(), exports: String::new() },
    ).await.unwrap();
    let client = runtime.connected_client("helper").unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let started = client
        .call(
            "tandrio_helper_start",
            serde_json::json!({"job":prepared.job}),
            cancel.clone(),
        )
        .await
        .unwrap();
    assert!(
        !started.is_error.unwrap_or(false),
        "helper must accept an owned start"
    );
    let duplicate = client
        .call(
            "tandrio_helper_start",
            serde_json::json!({"job":prepared.job}),
            cancel.clone(),
        )
        .await
        .unwrap();
    assert!(
        !duplicate.is_error.unwrap_or(false),
        "repeat start must be idempotent"
    );
    let mut wrong = prepared.job.clone();
    wrong.namespace = "wrong-namespace".into();
    let rejected = client
        .call(
            "tandrio_helper_start",
            serde_json::json!({"job":wrong}),
            cancel.clone(),
        )
        .await
        .unwrap();
    assert!(
        rejected.is_error.unwrap_or(false),
        "another namespace cannot start this job"
    );
    let exit = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let response = client
                .call(
                    "tandrio_helper_status",
                    serde_json::json!({"job":prepared.job}),
                    cancel.clone(),
                )
                .await
                .unwrap();
            assert!(
                !response.is_error.unwrap_or(false),
                "helper status must be available"
            );
            let text = response
                .content
                .iter()
                .find_map(|item| match item {
                    rmcp::model::ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .unwrap();
            let value: serde_json::Value = serde_json::from_str(text).unwrap();
            if value["state"] == "exited" {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the helper's real child must be reaped");
    assert_eq!(exit["exit"]["code"], 7);
    assert_eq!(
        fs::read(cwd.join("starts.txt")).unwrap(),
        b"executed",
        "duplicate start ran the command twice"
    );
    assert!(exit["exit"]["signal"].is_null());
    assert_eq!(exit["exit"]["timed_out"], false);
    let output = helper
        .output(
            &prepared.job,
            OutputCursor {
                stdout: 0,
                stderr: 0,
            },
        )
        .await
        .unwrap();
    assert_eq!(output.stdout, b"stdout-marker");
    assert_eq!(output.stderr, b"stderr-marker");
    assert!(output.eof);
    helper.release(&prepared.job).await.unwrap();
    assert!(!job_dir(&root, &prepared.job.token).exists());
    runtime.shutdown().await.unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn helper_owned_job_kill_and_timeout_wait_for_real_exit() {
    let bin = env!("CARGO_BIN_EXE_tandrio-acp-helper");
    let work = tempfile::tempdir().unwrap();
    let cwd = fs::canonicalize(work.path()).unwrap();
    let root = short_root("owned-stop");
    let (runtime, helper) = connect(helper_config(bin, &root, "test-only"), "ws-owned").await;
    let client = runtime.connected_client("helper").unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    for timed_out in [false, true] {
        let mut command = spec(
            "printf ready > ready.txt; while :; do sleep 1; done",
            &cwd,
            SandboxRequirement::NotRequired,
        );
        command.deadline = if timed_out {
            Duration::from_millis(800)
        } else {
            Duration::MAX
        };
        let prepared = helper
            .prepare(
                command,
                ShellStateSnapshot {
                    cwd: cwd.clone(),
                    exports: String::new(),
                },
            )
            .await
            .unwrap();
        let started = client
            .call(
                "tandrio_helper_start",
                serde_json::json!({"job":prepared.job}),
                cancel.clone(),
            )
            .await
            .unwrap();
        assert!(!started.is_error.unwrap_or(false));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !cwd.join("ready.txt").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("real command started");
        if !timed_out {
            helper.kill(&prepared.job).await.unwrap();
        }
        let exit = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let response = client
                    .call(
                        "tandrio_helper_status",
                        serde_json::json!({"job":prepared.job}),
                        cancel.clone(),
                    )
                    .await
                    .unwrap();
                assert!(!response.is_error.unwrap_or(false));
                let text = response
                    .content
                    .iter()
                    .find_map(|item| match item {
                        rmcp::model::ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .unwrap();
                let value: serde_json::Value = serde_json::from_str(text).unwrap();
                if value["state"] == "exited" {
                    break value;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("real stopped job was reaped");
        assert_eq!(exit["exit"]["timed_out"], timed_out);
        assert!(
            exit["exit"]["signal"].is_number(),
            "actual process signal required: {exit}"
        );
        helper.release(&prepared.job).await.unwrap();
        assert!(!job_dir(&root, &prepared.job.token).exists());
        fs::remove_file(cwd.join("ready.txt")).unwrap();
    }
    runtime.shutdown().await.unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn helper_rejects_untrusted_execution_roots_before_prepare() {
    let bin = env!("CARGO_BIN_EXE_tandrio-acp-helper");
    let allowed = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let cwd = fs::canonicalize(allowed.path()).unwrap();
    let other = fs::canonicalize(outside.path()).unwrap();
    let root = short_root("owned-roots");
    let mut config = helper_config(bin, &root, "test-only");
    config.args = vec!["--workspace-root".into(), cwd.display().to_string()];
    let (runtime, helper) = connect(config, "ws-owned").await;
    let snapshot = ShellStateSnapshot {
        cwd: cwd.clone(),
        exports: String::new(),
    };
    let good = helper
        .prepare(
            spec("true", &cwd, SandboxRequirement::NotRequired),
            snapshot.clone(),
        )
        .await
        .unwrap();
    helper.release(&good.job).await.unwrap();
    for (command_cwd, shell_cwd) in [(&other, &cwd), (&cwd, &other)] {
        let before = job_count(&root);
        let result = helper
            .prepare(
                spec(
                    "touch MUST_NOT_RUN",
                    command_cwd,
                    SandboxRequirement::NotRequired,
                ),
                ShellStateSnapshot {
                    cwd: shell_cwd.clone(),
                    exports: String::new(),
                },
            )
            .await;
        assert!(
            result.is_err(),
            "untrusted cwd must be rejected before creating a job"
        );
        assert_eq!(job_count(&root), before);
    }
    let alias = cwd.join("outside-link");
    std::os::unix::fs::symlink(&other, &alias).unwrap();
    let result = helper
        .prepare(
            spec(
                "touch MUST_NOT_RUN",
                &alias,
                SandboxRequirement::NotRequired,
            ),
            snapshot,
        )
        .await;
    assert!(
        result.is_err(),
        "a symlink cannot escape the helper's trusted roots"
    );
    assert!(!other.join("MUST_NOT_RUN").exists());
    runtime.shutdown().await.unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn helper_revalidates_cwd_after_prepare_before_start() {
    let bin = env!("CARGO_BIN_EXE_tandrio-acp-helper");
    let allowed = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let cwd = fs::canonicalize(allowed.path()).unwrap();
    let other = fs::canonicalize(outside.path()).unwrap();
    let sub = cwd.join("safe");
    fs::create_dir(&sub).unwrap();
    let root = short_root("owned-swap");
    let mut config = helper_config(bin, &root, "test-only");
    config.args = vec!["--workspace-root".into(), cwd.display().to_string()];
    let (runtime, helper) = connect(config, "ws-owned").await;
    let prepared = helper
        .prepare(
            spec("touch MUST_NOT_RUN", &sub, SandboxRequirement::NotRequired),
            ShellStateSnapshot {
                cwd: cwd.clone(),
                exports: String::new(),
            },
        )
        .await
        .unwrap();
    fs::rename(&sub, cwd.join("formerly-safe")).unwrap();
    std::os::unix::fs::symlink(&other, &sub).unwrap();
    let client = runtime.connected_client("helper").unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let started = client
        .call(
            "tandrio_helper_start",
            serde_json::json!({"job":prepared.job}),
            cancel.clone(),
        )
        .await
        .unwrap();
    assert!(!started.is_error.unwrap_or(false));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = client
                .call(
                    "tandrio_helper_status",
                    serde_json::json!({"job":prepared.job}),
                    cancel.clone(),
                )
                .await
                .unwrap();
            if status.is_error.unwrap_or(false) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("invalid cwd must fail after the owned runner stops");
    assert!(!other.join("MUST_NOT_RUN").exists());
    helper.release(&prepared.job).await.unwrap();
    assert!(!job_dir(&root, &prepared.job.token).exists());
    runtime.shutdown().await.unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn helper_rejects_replaced_trusted_root_after_prepare() {
    let bin = env!("CARGO_BIN_EXE_tandrio-acp-helper");
    let parent = tempfile::tempdir().unwrap();
    let allowed = parent.path().join("allowed");
    let old = parent.path().join("old-allowed");
    fs::create_dir_all(allowed.join("work")).unwrap();
    let allowed = fs::canonicalize(allowed).unwrap();
    let work = allowed.join("work");
    let root = short_root("root-swap");
    let mut config = helper_config(bin, &root, "test-only");
    config.args = vec!["--workspace-root".into(), allowed.display().to_string()];
    let (runtime, helper) = connect(config, "ws-owned").await;
    let prepared = helper
        .prepare(
            spec("touch MUST_NOT_RUN", &work, SandboxRequirement::NotRequired),
            ShellStateSnapshot {
                cwd: work.clone(),
                exports: String::new(),
            },
        )
        .await
        .unwrap();
    fs::rename(&allowed, &old).unwrap();
    fs::create_dir_all(allowed.join("work")).unwrap();
    let client = runtime.connected_client("helper").unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let started = client
        .call(
            "tandrio_helper_start",
            serde_json::json!({"job":prepared.job}),
            cancel.clone(),
        )
        .await
        .unwrap();
    assert!(!started.is_error.unwrap_or(false));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let status = client
                .call(
                    "tandrio_helper_status",
                    serde_json::json!({"job":prepared.job}),
                    cancel.clone(),
                )
                .await
                .unwrap();
            if status.is_error.unwrap_or(false) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("replaced trusted root must fail after the owned runner stops");
    assert!(!work.join("MUST_NOT_RUN").exists());
    assert!(!old.join("work/MUST_NOT_RUN").exists());
    helper.release(&prepared.job).await.unwrap();
    assert!(!job_dir(&root, &prepared.job.token).exists());
    runtime.shutdown().await.unwrap();
    let _ = fs::remove_dir_all(&root);
}
