use std::path::{Path, PathBuf};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use tools::{
    grant_for, is_auto_allow, is_edit_tool, resolve_path, AtomicPermission, PermissionDecision,
    PermissionHandle, Tool, ToolBridge, ToolContext, ToolRunResult,
};

struct PingTool;

#[derive(Deserialize, JsonSchema)]
struct PingArgs {
    n: u32,
}

#[async_trait]
impl Tool for PingTool {
    type Args = PingArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "ping"
    }

    fn description(&self) -> &'static str {
        "ping"
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        ToolRunResult::new(true, format!("pong-{}", args.n), format!("pong-{}", args.n))
    }
}

struct ContextProbeTool;

#[derive(Deserialize, JsonSchema)]
struct EmptyArgs {}

#[async_trait]
impl Tool for ContextProbeTool {
    type Args = EmptyArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "context_probe"
    }

    fn description(&self) -> &'static str {
        "probe tool context"
    }

    async fn run(&self, ctx: &ToolContext, _args: Self::Args) -> Self::Output {
        ToolRunResult::new(
            true,
            format!(
                "{}|cancelled={}",
                ctx.cwd.display(),
                ctx.cancel.is_cancelled()
            ),
            "context",
        )
    }
}

fn test_ctx() -> ToolContext {
    ToolContext::new(PathBuf::from("."), CancellationToken::new())
}

#[tokio::test]
async fn definitions_and_call_share_registry() {
    let mut bridge = ToolBridge::new();
    bridge.register(PingTool);
    let defs = bridge.tool_definitions();
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].name, "ping");
    let out = bridge
        .call(test_ctx(), "ping", serde_json::json!({"n": 2}), "c1")
        .await;
    assert!(out.ok);
    assert_eq!(out.prompt_text, "pong-2");
}

#[tokio::test]
async fn unknown_tool_and_bad_args_are_errors() {
    let bridge = ToolBridge::new();
    let unknown = bridge
        .call(test_ctx(), "nope", serde_json::json!({}), "c1")
        .await;
    assert!(!unknown.ok);
    assert!(unknown.prompt_text.contains("unknown tool"));

    let mut bridge = ToolBridge::new();
    bridge.register(PingTool);
    let bad = bridge
        .call(test_ctx(), "ping", serde_json::json!({"n": "x"}), "c1")
        .await;
    assert!(!bad.ok);
    assert!(bad.prompt_text.contains("invalid arguments"));
}

#[tokio::test]
async fn call_forwards_cwd_and_turn_cancel_context() {
    // ContextProbeTool 的 run() 把 ctx.cwd 与 ctx.cancel.is_cancelled() 写入 prompt_text。
    let mut bridge = ToolBridge::new();
    bridge.register(ContextProbeTool);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let out = bridge
        .call(
            ToolContext::new(PathBuf::from("/tmp/session-a"), cancel),
            "context_probe",
            serde_json::json!({}),
            "c-context",
        )
        .await;
    assert_eq!(out.prompt_text, "/tmp/session-a|cancelled=true");
}

#[test]
fn auto_allow_names() {
    assert!(is_auto_allow("read_file"));
    assert!(is_auto_allow("list_dir"));
    assert!(is_auto_allow("grep"));
    assert!(is_auto_allow("get_task_output"));
    assert!(is_auto_allow("kill_task"));
    assert!(!is_auto_allow("bash"));
    assert!(!is_auto_allow("write_file"));
    assert!(!is_auto_allow("edit_file"));
}

#[test]
fn resolve_path_absolute_and_relative() {
    let cwd = Path::new("/tmp/proj");
    assert_eq!(
        resolve_path(cwd, "src/a.rs"),
        PathBuf::from("/tmp/proj/src/a.rs")
    );
    assert_eq!(
        resolve_path(cwd, "/etc/passwd"),
        PathBuf::from("/etc/passwd")
    );
}

#[test]
fn is_edit_tool_write_and_replace_only() {
    assert!(is_edit_tool("write_file"));
    assert!(is_edit_tool("edit_file"));
    assert!(!is_edit_tool("delete_file"));
    assert!(!is_edit_tool("bash"));
    assert!(!is_edit_tool("read_file"));
}

#[test]
fn grant_for_write_path_is_stable_after_create() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let args = serde_json::json!({"file_path": "nested/new.txt"});
    let before = grant_for(cwd, "write_file", &args).unwrap();
    std::fs::create_dir_all(cwd.join("nested")).unwrap();
    std::fs::write(cwd.join("nested/new.txt"), "x").unwrap();
    let after = grant_for(cwd, "write_file", &args).unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn permission_bypass_and_set() {
    let p = AtomicPermission::deny_by_default();
    assert!(!p.bypass());
    assert_eq!(
        p.request("bash", "ls", None).await,
        PermissionDecision::Deny
    );
    p.set_bypass(true);
    assert!(p.bypass());
}

#[tokio::test]
async fn bash_registry_transfer_hands_over_process_output_and_private_state_file_without_cwd_pollute(
) {
    const CHILD: &str = "TANDRIO_ISOLATED_TOOLS_BRIDGE_TRANSFER_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let isolated_tmp = tempfile::tempdir().unwrap();
        let output =
            tokio::process::Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    "bridge::bash_registry_transfer_hands_over_process_output_and_private_state_file_without_cwd_pollute",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("TMPDIR", isolated_tmp.path())
                .env("TEMP", isolated_tmp.path())
                .env("TMP", isolated_tmp.path())
                .kill_on_drop(true)
                .output()
                .await
                .expect("spawn isolated bridge transfer test child");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "isolated bridge transfer test failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("1 passed"),
            "isolated bridge transfer test did not execute exactly 1 test:\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        return;
    }

    let bridge = ToolBridge::new();
    let initial_dir = tempfile::tempdir().unwrap();
    let initial_cwd = initial_dir.path().to_path_buf();
    let target_dir = tempfile::tempdir().unwrap();
    let target_cwd = target_dir.path().to_path_buf();
    let state = std::sync::Arc::new(std::sync::Mutex::new(tools::ShellState::new(
        initial_cwd.clone(),
    )));
    let bash_tool = tools::implementations::bash::BashTool::new(
        std::sync::Arc::clone(&bridge.bash),
        std::sync::Arc::clone(&state),
        std::sync::Arc::clone(&bridge.tasks),
    );
    let (sink, mut rx) = tools::TaskEventSink::channel();
    bridge.tasks.set_event_sink(sink.clone());
    bridge.bash.set_event_sink(sink);

    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(initial_cwd.clone(), cancel).with_call_id("call-trans-1");

    let temp_dir = std::env::temp_dir();
    let before_files: std::collections::HashSet<_> = std::fs::read_dir(&temp_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.starts_with("shell-"))
        })
        .collect();

    let command = format!("cd '{}' && echo step1 && sleep 60", target_cwd.display());
    let bash_handle = tokio::spawn(async move {
        bash_tool
            .run(
                &ctx,
                tools::implementations::bash::BashArgs {
                    command,
                    description: Some("slow foreground".into()),
                    timeout: None,
                    block_until_ms: None,
                },
            )
            .await
    });

    let spawned_call_id = loop {
        match rx.recv().await {
            Some(tools::TaskLifecycleEvent::ForegroundSpawned { call_id }) => break call_id,
            _ => continue,
        }
    };
    assert_eq!(spawned_call_id, "call-trans-1");

    let mut state_file_path = None;
    for _ in 0..50 {
        let live_files: Vec<_> = std::fs::read_dir(&temp_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|s| s.starts_with("shell-"))
                    && !before_files.contains(p)
            })
            .collect();
        if live_files.len() == 1 {
            state_file_path = Some(live_files[0].clone());
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let state_file_path = state_file_path
        .expect("exactly one private_state_file should remain alive for running bash");
    assert!(
        state_file_path.exists(),
        "private_state_file must exist while running"
    );

    let task_id = bridge.bash.transfer().await.expect("transfer must succeed");

    let cleared_call_id = loop {
        match rx.recv().await {
            Some(tools::TaskLifecycleEvent::ForegroundCleared { call_id }) => break call_id,
            _ => continue,
        }
    };
    assert_eq!(
        cleared_call_id, "call-trans-1",
        "transfer must emit ForegroundCleared"
    );

    let res = bash_handle.await.expect("bash tool join");
    assert!(
        res.ok,
        "tool run result should be ok: {:?}",
        res.prompt_text
    );
    assert!(
        res.prompt_text.contains(&task_id),
        "prompt text must contain task_id: {}",
        res.prompt_text
    );

    assert_eq!(
        bridge.bash.transfer().await,
        Err(tools::TransferError::NoActiveSpawnedBash),
        "transfer after completed foreground bash must return NoActiveSpawnedBash"
    );

    let snap = bridge.tasks.snapshot(&task_id).expect("task in registry");
    assert_eq!(snap.status, tools::TaskStatus::Running);

    assert!(
        state_file_path.exists(),
        "private_state_file must still exist after transfer while background task runs"
    );

    let current_cwd = state.lock().unwrap().cwd.clone();
    assert_eq!(current_cwd, initial_cwd);
    assert_ne!(current_cwd, target_cwd);

    let outcome = bridge.tasks.kill(&task_id).await;
    assert_eq!(outcome, tools::KillOutcome::Killed);

    let mut deleted = false;
    for _ in 0..50 {
        if !state_file_path.exists() {
            deleted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        deleted,
        "private_state_file must be cleanly deleted after background task terminal reap"
    );
}

#[tokio::test]
async fn transfer_rejects_cleanly_on_capacity_limit_without_killing_foreground() {
    let bridge = ToolBridge::new();
    let state = std::sync::Arc::new(std::sync::Mutex::new(tools::ShellState::new(
        std::env::temp_dir(),
    )));
    let bash_tool = tools::implementations::bash::BashTool::new(
        std::sync::Arc::clone(&bridge.bash),
        std::sync::Arc::clone(&state),
        std::sync::Arc::clone(&bridge.tasks),
    );
    let (sink, mut rx) = tools::TaskEventSink::channel();
    bridge.tasks.set_event_sink(sink.clone());
    bridge.bash.set_event_sink(sink);

    let mut reservations = Vec::new();
    for _ in 0..32 {
        let res = bridge.tasks.reserve_capacity().expect("reserve capacity");
        let id = bridge.tasks.register_reserved(
            res,
            "dummy".into(),
            99999,
            std::sync::Arc::new(std::sync::Mutex::new(String::new())),
            None,
        );
        reservations.push(id);
    }
    assert!(bridge.tasks.reserve_capacity().is_err());

    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(std::env::temp_dir(), cancel).with_call_id("call-cap-1");

    let bash_handle = tokio::spawn(async move {
        bash_tool
            .run(
                &ctx,
                tools::implementations::bash::BashArgs {
                    command: "sleep 0.2 && echo cap_ok".into(),
                    description: None,
                    timeout: None,
                    block_until_ms: None,
                },
            )
            .await
    });

    loop {
        match rx.recv().await {
            Some(tools::TaskLifecycleEvent::ForegroundSpawned { call_id })
                if call_id == "call-cap-1" =>
            {
                break;
            }
            _ => continue,
        }
    }

    let transfer_res = bridge.bash.transfer().await;
    match transfer_res {
        Err(tools::TransferError::CapacityFull(_)) => {}
        other => panic!("expected CapacityFull error, got: {other:?}"),
    }

    let res = bash_handle.await.expect("join");
    assert!(res.ok);
    assert!(res.prompt_text.contains("cap_ok"));

    let cleared_call_id = loop {
        match rx.recv().await {
            Some(tools::TaskLifecycleEvent::ForegroundCleared { call_id }) => break call_id,
            _ => continue,
        }
    };
    assert_eq!(
        cleared_call_id, "call-cap-1",
        "normal exit must emit ForegroundCleared"
    );

    assert_eq!(
        bridge.bash.transfer().await,
        Err(tools::TransferError::NoActiveSpawnedBash),
        "transfer after completed foreground bash must return NoActiveSpawnedBash"
    );

    for id in reservations {
        bridge
            .tasks
            .commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None);
    }
}

#[tokio::test]
async fn transfer_race_with_exit_and_post_transfer_foreground_cancel_isolated() {
    let bridge = ToolBridge::new();
    let state = std::sync::Arc::new(std::sync::Mutex::new(tools::ShellState::new(
        std::env::temp_dir(),
    )));
    let bash_tool = tools::implementations::bash::BashTool::new(
        std::sync::Arc::clone(&bridge.bash),
        std::sync::Arc::clone(&state),
        std::sync::Arc::clone(&bridge.tasks),
    );
    let (sink, mut rx) = tools::TaskEventSink::channel();
    bridge.tasks.set_event_sink(sink.clone());
    bridge.bash.set_event_sink(sink);

    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(std::env::temp_dir(), cancel).with_call_id("call-race-1");
    let res = bash_tool
        .run(
            &ctx,
            tools::implementations::bash::BashArgs {
                command: "echo fast_exit".into(),
                description: None,
                timeout: None,
                block_until_ms: None,
            },
        )
        .await;
    assert!(res.ok);
    assert_eq!(
        rx.recv().await,
        Some(tools::TaskLifecycleEvent::ForegroundSpawned {
            call_id: "call-race-1".into()
        })
    );
    assert_eq!(
        rx.recv().await,
        Some(tools::TaskLifecycleEvent::ForegroundCleared {
            call_id: "call-race-1".into()
        })
    );
    let trans = bridge.bash.transfer().await;
    assert_eq!(
        trans,
        Err(tools::TransferError::NoActiveSpawnedBash),
        "got: {trans:?}"
    );

    let cancel = CancellationToken::new();
    let cancel_for_foreground = cancel.clone();
    let ctx =
        ToolContext::new(std::env::temp_dir(), cancel_for_foreground).with_call_id("call-race-2");

    let bash_tool = tools::implementations::bash::BashTool::new(
        std::sync::Arc::clone(&bridge.bash),
        std::sync::Arc::clone(&state),
        std::sync::Arc::clone(&bridge.tasks),
    );
    let bash_handle = tokio::spawn(async move {
        bash_tool
            .run(
                &ctx,
                tools::implementations::bash::BashArgs {
                    command: "sleep 60".into(),
                    description: None,
                    timeout: None,
                    block_until_ms: None,
                },
            )
            .await
    });

    loop {
        match rx.recv().await {
            Some(tools::TaskLifecycleEvent::ForegroundSpawned { call_id })
                if call_id == "call-race-2" =>
            {
                break;
            }
            _ => continue,
        }
    }

    let task_id = bridge.bash.transfer().await.expect("transfer ok");
    let cleared_call_id = loop {
        match rx.recv().await {
            Some(tools::TaskLifecycleEvent::ForegroundCleared { call_id }) => break call_id,
            _ => continue,
        }
    };
    assert_eq!(
        cleared_call_id, "call-race-2",
        "transfer must emit ForegroundCleared"
    );

    let res = bash_handle.await.expect("join");
    assert!(res.ok);
    assert_eq!(
        bridge.bash.transfer().await,
        Err(tools::TransferError::NoActiveSpawnedBash)
    );

    cancel.cancel();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let snap = bridge.tasks.snapshot(&task_id).expect("task snapshot");
    assert_eq!(
        snap.status,
        tools::TaskStatus::Running,
        "background task must not be killed by foreground cancel"
    );

    bridge.tasks.kill(&task_id).await;
}

#[tokio::test]
async fn foreground_bash_timeout_and_cancel_emit_foreground_cleared() {
    let bridge = ToolBridge::new();
    let state = std::sync::Arc::new(std::sync::Mutex::new(tools::ShellState::new(
        std::env::temp_dir(),
    )));
    let bash_tool = tools::implementations::bash::BashTool::new(
        std::sync::Arc::clone(&bridge.bash),
        std::sync::Arc::clone(&state),
        std::sync::Arc::clone(&bridge.tasks),
    );
    let (sink, mut rx) = tools::TaskEventSink::channel();
    bridge.tasks.set_event_sink(sink.clone());
    bridge.bash.set_event_sink(sink);

    // Cancel test
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let ctx = ToolContext::new(std::env::temp_dir(), cancel).with_call_id("call-cancel-1");
    let handle = tokio::spawn({
        let tool = tools::implementations::bash::BashTool::new(
            std::sync::Arc::clone(&bridge.bash),
            std::sync::Arc::clone(&state),
            std::sync::Arc::clone(&bridge.tasks),
        );
        async move {
            tool.run(
                &ctx,
                tools::implementations::bash::BashArgs {
                    command: "sleep 30".into(),
                    description: None,
                    timeout: None,
                    block_until_ms: None,
                },
            )
            .await
        }
    });

    loop {
        match rx.recv().await {
            Some(tools::TaskLifecycleEvent::ForegroundSpawned { call_id })
                if call_id == "call-cancel-1" =>
            {
                break
            }
            _ => continue,
        }
    }
    cancel_trigger.cancel();
    let res = handle.await.expect("join");
    assert!(!res.ok);
    loop {
        match rx.recv().await {
            Some(tools::TaskLifecycleEvent::ForegroundCleared { call_id })
                if call_id == "call-cancel-1" =>
            {
                break
            }
            _ => continue,
        }
    }
    assert_eq!(
        bridge.bash.transfer().await,
        Err(tools::TransferError::NoActiveSpawnedBash)
    );

    // Timeout test
    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(std::env::temp_dir(), cancel).with_call_id("call-timeout-1");
    let res = bash_tool
        .run(
            &ctx,
            tools::implementations::bash::BashArgs {
                command: "sleep 30".into(),
                description: None,
                timeout: Some(50),
                block_until_ms: None,
            },
        )
        .await;
    assert!(!res.ok);
    let mut saw_spawned = false;
    let mut saw_cleared = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            tools::TaskLifecycleEvent::ForegroundSpawned { call_id }
                if call_id == "call-timeout-1" =>
            {
                saw_spawned = true;
            }
            tools::TaskLifecycleEvent::ForegroundCleared { call_id }
                if call_id == "call-timeout-1" =>
            {
                saw_cleared = true;
            }
            _ => {}
        }
    }
    assert!(saw_spawned, "timeout bash must emit ForegroundSpawned");
    assert!(saw_cleared, "timeout bash must emit ForegroundCleared");
    assert_eq!(
        bridge.bash.transfer().await,
        Err(tools::TransferError::NoActiveSpawnedBash)
    );
}

#[tokio::test]
async fn foreground_only_bash_runs_foreground_and_rejects_background_transfer() {
    let bridge = ToolBridge::mvp().with_can_background_bash(false);
    assert!(!bridge.can_background_bash());
    let out = bridge
        .call(
            test_ctx(),
            "bash",
            serde_json::json!({"command": "echo fg_ok"}),
            "c-fg-only",
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.prompt_text.contains("fg_ok"), "{}", out.prompt_text);

    let bg = bridge
        .call(
            test_ctx(),
            "bash",
            serde_json::json!({"command": "echo no_bg", "block_until_ms": 50}),
            "c-fg-no-bg",
        )
        .await;
    assert!(!bg.ok);
    assert!(bg.prompt_text.contains("disabled"), "{}", bg.prompt_text);

    assert_eq!(
        bridge.bash.transfer().await,
        Err(tools::TransferError::Other(
            "background bash is disabled for this role".into()
        ))
    );
}

#[tokio::test]
async fn concurrent_foreground_bashes_track_independently_and_gate_transfer() {
    let registry = std::sync::Arc::new(tools::BashRegistry::new());
    let (sink, mut rx) = tools::TaskEventSink::channel();
    registry.set_event_sink(sink);

    let (mut rx1, guard1) = registry.register_foreground("call-1".into(), 101);
    let (mut rx2, guard2) = registry.register_foreground("call-2".into(), 102);

    assert_eq!(
        rx.recv().await,
        Some(tools::TaskLifecycleEvent::ForegroundSpawned {
            call_id: "call-1".into(),
        })
    );
    assert_eq!(
        rx.recv().await,
        Some(tools::TaskLifecycleEvent::ForegroundSpawned {
            call_id: "call-2".into(),
        })
    );

    let active = registry.active_calls();
    assert_eq!(active.len(), 2);
    assert!(active.contains(&"call-1".to_string()));
    assert!(active.contains(&"call-2".to_string()));

    let transfer_err = registry.transfer().await;
    assert!(
        matches!(transfer_err, Err(tools::TransferError::Other(_))),
        "expected TransferError::Other when multiple foreground bashes are active, got: {transfer_err:?}"
    );
    assert!(rx1.try_recv().is_err());
    assert!(rx2.try_recv().is_err());

    drop(guard1);
    assert_eq!(
        rx.recv().await,
        Some(tools::TaskLifecycleEvent::ForegroundCleared {
            call_id: "call-1".into(),
        })
    );
    assert_eq!(registry.active_calls(), vec!["call-2".to_string()]);

    let registry_for_transfer = std::sync::Arc::clone(&registry);
    let transfer_handle = tokio::spawn(async move { registry_for_transfer.transfer().await });

    let req = tokio::time::timeout(std::time::Duration::from_millis(200), rx2)
        .await
        .expect("call-2 should receive TransferRequest")
        .expect("transfer channel open");
    let _ = req.reply_to.send(Ok("task-2".into()));

    assert_eq!(transfer_handle.await.unwrap(), Ok("task-2".into()));
    registry.mark_transferred("call-2");
    assert_eq!(
        rx.recv().await,
        Some(tools::TaskLifecycleEvent::ForegroundCleared {
            call_id: "call-2".into(),
        })
    );
    let mut guard2 = guard2;
    guard2.mark_transferred();
    drop(guard2);
    assert!(registry.active_calls().is_empty());

    // Arm two concurrent cancellation slots and verify disarm + kill isolation.
    let (gen1, tok1) = registry.arm();
    let (gen2, tok2) = registry.arm();
    assert!(!tok1.is_cancelled());
    assert!(!tok2.is_cancelled());

    registry.disarm(gen1);
    assert!(!tok1.is_cancelled());
    assert!(!tok2.is_cancelled());

    registry.kill();
    assert!(!tok1.is_cancelled(), "disarmed slot must not be cancelled");
    assert!(tok2.is_cancelled(), "armed slot must be cancelled");

    registry.disarm(gen2);

    let (gen3, tok3) = registry.arm();
    let (gen4, tok4) = registry.arm();
    registry.kill();
    assert!(tok3.is_cancelled(), "both armed slots must be cancelled");
    assert!(tok4.is_cancelled(), "both armed slots must be cancelled");
    registry.disarm(gen3);
    registry.disarm(gen4);
}

#[tokio::test]
async fn clear_does_not_remove_finishing_entry_for_different_pgid() {
    let registry = std::sync::Arc::new(tools::BashRegistry::new());
    let (sink, mut rx) = tools::TaskEventSink::channel();
    registry.set_event_sink(sink);

    let (_tx_rx, guard1) = registry.register_foreground("call-1".into(), 101);
    assert_eq!(
        rx.recv().await,
        Some(tools::TaskLifecycleEvent::ForegroundSpawned {
            call_id: "call-1".into(),
        })
    );
    assert!(registry.mark_finishing("call-1"));

    // Clearing an unrelated pgid must leave call-1's Finishing entry intact.
    registry.clear(999);
    assert!(
        rx.try_recv().is_err(),
        "clear(999) must not emit ForegroundCleared for call-1"
    );
    assert_eq!(
        registry.transfer().await,
        Err(tools::TransferError::AlreadyFinishing),
        "call-1 must remain in Finishing state after clear(999)"
    );

    // Clearing matching pgid 101 removes call-1 and emits ForegroundCleared.
    registry.clear(101);
    assert_eq!(
        rx.recv().await,
        Some(tools::TaskLifecycleEvent::ForegroundCleared {
            call_id: "call-1".into(),
        })
    );
    assert_eq!(
        registry.transfer().await,
        Err(tools::TransferError::NoActiveSpawnedBash)
    );

    drop(guard1);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn transfer_all_moves_all_concurrent_foreground_bashes_and_keeps_overflow_on_capacity_full() {
    let registry = std::sync::Arc::new(tools::BashRegistry::new());
    let (sink, _rx) = tools::TaskEventSink::channel();
    registry.set_event_sink(sink);

    // 1. Multiple concurrent foreground bashes all succeed via transfer_all.
    let (mut rx1, mut guard1) = registry.register_foreground("call-1".into(), 201);
    let (rx2, mut guard2) = registry.register_foreground("call-2".into(), 202);
    let (rx3, mut guard3) = registry.register_foreground("call-3".into(), 203);

    let reg = std::sync::Arc::clone(&registry);
    let handle = tokio::spawn(async move { reg.transfer_all().await });

    let req1 = rx1.try_recv().ok();
    let req1 = match req1 {
        Some(r) => r,
        None => tokio::time::timeout(std::time::Duration::from_millis(200), rx1)
            .await
            .unwrap()
            .unwrap(),
    };
    registry.mark_transferred("call-1");
    guard1.mark_transferred();
    let _ = req1.reply_to.send(Ok("task-1".into()));

    let req2 = tokio::time::timeout(std::time::Duration::from_millis(200), rx2)
        .await
        .unwrap()
        .unwrap();
    registry.mark_transferred("call-2");
    guard2.mark_transferred();
    let _ = req2.reply_to.send(Ok("task-2".into()));

    let req3 = tokio::time::timeout(std::time::Duration::from_millis(200), rx3)
        .await
        .unwrap()
        .unwrap();
    registry.mark_transferred("call-3");
    guard3.mark_transferred();
    let _ = req3.reply_to.send(Ok("task-3".into()));

    let outcome = handle.await.unwrap().expect("transfer_all must succeed");
    assert_eq!(
        outcome,
        tools::BackgroundTransferOutcome {
            task_ids: vec!["task-1".into(), "task-2".into(), "task-3".into()],
            remaining_foreground: 0,
            failure_reason: None,
        }
    );
    drop(guard1);
    drop(guard2);
    drop(guard3);

    // 2. Partial capacity full + naturally finishing sibling: no whole-batch rollback.
    let (rx_a, mut guard_a) = registry.register_foreground("call-a".into(), 301);
    let (rx_b, guard_b) = registry.register_foreground("call-b".into(), 302);
    let (rx_c, guard_c) = registry.register_foreground("call-c".into(), 303);

    let reg2 = std::sync::Arc::clone(&registry);
    let handle2 = tokio::spawn(async move { reg2.transfer_all().await });

    let req_a = tokio::time::timeout(std::time::Duration::from_millis(200), rx_a)
        .await
        .unwrap()
        .unwrap();
    // Simulate call-b finishing naturally while call-a is transferring.
    drop(rx_b);
    drop(guard_b);
    registry.mark_transferred("call-a");
    guard_a.mark_transferred();
    let _ = req_a.reply_to.send(Ok("task-a".into()));

    let req_c = tokio::time::timeout(std::time::Duration::from_millis(200), rx_c)
        .await
        .unwrap()
        .unwrap();
    let (_new_tx_c, _new_rx_c) = tokio::sync::oneshot::channel();
    registry.rollback_transfer("call-c", 303, _new_tx_c);
    let _ = req_c.reply_to.send(Err(tools::TransferError::CapacityFull(
        "Maximum active background tasks (32) reached".into(),
    )));

    let partial = handle2.await.unwrap().expect("partial outcome");
    assert_eq!(partial.task_ids, vec!["task-a".to_string()]);
    assert_eq!(partial.remaining_foreground, 1);
    assert!(
        partial
            .failure_reason
            .as_deref()
            .is_some_and(|s| s.contains("32")),
        "{partial:?}"
    );
    assert_eq!(registry.active_calls(), vec!["call-c".to_string()]);

    drop(guard_a);
    drop(guard_c);

    // 3. Disabled role fails fast.
    let disabled = std::sync::Arc::new(tools::BashRegistry::new());
    disabled.set_can_background_bash(false);
    assert_eq!(
        disabled.transfer_all().await,
        Err(tools::TransferError::Other(
            "background bash is disabled for this role".into()
        ))
    );

    // 4. Overlapping transfer_all calls serialize cleanly without splitting the batch.
    let reg_serial = std::sync::Arc::new(tools::BashRegistry::new());
    let (rx_s1, mut guard_s1) = reg_serial.register_foreground("call-s1".into(), 401);
    let (rx_s2, mut guard_s2) = reg_serial.register_foreground("call-s2".into(), 402);

    let reg_s_first = std::sync::Arc::clone(&reg_serial);
    let first_call = tokio::spawn(async move { reg_s_first.transfer_all().await });
    let req_s1 = tokio::time::timeout(std::time::Duration::from_millis(200), rx_s1)
        .await
        .unwrap()
        .unwrap();

    // Launch an overlapping second transfer_all while call-s1 is in Transferring state.
    let reg_s_second = std::sync::Arc::clone(&reg_serial);
    let second_call = tokio::spawn(async move { reg_s_second.transfer_all().await });
    tokio::task::yield_now().await;

    reg_serial.mark_transferred("call-s1");
    guard_s1.mark_transferred();
    let _ = req_s1.reply_to.send(Ok("task-s1".into()));

    let req_s2 = tokio::time::timeout(std::time::Duration::from_millis(200), rx_s2)
        .await
        .unwrap()
        .unwrap();
    reg_serial.mark_transferred("call-s2");
    guard_s2.mark_transferred();
    let _ = req_s2.reply_to.send(Ok("task-s2".into()));

    let first_outcome = first_call
        .await
        .unwrap()
        .expect("first transfer_all succeeds");
    assert_eq!(
        first_outcome.task_ids,
        vec!["task-s1".to_string(), "task-s2".to_string()]
    );
    assert_eq!(first_outcome.remaining_foreground, 0);

    let second_outcome = second_call.await.unwrap();
    assert!(
        matches!(
            second_outcome,
            Err(tools::TransferError::AlreadyTransferred
                | tools::TransferError::NoActiveSpawnedBash)
        ),
        "second serialized call must not steal items from the first batch: {second_outcome:?}"
    );
    drop(guard_s1);
    drop(guard_s2);
}
