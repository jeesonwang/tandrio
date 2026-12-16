//! Focused real stdio helper/client regressions; no lease sleeps or external service.
use mcp::{HelperClient, McpRuntime, McpServerConfig, McpServerRole};
use std::{collections::BTreeMap, fs, time::Duration};
use tools::{
    BackendErrorKind, CommandSpec, ExecutionOwner, OutputCursor, SandboxRequirement,
    ShellStateSnapshot,
};

// Publish readiness only after the long-lived child has joined the shell's
// process group. Otherwise release can race its fork and leave the pipes open.
const LIVE_GROUP: &str = r#"/bin/sleep 60 & child=$!; printf ready; wait "$child""#;

#[tokio::test]
async fn real_helper_typed_failures_and_post_exit_multi_chunk_output() {
    let root = tempfile::Builder::new()
        .prefix("hfx")
        .tempdir_in("/tmp")
        .unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut config = McpServerConfig::stdio("helper", env!("CARGO_BIN_EXE_tandrio-acp-helper"));
    config.role = McpServerRole::WorkspaceHelper;
    config.env.insert(
        "TANDRIO_HELPER_ROOT".into(),
        root.path().display().to_string(),
    );
    let mut configs = BTreeMap::new();
    configs.insert("helper".into(), config);
    let runtime = McpRuntime::new(configs, work.path().into());
    runtime
        .initialize(tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    let helper = HelperClient::from_connected(runtime.connected_client("helper").unwrap(), "ns");
    let owner = ExecutionOwner {
        session_id: "s".into(),
        executor_id: None,
        turn_id: None,
    };
    let mut spec = CommandSpec::new(
        "head -c 170123 /dev/zero; head -c 210321 /dev/zero >&2".into(),
        work.path().into(),
        BTreeMap::new(),
        Duration::from_secs(5),
        owner,
        SandboxRequirement::NotRequired,
    );
    spec.acp_confirmed = true;
    spec.client_terminal = true;
    let job = helper
        .prepare(
            spec,
            ShellStateSnapshot {
                cwd: work.path().into(),
                exports: "export PRIVATE_CANARY='only-private'\n".into(),
            },
        )
        .await
        .unwrap();
    let output = tokio::process::Command::new(&job.program)
        .args(&job.args)
        .env("TANDRIO_HELPER_ROOT", root.path())
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout.len(), 170123);
    assert_eq!(output.stderr.len(), 210321);
    // One post-exit RPC carries a complete bounded snapshot, independently of chunk cursor.
    let snapshot = helper
        .output(
            &job.job,
            OutputCursor {
                stdout: 0,
                stderr: 0,
            },
        )
        .await
        .unwrap();
    assert!(!snapshot.eof);
    let snapshot = snapshot.snapshot.unwrap();
    assert_eq!(snapshot.stdout.total, 170123);
    assert_eq!(snapshot.stderr.total, 210321);
    assert_eq!(snapshot.stdout.head, output.stdout[..8192]);
    assert_eq!(snapshot.stdout.tail, output.stdout[170123 - 8192..]);
    assert_eq!(snapshot.stderr.head, output.stderr[..8192]);
    assert_eq!(snapshot.stderr.tail, output.stderr[210321 - 8192..]);
    let mut cursor = OutputCursor {
        stdout: 0,
        stderr: 0,
    };
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let mut pages = 0;
    loop {
        let out = helper.output(&job.job, cursor).await.unwrap();
        pages += 1;
        assert!(out.stdout.len() <= 65536 && out.stderr.len() <= 65536);
        assert_eq!(out.cursor.stdout, cursor.stdout + out.stdout.len() as u64);
        assert_eq!(out.cursor.stderr, cursor.stderr + out.stderr.len() as u64);
        a.extend(out.stdout);
        b.extend(out.stderr);
        cursor = out.cursor;
        if out.eof {
            break;
        }
        assert!(pages < 10);
    }
    assert!(pages > 1);
    assert_eq!(a, output.stdout);
    assert_eq!(b, output.stderr);
    let mut wrong = job.job.clone();
    wrong.namespace = "other".into();
    assert_eq!(
        helper.state(&wrong).await.unwrap_err().kind(),
        BackendErrorKind::Denied
    );
    let dir = root.path().join("jobs").join(&job.job.token);
    fs::remove_file(dir.join("state.json")).unwrap();
    let error = helper.state(&job.job).await.unwrap_err();
    assert_eq!(error.kind(), BackendErrorKind::Io);
    assert!(!error.message.contains("only-private"));
    assert!(!error.message.contains(&job.job.token));
    helper.release(&job.job).await.unwrap();
    assert!(!dir.exists());
    assert_eq!(
        helper.output(&job.job, cursor).await.unwrap_err().kind(),
        BackendErrorKind::NotFound
    );
    helper.release(&job.job).await.unwrap();
    // The real wire preserves Unconfirmed and keeps the live job until actual
    // Child wait + authenticated settled, then release retries without re-exec.
    let mut spec = CommandSpec::new(
        LIVE_GROUP.into(),
        work.path().into(),
        BTreeMap::new(),
        Duration::from_secs(60),
        ExecutionOwner {
            session_id: "live".into(),
            executor_id: None,
            turn_id: None,
        },
        SandboxRequirement::NotRequired,
    );
    spec.acp_confirmed = true;
    spec.client_terminal = true;
    let live = helper
        .prepare(
            spec,
            ShellStateSnapshot {
                cwd: work.path().into(),
                exports: String::new(),
            },
        )
        .await
        .unwrap();
    let live_dir = root.path().join("jobs").join(&live.job.token);
    let running = tokio::spawn(
        tokio::process::Command::new(&live.program)
            .args(&live.args)
            .env("TANDRIO_HELPER_ROOT", root.path())
            .output(),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut poll = tokio::time::interval(Duration::from_millis(2));
        loop {
            poll.tick().await;
            if fs::metadata(live_dir.join("stdout.log"))
                .map(|m| m.len() >= 5)
                .unwrap_or(false)
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    let error = helper.release(&live.job).await.unwrap_err();
    assert_eq!(error.kind(), BackendErrorKind::Io);
    assert_eq!(error.message, "helper cleanup unconfirmed");
    assert!(live_dir.exists());
    let stopped = tokio::time::timeout(Duration::from_secs(15), running)
        .await
        .expect("released helper must reap the shell, drain output and confirm settlement")
        .unwrap()
        .unwrap();
    assert!(!stopped.status.success());
    helper.release(&live.job).await.unwrap();
    assert!(!live_dir.exists());
    helper.release(&live.job).await.unwrap();
    drop(helper);
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn eof_kills_running_group_then_waits_for_authenticated_settlement() {
    let root = tempfile::Builder::new()
        .prefix("heof")
        .tempdir_in("/tmp")
        .unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut cfg = McpServerConfig::stdio("helper", env!("CARGO_BIN_EXE_tandrio-acp-helper"));
    cfg.role = McpServerRole::WorkspaceHelper;
    cfg.env.insert(
        "TANDRIO_HELPER_ROOT".into(),
        root.path().display().to_string(),
    );
    let mut configs = BTreeMap::new();
    configs.insert("helper".into(), cfg);
    let runtime = McpRuntime::new(configs, work.path().into());
    runtime
        .initialize(tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    let helper = HelperClient::from_connected(runtime.connected_client("helper").unwrap(), "ns");
    let mut spec = CommandSpec::new(
        LIVE_GROUP.into(),
        work.path().into(),
        BTreeMap::new(),
        Duration::from_secs(60),
        ExecutionOwner {
            session_id: "s".into(),
            executor_id: None,
            turn_id: None,
        },
        SandboxRequirement::NotRequired,
    );
    spec.acp_confirmed = true;
    spec.client_terminal = true;
    let job = helper
        .prepare(
            spec,
            ShellStateSnapshot {
                cwd: work.path().into(),
                exports: String::new(),
            },
        )
        .await
        .unwrap();
    let dir = root.path().join("jobs").join(&job.job.token);
    let child = tokio::process::Command::new(&job.program)
        .args(&job.args)
        .env("TANDRIO_HELPER_ROOT", root.path())
        .output();
    let running = tokio::spawn(child);
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut poll = tokio::time::interval(Duration::from_millis(2));
        loop {
            poll.tick().await;
            if fs::metadata(dir.join("stdout.log"))
                .map(|m| m.len() >= 5)
                .unwrap_or(false)
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    drop(helper);
    runtime.shutdown().await.unwrap();
    let out = tokio::time::timeout(Duration::from_secs(15), running)
        .await
        .expect("helper must exit after EOF and confirmed settlement")
        .unwrap()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        !dir.exists(),
        "EOF retired server before real exec settlement"
    );
}
