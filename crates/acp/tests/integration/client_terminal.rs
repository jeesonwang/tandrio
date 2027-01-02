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

use crate::common;

use common::runtime::AcpTestRig;

const SECRET: &str = "super-secret-export";
const EXPECTED_BACKGROUND: &str = "hello-from-term";

struct Script {
    hold_create: AtomicBool,
    create_error: AtomicBool,
    create_error_message: Mutex<String>,
    hold_kill: AtomicBool,
    hold_release: AtomicBool,
    kill_without_exit: AtomicBool,
    hold_output: AtomicBool,
    hold_wait: AtomicBool,
    output_error: AtomicBool,
    wait_error: AtomicBool,
    wait_error_message: Mutex<String>,
    kill_count: AtomicUsize,
    kill_failures: AtomicUsize,
    release_count: AtomicUsize,
    release_before_exit: AtomicUsize,
    answered: Mutex<HashSet<String>>,
    exited: Mutex<HashSet<String>>,
    released: Mutex<HashSet<String>>,
    strict_after_release: AtomicBool,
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
            create_error: AtomicBool::new(false),
            create_error_message: Mutex::new("create failed".into()),
            hold_kill: AtomicBool::new(false),
            hold_release: AtomicBool::new(false),
            kill_without_exit: AtomicBool::new(false),
            hold_output: AtomicBool::new(false),
            hold_wait: AtomicBool::new(false),
            output_error: AtomicBool::new(false),
            wait_error: AtomicBool::new(false),
            wait_error_message: Mutex::new("wait failed".into()),
            kill_count: AtomicUsize::new(0),
            kill_failures: AtomicUsize::new(0),
            release_count: AtomicUsize::new(0),
            release_before_exit: AtomicUsize::new(0),
            answered: Mutex::new(HashSet::new()),
            exited: Mutex::new(HashSet::new()),
            released: Mutex::new(HashSet::new()),
            strict_after_release: AtomicBool::new(false),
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

fn gateway() -> (Gateway, CancellationToken, tempfile::TempDir) {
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
    (gateway, shutdown, home)
}

#[tokio::test]
async fn retained_peer_does_not_pin_the_resource_registry() {
    let (gateway, _shutdown, _home) = gateway();
    let peer = gateway.peer();
    let registry = Arc::downgrade(&gateway.lifecycle().registry());
    drop(gateway);
    assert!(registry.upgrade().is_none());
    let owner = owner_for(peer.connection_id(), "closed");
    assert!(peer
        .request(
            acp::ClientMethod::CreateTerminal,
            json!({}),
            owner,
            CancellationToken::new()
        )
        .await
        .is_err());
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
    let tool = BashTool::new(
        Arc::new(BashRegistry::new()),
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        Arc::clone(&tasks),
    )
    .with_backend(backend);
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
                    block_until_ms: Some(0),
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
    // The client terminal backend is shared, but the child has its own registry.
    let tasks = Arc::new(TaskRegistry::new());
    tasks.set_owner_session_id("subagent");
    let kill_tool = BashTool::new(
        Arc::new(BashRegistry::new()),
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        Arc::clone(&tasks),
    )
    .with_backend(Arc::clone(&terminal) as Arc<dyn CommandBackend>);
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
                    block_until_ms: Some(0),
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
    let mut stop_ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
        .with_execution(execution("subagent"));
    stop_ctx.sampling_request_id = Some("close-service".into());
    tasks.bind_stop_request("close-service", &stop_ctx.stall_view);
    tasks.bind_stop_call("close-service", &kill_id);
    let kill_task = tokio::spawn(async move {
        KillTaskTool { tasks: kill_tasks }
            .run(
                &stop_ctx,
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
async fn bg_contract_client_terminal_probes_before_alert_and_stop() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let script = Script::new();
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "progress")
        .remote();
    let terminal = Arc::new(ClientTerminalBackend::new(
        caps,
        gateway.lifecycle().registry(),
    ));
    let dir = tempfile::tempdir().unwrap();
    let tasks = Arc::new(TaskRegistry::new());
    tasks.set_owner_session_id("progress");
    let tool = BashTool::new(
        Arc::new(BashRegistry::new()),
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        tasks.clone(),
    )
    .with_backend(terminal.clone());
    let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
        .with_execution(execution("progress"));
    let launch = tokio::spawn(async move {
        tool.run(
            &ctx,
            BashArgs {
                command: "test".into(),
                timeout: None,
                description: None,
                block_until_ms: Some(0),
            },
        )
        .await
    });
    drive_until_fast(&mut rig, &script, || launch.is_finished()).await;
    let id = task_id_from(&launch.await.unwrap().prompt_text);
    let ids = std::slice::from_ref(&id);
    let cancel = CancellationToken::new();
    tokio::time::pause();
    // Equal-sized updates still count as progress. A snapshot is never appended
    // as a second copy of the eventual terminal output.
    for n in 1..=5 {
        let text = format!("step {n}");
        *script.output_text.lock().unwrap() = text.clone();
        tokio::time::advance(Duration::from_secs(31)).await;
        drive_until_fast(&mut rig, &script, || {
            tasks.snapshot(&id).unwrap().output.contains(&text)
        })
        .await;
        let poll = tasks.wait_all_with_reason(ids, 0, &cancel).await;
        let progress = poll.items[0].progress.unwrap();
        assert_eq!(progress.stall_count, 0);
        assert_eq!(progress.progress_version, n);
    }
    script.output_error.store(true, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(121)).await;
    drive_until_fast(&mut rig, &script, || {
        tasks.snapshot(&id).unwrap().output.is_empty()
    })
    .await;
    let unknown = tasks.wait_all_with_reason(ids, 100, &cancel).await;
    assert_eq!(unknown.items[0].reason, tools::WaitReason::ProgressUnknown);
    script.output_error.store(false, Ordering::SeqCst);
    *script.output_text.lock().unwrap() = "stable".into();
    tokio::time::advance(Duration::from_secs(31)).await;
    drive_until_fast(&mut rig, &script, || {
        tasks.snapshot(&id).unwrap().output.contains("stable")
    })
    .await;
    let waiter = {
        let tasks = tasks.clone();
        let id = id.clone();
        tokio::spawn(async move {
            tasks
                .wait_all_with_reason(&[id], 300_000, &CancellationToken::new())
                .await
        })
    };
    tokio::time::advance(Duration::from_secs(121)).await;
    drive_until_fast(&mut rig, &script, || waiter.is_finished()).await;
    let stalled = waiter.await.unwrap();
    assert_eq!(stalled.items[0].reason, tools::WaitReason::SuspectedStall);
    let evidence = tasks.stall(&id).unwrap().0;
    assert!(tasks.confirm_stall(&evidence));
    *script.output_text.lock().unwrap() = "working again".into();
    let kill = {
        let tool = KillTaskTool {
            tasks: tasks.clone(),
        };
        let mut ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
            .with_execution(execution("progress"));
        ctx.sampling_request_id = Some("A".into());
        ctx.stall_view = Arc::new([(id.clone(), evidence)].into());
        tasks.bind_stop_request("A", &ctx.stall_view);
        let args = serde_json::from_value(serde_json::json!({"task_id":id})).unwrap();
        tokio::spawn(async move { tool.run(&ctx, args).await })
    };
    drive_until_fast(&mut rig, &script, || kill.is_finished()).await;
    let rejected = kill.await.unwrap();
    assert!(
        !rejected.ok
            && rejected
                .prompt_text
                .contains("任务在告警后已恢复进展，未发送停止信号")
    );
    assert_eq!(script.kill_count.load(Ordering::SeqCst), 0);
    assert!(tasks
        .snapshot(&id)
        .unwrap()
        .output
        .contains("working again"));
    tokio::time::resume();
    for terminal_id in terminal.live_terminal_ids() {
        script.exited.lock().unwrap().insert(terminal_id);
    }
    drive_until_fast(&mut rig, &script, || {
        !tasks.snapshot(&id).unwrap().status.is_running()
    })
    .await;
    assert_eq!(tasks.snapshot(&id).unwrap().output, "working again\n");
    assert_eq!(
        tasks.record_snapshot(&id).unwrap().termination,
        Some(tools::TerminationReason::Exited(0))
    );
    terminal.release_all().await;
}

#[tokio::test]
async fn required_sandbox_does_not_create() {
    let (gateway, _shutdown, _home) = gateway();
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
async fn stalled_terminal_output_times_out_without_losing_owner_and_allows_a_fresh_read() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let owner = owner_for(gateway.connection_id(), "output-timeout-sess");
    let script = Script::new();
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_millis(250))
        .with_peer(gateway.peer(), "output-timeout-sess")
        .remote();
    let terminal = Arc::new(ClientTerminalBackend::new(caps, registry.clone()));
    let dir = tempfile::tempdir().unwrap();
    let mut spec = command_spec(dir.path(), "printf output", "output-timeout-sess");
    spec.capture_shell_state = false;
    let spawned = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_until_fast(&mut rig, &script, || spawned.is_finished()).await;
    let handle = spawned.await.unwrap().unwrap();
    let terminal_id = handle.terminal_label().expect("created terminal id");
    assert_eq!(registry.live_count(), 1);

    script.hold_output.store(true, Ordering::SeqCst);
    let mut first = tokio::spawn({
        let handle = handle.clone();
        async move { handle.output(None).await }
    });
    drive_until_fast(&mut rig, &script, || {
        script
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| frame.contains("terminal/output"))
    })
    .await;
    let old_id = rig
        .trace()
        .frames
        .iter()
        .find(|frame| frame["method"] == "terminal/output")
        .and_then(|frame| frame.get("id"))
        .expect("actual output request id")
        .to_string();
    assert!(!script.answered.lock().unwrap().contains(&old_id));
    let error = tokio::time::timeout(Duration::from_secs(2), &mut first)
        .await
        .expect("stalled output must honor the short RPC timeout")
        .unwrap()
        .expect_err("stalled output cannot succeed");
    assert_eq!(error.kind(), tools::BackendErrorKind::Io);
    assert_eq!(error.to_string(), "terminal rpc timed out");
    assert_eq!(
        registry.live_count(),
        1,
        "timeout must retain terminal ownership"
    );
    assert_eq!(
        handle.terminal_label().as_deref(),
        Some(terminal_id.as_str())
    );
    assert_eq!(script.kill_count.load(Ordering::SeqCst), 0);
    assert_eq!(script.release_count.load(Ordering::SeqCst), 0);

    *script.output_text.lock().unwrap() = "late-output".into();
    script.hold_output.store(false, Ordering::SeqCst);
    answer(&mut rig, &script).await;
    assert!(script.answered.lock().unwrap().contains(&old_id));
    *script.output_text.lock().unwrap() = "fresh-output".into();
    let second = tokio::spawn({
        let handle = handle.clone();
        async move { handle.output(None).await }
    });
    drive_until_fast(&mut rig, &script, || second.is_finished()).await;
    assert_eq!(second.await.unwrap().unwrap().stdout, b"fresh-output");
    assert_eq!(registry.live_count(), 1);

    script.exited.lock().unwrap().insert(terminal_id);
    let waiting = tokio::spawn({
        let handle = handle.clone();
        async move { handle.wait().await }
    });
    drive_until_fast(&mut rig, &script, || waiting.is_finished()).await;
    assert_eq!(waiting.await.unwrap().unwrap().code, Some(0));
    let release = tokio::spawn(async move { handle.release().await });
    drive_until_fast(&mut rig, &script, || release.is_finished()).await;
    release.await.unwrap().unwrap();
    assert_eq!(script.release_count.load(Ordering::SeqCst), 1);
    assert_eq!(script.release_before_exit.load(Ordering::SeqCst), 0);
    let cleanup_registry = registry.clone();
    let cleanup = tokio::spawn(async move { cleanup_registry.cleanup(owner).await });
    drive_until_fast(&mut rig, &script, || cleanup.is_finished()).await;
    assert!(cleanup.await.unwrap().unconfirmed.is_empty());
    assert_eq!(registry.live_count(), 0);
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
    let (gateway, _shutdown, _home) = gateway();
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
async fn aborted_create_waiter_still_releases_a_late_terminal() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let script = Script::new();
    script.hold_create.store(true, Ordering::SeqCst);
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true).with_peer(gateway.peer(), "aborted-create"),
        gateway.lifecycle().registry(),
    ));
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf late", "aborted-create");
    let create = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_until_fast(&mut rig, &script, || terminal.creates() == 1).await;
    create.abort();
    assert!(create.await.is_err_and(|error| error.is_cancelled()));
    script.hold_create.store(false, Ordering::SeqCst);
    tokio::time::timeout(
        Duration::from_secs(2),
        drive_without_frames(&mut rig, &script, || {
            script.release_count.load(Ordering::SeqCst) == 1
        }),
    )
    .await
    .expect("the late terminal was left running until backend shutdown");
    assert_eq!(script.kill_count.load(Ordering::SeqCst), 1);
    assert_eq!(terminal.live_terminal_ids(), ["term-1"]);
}

#[tokio::test]
async fn a_cancelled_create_cannot_kill_an_already_owned_terminal_id() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let script = Script::new();
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true).with_peer(gateway.peer(), "same-id"),
        gateway.lifecycle().registry(),
    ));
    let dir = tempfile::tempdir().unwrap();
    let start = |cancel| {
        let terminal = terminal.clone();
        let spec = command_spec(dir.path(), "printf same", "same-id");
        tokio::spawn(async move { terminal.spawn(spec, cancel).await })
    };
    let first = start(CancellationToken::new());
    drive_until_fast(&mut rig, &script, || first.is_finished()).await;
    let handle = first.await.unwrap().unwrap();
    let id = handle.terminal_label().unwrap();

    script.hold_create.store(true, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let second = start(cancel.clone());
    drive_until_fast(&mut rig, &script, || terminal.creates() == 2).await;
    cancel.cancel();
    assert!(second.await.unwrap().is_err());
    // The peer answers the cancelled request with the first terminal's ID.
    script.next_id.store(1, Ordering::SeqCst);
    script.hold_create.store(false, Ordering::SeqCst);
    drive_until_fast(&mut rig, &script, || {
        script.next_id.load(Ordering::SeqCst) == 2 && gateway.pending_reverse_requests() == 0
    })
    .await;
    assert_eq!(terminal.live_terminal_ids(), [id.clone()]);
    assert_eq!(script.kill_count.load(Ordering::SeqCst), 0);
    assert_eq!(script.release_count.load(Ordering::SeqCst), 0);
    script.exited.lock().unwrap().insert(id);
    let release = tokio::spawn(async move { handle.release().await });
    drive_until_fast(&mut rig, &script, || release.is_finished()).await;
    release.await.unwrap().unwrap();
    assert_eq!(script.release_count.load(Ordering::SeqCst), 1);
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
    drive_until_fast(&mut rig, &script, || spawn_task.is_finished()).await;
    let timed = spawn_task.await.expect("timeout spawn");
    assert!(timed.is_err(), "create timeout");
    script.hold_create.store(false, Ordering::SeqCst);
    drive_until_fast(&mut rig, &script, || {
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
async fn terminal_rpc_wait_error_is_redacted_from_bash_result() {
    const CANARY: &str = "TERMINAL_RPC_SECRET_CANARY_8145";
    // v2 uses agent-owned terminals; this client reverse RPC belongs to v1.
    let flavor = acp::ProtocolFlavor::V1;
    let mut rig = AcpTestRig::start(flavor).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let script = Script::new();
    script.wait_error.store(true, Ordering::SeqCst);
    *script.wait_error_message.lock().unwrap() = format!("untrusted terminal error: {CANARY}");
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "redact-sess")
        .remote();
    let backend = Arc::new(ClientTerminalBackend::new(caps, registry));
    let dir = tempfile::tempdir().unwrap();
    let tool = BashTool::new(
        Arc::new(BashRegistry::new()),
        Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf()))),
        Arc::new(TaskRegistry::new()),
    )
    .with_backend(backend as Arc<dyn CommandBackend>);
    let context = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
        .with_execution(execution("redact-sess"));
    let task = tokio::spawn(async move {
        tool.run(
            &context,
            BashArgs {
                command: "true".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await
    });
    drive_until_fast(&mut rig, &script, || task.is_finished()).await;
    let result = task.await.unwrap();
    assert!(!result.ok, "{flavor:?}");
    assert!(
        result.prompt_text.contains("wait") && result.prompt_text.contains("backend I/O error"),
        "{flavor:?}: {}",
        result.prompt_text
    );
    assert!(
        !result.prompt_text.contains(CANARY),
        "{flavor:?}: terminal error secret reached model tool result"
    );
    assert!(!result.summary.contains(CANARY));
    assert!(
        script
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| frame.contains("terminal/wait_for_exit")),
        "the real terminal wait RPC must execute"
    );
}

#[tokio::test]
async fn terminal_rpc_create_error_redacts_raw_backend_diagnostic() {
    const CANARY: &str = "TERMINAL_CREATE_SECRET_CANARY_9821";
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let script = Script::new();
    script.create_error.store(true, Ordering::SeqCst);
    *script.create_error_message.lock().unwrap() = format!("client private data: {CANARY}");
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "create-origin-sess")
        .remote();
    let terminal = Arc::new(ClientTerminalBackend::new(caps, registry));
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "true", "create-origin-sess");
    let spawn = tokio::spawn(async move { terminal.spawn(spec, CancellationToken::new()).await });
    drive_until_fast(&mut rig, &script, || spawn.is_finished()).await;
    let error = match spawn.await.unwrap() {
        Err(error) => error,
        Ok(_) => panic!("terminal create must fail"),
    };
    assert_eq!(error.kind(), tools::BackendErrorKind::Io);
    assert!(
        !format!("{error:?} {error}").contains(CANARY),
        "raw backend diagnostic leaked terminal create data"
    );
}

#[tokio::test]
async fn terminal_rpc_wait_error_redacts_raw_backend_diagnostic() {
    const CANARY: &str = "TERMINAL_ORIGIN_SECRET_CANARY_7418";
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let script = Script::new();
    script.wait_error.store(true, Ordering::SeqCst);
    *script.wait_error_message.lock().unwrap() = format!("client private data: {CANARY}");
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(5))
        .with_peer(gateway.peer(), "origin-sess")
        .remote();
    let terminal = Arc::new(ClientTerminalBackend::new(caps, registry));
    let dir = tempfile::tempdir().unwrap();
    let spawn_terminal = terminal.clone();
    let spec = command_spec(dir.path(), "true", "origin-sess");
    let spawn =
        tokio::spawn(async move { spawn_terminal.spawn(spec, CancellationToken::new()).await });
    drive_until_fast(&mut rig, &script, || spawn.is_finished()).await;
    let handle = spawn.await.unwrap().unwrap();
    let wait_handle = handle.clone();
    let wait = tokio::spawn(async move { wait_handle.wait().await });
    drive_until_fast(&mut rig, &script, || wait.is_finished()).await;
    let error = wait.await.unwrap().expect_err("terminal wait must fail");
    script.wait_error.store(false, Ordering::SeqCst);
    for id in terminal.live_terminal_ids() {
        script.exited.lock().unwrap().insert(id);
    }
    let release = tokio::spawn(async move { handle.release().await });
    drive_until_fast(&mut rig, &script, || release.is_finished()).await;
    release.await.unwrap().unwrap();
    assert_eq!(error.kind(), tools::BackendErrorKind::Io);
    assert!(
        !format!("{error:?} {error}").contains(CANARY),
        "raw backend diagnostic leaked terminal error data"
    );
}

#[tokio::test]
async fn stdout_and_stderr_keep_head_and_tail() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    rig.initialize().await;
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let root = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o750)).unwrap();
    }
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
    assert!(
        root.path().is_dir(),
        "the caller still owns the shared root"
    );
    assert_mode(root.path(), 0o750);
    assert!(!job.exists(), "the terminal still owns a job directory");
}

#[tokio::test]
async fn closed_peer_before_enqueue_cleans_client_and_helper_lease() {
    check_closed_peer_cleanup(false).await;
}

#[tokio::test]
async fn closed_peer_before_enqueue_releases_the_shared_job() {
    check_closed_peer_cleanup(true).await;
}

async fn check_closed_peer_cleanup(shared: bool) {
    let (gateway, shutdown, _home) = gateway();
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
        .with_helper_lease(lease.clone());
    let caps = if shared {
        caps.shared(helper.path().to_owned())
    } else {
        caps.remote()
    };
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
    assert_eq!(terminal.creates(), 0, "the closed queue accepted no create");
    let report = registry.cleanup(owner_for(connection, "dead-sess")).await;
    assert!(
        report.unconfirmed.is_empty(),
        "the closed queue left no client terminal to settle: {report:?}"
    );
    assert!(report.failed.is_empty());
    assert!(!lease.exists(), "helper lease still runs");
    assert!(terminal.client_cleanups() >= 1);
    let again = registry.cleanup(owner_for(connection, "dead-sess")).await;
    assert!(again.unconfirmed.is_empty());
    assert!(!lease.exists(), "retry must not resurrect the helper lease");
    assert_eq!(again.failed.len(), 0);
    assert!(helper.path().read_dir().unwrap().next().is_none());
}

#[tokio::test]
async fn terminal_wait_is_not_limited_by_the_short_control_rpc_timeout() {
    for deadline in [Duration::from_secs(3), Duration::MAX] {
        let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
        rig.set_client_capabilities(json!({"terminal": true}));
        assert!(rig.initialize().await.get("result").is_some());
        let gateway = rig.gateway();
        let script = Script::new();
        let caps = TerminalCaps::new(true)
            .with_timeout(Duration::from_millis(250))
            .with_peer(gateway.peer(), "long-wait-sess")
            .remote();
        let terminal = Arc::new(ClientTerminalBackend::new(
            caps,
            gateway.lifecycle().registry(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut spec = command_spec(dir.path(), "sleep 1", "long-wait-sess");
        spec.deadline = deadline;
        spec.capture_shell_state = false;
        let spawned = tokio::spawn({
            let terminal = terminal.clone();
            async move { terminal.spawn(spec, CancellationToken::new()).await }
        });
        drive_until_fast(&mut rig, &script, || spawned.is_finished()).await;
        let handle = spawned.await.unwrap().unwrap();
        let wait = tokio::spawn({
            let handle = handle.clone();
            async move { handle.wait().await }
        });
        drive_until_fast(&mut rig, &script, || {
            script
                .frames
                .lock()
                .unwrap()
                .iter()
                .any(|frame| frame.contains("terminal/wait_for_exit"))
        })
        .await;
        let until = tokio::time::Instant::now() + Duration::from_millis(500);
        while tokio::time::Instant::now() < until && !wait.is_finished() {
            let _ = tokio::time::timeout(Duration::from_millis(5), rig.collect()).await;
            answer(&mut rig, &script).await;
        }
        assert!(
            !wait.is_finished(),
            "the running command must outlive a short control RPC timeout"
        );
        assert_eq!(script.kill_count.load(Ordering::SeqCst), 0);
        for id in terminal.live_terminal_ids() {
            script.exited.lock().unwrap().insert(id);
        }
        drive_until_fast(&mut rig, &script, || wait.is_finished()).await;
        assert_eq!(wait.await.unwrap().unwrap().code, Some(0));
        let release = tokio::spawn(async move { handle.release().await });
        drive_until_fast(&mut rig, &script, || release.is_finished()).await;
        release.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn terminal_timeout_does_not_confirm_exit_from_a_kill_acknowledgement() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let script = Script::new();
    script.kill_without_exit.store(true, Ordering::SeqCst);
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_millis(250))
        .with_peer(gateway.peer(), "kill-ack-sess")
        .remote();
    let terminal = Arc::new(ClientTerminalBackend::new(
        caps,
        gateway.lifecycle().registry(),
    ));
    let dir = tempfile::tempdir().unwrap();
    let mut spec = command_spec(dir.path(), "sleep 30", "kill-ack-sess");
    spec.deadline = Duration::from_millis(120);
    spec.capture_shell_state = false;
    let spawned = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_until_fast(&mut rig, &script, || spawned.is_finished()).await;
    let handle = spawned.await.unwrap().unwrap();
    let first = tokio::spawn({
        let handle = handle.clone();
        async move { handle.wait().await }
    });
    drive_until_fast(&mut rig, &script, || first.is_finished()).await;
    assert!(
        first.await.unwrap().is_err(),
        "a kill acknowledgement alone does not confirm process exit"
    );
    assert_eq!(script.kill_count.load(Ordering::SeqCst), 1);
    assert_eq!(script.release_count.load(Ordering::SeqCst), 0);

    for id in terminal.live_terminal_ids() {
        script.exited.lock().unwrap().insert(id);
    }
    handle.request_kill();
    let second = tokio::spawn({
        let handle = handle.clone();
        async move { handle.wait().await }
    });
    drive_until_fast(&mut rig, &script, || second.is_finished()).await;
    let exit = second.await.unwrap().unwrap();
    assert!(
        exit.timed_out,
        "a later cleanup request must preserve the original deadline cause"
    );
    assert!(!exit.cancelled);
    assert_eq!(exit.code, Some(0));
    assert_eq!(
        script.kill_count.load(Ordering::SeqCst),
        1,
        "retry must reuse the confirmed kill receipt"
    );
    let release = tokio::spawn(async move { handle.release().await });
    drive_until_fast(&mut rig, &script, || release.is_finished()).await;
    release.await.unwrap().unwrap();
}

async fn release_request_survives_waiter_stop(abort: bool) {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let script = Script::new();
    let caps = TerminalCaps::new(true)
        .with_timeout(if abort {
            Duration::from_secs(3)
        } else {
            Duration::from_millis(250)
        })
        .with_peer(gateway.peer(), "release-owner-sess")
        .remote();
    let terminal = Arc::new(ClientTerminalBackend::new(
        caps,
        gateway.lifecycle().registry(),
    ));
    let dir = tempfile::tempdir().unwrap();
    let mut spec = command_spec(dir.path(), "true", "release-owner-sess");
    spec.capture_shell_state = false;
    let spawned = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_until_fast(&mut rig, &script, || spawned.is_finished()).await;
    let handle = spawned.await.unwrap().unwrap();
    for id in terminal.live_terminal_ids() {
        script.exited.lock().unwrap().insert(id);
    }
    let waiting = tokio::spawn({
        let handle = handle.clone();
        async move { handle.wait().await }
    });
    drive_until_fast(&mut rig, &script, || waiting.is_finished()).await;
    assert_eq!(waiting.await.unwrap().unwrap().code, Some(0));

    script.hold_release.store(true, Ordering::SeqCst);
    let first = tokio::spawn({
        let handle = handle.clone();
        async move { handle.release().await }
    });
    drive_until_fast(&mut rig, &script, || {
        script
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| frame.contains("terminal/release"))
    })
    .await;
    if abort {
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
    } else {
        drive_until_fast(&mut rig, &script, || first.is_finished()).await;
        assert!(
            first.await.unwrap().is_err(),
            "a stalled release must report an unconfirmed timeout"
        );
    }
    let second = tokio::spawn({
        let handle = handle.clone();
        async move { handle.release().await }
    });
    let until = tokio::time::Instant::now() + Duration::from_millis(100);
    while tokio::time::Instant::now() < until && !second.is_finished() {
        let _ = tokio::time::timeout(Duration::from_millis(5), rig.collect()).await;
        answer(&mut rig, &script).await;
    }
    assert!(
        !second.is_finished(),
        "a sent release cannot be confirmed before its actual reply"
    );
    script.hold_release.store(false, Ordering::SeqCst);
    drive_until_fast(&mut rig, &script, || second.is_finished()).await;
    second.await.unwrap().unwrap();
    let release_requests = rig
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["method"] == "terminal/release")
        .count();
    assert_eq!(
        release_requests, 1,
        "retry must share the original physical request"
    );
    assert_eq!(script.release_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn aborted_terminal_release_keeps_the_actual_request_owned_until_reply() {
    release_request_survives_waiter_stop(true).await;
}

#[tokio::test]
async fn timed_out_terminal_release_keeps_the_actual_request_owned_until_reply() {
    release_request_survives_waiter_stop(false).await;
}

#[tokio::test]
async fn timed_out_terminal_kill_keeps_the_actual_request_owned_until_reply() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let script = Script::new();
    script.hold_kill.store(true, Ordering::SeqCst);
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_millis(250))
        .with_peer(gateway.peer(), "kill-owner-sess")
        .remote();
    let terminal = Arc::new(ClientTerminalBackend::new(
        caps,
        gateway.lifecycle().registry(),
    ));
    let dir = tempfile::tempdir().unwrap();
    let mut spec = command_spec(dir.path(), "sleep 30", "kill-owner-sess");
    spec.capture_shell_state = false;
    let spawned = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_until_fast(&mut rig, &script, || spawned.is_finished()).await;
    let handle = spawned.await.unwrap().unwrap();
    let first = tokio::spawn({
        let handle = handle.clone();
        async move { handle.kill().await }
    });
    drive_until_fast(&mut rig, &script, || first.is_finished()).await;
    assert!(
        first.await.unwrap().is_err(),
        "a stalled kill must remain unconfirmed"
    );
    let second = tokio::spawn({
        let handle = handle.clone();
        async move { handle.kill().await }
    });
    let until = tokio::time::Instant::now() + Duration::from_millis(100);
    while tokio::time::Instant::now() < until && !second.is_finished() {
        let _ = tokio::time::timeout(Duration::from_millis(5), rig.collect()).await;
        answer(&mut rig, &script).await;
    }
    let kill_requests = rig
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["method"] == "terminal/kill")
        .count();
    assert_eq!(
        kill_requests, 1,
        "retry must share the original physical kill request"
    );
    assert!(!second.is_finished());
    script.hold_kill.store(false, Ordering::SeqCst);
    drive_until_fast(&mut rig, &script, || second.is_finished()).await;
    second.await.unwrap().unwrap();
    assert_eq!(script.kill_count.load(Ordering::SeqCst), 1);
    let release = tokio::spawn(async move { handle.release().await });
    drive_until_fast(&mut rig, &script, || release.is_finished()).await;
    release.await.unwrap().unwrap();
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
    let inside = workspace.path().join(".tandrio").join("terminals");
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
        "must not write {{cwd}}/.tandrio/terminals"
    );
    let job_dir = script_path.parent().expect("job dir");
    assert_eq!(
        job_dir.parent(),
        Some(std::env::temp_dir().as_path()),
        "fallback should not create a persistent process directory"
    );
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
                file_path: ".tandrio/terminals".into(),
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

async fn remote_terminal_session(command: &'static str) -> (AcpTestRig, String) {
    let home = tempfile::tempdir().expect("home");
    let root = home.path().to_path_buf();
    let factory = acp::ShellSessionFactory::new(acp::SessionStorageLayout { root })
        .with_sampler_factory(move || {
            let (handle, _probe) =
                sampler::scripted_handle(vec![scripted_bash(command), scripted_done()]);
            handle
        });
    let mut rig = AcpTestRig::start_with_namespace(
        acp::ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        Arc::new(factory),
        home,
        "remote",
    )
    .await;
    rig.set_client_capabilities(json!({"terminal": true}));
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = rig.open_session().await;
    (rig, session)
}

#[tokio::test]
async fn catastrophic_remote_terminal_refuses_before_permission_or_create() {
    let (mut rig, session) = remote_terminal_session("rm -rf ~/.ssh").await;
    let done = rig
        .call(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "run"}]}),
        )
        .await;
    assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
    let updates = session_updates(&rig);
    assert!(
        updates.iter().any(|update| {
            update["sessionUpdate"] == "tool_call_update"
                && update["status"] == "failed"
                && update
                    .to_string()
                    .contains("Refused: this command targets a protected path (~/.ssh)")
        }),
        "{updates:?}"
    );
    assert!(
        !rig.trace().frames.iter().any(|frame| matches!(
            frame["method"].as_str(),
            Some("session/request_permission" | "terminal/create")
        )),
        "{}",
        trace_text(&rig)
    );
}

#[tokio::test]
async fn catastrophic_remote_terminal_filtered_cleanup_uses_normal_permission() {
    const COMMAND: &str = "find ~/Documents -type f -name '*.tmp' -delete";
    let (mut rig, session) = remote_terminal_session(COMMAND).await;
    rig.begin_call(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": "run"}]}),
    )
    .await;
    // The synthetic client acknowledges approval and captures the RPC only.
    // No host shell is invoked.
    let create = wait_for_terminal_create(&mut rig, &session).await;
    assert_eq!(create["params"]["args"], json!(["-c", COMMAND]));
    let frames = &rig.trace().frames;
    let permission = frames
        .iter()
        .position(|f| f["method"] == "session/request_permission")
        .unwrap();
    let launch = frames
        .iter()
        .position(|f| f["method"] == "terminal/create")
        .unwrap();
    assert!(permission < launch);
}

#[tokio::test]
async fn terminal_capability_without_shared_filesystem_is_remote() {
    let (mut rig, session) = remote_terminal_session("printf hi").await;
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
    let terminals = rig.cwd().join(".tandrio").join("terminals");
    assert!(
        !terminals.exists(),
        "terminal capability wrote a workspace terminal dir at {}",
        terminals.display()
    );
    assert!(
        !command.contains(".tandrio/terminals"),
        "client received an agent-local workspace path: {command} args={args:?}"
    );
    assert!(
        args.iter().all(|arg| !arg.contains(".tandrio/terminals")),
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
    assert_eq!(command, "tandrio-acp-helper");
    assert_eq!(args, vec![format!("nbjob1_{token}")]);
    assert!(
        !rig.cwd().join(".tandrio").join("terminals").exists(),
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
            program: "tandrio-acp-helper".into(),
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
    let prompt = rig
        .begin_call(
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
        if finished && ids.contains(&expected) {
            // Terminal updates can arrive before the turn's final sidecar writes.
            // Keep the fixture home alive until the session has shut down.
            let done = rig.wait_id(&prompt).await;
            assert!(done.get("result").is_some(), "{done}");
            rig.close_session(&session).await;
            assert_eq!(rig.session_count(), 0);
            let ids = terminal_ids(&session_updates(&rig));
            assert!(!ids.is_empty());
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
            arguments: format!(r#"{{"command":"{command}","block_until_ms":0}}"#),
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
    bytes.extend(std::iter::repeat_n(mid, 40_000));
    bytes.extend(std::iter::repeat_n(tail, 20_000));
    bytes
}

fn task_id_from(text: &str) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix("task_id: "))
        .unwrap_or_else(|| panic!("missing task id in {text}"))
        .trim()
        .to_string()
}

// Peer::collect normally waits 200 ms for idle, which exceeds this test's
// 80 ms RPC deadline. Its incoming channel receive is cancellation-safe and
// already collected frames remain in the trace when the short poll expires.
async fn drive_until_fast(rig: &mut AcpTestRig, script: &Script, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let _ = tokio::time::timeout(Duration::from_millis(5), rig.collect()).await;
        answer(rig, script).await;
        if done() {
            return;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("terminal rpc stalled: {}", trace_text(rig));
        }
    }
}

async fn drive_without_frames(rig: &mut AcpTestRig, script: &Script, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let _ = tokio::time::timeout(Duration::from_millis(5), rig.collect()).await;
        answer(rig, script).await;
        if done() {
            return;
        }
        assert!(
            tokio::time::Instant::now() <= deadline,
            "terminal test stalled"
        );
    }
}

async fn drive_until(rig: &mut AcpTestRig, script: &Script, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        answer(rig, script).await;
        if done() {
            rig.collect().await;
            answer(rig, script).await;
            return;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            panic!("terminal rpc stalled: {}", trace_text(rig));
        }
        // Task snapshots and held replies can change without a new frame.
        let _ = rig
            .receive_before(deadline.min(now + Duration::from_millis(200)))
            .await;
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
        if script.create_error.load(Ordering::SeqCst) {
            let message = script.create_error_message.lock().unwrap().clone();
            rig.send_value(json!({"jsonrpc":"2.0", "id":id,
                "error":{"code":-32603,"message":message.clone(),"data":{"private":message}}}))
                .await;
            return;
        }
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
        if script.hold_kill.load(Ordering::SeqCst) {
            script
                .answered
                .lock()
                .expect("answered")
                .remove(&id.to_string());
            return;
        }
        script.kill_count.fetch_add(1, Ordering::SeqCst);
        if script
            .kill_failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            rig.send_value(json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32603,"message":"injected kill failure"}})).await;
            return;
        }
        if script.strict_after_release.load(Ordering::SeqCst)
            && script
                .released
                .lock()
                .expect("released")
                .contains(&terminal_id)
        {
            rig.send_value(json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32002,"message":"terminal released"}})).await;
            return;
        }
        if !script.kill_without_exit.load(Ordering::SeqCst) {
            script.exited.lock().expect("exited").insert(terminal_id);
        }
        rig.send_value(json!({"jsonrpc": "2.0", "id": id, "result": {}}))
            .await;
        return;
    }
    if method == "terminal/release" {
        if script.hold_release.load(Ordering::SeqCst) {
            script
                .answered
                .lock()
                .expect("answered")
                .remove(&id.to_string());
            return;
        }
        let exited = script.exited.lock().expect("exited").contains(&terminal_id);
        if !exited {
            script.release_before_exit.fetch_add(1, Ordering::SeqCst);
        }
        script.release_count.fetch_add(1, Ordering::SeqCst);
        script
            .released
            .lock()
            .expect("released")
            .insert(terminal_id);
        rig.send_value(json!({"jsonrpc": "2.0", "id": id, "result": {}}))
            .await;
        return;
    }
    if method == "terminal/output" {
        if script.hold_output.load(Ordering::SeqCst) {
            script
                .answered
                .lock()
                .expect("answered")
                .remove(&id.to_string());
            return;
        }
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
        if script.hold_wait.load(Ordering::SeqCst) {
            script
                .answered
                .lock()
                .expect("answered")
                .remove(&id.to_string());
            return;
        }
        if script.wait_error.load(Ordering::SeqCst) {
            let message = script
                .wait_error_message
                .lock()
                .expect("wait error")
                .clone();
            rig.send_value(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32603, "message": message.clone(), "data": {"private": message}}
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
#[ignore = "requires cargo build -p tandrio --bin tandrio-acp-helper first"]
async fn real_helper_wait_then_single_snapshot_and_cursor_chunks() {
    let bin = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tandrio-acp-helper");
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
        "TANDRIO_HELPER_ROOT".into(),
        root.path().display().to_string(),
    );
    let mut configs = std::collections::BTreeMap::new();
    configs.insert("helper".into(), cfg);
    let runtime = mcp::McpRuntime::new(configs, work.path().into());
    runtime.initialize(CancellationToken::new()).await.unwrap();
    let helper = Arc::new(mcp::HelperClient::from_connected(
        runtime
            .connected_client("helper")
            .unwrap_or_else(|| panic!("real helper did not connect: {:?}", runtime.status_list())),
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
        .env("TANDRIO_HELPER_ROOT", root.path())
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

struct HeldPrepareHelper {
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
    kills: AtomicUsize,
    releases: AtomicUsize,
    fail_releases: usize,
}

#[async_trait::async_trait]
impl acp::TerminalHelper for HeldPrepareHelper {
    async fn prepare(&self, spec: CommandSpec) -> tools::BackendResult<tools::PreparedShellJob> {
        assert!(spec.shell_dispatch_check.is_none());
        self.entered.notify_one();
        self.resume.notified().await;
        Ok(tools::PreparedShellJob {
            program: "helper".into(),
            args: vec!["opaque-job".into()],
            cwd: spec.cwd,
            job: tools::HelperJobId {
                lease_id: "lease".into(),
                owner: spec.owner,
                namespace: "test".into(),
                token: "late-job".into(),
            },
        })
    }
    async fn output(
        &self,
        _: &tools::HelperJobId,
        cursor: OutputCursor,
    ) -> tools::BackendResult<tools::HelperOutput> {
        Ok(tools::HelperOutput {
            stdout: vec![],
            stderr: vec![],
            cursor,
            eof: true,
            snapshot: None,
        })
    }
    async fn state(&self, _: &tools::HelperJobId) -> tools::BackendResult<ShellStateSnapshot> {
        Ok(ShellStateSnapshot {
            cwd: PathBuf::from("/tmp"),
            exports: String::new(),
        })
    }
    async fn kill(&self, _: &tools::HelperJobId) -> tools::BackendResult<()> {
        self.kills.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn release(&self, _: &tools::HelperJobId) -> tools::BackendResult<()> {
        let attempt = self.releases.fetch_add(1, Ordering::SeqCst);
        if attempt < self.fail_releases {
            Err(tools::BackendError::io("injected release failure"))
        } else {
            Ok(())
        }
    }
}

struct StalledCleanupHelper {
    inner: HeldPrepareHelper,
    block_kill: bool,
    held: AtomicBool,
    entered: AtomicBool,
    wake: tokio::sync::Notify,
}

impl StalledCleanupHelper {
    async fn stall(&self) {
        self.entered.store(true, Ordering::SeqCst);
        loop {
            let notified = self.wake.notified();
            if !self.held.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

#[async_trait::async_trait]
impl acp::TerminalHelper for StalledCleanupHelper {
    async fn prepare(&self, spec: CommandSpec) -> tools::BackendResult<tools::PreparedShellJob> {
        acp::TerminalHelper::prepare(&self.inner, spec).await
    }
    async fn output(
        &self,
        job: &tools::HelperJobId,
        cursor: OutputCursor,
    ) -> tools::BackendResult<tools::HelperOutput> {
        acp::TerminalHelper::output(&self.inner, job, cursor).await
    }
    async fn state(&self, job: &tools::HelperJobId) -> tools::BackendResult<ShellStateSnapshot> {
        acp::TerminalHelper::state(&self.inner, job).await
    }
    async fn kill(&self, job: &tools::HelperJobId) -> tools::BackendResult<()> {
        if self.block_kill {
            self.stall().await;
        }
        acp::TerminalHelper::kill(&self.inner, job).await
    }
    async fn release(&self, job: &tools::HelperJobId) -> tools::BackendResult<()> {
        if !self.block_kill {
            self.stall().await;
        }
        acp::TerminalHelper::release(&self.inner, job).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stalled_helper_cleanup_times_out_and_keeps_owner_for_retry() {
    for block_kill in [true, false] {
        let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
        rig.set_client_capabilities(json!({"terminal":true}));
        assert!(rig.initialize().await.get("result").is_some());
        let gateway = rig.gateway();
        let registry = gateway.lifecycle().registry();
        let owner = owner_for(gateway.connection_id(), "stalled-cleanup");
        let helper = Arc::new(StalledCleanupHelper {
            inner: HeldPrepareHelper {
                entered: tokio::sync::Notify::new(),
                resume: tokio::sync::Notify::new(),
                kills: AtomicUsize::new(0),
                releases: AtomicUsize::new(0),
                fail_releases: 0,
            },
            block_kill,
            held: AtomicBool::new(true),
            entered: AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
        });
        helper.inner.resume.notify_one();
        let terminal = Arc::new(ClientTerminalBackend::new(
            TerminalCaps::new(true)
                .with_timeout(Duration::from_secs(1))
                .with_peer(gateway.peer(), "stalled-cleanup")
                .remote()
                .with_helper(helper.clone()),
            registry.clone(),
        ));
        let script = Script::new();
        script.strict_after_release.store(true, Ordering::SeqCst);
        let dir = tempfile::tempdir().unwrap();
        let spec = command_spec(dir.path(), "printf done", "stalled-cleanup");
        let task = tokio::spawn({
            let terminal = terminal.clone();
            async move { terminal.spawn(spec, CancellationToken::new()).await }
        });
        drive_until(&mut rig, &script, || task.is_finished()).await;
        let handle = task.await.unwrap().unwrap();
        script
            .exited
            .lock()
            .unwrap()
            .insert(handle.terminal_label().unwrap());
        let wait = tokio::spawn({
            let handle = handle.clone();
            async move { handle.wait().await }
        });
        drive_until(&mut rig, &script, || wait.is_finished()).await;
        assert_eq!(wait.await.unwrap().unwrap().code, Some(0));
        let first = tokio::spawn({
            let handle = handle.clone();
            async move { handle.release().await }
        });
        drive_until(&mut rig, &script, || helper.entered.load(Ordering::SeqCst)).await;
        let returned = tokio::time::timeout(
            Duration::from_millis(1800),
            drive_until(&mut rig, &script, || first.is_finished()),
        )
        .await
        .is_ok();
        let owned = registry.live_count();
        helper.held.store(false, Ordering::SeqCst);
        helper.wake.notify_waiters();
        if !returned {
            drive_until(&mut rig, &script, || first.is_finished()).await;
            let _ = first.await;
            panic!(
                "helper {} must not block release indefinitely",
                if block_kill { "kill" } else { "release" }
            );
        }
        assert!(
            first.await.unwrap().is_err(),
            "unconfirmed cleanup must return an error"
        );
        assert_eq!(owned, 1, "the unresolved helper job must remain owned");
        let cleanup = tokio::spawn({
            let registry = registry.clone();
            async move { registry.cleanup(owner).await }
        });
        drive_until(&mut rig, &script, || cleanup.is_finished()).await;
        let report = cleanup.await.unwrap();
        assert_eq!(
            report.confirmed, 1,
            "retry must confirm the helper release: {report:?}"
        );
        assert_eq!(registry.live_count(), 0);
        assert_eq!(script.kill_count.load(Ordering::SeqCst), 0);
        assert_eq!(script.release_count.load(Ordering::SeqCst), 1);
        assert_eq!(helper.inner.releases.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_create_at_reverse_rpc_capacity_does_not_report_start() {
    let limits = ServerLimits {
        reverse_rpcs_per_connection: 0,
        ..ServerLimits::default()
    };
    let mut rig = AcpTestRig::start_with(acp::ProtocolFlavor::V1, limits).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let terminal = ClientTerminalBackend::new(
        TerminalCaps::new(true)
            .with_peer(gateway.peer(), "create-capacity")
            .remote(),
        registry.clone(),
    );
    let dir = tempfile::tempdir().unwrap();
    let mut spec = command_spec(dir.path(), "printf pending", "create-capacity");
    let starts = Arc::new(AtomicUsize::new(0));
    spec.shell_dispatch_check = Some(Arc::new({
        let starts = starts.clone();
        move || {
            starts.fetch_add(1, Ordering::SeqCst);
            tools::ShellDispatchCheck::Proceed
        }
    }));

    let result = terminal.spawn(spec, CancellationToken::new()).await;
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(terminal.creates(), 0);
    assert!(result.is_err());
    assert!(terminal.live_terminal_ids().is_empty());
    assert_eq!(gateway.pending_reverse_requests(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_bash_state_during_terminal_prepare_prevents_start_and_cleans_job() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let helper = Arc::new(HeldPrepareHelper {
        entered: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
        kills: AtomicUsize::new(0),
        releases: AtomicUsize::new(0),
        fail_releases: 0,
    });
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(3))
        .with_peer(gateway.peer(), "stale-prepare-session")
        .remote()
        .with_helper(helper.clone());
    let terminal = Arc::new(ClientTerminalBackend::new(caps, registry.clone()));
    let dir = tempfile::tempdir().unwrap();
    let state = Arc::new(Mutex::new(ShellState::new(dir.path().to_path_buf())));
    let bash = BashTool::new(
        Arc::new(BashRegistry::new()),
        state.clone(),
        Arc::new(TaskRegistry::new()),
    )
    .with_backend(terminal.clone());
    let mut ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new());
    ctx.execution_owner = execution("stale-prepare-session");
    ctx.approved_shell_state = Some(Arc::new(state.lock().unwrap().snapshot()));
    let starts = Arc::new(AtomicUsize::new(0));
    ctx.shell_dispatch_check = Some(Arc::new({
        let starts = starts.clone();
        move || {
            starts.fetch_add(1, Ordering::SeqCst);
            tools::ShellDispatchCheck::Proceed
        }
    }));
    let task = tokio::spawn(async move {
        bash.run(
            &ctx,
            BashArgs {
                command: "printf never".into(),
                timeout: Some(5_000),
                description: None,
                block_until_ms: None,
            },
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), helper.entered.notified())
        .await
        .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    *state.lock().unwrap() = ShellState::new(dir.path().join("changed"));
    helper.resume.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.control, Some(tools::ToolControl::ShellStateChanged));
    assert!(result.prompt_text.is_empty());
    tokio::time::timeout(Duration::from_secs(3), async {
        while registry.live_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(terminal.creates(), 0);
    assert!(terminal.live_terminal_ids().is_empty());
    assert_eq!(helper.releases.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_client_terminal_prepare_keeps_owner_and_cleans_late_job() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let helper = Arc::new(HeldPrepareHelper {
        entered: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
        kills: AtomicUsize::new(0),
        releases: AtomicUsize::new(0),
        fail_releases: 0,
    });
    let caps = TerminalCaps::new(true)
        .with_timeout(Duration::from_secs(3))
        .with_peer(gateway.peer(), "prepare-session")
        .remote()
        .with_helper(helper.clone());
    let terminal = Arc::new(ClientTerminalBackend::new(caps, registry.clone()));
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf never", "prepare-session");
    let cancel = CancellationToken::new();
    let mut task = tokio::spawn({
        let terminal = terminal.clone();
        let cancel = cancel.clone();
        async move { terminal.spawn(spec, cancel).await }
    });
    tokio::time::timeout(Duration::from_secs(3), helper.entered.notified())
        .await
        .expect("prepare entered");
    let owned_before_cancel = registry.live_count();
    cancel.cancel();
    let early = tokio::time::timeout(Duration::from_millis(500), &mut task).await;
    let returned_before_prepare = early.is_ok();
    let still_owned = registry.live_count();
    let creates_before_prepare = terminal.creates();
    helper.resume.notify_one();
    let result = match early {
        Ok(result) => result.unwrap(),
        Err(_) => tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap(),
    };
    let cleaned = tokio::time::timeout(Duration::from_secs(3), async {
        while helper.releases.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let creates = terminal.creates();
    terminal.release_all().await;
    assert_eq!(
        owned_before_cancel, 1,
        "helper preparation must be registered before its RPC"
    );
    assert!(
        returned_before_prepare,
        "cancel must not wait for the pending helper RPC"
    );
    assert_eq!(
        still_owned, 1,
        "a late prepare needs a retained physical owner"
    );
    assert_eq!(creates_before_prepare, 0);
    assert!(matches!(result, Err(ref error) if error.kind() == tools::BackendErrorKind::Cancelled));
    assert!(cleaned, "a late prepared job must actually be released");
    assert_eq!(
        creates, 0,
        "cancelled preparation must not create a client terminal"
    );
    assert_eq!(helper.kills.load(Ordering::SeqCst), 1);
    assert_eq!(helper.releases.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_client_helper_release_failure_retains_owner_for_retry() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let owner = owner_for(gateway.connection_id(), "retry-session");
    let helper = Arc::new(HeldPrepareHelper {
        entered: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
        kills: AtomicUsize::new(0),
        releases: AtomicUsize::new(0),
        fail_releases: 1,
    });
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true)
            .with_timeout(Duration::from_secs(3))
            .with_peer(gateway.peer(), "retry-session")
            .remote()
            .with_helper(helper.clone()),
        registry.clone(),
    ));
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf never", "retry-session");
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let terminal = terminal.clone();
        let cancel = cancel.clone();
        async move { terminal.spawn(spec, cancel).await }
    });
    tokio::time::timeout(Duration::from_secs(3), helper.entered.notified())
        .await
        .unwrap();
    cancel.cancel();
    assert!(
        matches!(tokio::time::timeout(Duration::from_secs(3), task).await.unwrap().unwrap(),
        Err(ref error) if error.kind() == tools::BackendErrorKind::Cancelled)
    );
    helper.resume.notify_one();
    tokio::time::timeout(Duration::from_secs(3), async {
        while helper.releases.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        registry.live_count(),
        1,
        "failed release must retain its actual job owner"
    );
    let report = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let report = registry.cleanup(owner.clone()).await;
            if report.confirmed == 1 {
                break report;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("retry must confirm actual release");
    assert_eq!(report.confirmed, 1);
    assert_eq!(registry.live_count(), 0);
    assert_eq!(helper.releases.load(Ordering::SeqCst), 2);
    assert_eq!(terminal.creates(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn completed_client_terminal_retries_helper_release_without_rekilling_terminal() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let owner = owner_for(gateway.connection_id(), "release-retry");
    let helper = Arc::new(HeldPrepareHelper {
        entered: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
        kills: AtomicUsize::new(0),
        releases: AtomicUsize::new(0),
        fail_releases: 1,
    });
    helper.resume.notify_one();
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true)
            .with_timeout(Duration::from_secs(3))
            .with_peer(gateway.peer(), "release-retry")
            .remote()
            .with_helper(helper.clone()),
        registry.clone(),
    ));
    let script = Script::new();
    script.strict_after_release.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf done", "release-retry");
    let task = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_until(&mut rig, &script, || task.is_finished()).await;
    let handle = task.await.unwrap().unwrap();
    script
        .exited
        .lock()
        .unwrap()
        .insert(handle.terminal_label().unwrap());
    let wait = tokio::spawn({
        let handle = handle.clone();
        async move { handle.wait().await }
    });
    drive_until(&mut rig, &script, || wait.is_finished()).await;
    assert_eq!(wait.await.unwrap().unwrap().code, Some(0));
    let first = tokio::spawn({
        let handle = handle.clone();
        async move { handle.release().await }
    });
    drive_until(&mut rig, &script, || first.is_finished()).await;
    assert!(
        first.await.unwrap().is_err(),
        "unconfirmed helper release must surface"
    );
    assert_eq!(registry.live_count(), 1);
    assert_eq!(script.release_count.load(Ordering::SeqCst), 1);
    let cleanup = tokio::spawn({
        let registry = registry.clone();
        async move { registry.cleanup(owner).await }
    });
    drive_until(&mut rig, &script, || cleanup.is_finished()).await;
    let report = cleanup.await.unwrap();
    assert_eq!(
        report.confirmed, 1,
        "helper retry after a released terminal must succeed: {report:?}"
    );
    assert_eq!(registry.live_count(), 0);
    assert_eq!(
        script.kill_count.load(Ordering::SeqCst),
        0,
        "released terminal must not be killed again"
    );
    assert_eq!(helper.releases.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn timed_out_or_aborted_helper_prepare_stays_owned_until_late_cleanup() {
    for abort in [false, true] {
        let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
        rig.set_client_capabilities(json!({"terminal":true}));
        assert!(rig.initialize().await.get("result").is_some());
        let gateway = rig.gateway();
        let registry = gateway.lifecycle().registry();
        let helper = Arc::new(HeldPrepareHelper {
            entered: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
            kills: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            fail_releases: 0,
        });
        let terminal = Arc::new(ClientTerminalBackend::new(
            TerminalCaps::new(true)
                .with_timeout(Duration::from_millis(100))
                .with_peer(gateway.peer(), "prepare-abort")
                .remote()
                .with_helper(helper.clone()),
            registry.clone(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let spec = command_spec(dir.path(), "printf never", "prepare-abort");
        let task = tokio::spawn({
            let terminal = terminal.clone();
            async move { terminal.spawn(spec, CancellationToken::new()).await }
        });
        tokio::time::timeout(Duration::from_secs(3), helper.entered.notified())
            .await
            .unwrap();
        assert_eq!(registry.live_count(), 1);
        if abort {
            task.abort();
        }
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap();
        if abort {
            assert!(matches!(&result, Err(error) if error.is_cancelled()));
        } else {
            assert!(
                matches!(result.unwrap(), Err(ref error) if error.kind() == tools::BackendErrorKind::Io)
            );
        }
        assert_eq!(
            registry.live_count(),
            1,
            "pending helper still needs its owner"
        );
        helper.resume.notify_one();
        tokio::time::timeout(Duration::from_secs(3), async {
            while registry.live_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("late helper job must actually be retired");
        assert_eq!(terminal.creates(), 0);
        assert_eq!(helper.kills.load(Ordering::SeqCst), 1);
        assert_eq!(helper.releases.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_release_closes_admission_after_transport_ends() {
    for _ in 0..16 {
        let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
        rig.set_client_capabilities(json!({"terminal": true}));
        assert!(rig.initialize().await.get("result").is_some());
        let gateway = rig.gateway();
        let terminal = Arc::new(ClientTerminalBackend::new(
            TerminalCaps::new(true)
                .with_timeout(Duration::from_secs(3))
                .with_peer(gateway.peer(), "ended-reference-fixture")
                .remote(),
            gateway.lifecycle().registry(),
        ));
        let script = Script::new();
        let dir = tempfile::tempdir().unwrap();
        let spec = command_spec(dir.path(), "fixture-command", "ended-reference-fixture");
        let spawn = tokio::spawn({
            let terminal = terminal.clone();
            async move { terminal.spawn(spec, CancellationToken::new()).await }
        });
        drive_until_fast(&mut rig, &script, || spawn.is_finished()).await;
        let handle = spawn.await.unwrap().unwrap();
        let budget = protocol::ContentBudget::new(8, 1024 * 1024);
        let hold = budget
            .try_reserve(0, tools::terminal_presentation_metadata_bytes())
            .unwrap();
        let (initial, presentation) = tools::TerminalPresentation::gated_channel(hold).unwrap();
        // Keep the initial receipt unresolved, so release can only finish when
        // the actual in-memory transport reports its termination.
        handle.attach_presentation(presentation);
        rig.close_client().await;
        tokio::time::timeout(Duration::from_secs(3), gateway.control().wait_termination())
            .await
            .expect("in-memory transport did not terminate");
        let outcome = tokio::time::timeout(Duration::from_secs(3), handle.release())
            .await
            .expect("release did not return after termination");
        assert!(outcome.is_err());
        let admission = initial.try_admit_reference();
        if let Ok(reference) = &admission {
            reference.confirm(tools::TerminalPresentationStatus::Discarded);
        }
        assert!(
            matches!(admission, Err(tools::TerminalReferenceError::Closing)),
            "release after termination left admission open"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_release_waits_for_all_prepaid_reference_receipts() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal": true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true)
            .with_timeout(Duration::from_secs(3))
            .with_peer(gateway.peer(), "gated-reference-fixture")
            .remote(),
        gateway.lifecycle().registry(),
    ));
    let script = Script::new();
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "fixture-command", "gated-reference-fixture");
    let spawn = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_until_fast(&mut rig, &script, || spawn.is_finished()).await;
    let handle = spawn.await.unwrap().unwrap();

    let budget = protocol::ContentBudget::new(8, 1024 * 1024);
    let hold = budget
        .try_reserve(0, tools::terminal_presentation_metadata_bytes())
        .unwrap();
    let (initial, presentation) = tools::TerminalPresentation::gated_channel(hold).unwrap();
    let first = initial.try_admit_reference().unwrap();
    let second = initial.try_admit_reference().unwrap();
    handle.attach_presentation(presentation);
    initial.confirm(tools::TerminalPresentationStatus::Written);
    let release = tokio::spawn({
        let handle = handle.clone();
        async move { handle.release().await }
    });
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match initial.try_admit_reference() {
                Err(tools::TerminalReferenceError::Closing) => break true,
                Ok(probe) => probe.confirm(tools::TerminalPresentationStatus::Discarded),
                Err(_) => break false,
            }
            if release.is_finished() || script.release_count.load(Ordering::SeqCst) != 0 {
                break false;
            }
            let _ = tokio::time::timeout(Duration::from_millis(5), rig.collect()).await;
            answer(&mut rig, &script).await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or(false);
    let premature_release = script.release_count.load(Ordering::SeqCst) != 0;
    first.confirm(tools::TerminalPresentationStatus::Written);
    second.confirm(tools::TerminalPresentationStatus::Discarded);
    drive_until_fast(&mut rig, &script, || release.is_finished()).await;
    let released = release.await.unwrap().is_ok();
    assert!(
        closed && !premature_release && released,
        "closed={closed} premature_release={premature_release} released={released}"
    );
    assert_eq!(script.release_count.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_release_waits_for_concurrent_cleanup_kill() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let owner = owner_for(gateway.connection_id(), "kill-release-race");
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true)
            .with_timeout(Duration::from_secs(3))
            .with_peer(gateway.peer(), "kill-release-race")
            .remote(),
        registry.clone(),
    ));
    let script = Script::new();
    script.hold_kill.store(true, Ordering::SeqCst);
    script.strict_after_release.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf running", "kill-release-race");
    let spawn = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_until(&mut rig, &script, || spawn.is_finished()).await;
    let handle = spawn.await.unwrap().unwrap();
    let cleanup = tokio::spawn({
        let registry = registry.clone();
        async move { registry.cleanup(owner).await }
    });
    drive_until(&mut rig, &script, || {
        script
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| frame.contains("terminal/kill"))
    })
    .await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = tokio::spawn({
        let handle = handle.clone();
        let entered = entered.clone();
        async move {
            entered.notify_one();
            handle.release().await
        }
    });
    entered.notified().await;
    let until = tokio::time::Instant::now() + Duration::from_millis(300);
    while tokio::time::Instant::now() < until {
        rig.collect().await;
        answer(&mut rig, &script).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let released_before_kill = script.release_count.load(Ordering::SeqCst);
    script.hold_kill.store(false, Ordering::SeqCst);
    drive_until(&mut rig, &script, || {
        cleanup.is_finished() && release.is_finished()
    })
    .await;
    let report = cleanup.await.unwrap();
    let released = release.await.unwrap();
    assert_eq!(
        released_before_kill, 0,
        "release must wait for the in-flight kill response"
    );
    assert_eq!(report.confirmed, 1, "{report:?}");
    assert!(released.is_ok());
    assert_eq!(script.kill_count.load(Ordering::SeqCst), 1);
    assert_eq!(script.release_count.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_release_retries_after_reverse_rpc_capacity() {
    let limits = ServerLimits {
        reverse_rpcs_per_connection: 1,
        ..ServerLimits::default()
    };
    let mut rig = AcpTestRig::start_with(acp::ProtocolFlavor::V1, limits).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let owner = owner_for(gateway.connection_id(), "release-capacity");
    let lease_root = tempfile::tempdir().unwrap();
    let lease = lease_root.path().join("lease");
    std::fs::create_dir(&lease).unwrap();
    let sentinel = lease.join("sentinel");
    std::fs::write(&sentinel, b"retained").unwrap();
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true)
            .with_timeout(Duration::from_secs(3))
            .with_peer(gateway.peer(), "release-capacity")
            .remote()
            .with_helper_lease(lease.clone()),
        registry.clone(),
    ));
    let script = Script::new();
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf running", "release-capacity");
    let spawn = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_without_frames(&mut rig, &script, || spawn.is_finished()).await;
    let handle = spawn.await.unwrap().unwrap();
    let kill = tokio::spawn({
        let handle = handle.clone();
        async move { handle.kill().await }
    });
    drive_without_frames(&mut rig, &script, || kill.is_finished()).await;
    kill.await.unwrap().unwrap();
    drive_without_frames(&mut rig, &script, || registry.live_count() == 1).await;

    script.hold_output.store(true, Ordering::SeqCst);
    let terminal_id = handle.terminal_label().unwrap();
    let blocker = tokio::spawn({
        let peer = gateway.peer();
        let blocker_owner = owner_for(gateway.connection_id(), "capacity-blocker");
        async move {
            peer.request(
                acp::ClientMethod::TerminalOutput,
                json!({"sessionId":"release-capacity", "terminalId":terminal_id}),
                blocker_owner,
                CancellationToken::new(),
            )
            .await
        }
    });
    drive_without_frames(&mut rig, &script, || {
        gateway.pending_reverse_requests() == 1
            && script
                .frames
                .lock()
                .unwrap()
                .iter()
                .any(|frame| frame.contains("terminal/output"))
    })
    .await;

    let (presentation_ack, presentation) = tools::TerminalPresentation::channel(None);
    handle.attach_presentation(presentation);
    let first = tokio::spawn({
        let registry = registry.clone();
        let owner = owner.clone();
        async move { registry.cleanup(owner).await }
    });
    let second = tokio::spawn({
        let registry = registry.clone();
        let owner = owner.clone();
        async move { registry.cleanup(owner).await }
    });
    drive_without_frames(&mut rig, &script, || registry.cleanup_waiters(&owner) >= 2).await;
    presentation_ack.confirm(tools::TerminalPresentationStatus::Written);
    drive_without_frames(&mut rig, &script, || {
        first.is_finished() && second.is_finished()
    })
    .await;
    let first = first.await.unwrap();
    let second = second.await.unwrap();
    let lease_after_capacity = sentinel.exists();
    let cleanups_after_capacity = terminal.client_cleanups();
    let release_count_after_capacity = rig
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["method"] == "terminal/release")
        .count();
    script.hold_output.store(false, Ordering::SeqCst);
    drive_without_frames(&mut rig, &script, || blocker.is_finished()).await;
    blocker.await.unwrap().unwrap();
    drive_without_frames(&mut rig, &script, || {
        gateway.pending_reverse_requests() == 0 && registry.live_count() == 1
    })
    .await;
    let retry = tokio::spawn({
        let registry = registry.clone();
        async move { registry.cleanup(owner).await }
    });
    drive_without_frames(&mut rig, &script, || retry.is_finished()).await;
    let report = retry.await.unwrap();
    let release_count = rig
        .trace()
        .frames
        .iter()
        .filter(|frame| frame["method"] == "terminal/release")
        .count();
    assert_eq!(
        report.confirmed, 1,
        "retry must receive release confirmation"
    );
    assert_eq!(first.confirmed, 0);
    assert_eq!(second.confirmed, 0);
    assert_eq!(first.failed.len() + first.unconfirmed.len(), 1);
    assert_eq!(second.failed.len() + second.unconfirmed.len(), 1);
    assert_eq!(
        cleanups_after_capacity, 1,
        "cleanup callers share an owner receipt"
    );
    assert_eq!(release_count_after_capacity, 0);
    assert_eq!(release_count, 1);
    assert_eq!(registry.live_count(), 0);
    assert_eq!(script.kill_count.load(Ordering::SeqCst), 1);
    assert!(
        lease_after_capacity,
        "capacity rejection must retain the local lease"
    );
    assert!(
        !lease.exists(),
        "confirmed release may remove the local lease"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_terminal_kill_retains_owner_and_retries_before_release() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let owner = owner_for(gateway.connection_id(), "kill-retry");
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true)
            .with_timeout(Duration::from_secs(3))
            .with_peer(gateway.peer(), "kill-retry")
            .remote(),
        registry.clone(),
    ));
    let script = Script::new();
    script.kill_failures.store(1, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf running", "kill-retry");
    let spawn = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_until(&mut rig, &script, || spawn.is_finished()).await;
    let _handle = spawn.await.unwrap().unwrap();
    let first = tokio::spawn({
        let registry = registry.clone();
        let owner = owner.clone();
        async move { registry.cleanup(owner).await }
    });
    drive_until(&mut rig, &script, || first.is_finished()).await;
    let report = first.await.unwrap();
    assert_eq!(report.confirmed, 0);
    assert_eq!(
        report.unconfirmed.len(),
        1,
        "failed kill is not cleanup confirmation: {report:?}"
    );
    assert_eq!(registry.live_count(), 1);
    assert_eq!(
        script.release_count.load(Ordering::SeqCst),
        0,
        "must not release before kill is confirmed"
    );
    let retry = tokio::spawn({
        let registry = registry.clone();
        async move { registry.cleanup(owner).await }
    });
    drive_until(&mut rig, &script, || retry.is_finished()).await;
    let report = retry.await.unwrap();
    assert_eq!(report.confirmed, 1, "{report:?}");
    assert_eq!(registry.live_count(), 0);
    assert_eq!(script.kill_count.load(Ordering::SeqCst), 2);
    assert_eq!(script.release_count.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_late_client_create_releases_its_helper_after_terminal() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let helper = Arc::new(HeldPrepareHelper {
        entered: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
        kills: AtomicUsize::new(0),
        releases: AtomicUsize::new(0),
        fail_releases: 0,
    });
    helper.resume.notify_one();
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true)
            .with_timeout(Duration::from_secs(3))
            .with_peer(gateway.peer(), "late-create-helper")
            .remote()
            .with_helper(helper.clone()),
        registry.clone(),
    ));
    let script = Script::new();
    script.hold_create.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf never", "late-create-helper");
    let cancel = CancellationToken::new();
    let spawn = tokio::spawn({
        let terminal = terminal.clone();
        let cancel = cancel.clone();
        async move { terminal.spawn(spec, cancel).await }
    });
    drive_until(&mut rig, &script, || terminal.creates() == 1).await;
    cancel.cancel();
    drive_until(&mut rig, &script, || spawn.is_finished()).await;
    assert!(
        matches!(spawn.await.unwrap(), Err(ref error) if error.kind() == tools::BackendErrorKind::Cancelled)
    );
    assert_eq!(
        helper.releases.load(Ordering::SeqCst),
        0,
        "helper cannot retire before terminal create settles"
    );
    script.hold_create.store(false, Ordering::SeqCst);
    drive_until(&mut rig, &script, || {
        helper.releases.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(script.kill_count.load(Ordering::SeqCst), 1);
    assert_eq!(script.release_count.load(Ordering::SeqCst), 1);
    assert_eq!(helper.kills.load(Ordering::SeqCst), 1);
    terminal.release_all().await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while registry.live_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both terminal and helper must retire once");
    assert_eq!(helper.releases.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn aborted_terminal_kill_keeps_physical_request_owned_until_reply() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let owner = owner_for(gateway.connection_id(), "aborted-kill");
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true)
            .with_timeout(Duration::from_secs(3))
            .with_peer(gateway.peer(), "aborted-kill")
            .remote(),
        registry.clone(),
    ));
    let script = Script::new();
    script.hold_kill.store(true, Ordering::SeqCst);
    script.strict_after_release.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let spec = command_spec(dir.path(), "printf running", "aborted-kill");
    let spawn = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_until(&mut rig, &script, || spawn.is_finished()).await;
    let handle = spawn.await.unwrap().unwrap();
    let killing = tokio::spawn({
        let handle = handle.clone();
        async move { handle.kill().await }
    });
    drive_until(&mut rig, &script, || {
        script
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| frame.contains("terminal/kill"))
    })
    .await;
    assert_eq!(rig.pending_reverse_requests(), 1);
    killing.abort();
    assert!(killing.await.unwrap_err().is_cancelled());
    tokio::task::yield_now().await;
    let retained = rig.pending_reverse_requests();
    let cleanup = tokio::spawn({
        let registry = registry.clone();
        async move { registry.cleanup(owner).await }
    });
    let _ = tokio::time::timeout(
        Duration::from_millis(300),
        drive_until_fast(&mut rig, &script, || cleanup.is_finished()),
    )
    .await;
    script.hold_kill.store(false, Ordering::SeqCst);
    drive_until(&mut rig, &script, || cleanup.is_finished()).await;
    let report = cleanup.await.unwrap();
    assert_eq!(
        retained, 1,
        "aborting the caller must not drop an already-written kill request"
    );
    assert_eq!(
        report.confirmed, 1,
        "cleanup must wait for the original kill: {report:?}"
    );
    assert_eq!(
        script.kill_count.load(Ordering::SeqCst),
        1,
        "no duplicate kill may race the original response"
    );
    assert_eq!(script.release_count.load(Ordering::SeqCst), 1);
    assert_eq!(registry.live_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_release_waits_for_held_wait_then_retires_once() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let owner = owner_for(gateway.connection_id(), "drain-wait-retire");
    let lease_root = tempfile::tempdir().unwrap();
    let lease = lease_root.path().join("lease");
    std::fs::create_dir(&lease).unwrap();
    let sentinel = lease.join("sentinel");
    std::fs::write(&sentinel, b"owned").unwrap();
    let helper = Arc::new(HeldPrepareHelper {
        entered: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
        kills: AtomicUsize::new(0),
        releases: AtomicUsize::new(0),
        fail_releases: 0,
    });
    helper.resume.notify_one();
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true)
            .with_timeout(Duration::from_secs(3))
            .with_peer(gateway.peer(), "drain-wait-retire")
            .remote()
            .with_helper(helper.clone())
            .with_helper_lease(lease.clone()),
        registry.clone(),
    ));
    let script = Script::new();
    script.hold_wait.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let mut spec = command_spec(dir.path(), "printf running", "drain-wait-retire");
    spec.deadline = Duration::MAX;
    let spawn = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_without_frames(&mut rig, &script, || spawn.is_finished()).await;
    let handle = spawn.await.unwrap().unwrap();
    let wait = tokio::spawn({
        let handle = handle.clone();
        async move { handle.wait().await }
    });
    drive_without_frames(&mut rig, &script, || {
        script
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| frame.contains("terminal/wait_for_exit"))
    })
    .await;
    assert!(!wait.is_finished(), "held wait must stay pending");

    let budget = protocol::ContentBudget::new(1, 128);
    let (presentation_ack, presentation) =
        tools::TerminalPresentation::channel(Some(budget.try_reserve(1, 128).unwrap()));
    handle.attach_presentation(presentation);
    presentation_ack.confirm(tools::TerminalPresentationStatus::Written);
    drop(presentation_ack);
    assert_eq!(budget.snapshot().bytes, 128);
    let release = tokio::spawn({
        let handle = handle.clone();
        async move { handle.release().await }
    });

    let until = tokio::time::Instant::now() + Duration::from_millis(150);
    while tokio::time::Instant::now() < until {
        let _ = tokio::time::timeout(Duration::from_millis(5), rig.collect()).await;
        answer(&mut rig, &script).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(!wait.is_finished(), "wait must still be pending");
    assert!(
        !release.is_finished(),
        "release must wait at the drain gate while wait is in flight"
    );
    assert_eq!(
        rig.trace()
            .frames
            .iter()
            .filter(|frame| frame["method"] == "terminal/release")
            .count(),
        0,
        "terminal/release must not be sent before held wait settles"
    );
    assert_eq!(script.release_count.load(Ordering::SeqCst), 0);
    assert_eq!(helper.kills.load(Ordering::SeqCst), 0);
    assert_eq!(helper.releases.load(Ordering::SeqCst), 0);
    assert!(sentinel.exists(), "local lease must remain while draining");
    assert!(
        registry.live_count() >= 1,
        "registry owner must remain while draining"
    );

    for id in terminal.live_terminal_ids() {
        script.exited.lock().unwrap().insert(id);
    }
    script.hold_wait.store(false, Ordering::SeqCst);
    drive_without_frames(&mut rig, &script, || {
        wait.is_finished() && release.is_finished()
    })
    .await;
    let exit = wait.await.unwrap().expect("held wait must finish cleanly");
    assert_eq!(exit.code, Some(0));
    release
        .await
        .unwrap()
        .expect("release must retire once wait settles");
    assert_eq!(
        rig.trace()
            .frames
            .iter()
            .filter(|frame| frame["method"] == "terminal/release")
            .count(),
        1,
        "terminal/release must be sent exactly once"
    );
    assert_eq!(script.release_count.load(Ordering::SeqCst), 1);
    assert_eq!(helper.kills.load(Ordering::SeqCst), 1);
    assert_eq!(helper.releases.load(Ordering::SeqCst), 1);
    assert!(
        !lease.exists(),
        "local lease must be removed after confirmed release"
    );
    drop(handle);
    assert_eq!(
        budget.snapshot().bytes,
        0,
        "the receipt must not retain terminal state"
    );
    let report = registry.cleanup(owner).await;
    assert_eq!(report.confirmed, 1, "cleanup must confirm after release");
    assert_eq!(registry.live_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn terminal_release_retains_owner_when_held_wait_hits_client_eof() {
    let mut rig = AcpTestRig::start(acp::ProtocolFlavor::V1).await;
    rig.set_client_capabilities(json!({"terminal":true}));
    assert!(rig.initialize().await.get("result").is_some());
    let gateway = rig.gateway();
    let registry = gateway.lifecycle().registry();
    let owner = owner_for(gateway.connection_id(), "drain-wait-eof");
    let lease_root = tempfile::tempdir().unwrap();
    let lease = lease_root.path().join("lease");
    std::fs::create_dir(&lease).unwrap();
    let sentinel = lease.join("sentinel");
    std::fs::write(&sentinel, b"owned").unwrap();
    let helper = Arc::new(HeldPrepareHelper {
        entered: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
        kills: AtomicUsize::new(0),
        releases: AtomicUsize::new(0),
        fail_releases: 0,
    });
    helper.resume.notify_one();
    let terminal = Arc::new(ClientTerminalBackend::new(
        TerminalCaps::new(true)
            .with_timeout(Duration::from_secs(3))
            .with_peer(gateway.peer(), "drain-wait-eof")
            .remote()
            .with_helper(helper.clone())
            .with_helper_lease(lease.clone()),
        registry.clone(),
    ));
    let script = Script::new();
    script.hold_wait.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let mut spec = command_spec(dir.path(), "printf running", "drain-wait-eof");
    spec.deadline = Duration::MAX;
    let spawn = tokio::spawn({
        let terminal = terminal.clone();
        async move { terminal.spawn(spec, CancellationToken::new()).await }
    });
    drive_without_frames(&mut rig, &script, || spawn.is_finished()).await;
    let handle = spawn.await.unwrap().unwrap();
    let wait = tokio::spawn({
        let handle = handle.clone();
        async move { handle.wait().await }
    });
    drive_without_frames(&mut rig, &script, || {
        script
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| frame.contains("terminal/wait_for_exit"))
    })
    .await;

    let (presentation_ack, presentation) = tools::TerminalPresentation::channel(None);
    handle.attach_presentation(presentation);
    presentation_ack.confirm(tools::TerminalPresentationStatus::Written);
    let release = tokio::spawn({
        let handle = handle.clone();
        async move { handle.release().await }
    });

    let until = tokio::time::Instant::now() + Duration::from_millis(150);
    while tokio::time::Instant::now() < until {
        let _ = tokio::time::timeout(Duration::from_millis(5), rig.collect()).await;
        answer(&mut rig, &script).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(!wait.is_finished(), "wait must remain pending before EOF");
    assert!(
        !release.is_finished(),
        "release must remain blocked at drain gate before EOF"
    );
    assert_eq!(
        rig.trace()
            .frames
            .iter()
            .filter(|frame| frame["method"] == "terminal/release")
            .count(),
        0,
        "terminal/release must not be sent before EOF"
    );
    assert_eq!(helper.kills.load(Ordering::SeqCst), 0);
    assert_eq!(helper.releases.load(Ordering::SeqCst), 0);
    assert!(sentinel.exists(), "local lease must exist before EOF");

    rig.close_client().await;
    tokio::time::timeout(Duration::from_secs(3), gateway.control().wait_termination())
        .await
        .expect("transport did not terminate on client EOF");
    let wait_result = tokio::time::timeout(Duration::from_secs(3), wait)
        .await
        .expect("wait did not settle on client EOF")
        .unwrap();
    let release_result = tokio::time::timeout(Duration::from_secs(3), release)
        .await
        .expect("release did not settle on client EOF")
        .unwrap();
    let cleanup_report = tokio::time::timeout(Duration::from_secs(3), registry.cleanup(owner))
        .await
        .expect("cleanup did not settle on client EOF");

    assert!(wait_result.is_err(), "wait must fail on client EOF");
    assert!(release_result.is_err(), "release must fail on client EOF");
    assert_eq!(
        cleanup_report.confirmed, 0,
        "cleanup must not confirm after unsettled EOF"
    );
    assert!(
        !cleanup_report.unconfirmed.is_empty(),
        "cleanup must report unconfirmed resource after EOF"
    );
    assert_eq!(
        rig.trace()
            .frames
            .iter()
            .filter(|frame| frame["method"] == "terminal/release")
            .count(),
        0,
        "terminal/release must never be sent after unsettled EOF"
    );
    assert_eq!(script.release_count.load(Ordering::SeqCst), 0);
    assert_eq!(helper.kills.load(Ordering::SeqCst), 0);
    assert_eq!(helper.releases.load(Ordering::SeqCst), 0);
    assert!(
        sentinel.exists(),
        "local lease must be retained after unsettled EOF"
    );
    assert!(
        registry.live_count() >= 1,
        "registry owner must be retained after unsettled EOF"
    );
}
