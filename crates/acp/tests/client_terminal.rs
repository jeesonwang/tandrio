//! Client terminal ownership. Cancel keeps the create future, background
//! caches output before release, and terminal/output is not a guessed delta.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acp::{
    select_command_backend, AcpServerOptions, ClientTerminalBackend, ConnectionId, Gateway,
    ResourceOwner, ServerLimits, SessionStorageLayout, ShellSessionFactory, TerminalCaps,
    TerminalDisplay, TerminalLeaseRegistry, WorkspaceProfile,
};
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::implementations::bash::{BashArgs, BashTool};
use tools::implementations::kill_task::{KillTaskArgs, KillTaskTool};
use tools::implementations::task_output::{TaskOutputArgs, TaskOutputTool};
use tools::{
    BashRegistry, CommandBackend, CommandSpec, ExecutionOwner, OutputCursor, SandboxRequirement,
    ShellState, ShellStateSnapshot, TaskRegistry, Tool, ToolContext,
};

mod common;

use common::runtime::AcpTestRig;

const SECRET: &str = "super-secret-export";
const EXPECTED_BACKGROUND: &str = "hello-from-term";

struct Script {
    hold_create: AtomicBool,
    output_error: AtomicBool,
    wait_error: AtomicBool,
    kill_count: AtomicUsize,
    release_count: AtomicUsize,
    release_before_exit: AtomicUsize,
    answered: Mutex<HashSet<String>>,
    exited: Mutex<HashSet<String>>,
    commands: Mutex<Vec<String>>,
    args: Mutex<Vec<Vec<String>>>,
    frames: Mutex<Vec<String>>,
    output_text: Mutex<String>,
    next_id: AtomicUsize,
}

impl Script {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            hold_create: AtomicBool::new(false),
            output_error: AtomicBool::new(false),
            wait_error: AtomicBool::new(false),
            kill_count: AtomicUsize::new(0),
            release_count: AtomicUsize::new(0),
            release_before_exit: AtomicUsize::new(0),
            answered: Mutex::new(HashSet::new()),
            exited: Mutex::new(HashSet::new()),
            commands: Mutex::new(Vec::new()),
            args: Mutex::new(Vec::new()),
            frames: Mutex::new(Vec::new()),
            output_text: Mutex::new(EXPECTED_BACKGROUND.into()),
            next_id: AtomicUsize::new(1),
        })
    }

    fn reset_counts(&self) {
        self.kill_count.store(0, Ordering::SeqCst);
        self.release_count.store(0, Ordering::SeqCst);
        self.release_before_exit.store(0, Ordering::SeqCst);
    }
}

struct LateCreated {
    kill_count: usize,
    release_count: usize,
}

struct BackgroundWatch {
    release_count_before_exit: usize,
}

struct FinishedTask {
    cached_output: String,
}

fn owner_for(connection: ConnectionId, session: &str) -> ResourceOwner {
    ResourceOwner::new(connection, session)
}

fn execution(session: &str) -> ExecutionOwner {
    ExecutionOwner {
        session_id: session.into(),
        executor_id: None,
        turn_id: None,
    }
}

fn command_spec(dir: &Path, command: &str, session: &str) -> CommandSpec {
    let mut spec = CommandSpec::new(
        command.into(),
        dir.to_path_buf(),
        Default::default(),
        Duration::from_secs(5),
        execution(session),
        SandboxRequirement::NotRequired,
    );
    spec.acp_confirmed = true;
    spec.client_terminal = true;
    spec.capture_shell_state = true;
    spec.restored_shell = Some(ShellStateSnapshot {
        cwd: dir.to_path_buf(),
        exports: format!("export SECRET='{SECRET}'\n"),
    });
    spec
}

fn gateway() -> (Gateway, CancellationToken) {
    let home = tempfile::tempdir().expect("home");
    let storage = SessionStorageLayout {
        root: home.path().to_path_buf(),
    };
    let factory = Arc::new(ShellSessionFactory::new(storage.clone()));
    let shutdown = CancellationToken::new();
    let gateway = Gateway::new(
        factory,
        AcpServerOptions {
            limits: ServerLimits::default(),
            storage,
            workspace: WorkspaceProfile {
                namespace: "test".into(),
                writable_roots: Vec::new(),
            },
            shutdown: shutdown.clone(),
        },
    );
    std::mem::forget(home);
    (gateway, shutdown)
}

#[tokio::test]
async fn terminal_cancel_and_background_ownership() {
    assert_eq!(
        TerminalCaps::new(true).create_timeout(),
        Duration::from_secs(30)
    );
    let leases = TerminalLeaseRegistry::new();
    let connection = ConnectionId::fresh();
    let pending = leases.reserve(owner_for(connection, "pending-owner"));
    let transferred = match pending.transfer("term-once") {
        Ok(transferred) => transferred,
        Err(_) => panic!("pending transfers once"),
    };
    assert_eq!(transferred.terminal_id(), "term-once");
    let other = leases.reserve(owner_for(connection, "pending-owner"));
    assert!(
        other.transfer("term-once").is_err(),
        "a terminal id has one owner after transfer"
    );

    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let connection = gateway.connection_id();
    let script = Script::new();
    script.hold_create.store(true, Ordering::SeqCst);
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "foreground")
        .remote();
    let terminal = Arc::new(ClientTerminalBackend::new(caps, Arc::clone(&registry)));
    let cancel = CancellationToken::new();
    let late_dir = tempfile::tempdir().unwrap();
    let late_spec = command_spec(late_dir.path(), "printf late", "foreground");
    let spawn_terminal = Arc::clone(&terminal);
    let spawn_cancel = cancel.clone();
    let spawn_task: JoinHandle<tools::BackendResult<Arc<dyn tools::CommandHandle>>> =
        tokio::spawn(async move { spawn_terminal.spawn(late_spec, spawn_cancel).await });
    drive_until(&mut rig, &script, || terminal.creates() >= 1).await;
    assert_eq!(terminal.creates(), 1);
    cancel.cancel();
    script.hold_create.store(false, Ordering::SeqCst);
    drive_until(&mut rig, &script, || spawn_task.is_finished()).await;
    let late_result = spawn_task.await.expect("late spawn");
    assert!(
        late_result.is_err(),
        "cancel during create does not return a live handle"
    );
    drive_until(&mut rig, &script, || {
        script.kill_count.load(Ordering::SeqCst) >= 1
            && script.release_count.load(Ordering::SeqCst) >= 1
    })
    .await;
    let late_created = LateCreated {
        kill_count: script.kill_count.load(Ordering::SeqCst),
        release_count: script.release_count.load(Ordering::SeqCst),
    };
    assert_eq!(late_created.kill_count, 1);
    assert_eq!(late_created.release_count, 1);
    assert!(
        !trace_text(&rig).contains(SECRET),
        "exports must not ride the terminal wire"
    );

    script.reset_counts();
    script.exited.lock().expect("exited").clear();
    let dir = tempfile::tempdir().unwrap();
    let tasks = Arc::new(TaskRegistry::new());
    let backend: Arc<dyn CommandBackend> = Arc::clone(&terminal) as Arc<dyn CommandBackend>;
    let tool = BashTool {
        registry: Arc::new(BashRegistry::new()),
        state: Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks: Arc::clone(&tasks),
        backend,
    };
    let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
        .with_execution(execution("background"));
    let run_tool = tool;
    let run_task = tokio::spawn(async move {
        run_tool
            .run(
                &ctx,
                BashArgs {
                    command: "printf hello-from-term".into(),
                    timeout: None,
                    description: None,
                    background: Some(true),
                    block_until_ms: None,
                },
            )
            .await
    });
    drive_until(&mut rig, &script, || run_task.is_finished()).await;
    let started = run_task.await.expect("background");
    assert!(started.ok, "{}", started.prompt_text);
    tokio::time::sleep(Duration::from_millis(80)).await;
    answer(&mut rig, &script).await;
    let background = BackgroundWatch {
        release_count_before_exit: script.release_before_exit.load(Ordering::SeqCst),
    };
    assert_eq!(background.release_count_before_exit, 0);
    let task_id = task_id_from(&started.prompt_text);
    script
        .output_text
        .lock()
        .expect("output")
        .clone_from(&EXPECTED_BACKGROUND.to_string());
    for id in terminal.live_terminal_ids() {
        script.exited.lock().expect("exited").insert(id);
    }
    drive_until(&mut rig, &script, || {
        tasks
            .snapshot(&task_id)
            .is_some_and(|snap| !snap.status.is_running() && !snap.output.is_empty())
    })
    .await;
    let snap = tasks.snapshot(&task_id).expect("cached task");
    let finished = FinishedTask {
        cached_output: snap.output,
    };
    let expected_output = format!("{EXPECTED_BACKGROUND}\n");
    assert_eq!(finished.cached_output, expected_output);
    let read = TaskOutputTool {
        tasks: Arc::clone(&tasks),
    }
    .run(
        &ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()),
        TaskOutputArgs {
            task_ids: vec![task_id.clone()],
            timeout: Some(0),
        },
    )
    .await;
    assert!(read.ok, "{}", read.prompt_text);
    assert!(read.prompt_text.contains(EXPECTED_BACKGROUND));

    script.reset_counts();
    script.exited.lock().expect("exited").clear();
    let kill_tool = BashTool {
        registry: Arc::new(BashRegistry::new()),
        state: Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks: Arc::clone(&tasks),
        backend: Arc::clone(&terminal) as Arc<dyn CommandBackend>,
    };
    let kill_ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
        .with_execution(execution("subagent"));
    let kill_run = tokio::spawn(async move {
        kill_tool
            .run(
                &kill_ctx,
                BashArgs {
                    command: "sleep 30".into(),
                    timeout: None,
                    description: None,
                    background: Some(true),
                    block_until_ms: None,
                },
            )
            .await
    });
    drive_until(&mut rig, &script, || kill_run.is_finished()).await;
    let kill_started = kill_run.await.expect("kill background");
    assert!(kill_started.ok, "{}", kill_started.prompt_text);
    let kill_id = task_id_from(&kill_started.prompt_text);
    let kill_tasks = Arc::clone(&tasks);
    let kill_id_run = kill_id.clone();
    let kill_task = tokio::spawn(async move {
        KillTaskTool { tasks: kill_tasks }
            .run(
                &ToolContext::new(dir.path().to_path_buf(), CancellationToken::new()),
                KillTaskArgs {
                    task_id: kill_id_run,
                },
            )
            .await
    });
    drive_until(&mut rig, &script, || {
        kill_task.is_finished()
            && script.kill_count.load(Ordering::SeqCst) >= 1
            && tasks
                .snapshot(&kill_id)
                .is_some_and(|snap| !snap.status.is_running())
    })
    .await;
    let killed = kill_task.await.expect("kill");
    assert!(killed.ok, "{}", killed.prompt_text);
    let owners = terminal.registered_sessions();
    assert!(owners.iter().any(|id| id == "foreground"));
    assert!(owners.iter().any(|id| id == "background"));
    assert!(owners.iter().any(|id| id == "subagent"));
    let _ = registry.cleanup(owner_for(connection, "foreground")).await;
    let _ = registry.cleanup(owner_for(connection, "background")).await;
    let report = registry.cleanup(owner_for(connection, "subagent")).await;
    let _ = report;
    terminal.release_all().await;
    assert!(script.release_count.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn required_sandbox_does_not_create() {
    let (gateway, _shutdown) = gateway();
    let registry = gateway.lifecycle().registry();
    let caps = TerminalCaps::new(true)
        .with_peer(gateway.peer(), "sess")
        .remote();
    let terminal = ClientTerminalBackend::new(caps, registry);
    let dir = tempfile::tempdir().unwrap();
    let mut spec = command_spec(dir.path(), "touch denied", "sess");
    spec.sandbox = SandboxRequirement::Required;
    let error = match terminal.spawn(spec, CancellationToken::new()).await {
        Err(error) => error,
        Ok(_) => panic!("required sandbox must fail before create"),
    };
    assert_eq!(error.kind(), tools::BackendErrorKind::Denied);
    assert_eq!(terminal.creates(), 0);
}

#[tokio::test]
async fn terminal_output_is_authoritative_and_private_cursor_is_real() {
    let mut remote = TerminalDisplay::authoritative("client-term");
    assert!(remote.observe_terminal_output("echo echo").is_none());
    assert_eq!(remote.snapshot_bytes(), b"echo echo");
    assert!(
        remote.observe_terminal_output("echo echo").is_none(),
        "repeated terminal/output must not invent a delta"
    );
    assert_eq!(remote.snapshot_bytes(), b"echo echo");
    assert_eq!(
        remote.cursor(),
        OutputCursor {
            stdout: 0,
            stderr: 0
        }
    );

    let mut owned = TerminalDisplay::agent_owned("agent-owned:bash-1");
    let first = owned.append_private(b"ab").expect("chunk");
    let second = owned.append_private(b"c\xff").expect("chunk");
    assert_eq!(first, b"ab");
    assert_eq!(second, b"c\xff");
    assert_eq!(owned.snapshot_bytes(), b"abc\xff");
    assert_eq!(owned.cursor().stdout, 4);
    assert_eq!(owned.reference_id(), "agent-owned:bash-1");
    let replay = owned.v2_replay();
    assert_eq!(replay.reference_id, "agent-owned:bash-1");
    assert_eq!(replay.snapshot, b"abc\xff");
    assert_eq!(replay.chunks.concat(), b"abc\xff");
    assert_ne!(replay.reference_id, "client-term");

    let client = TerminalDisplay::client_reference("client-term-9");
    assert_eq!(client.v1_terminal_id(), Some("client-term-9"));
    assert_ne!(client.v1_terminal_id(), Some("call-1"));
}

#[tokio::test]
async fn shared_path_keeps_state_remote_does_not_claim_it() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let root = tempfile::tempdir().unwrap();
    let script = Script::new();
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "shared-sess")
        .shared(root.path().to_path_buf());
    let terminal = Arc::new(ClientTerminalBackend::new(caps, Arc::clone(&registry)));
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    let spec = command_spec(dir.path(), "cd nested && export DEMO=kept", "shared-sess");
    let spawn_terminal = Arc::clone(&terminal);
    let spawn_task =
        tokio::spawn(async move { spawn_terminal.spawn(spec, CancellationToken::new()).await });
    drive_until(&mut rig, &script, || spawn_task.is_finished()).await;
    let handle = spawn_task.await.expect("spawn").expect("shared spawn");
    let (command, args) = last_create_argv(&script);
    assert!(
        matches!(command.as_str(), "bash" | "/bin/bash"),
        "shared terminal command must be bash, got {command}"
    );
    assert_eq!(args.len(), 1, "shared terminal args: {args:?}");
    assert!(
        !command.contains(SECRET) && args.iter().all(|arg| !arg.contains(SECRET)),
        "shared terminal rpc leaked exports: {command} {args:?}"
    );
    let script_path = PathBuf::from(&args[0]);
    assert!(
        script_path.is_file(),
        "missing private script {script_path:?}"
    );
    let body = std::fs::read_to_string(&script_path).unwrap();
    assert!(
        body.contains(SECRET),
        "shared path must keep helper private state"
    );
    let mode = std::fs::metadata(&script_path).unwrap().permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(mode.mode() & 0o777, 0o600);
    }
    let status = Command::new("bash").arg(&script_path).status().unwrap();
    assert!(status.success(), "shared wrapper failed");
    for id in terminal.live_terminal_ids() {
        script.exited.lock().expect("exited").insert(id);
    }
    let wait_handle = Arc::clone(&handle);
    let wait_task = tokio::spawn(async move { wait_handle.wait().await });
    drive_until(&mut rig, &script, || wait_task.is_finished()).await;
    let exit = wait_task.await.expect("wait").expect("exit");
    let state_path = script_path.with_file_name("state");
    let dumped = std::fs::read(&state_path).unwrap_or_default();
    let shell = exit.shell.unwrap_or_else(|| {
        panic!(
            "shared path returns private shell state; dumped {} bytes from {}",
            dumped.len(),
            state_path.display()
        )
    });
    assert_eq!(shell.cwd, nested);
    assert!(shell.exports.contains(SECRET));
    assert!(shell.exports.contains("DEMO"));
    let output = handle.output(None).await.expect("output");
    assert!(!output.stdout_text().contains(SECRET));
    assert!(!output.stderr_text().contains(SECRET));
    let release_handle = Arc::clone(&handle);
    let release_task = tokio::spawn(async move {
        release_handle.release().await.expect("release");
        release_handle.release().await.expect("second release");
    });
    drive_until(&mut rig, &script, || release_task.is_finished()).await;
    release_task.await.expect("release");

    let remote_script = Script::new();
    let helper = tempfile::tempdir().unwrap();
    let lease = helper.path().join("helper-job");
    std::fs::create_dir(&lease).unwrap();
    std::fs::write(lease.join("state"), format!("export SECRET='{SECRET}'")).unwrap();
    let remote_caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "remote-sess")
        .remote()
        .with_helper_lease(lease.clone());
    let remote = Arc::new(ClientTerminalBackend::new(remote_caps, registry));
    assert!(!remote.claims_private_state());
    let remote_dir = tempfile::tempdir().unwrap();
    let remote_spec = command_spec(remote_dir.path(), "printf hi", "remote-sess");
    let remote_terminal = Arc::clone(&remote);
    let remote_task = tokio::spawn(async move {
        remote_terminal
            .spawn(remote_spec, CancellationToken::new())
            .await
    });
    drive_until(&mut rig, &remote_script, || remote_task.is_finished()).await;
    let remote_handle = remote_task.await.expect("remote spawn").expect("remote");
    let remote_command = remote_script
        .commands
        .lock()
        .expect("commands")
        .last()
        .cloned()
        .unwrap();
    assert!(!remote_command.contains(SECRET));
    assert!(!remote_command.contains(&lease.display().to_string()));
    for id in remote.live_terminal_ids() {
        remote_script.exited.lock().expect("exited").insert(id);
    }
    let remote_wait = tokio::spawn({
        let handle = Arc::clone(&remote_handle);
        async move { handle.wait().await }
    });
    drive_until(&mut rig, &remote_script, || remote_wait.is_finished()).await;
    let remote_exit = remote_wait.await.expect("wait").expect("exit");
    assert!(
        remote_exit.shell.is_none(),
        "terminal-only remote has no helper private state"
    );
    let output_task = tokio::spawn({
        let handle = Arc::clone(&remote_handle);
        async move { handle.output(None).await }
    });
    drive_until(&mut rig, &remote_script, || output_task.is_finished()).await;
    let remote_output = output_task.await.expect("output").expect("output");
    assert_eq!(remote_output.view, tools::OutputView::Snapshot);
    assert!(!remote_output.stdout_text().contains(SECRET));
    assert!(lease.exists(), "unrelated helper lease stays until cleanup");
}

#[tokio::test]
async fn no_terminal_capability_uses_native() {
    let (gateway, _shutdown) = gateway();
    let registry = gateway.lifecycle().registry();
    let disabled = select_command_backend(TerminalCaps::new(false), Arc::clone(&registry))
        .expect("native fallback");
    let v2 = select_command_backend(TerminalCaps::new(true).v2(), Arc::clone(&registry))
        .expect("v2 skips client terminal");
    let dir = tempfile::tempdir().unwrap();
    for backend in [disabled, v2] {
        let handle = backend
            .spawn(
                CommandSpec::new(
                    "printf hi".into(),
                    dir.path().to_path_buf(),
                    Default::default(),
                    Duration::from_secs(5),
                    execution("native"),
                    SandboxRequirement::NotRequired,
                ),
                CancellationToken::new(),
            )
            .await
            .expect("native spawn");
        let exit = handle.wait().await.expect("wait");
        assert_eq!(exit.code, Some(0));
        let output = handle.output(None).await.expect("output");
        assert_eq!(output.stdout, b"hi");
        handle.release().await.expect("release");
    }
}

#[tokio::test]
async fn create_timeout_duplicate_cleanup_and_rpc_errors() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let script = Script::new();
    script.hold_create.store(true, Ordering::SeqCst);
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_millis(80))
        .with_peer(gateway.peer(), "timeout-sess")
        .remote();
    let terminal = Arc::new(ClientTerminalBackend::new(caps, Arc::clone(&registry)));
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf slow", "timeout-sess");
    let spawn_terminal = Arc::clone(&terminal);
    let spawn_task =
        tokio::spawn(async move { spawn_terminal.spawn(spec, CancellationToken::new()).await });
    drive_until(&mut rig, &script, || spawn_task.is_finished()).await;
    let timed = spawn_task.await.expect("timeout spawn");
    assert!(timed.is_err(), "create timeout");
    script.hold_create.store(false, Ordering::SeqCst);
    drive_until(&mut rig, &script, || {
        script.kill_count.load(Ordering::SeqCst) >= 1
            && script.release_count.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(script.kill_count.load(Ordering::SeqCst), 1);
    assert_eq!(script.release_count.load(Ordering::SeqCst), 1);

    script.hold_create.store(false, Ordering::SeqCst);
    script.reset_counts();
    let ok_caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "err-sess")
        .remote();
    let ok = Arc::new(ClientTerminalBackend::new(ok_caps, registry));
    let err_dir = tempfile::tempdir().unwrap();
    let err_spec = command_spec(err_dir.path(), "printf err", "err-sess");
    let err_terminal = Arc::clone(&ok);
    let err_task =
        tokio::spawn(async move { err_terminal.spawn(err_spec, CancellationToken::new()).await });
    drive_until(&mut rig, &script, || err_task.is_finished()).await;
    let handle = err_task.await.expect("spawn").expect("handle");
    script.output_error.store(true, Ordering::SeqCst);
    let output_task = tokio::spawn({
        let handle = Arc::clone(&handle);
        async move {
            handle
                .output(Some(OutputCursor {
                    stdout: 0,
                    stderr: 0,
                }))
                .await
        }
    });
    drive_until(&mut rig, &script, || output_task.is_finished()).await;
    assert!(output_task.await.expect("output").is_err());
    script.output_error.store(false, Ordering::SeqCst);
    script.wait_error.store(true, Ordering::SeqCst);
    let wait_task = tokio::spawn({
        let handle = Arc::clone(&handle);
        async move { handle.wait().await }
    });
    drive_until(&mut rig, &script, || wait_task.is_finished()).await;
    assert!(wait_task.await.expect("wait").is_err());
    script.wait_error.store(false, Ordering::SeqCst);
    for id in ok.live_terminal_ids() {
        script.exited.lock().expect("exited").insert(id);
    }
    let release_handle = Arc::clone(&handle);
    let release_task = tokio::spawn(async move {
        release_handle.release().await.expect("release");
        release_handle.release().await.expect("duplicate release");
    });
    drive_until(&mut rig, &script, || release_task.is_finished()).await;
    release_task.await.expect("release");
    let releases = script.release_count.load(Ordering::SeqCst);
    let third = Arc::clone(&handle);
    let third_task = tokio::spawn(async move {
        third.release().await.expect("third release");
    });
    drive_until(&mut rig, &script, || third_task.is_finished()).await;
    third_task.await.expect("third");
    assert_eq!(script.release_count.load(Ordering::SeqCst), releases);
}

#[tokio::test]
async fn stdout_and_stderr_keep_head_and_tail() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let root = tempfile::tempdir().unwrap();
    let script = Script::new();
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "bytes-sess")
        .shared(root.path().to_path_buf());
    let terminal = Arc::new(ClientTerminalBackend::new(caps, registry));
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf bytes", "bytes-sess");
    let spawn_terminal = Arc::clone(&terminal);
    let spawn_task =
        tokio::spawn(async move { spawn_terminal.spawn(spec, CancellationToken::new()).await });
    drive_until(&mut rig, &script, || spawn_task.is_finished()).await;
    let handle = spawn_task.await.expect("spawn").expect("handle");
    let (_command, args) = last_create_argv(&script);
    let script_path = PathBuf::from(args.first().map(String::as_str).unwrap_or(""));
    let job = script_path.parent().expect("job dir");
    let stdout = head_mid_tail(b'H', b'M', b'T');
    let stderr = head_mid_tail(b'h', b'm', b't');
    std::fs::write(job.join("stdout.log"), &stdout).unwrap();
    std::fs::write(job.join("stderr.log"), &stderr).unwrap();
    let output = handle.output(None).await.expect("snapshot");
    assert!(output.truncated);
    assert!(output.stdout.iter().all(|byte| *byte == b'H'));
    assert!(output.stdout_tail.iter().all(|byte| *byte == b'T'));
    assert!(output.stderr.iter().all(|byte| *byte == b'h'));
    assert!(output.stderr_tail.iter().all(|byte| *byte == b't'));
    assert!(output.stdout_gap.is_some());
    assert!(output.stderr_gap.is_some());
    assert!(!output.stdout.is_empty());
    assert!(!output.stdout_tail.is_empty());
    let cursor = output.cursor;
    assert_eq!(cursor.stdout, stdout.len() as u64);
    assert_eq!(cursor.stderr, stderr.len() as u64);
    std::fs::write(
        job.join("stdout.log"),
        [stdout.clone(), b"Z".to_vec()].concat(),
    )
    .unwrap();
    let chunk = handle.output(Some(cursor)).await.expect("chunk");
    assert_eq!(chunk.view, tools::OutputView::Chunk);
    assert_eq!(chunk.stdout, b"Z");
    assert_eq!(chunk.cursor.stdout, cursor.stdout + 1);
    let release_handle = Arc::clone(&handle);
    let release_task = tokio::spawn(async move {
        release_handle.release().await.expect("release");
    });
    drive_until(&mut rig, &script, || release_task.is_finished()).await;
    release_task.await.expect("release");
}

#[tokio::test]
async fn unconfirmed_rpc_still_cleans_client_and_helper_lease() {
    let (gateway, shutdown) = gateway();
    let peer = gateway.peer();
    let registry = gateway.lifecycle().registry();
    let connection = gateway.connection_id();
    shutdown.cancel();
    drop(gateway);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let helper = tempfile::tempdir().unwrap();
    let lease = helper.path().join("lease");
    std::fs::create_dir(&lease).unwrap();
    std::fs::write(lease.join("state"), b"private").unwrap();
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_millis(200))
        .with_peer(peer, "dead-sess")
        .remote()
        .with_helper_lease(lease.clone());
    let terminal = ClientTerminalBackend::new(caps, Arc::clone(&registry));
    let dir = tempfile::tempdir().unwrap();
    let error = match terminal
        .spawn(
            command_spec(dir.path(), "printf gone", "dead-sess"),
            CancellationToken::new(),
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("rpc cannot be sent"),
    };
    assert_eq!(error.kind(), tools::BackendErrorKind::Io);
    let report = registry.cleanup(owner_for(connection, "dead-sess")).await;
    assert!(
        !report.unconfirmed.is_empty(),
        "closed peer records an unconfirmed terminal"
    );
    assert!(!lease.exists(), "helper lease still runs");
    assert!(terminal.client_cleanups() >= 1);
    let again = registry.cleanup(owner_for(connection, "dead-sess")).await;
    assert!(
        !again.unconfirmed.is_empty(),
        "dead peer remains unconfirmed on retry"
    );
    assert!(!lease.exists(), "retry must not resurrect the helper lease");
    assert_eq!(again.failed.len(), 0);
}

#[tokio::test]
async fn command_deadline_is_enforced() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let script = Script::new();
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "deadline-sess")
        .remote();
    let terminal = Arc::new(ClientTerminalBackend::new(caps, registry));
    let dir = tempfile::tempdir().unwrap();
    let mut spec = command_spec(dir.path(), "sleep 30", "deadline-sess");
    spec.deadline = Duration::from_millis(150);
    let spawn_terminal = Arc::clone(&terminal);
    let spawn_task =
        tokio::spawn(async move { spawn_terminal.spawn(spec, CancellationToken::new()).await });
    drive_until(&mut rig, &script, || spawn_task.is_finished()).await;
    let handle = spawn_task.await.expect("spawn").expect("handle");
    let started = std::time::Instant::now();
    let wait_task = tokio::spawn({
        let handle = Arc::clone(&handle);
        async move { handle.wait().await }
    });
    drive_until(&mut rig, &script, || wait_task.is_finished()).await;
    let exit = wait_task.await.expect("wait").expect("deadline exit");
    assert!(exit.timed_out);
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(script.kill_count.load(Ordering::SeqCst) >= 1);
    let release_handle = Arc::clone(&handle);
    let release_task = tokio::spawn(async move {
        release_handle.release().await.expect("release");
    });
    drive_until(&mut rig, &script, || release_task.is_finished()).await;
    release_task.await.expect("release");
}

#[tokio::test]
async fn create_argv_is_bash_plus_script_path() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let root = tempfile::tempdir().unwrap();
    let script = Script::new();
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "argv-sess")
        .shared(root.path().to_path_buf());
    let terminal = Arc::new(ClientTerminalBackend::new(caps, registry));
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf argv-check", "argv-sess");
    let spawn_terminal = Arc::clone(&terminal);
    let spawn_task =
        tokio::spawn(async move { spawn_terminal.spawn(spec, CancellationToken::new()).await });
    drive_until(&mut rig, &script, || spawn_task.is_finished()).await;
    let handle = spawn_task.await.expect("spawn").expect("shared spawn");
    let (command, args) = last_create_argv(&script);
    assert!(
        matches!(command.as_str(), "bash" | "/bin/bash"),
        "terminal/create command must be bash, got {command}"
    );
    assert_eq!(
        args.len(),
        1,
        "terminal/create args must be the script path, got {args:?}"
    );
    let script_path = PathBuf::from(&args[0]);
    assert!(
        script_path.is_file(),
        "client argv does not name the private script: {script_path:?}"
    );
    let body = std::fs::read_to_string(&script_path).unwrap();
    assert!(
        !body.starts_with("#!"),
        "the client must exec bash, not a shebang-less script"
    );
    assert!(body.contains("printf argv-check"));
    assert!(body.contains(SECRET));
    assert_ne!(command, script_path.display().to_string());
    let _ = handle;
}

#[tokio::test]
async fn cancel_during_create_returns_without_a_receipt() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let script = Script::new();
    script.hold_create.store(true, Ordering::SeqCst);
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(30))
        .with_peer(gateway.peer(), "cancel-hang")
        .remote();
    let terminal = Arc::new(ClientTerminalBackend::new(caps, registry));
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf never", "cancel-hang");
    let cancel = CancellationToken::new();
    let spawn_terminal = Arc::clone(&terminal);
    let spawn_cancel = cancel.clone();
    let spawn_task = tokio::spawn(async move { spawn_terminal.spawn(spec, spawn_cancel).await });
    drive_until(&mut rig, &script, || terminal.creates() >= 1).await;
    cancel.cancel();
    let finished = tokio::time::timeout(Duration::from_secs(2), spawn_task).await;
    let joined = finished.expect("cancel during create waited for a client that never answers");
    let result = joined.expect("spawn task");
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("cancel during create returned a live handle"),
    };
    assert_eq!(error.kind(), tools::BackendErrorKind::Cancelled);
}

#[tokio::test]
async fn published_create_without_receipt_is_unconfirmed() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let peer = gateway.peer();
    let registry = gateway.lifecycle().registry();
    let connection = gateway.connection_id();
    let script = Script::new();
    script.hold_create.store(true, Ordering::SeqCst);
    let helper = tempfile::tempdir().unwrap();
    let lease = helper.path().join("lease");
    std::fs::create_dir(&lease).unwrap();
    std::fs::write(lease.join("state"), b"private").unwrap();
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(peer, "published-sess")
        .remote()
        .with_helper_lease(lease.clone());
    let terminal = Arc::new(ClientTerminalBackend::new(caps, Arc::clone(&registry)));
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf published", "published-sess");
    let spawn_terminal = Arc::clone(&terminal);
    let spawn_task =
        tokio::spawn(async move { spawn_terminal.spawn(spec, CancellationToken::new()).await });
    drive_until(&mut rig, &script, || {
        script
            .frames
            .lock()
            .expect("frames")
            .iter()
            .any(|frame| frame.contains("terminal/create"))
    })
    .await;
    rig.close_client().await;
    let finished = tokio::time::timeout(Duration::from_secs(5), spawn_task).await;
    let joined = finished.expect("published create never settled after the client went away");
    let error = match joined.expect("spawn task") {
        Err(error) => error,
        Ok(_) => panic!("missing create receipt returned a handle"),
    };
    assert_eq!(error.kind(), tools::BackendErrorKind::Io);
    let report = registry
        .cleanup(owner_for(connection, "published-sess"))
        .await;
    assert!(
        !report.unconfirmed.is_empty(),
        "a published terminal/create with no receipt must be unconfirmed, not a confirmed kill/release: {error} {report:?}"
    );
    assert!(
        report.confirmed == 0,
        "kill/release must not be confirmed without a terminal id: {report:?}"
    );
    assert!(!lease.exists(), "helper lease cleanup still runs");
    assert!(terminal.client_cleanups() >= 1);
}

#[tokio::test]
async fn private_script_stays_outside_the_workspace() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let workspace = tempfile::tempdir().unwrap();
    let inside = workspace.path().join(".nanobuild").join("terminals");
    let script = Script::new();
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "private-sess")
        .shared(inside.clone());
    let terminal = Arc::new(ClientTerminalBackend::new(caps, registry));
    let spec = command_spec(workspace.path(), "printf private", "private-sess");
    let spawn_terminal = Arc::clone(&terminal);
    let spawn_task =
        tokio::spawn(async move { spawn_terminal.spawn(spec, CancellationToken::new()).await });
    drive_until(&mut rig, &script, || spawn_task.is_finished()).await;
    let handle = spawn_task.await.expect("spawn").expect("spawn");
    let (command, args) = last_create_argv(&script);
    assert!(
        matches!(command.as_str(), "bash" | "/bin/bash") && args.len() == 1,
        "terminal/create argv must be bash plus the script, got command={command} args={args:?}"
    );
    let script_path = PathBuf::from(&args[0]);
    assert!(
        !script_path.starts_with(workspace.path()),
        "private script is inside the workspace: {}",
        script_path.display()
    );
    assert!(
        !inside.exists() || dir_is_empty(&inside),
        "must not write {{cwd}}/.nanobuild/terminals"
    );
    let job_dir = script_path.parent().expect("job dir");
    assert_mode(job_dir, 0o700);
    assert_mode(&script_path, 0o600);
    let state_path = script_path.with_file_name("state");
    assert!(state_path.is_file(), "env state file was not created");
    assert_mode(&state_path, 0o600);
    assert!(
        !workspace_contains(workspace.path(), SECRET),
        "workspace read can see exports"
    );
    let ctx = tools::ToolContext::new(workspace.path().to_path_buf(), CancellationToken::new());
    let grep = tools::implementations::grep::GrepTool
        .run(
            &ctx,
            tools::implementations::grep::GrepArgs {
                pattern: SECRET.into(),
                path: Some(workspace.path().display().to_string()),
                ..tools::implementations::grep::GrepArgs::default()
            },
        )
        .await;
    assert!(
        !grep.prompt_text.contains(SECRET),
        "workspace grep returned exports: {}",
        grep.prompt_text
    );
    let read = tools::implementations::read_file::ReadFileTool
        .run(
            &ctx,
            tools::implementations::read_file::ReadFileArgs {
                target_file: ".nanobuild/terminals".into(),
                offset: None,
                limit: None,
            },
        )
        .await;
    assert!(
        !read.prompt_text.contains(SECRET),
        "workspace read returned exports: {}",
        read.prompt_text
    );
    for id in terminal.live_terminal_ids() {
        script.exited.lock().expect("exited").insert(id);
    }
    let release_handle = Arc::clone(&handle);
    let release_task = tokio::spawn(async move {
        release_handle.release().await.expect("release");
    });
    drive_until(&mut rig, &script, || release_task.is_finished()).await;
    release_task.await.expect("release");
    assert!(!script_path.exists(), "release left the private script");
    assert!(!state_path.exists(), "release left the env state file");
    assert!(!job_dir.exists(), "release left the private directory");
}

#[tokio::test]
async fn terminal_capability_without_shared_filesystem_is_remote() {
    let home = tempfile::tempdir().expect("home");
    let root = home.path().to_path_buf();
    let factory = acp::ShellSessionFactory::new(acp::SessionStorageLayout { root: root.clone() })
        .with_sampler_factory(|| {
            let (handle, _probe) =
                sampler::scripted_handle(vec![scripted_bash("printf hi"), scripted_done()]);
            handle
        });
    let mut rig = AcpTestRig::start_with_factory(
        acp::ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        Arc::new(factory),
        home,
    )
    .await;
    rig.set_client_capabilities(json!({"terminal": true}));
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = rig.open_session().await;
    rig.begin_call(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "run"}]}),
    )
    .await;
    let create = wait_for_terminal_create(&mut rig, &session).await;
    let command = create["params"]["command"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let args = create["params"]["args"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let terminals = rig.cwd().join(".nanobuild").join("terminals");
    assert!(
        !terminals.exists(),
        "terminal capability wrote a workspace terminal dir at {}",
        terminals.display()
    );
    assert!(
        !command.contains(".nanobuild/terminals"),
        "client received an agent-local workspace path: {command} args={args:?}"
    );
    assert!(
        args.iter().all(|arg| !arg.contains(".nanobuild/terminals")),
        "client args point at the agent workspace: {args:?}"
    );
    assert!(
        matches!(command.as_str(), "/bin/bash" | "bash"),
        "a terminal-only client must exec bash, got {command} args={args:?}"
    );
    assert_eq!(
        args,
        vec!["-c".to_string(), "printf hi".to_string()],
        "remote terminal/create must be bash -c the user command, got {command} args={args:?}"
    );
}

#[tokio::test]
async fn helper_channel_is_the_client_argv() {
    let home = tempfile::tempdir().expect("home");
    let root = home.path().to_path_buf();
    let factory = acp::ShellSessionFactory::new(acp::SessionStorageLayout { root: root.clone() })
        .with_sampler_factory(|| {
            let (handle, _probe) =
                sampler::scripted_handle(vec![scripted_bash("printf hi"), scripted_done()]);
            handle
        });
    let mut rig = AcpTestRig::start_with_factory(
        acp::ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        Arc::new(factory),
        home,
    )
    .await;
    rig.set_client_capabilities(json!({"terminal": true}));
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let token = "ab".repeat(32);
    rig.gateway().set_shell_helper(Arc::new(FakeHelper {
        token: token.clone(),
    }));
    let session = rig.open_session().await;
    rig.begin_call(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "run"}]}),
    )
    .await;
    let create = wait_for_terminal_create(&mut rig, &session).await;
    let command = create["params"]["command"].as_str().unwrap_or("");
    let args = create["params"]["args"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    assert_eq!(command, "nanobuild-acp-helper");
    assert_eq!(args, vec![format!("nbjob1_{token}")]);
    assert!(
        !rig.cwd().join(".nanobuild").join("terminals").exists(),
        "helper channel wrote an agent-local terminal directory"
    );
    assert!(
        !command.contains(SECRET) && args.iter().all(|arg| !arg.contains(SECRET)),
        "helper argv leaked exports"
    );
    assert!(
        args.iter().all(|arg| !arg.contains("script.sh")),
        "helper argv handed the client an agent script: {args:?}"
    );
}

struct FakeHelper {
    token: String,
}

#[async_trait::async_trait]
impl acp::TerminalHelper for FakeHelper {
    async fn prepare(
        &self,
        spec: tools::CommandSpec,
    ) -> tools::BackendResult<tools::PreparedShellJob> {
        Ok(tools::PreparedShellJob {
            program: "nanobuild-acp-helper".into(),
            args: vec![format!("nbjob1_{}", self.token)],
            cwd: spec.cwd.clone(),
            job: tools::HelperJobId {
                lease_id: "lease".into(),
                owner: spec.owner.clone(),
                namespace: "test".into(),
                token: self.token.clone(),
            },
        })
    }

    async fn output(
        &self,
        _job: &tools::HelperJobId,
        cursor: tools::OutputCursor,
    ) -> tools::BackendResult<tools::HelperOutput> {
        Ok(tools::HelperOutput {
            stdout: Vec::new(),
            stderr: Vec::new(),
            cursor,
            eof: true,
            snapshot: Some(tools::HelperSnapshot {
                stdout: tools::HelperStreamSnapshot {
                    head: Vec::new(),
                    tail: Vec::new(),
                    total: 0,
                },
                stderr: tools::HelperStreamSnapshot {
                    head: Vec::new(),
                    tail: Vec::new(),
                    total: 0,
                },
            }),
        })
    }

    async fn state(
        &self,
        _job: &tools::HelperJobId,
    ) -> tools::BackendResult<tools::ShellStateSnapshot> {
        Ok(tools::ShellStateSnapshot {
            cwd: PathBuf::from("/tmp"),
            exports: String::new(),
        })
    }

    async fn kill(&self, _job: &tools::HelperJobId) -> tools::BackendResult<()> {
        Ok(())
    }

    async fn release(&self, _job: &tools::HelperJobId) -> tools::BackendResult<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_terminal_ids_stay_on_one_agent_owned_id() {
    let home = tempfile::tempdir().expect("home");
    let root = home.path().to_path_buf();
    let factory = acp::ShellSessionFactory::new(acp::SessionStorageLayout { root })
        .with_sampler_factory(|| {
            let (handle, _probe) = sampler::scripted_handle(vec![
                scripted_bash_background("printf hello-owned"),
                scripted_done(),
            ]);
            handle
        });
    let mut rig = AcpTestRig::start_with_factory(
        acp::ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        Arc::new(factory),
        home,
    )
    .await;
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = rig.open_session().await;
    rig.begin_call(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "background"}]}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut answered = HashSet::new();
    loop {
        allow_permissions(&mut rig, &mut answered).await;
        let updates = session_updates(&rig);
        let call_id = updates.iter().find_map(|update| {
            (update["sessionUpdate"] == "tool_call_update" && update["name"] == "bash")
                .then(|| update["toolCallId"].as_str().map(str::to_string))
                .flatten()
        });
        let Some(call_id) = call_id else {
            assert!(
                tokio::time::Instant::now() < deadline,
                "bash tool call id was not published"
            );
            rig.collect().await;
            continue;
        };
        let expected = format!("agent-owned:{call_id}");
        let ids = terminal_ids(&updates);
        let finished = updates.iter().any(|update| {
            update["toolCallId"] == call_id
                && update["content"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["type"] == "terminal"))
        });
        let saw_bytes = ids.iter().any(|id| id == &expected);
        if finished && saw_bytes {
            assert!(
                ids.iter().all(|id| id == &expected),
                "chunk, snapshot, and finished tool reference switched ids: {ids:?}"
            );
            assert!(
                ids.iter()
                    .all(|id| !id.contains(":b-") && !id.starts_with("agent-owned:b-")),
                "finished reference used the task id: {ids:?}"
            );
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "v2 terminal ids were not stable: {ids:?} updates={}",
            serde_json::to_string(&updates).unwrap_or_default()
        );
        rig.collect().await;
    }
}

fn last_create_argv(script: &Script) -> (String, Vec<String>) {
    let commands = script.commands.lock().expect("commands");
    let args = script.args.lock().expect("args");
    let command = commands.last().cloned().unwrap_or_default();
    let args = args.last().cloned().unwrap_or_default();
    (command, args)
}

fn assert_mode(path: &Path, expected: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, expected, "mode of {} is {mode:o}", path.display());
    }
    let _ = (path, expected);
}

fn dir_is_empty(path: &Path) -> bool {
    std::fs::read_dir(path)
        .map(|entries| entries.flatten().next().is_none())
        .unwrap_or(true)
}

fn workspace_contains(root: &Path, needle: &str) -> bool {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if std::fs::read_to_string(&path)
                .ok()
                .is_some_and(|text| text.contains(needle))
            {
                return true;
            }
        }
    }
    false
}

fn scripted_bash(command: &str) -> sampler::ScriptedResponse {
    let mut response = protocol::ConversationResponse::assistant(
        "",
        vec![protocol::ToolCall {
            id: "bash-1".into(),
            name: "bash".into(),
            arguments: format!(r#"{{"command":"{command}"}}"#),
        }],
    );
    response.stop_reason = Some(protocol::StopReason::ToolCalls);
    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

fn scripted_bash_background(command: &str) -> sampler::ScriptedResponse {
    let mut response = protocol::ConversationResponse::assistant(
        "",
        vec![protocol::ToolCall {
            id: "bash-owned".into(),
            name: "bash".into(),
            arguments: format!(r#"{{"command":"{command}","background":true}}"#),
        }],
    );
    response.stop_reason = Some(protocol::StopReason::ToolCalls);
    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

fn scripted_done() -> sampler::ScriptedResponse {
    let mut response = protocol::ConversationResponse::assistant("done", vec![]);
    response.stop_reason = Some(protocol::StopReason::Stop);
    sampler::ScriptedResponse::Events(vec![sampler::SamplingEvent::Completed {
        request_id: String::new(),
        response,
    }])
}

fn session_updates(rig: &AcpTestRig) -> Vec<Value> {
    rig.trace()
        .frames
        .iter()
        .filter(|frame| frame["method"] == "session/update")
        .map(|frame| frame["params"]["update"].clone())
        .collect()
}

fn terminal_ids(updates: &[Value]) -> Vec<String> {
    let mut ids = Vec::new();
    for update in updates {
        if let Some(id) = update["terminalId"].as_str() {
            ids.push(id.to_string());
        }
        if let Some(items) = update["content"].as_array() {
            for item in items {
                if item["type"] == "terminal" {
                    if let Some(id) = item["terminalId"].as_str() {
                        ids.push(id.to_string());
                    }
                }
            }
        }
    }
    ids
}

async fn allow_permissions(rig: &mut AcpTestRig, answered: &mut HashSet<String>) {
    let frames = rig.trace().frames.clone();
    for frame in frames {
        if frame["method"] != "session/request_permission" {
            continue;
        }
        let Some(id) = frame["id"].as_str() else {
            continue;
        };
        if !answered.insert(id.to_string()) {
            continue;
        }
        rig.reply(
            id,
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}}),
        )
        .await;
    }
}

async fn wait_for_terminal_create(rig: &mut AcpTestRig, session: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut answered = HashSet::new();
    loop {
        allow_permissions(rig, &mut answered).await;
        if let Some(frame) = rig.trace().frames.iter().find(|frame| {
            frame["method"] == "terminal/create" && frame["params"]["sessionId"] == session
        }) {
            return frame.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "terminal/create was not sent: {}",
            trace_text(rig)
        );
        rig.collect().await;
    }
}

fn head_mid_tail(head: u8, mid: u8, tail: u8) -> Vec<u8> {
    let mut bytes = vec![head; 20_000];
    bytes.extend(std::iter::repeat(mid).take(40_000));
    bytes.extend(std::iter::repeat(tail).take(20_000));
    bytes
}

fn task_id_from(text: &str) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix("task_id: "))
        .unwrap_or_else(|| panic!("missing task id in {text}"))
        .trim()
        .to_string()
}

async fn drive_until(rig: &mut AcpTestRig, script: &Script, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        rig.collect().await;
        answer(rig, script).await;
        if done() {
            rig.collect().await;
            answer(rig, script).await;
            return;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("terminal rpc stalled: {}", trace_text(rig));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn answer(rig: &mut AcpTestRig, script: &Script) {
    let frames = rig.trace().frames.clone();
    for frame in &frames {
        reply_frame(rig, script, frame).await;
    }
}

async fn reply_frame(rig: &mut AcpTestRig, script: &Script, frame: &Value) {
    if let Some(entries) = frame.as_array() {
        for entry in entries {
            Box::pin(reply_frame(rig, script, entry)).await;
        }
        return;
    }
    let method = frame["method"].as_str().unwrap_or("");
    if !method.starts_with("terminal/") {
        return;
    }
    let Some(id) = frame.get("id").filter(|id| !id.is_null()) else {
        return;
    };
    let key = id.to_string();
    if !script.answered.lock().expect("answered").insert(key) {
        return;
    }
    script
        .frames
        .lock()
        .expect("frames")
        .push(frame.to_string());
    if method == "terminal/create" {
        let command = frame["params"]["command"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if script.hold_create.load(Ordering::SeqCst) {
            script
                .answered
                .lock()
                .expect("answered")
                .remove(&id.to_string());
            return;
        }
        let args = frame["params"]["args"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        script.args.lock().expect("args").push(args);
        script.commands.lock().expect("commands").push(command);
        let terminal_id = format!("term-{}", script.next_id.fetch_add(1, Ordering::SeqCst));
        rig.send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"terminalId": terminal_id}
        }))
        .await;
        return;
    }
    let terminal_id = frame["params"]["terminalId"]
        .as_str()
        .unwrap_or("")
        .to_string();
    if method == "terminal/kill" {
        script.kill_count.fetch_add(1, Ordering::SeqCst);
        script.exited.lock().expect("exited").insert(terminal_id);
        rig.send_value(json!({"jsonrpc": "2.0", "id": id, "result": {}}))
            .await;
        return;
    }
    if method == "terminal/release" {
        let exited = script.exited.lock().expect("exited").contains(&terminal_id);
        if !exited {
            script.release_before_exit.fetch_add(1, Ordering::SeqCst);
        }
        script.release_count.fetch_add(1, Ordering::SeqCst);
        rig.send_value(json!({"jsonrpc": "2.0", "id": id, "result": {}}))
            .await;
        return;
    }
    if method == "terminal/output" {
        if script.output_error.load(Ordering::SeqCst) {
            rig.send_value(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32603, "message": "output failed"}
            }))
            .await;
            return;
        }
        let output = script.output_text.lock().expect("output").clone();
        rig.send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"output": output, "truncated": false}
        }))
        .await;
        return;
    }
    if method == "terminal/wait_for_exit" {
        if script.wait_error.load(Ordering::SeqCst) {
            rig.send_value(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32603, "message": "wait failed"}
            }))
            .await;
            return;
        }
        if !script.exited.lock().expect("exited").contains(&terminal_id) {
            script
                .answered
                .lock()
                .expect("answered")
                .remove(&id.to_string());
            return;
        }
        rig.send_value(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"exitCode": 0}
        }))
        .await;
    }
}

fn trace_text(rig: &AcpTestRig) -> String {
    rig.trace()
        .frames
        .iter()
        .filter_map(|frame| serde_json::to_string(frame).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

// This adapter is only a test fixture for the actual helper wire; the full26
// production CLI/factory adapter remains a separate task.
struct RealSnapshotHelper(Arc<mcp::HelperClient>);
#[async_trait::async_trait]
impl acp::TerminalHelper for RealSnapshotHelper {
    async fn prepare(&self, spec: CommandSpec) -> tools::BackendResult<tools::PreparedShellJob> {
        let state = spec.restored_shell.clone().unwrap_or(ShellStateSnapshot {
            cwd: spec.cwd.clone(),
            exports: String::new(),
        });
        self.0.prepare(spec, state).await
    }
    async fn output(
        &self,
        job: &tools::HelperJobId,
        cursor: OutputCursor,
    ) -> tools::BackendResult<tools::HelperOutput> {
        self.0.output(job, cursor).await
    }
    async fn state(&self, job: &tools::HelperJobId) -> tools::BackendResult<ShellStateSnapshot> {
        self.0.state(job).await
    }
    async fn kill(&self, job: &tools::HelperJobId) -> tools::BackendResult<()> {
        self.0.kill(job).await
    }
    async fn release(&self, job: &tools::HelperJobId) -> tools::BackendResult<()> {
        self.0.release(job).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires cargo build -p nanobuild --bin nanobuild-acp-helper first"]
async fn real_helper_wait_then_single_snapshot_and_cursor_chunks() {
    let bin = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("nanobuild-acp-helper");
    assert!(
        bin.is_file(),
        "build the actual helper binary before this opt-in integration test"
    );
    let root = tempfile::Builder::new()
        .prefix("hacp")
        .tempdir_in("/tmp")
        .unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut cfg = mcp::McpServerConfig::stdio("helper", bin.display().to_string());
    cfg.role = mcp::McpServerRole::WorkspaceHelper;
    cfg.env.insert(
        "NANOBUILD_HELPER_ROOT".into(),
        root.path().display().to_string(),
    );
    let mut configs = std::collections::BTreeMap::new();
    configs.insert("helper".into(), cfg);
    let runtime = mcp::McpRuntime::new(configs, work.path().into());
    runtime.initialize(CancellationToken::new()).await.unwrap();
    let helper = Arc::new(mcp::HelperClient::from_connected(
        runtime.connected_client("helper").unwrap(),
        "test",
    ));
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let script = Script::new();
    let caps = TerminalCaps::new(true)
        .with_peer(gateway.peer(), "snapshot-real")
        .remote()
        .with_helper(Arc::new(RealSnapshotHelper(Arc::clone(&helper))));
    let terminal = Arc::new(ClientTerminalBackend::new(
        caps,
        gateway.lifecycle().registry(),
    ));
    let spec = command_spec(
        work.path(),
        "head -c 170123 /dev/zero; head -c 210321 /dev/zero >&2",
        "snapshot-real",
    );
    let backend = Arc::clone(&terminal);
    let spawn = tokio::spawn(async move { backend.spawn(spec, CancellationToken::new()).await });
    drive_until(&mut rig, &script, || spawn.is_finished()).await;
    let handle = spawn.await.unwrap().unwrap();
    let (program, args) = last_create_argv(&script);
    let child = tokio::process::Command::new(program)
        .args(args)
        .env("NANOBUILD_HELPER_ROOT", root.path())
        .output()
        .await
        .unwrap();
    assert!(child.status.success());
    script
        .exited
        .lock()
        .unwrap()
        .extend(terminal.live_terminal_ids());
    let waiting = Arc::clone(&handle);
    let wait = tokio::spawn(async move { waiting.wait().await });
    drive_until(&mut rig, &script, || wait.is_finished()).await;
    assert_eq!(wait.await.unwrap().unwrap().code, Some(0));
    let snapshot = handle.output(None).await.unwrap();
    assert_eq!(snapshot.stdout_total, 170123);
    assert_eq!(snapshot.stderr_total, 210321);
    assert!(snapshot.truncated);
    assert_eq!(snapshot.stdout, child.stdout[..8192]);
    assert_eq!(snapshot.stdout_tail, child.stdout[170123 - 8192..]);
    assert_eq!(snapshot.stderr, child.stderr[..8192]);
    assert_eq!(snapshot.stderr_tail, child.stderr[210321 - 8192..]);
    assert_eq!(
        snapshot.stdout_gap,
        Some(tools::ByteSpan {
            start: 8192,
            end: 170123 - 8192
        })
    );
    assert_eq!(
        snapshot.stderr_gap,
        Some(tools::ByteSpan {
            start: 8192,
            end: 210321 - 8192
        })
    );
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let mut cursor = OutputCursor {
        stdout: 0,
        stderr: 0,
    };
    for _ in 0..10 {
        let out = handle.output(Some(cursor)).await.unwrap();
        assert_eq!(out.cursor.stdout, cursor.stdout + out.stdout.len() as u64);
        assert_eq!(out.cursor.stderr, cursor.stderr + out.stderr.len() as u64);
        if out.stdout.is_empty() && out.stderr.is_empty() {
            break;
        }
        a.extend(out.stdout);
        b.extend(out.stderr);
        cursor = out.cursor;
    }
    assert_eq!(a, child.stdout);
    assert_eq!(b, child.stderr);
    let released = Arc::clone(&handle);
    let release = tokio::spawn(async move { released.release().await });
    drive_until(&mut rig, &script, || release.is_finished()).await;
    release.await.unwrap().unwrap();
    drop(handle);
    drop(terminal);
    drop(helper);
    runtime.shutdown().await.unwrap();
}
