use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use chat::rewind::{load_points, rewind_points_path, CheckpointTaint};
use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationResponse, ThinkingLevel, ToolCall,
};
use sampler::{
    scripted_handle, scripted_handle_with_limits, EndpointUpdate, SamplingEvent, ScriptedProbe,
    ScriptedResponse,
};
use serde_json::Value;
use shell::session::{
    ActorExitProbe, InjectTestPause, RewindTestHold, SessionEvent, SessionEventReceiver,
    ShutdownTestHold, TurnKey,
};
use shell::{
    definition_fingerprint, AgentHost, AgentInboxDrainer, AgentInboxDrainerSlot, AgentRecord,
    AgentTreeManager, AgentTreeManagerConfig, ChildConfigResolver, ChildSessionConfig,
    ChildSessionFactory, ConfigRef, ConfigSourceRef, CredentialRef, ExtensionOps, FollowUpRoute,
    PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings, PersistedSessionPolicy,
    ReloadConfigError, ReloadRequest, RouteSnapshot, SessionCommand, SessionHandle, SessionWiring,
    SpawnPause, SpawnRequest, SpawnTestGate, SubagentBoot, SubagentError, SubagentStore,
    TurnOutcome, AGENT_RECORD_VERSION, SUBAGENT_TAINT_REASON,
};
use skills::{DiscoveryRoots, SkillsConfig};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{
    canonicalize_nearest_existing, AgentControl, AgentPath, AgentStatus, AtomicPermission,
    FileOpLock, ForkTurns, PermissionDecision, PermissionGrant, PermissionHandle, SessionPolicy,
    WaitBounds, AGENT_COORDINATION_TOOLS,
};

const COORD_TOOLS: &[&str] = AGENT_COORDINATION_TOOLS;

const SECRET: &str = "sk-test-secret";
const QUERY_SECRET: &str = "query-secret-value";
const MCP_ENV_SECRET: &str = "mcp-env-secret";
const MCP_ARG_SECRET: &str = "mcp-arg-secret";
const MCP_HEADER_SECRET: &str = "mcp-header-secret";
const MCP_URL_SECRET: &str = "mcp-url-secret";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_session_boundaries() {
    assert_session_flags();
    lifecycle_shutdown_and_snapshot().await;
    submit_races_shutdown_returns_no_false_receipt().await;
    submit_during_rewind_or_compact_stays_queued().await;
    submit_during_cancel_is_cancelled().await;
    submit_after_exit_begins_is_shutdown().await;
    persisted_policy_round_trips_permission_rules().await;
    child_boot_preserves_parent_permission().await;
    child_slots_and_extensions_are_isolated().await;
    child_reload_config_preserves_source().await;
    child_snapshot_preserves_parallel_tool_calls().await;
}

/// Shutdown replies before the actor drops its history-writer clone.
/// The probe lock is released before the caller opens that file again.
async fn wait_history_writer_released(path: &Path) {
    let started = std::time::Instant::now();
    loop {
        match chat::SessionWriteLease::acquire(path) {
            Ok(lease) => {
                drop(lease);
                return;
            }
            Err(chat::ChatError::WriterActive) if started.elapsed() < Duration::from_secs(5) => {
                tokio::task::yield_now().await;
            }
            Err(error) => panic!("history writer did not release {path:?}: {error}"),
        }
    }
}

fn assert_session_flags() {
    let wiring = SessionWiring::new(protocol::ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ));
    assert!(wiring.subagents().subagents_enabled);
    assert!(!wiring.with_subagents(false).subagents().subagents_enabled);
}

async fn lifecycle_shutdown_and_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let permission = Arc::new(CountingPermission::new());
    let permission_handle: Arc<dyn PermissionHandle> = permission.clone();
    let lock = FileOpLock::new();
    let startup = route_snapshot(
        "startup",
        endpoint(
            "startup-model",
            "https://startup.example/v1",
            100_000,
            1_024,
            None,
        ),
        false,
        None,
    );
    let switched = secret_route();
    let live = Arc::new(Mutex::new(startup.clone()));
    let mut docs = shell::McpServerConfig::http(
        "docs",
        format!("http://user:{MCP_URL_SECRET}@127.0.0.1:9/mcp?key={MCP_URL_SECRET}"),
    );
    docs.args = vec![format!("--token={MCP_ARG_SECRET}")];
    docs.env.insert("API_TOKEN".into(), MCP_ENV_SECRET.into());
    docs.headers
        .insert("X-Api-Key".into(), MCP_HEADER_SECRET.into());
    let mut mcp_servers = BTreeMap::new();
    mcp_servers.insert("docs".into(), docs);
    let skills = SkillsConfig {
        enabled: true,
        paths: vec!["extra-skills".into()],
        ignore: Vec::new(),
        disabled: Vec::new(),
    };
    let user_skills = cwd.join("user-skills");
    let config_skills = cwd.join("config-skills");
    let wiring = SessionWiring::new(protocol::ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ))
    .with_route_catalog(
        vec![startup.clone(), switched.clone()],
        ThinkingLevel::Medium,
    )
    .with_route_slots(startup.clone(), live.clone())
    .with_active_route(startup)
    .with_policy(marker_policy(cwd.join("policy-root")))
    .with_skills(skills)
    .with_skill_roots(Some(user_skills.clone()), None, Some(config_skills.clone()))
    .with_mcp_servers(mcp_servers)
    .with_file_op_lock(lock.clone())
    .with_subagents(true);
    let chat = chat::ChatStateHandle::spawn(cwd.join("parent.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![completed("ok")]);
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        cwd.clone(),
        sampler,
        chat,
        permission_handle,
        wiring,
        Some(17),
    );
    assert!(FileOpLock::ptr_eq(
        &lock,
        &handle.file_op_lock().expect("parent lock")
    ));
    let outcome = prompt(&handle, "hello").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "ok".into()
        }
    );
    handle.set_auto_compact_threshold(42);
    handle
        .set_route("switched".into(), "switched-model".into())
        .await
        .unwrap();
    let snap = timeout(Duration::from_secs(2), handle.snapshot_for_subagent())
        .await
        .expect("snapshot reply")
        .expect("sampleable snapshot");
    assert_snapshot_matches_switch(&snap, &cwd, &user_skills, &config_skills);
    assert_spec_has_no_secrets(&snap.reload_spec);

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    handle.set_rewind_test_hold(Some(RewindTestHold {
        started: started.clone(),
        release: release.clone(),
    }));
    let (rewind_tx, rewind_rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: rewind_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("rewind started");
    let during = timeout(Duration::from_secs(2), handle.snapshot_for_subagent())
        .await
        .expect("snapshot during rewind")
        .expect("rewind select answers snapshot");
    assert_eq!(during.route.model_id, "switched-model");
    assert_eq!(during.route.route_name, "switched");
    assert_eq!(during.thinking_level, Some(ThinkingLevel::High));
    assert_ne!(during.route.model_id, "startup-model");
    release.notify_one();
    let report = timeout(Duration::from_secs(2), rewind_rx)
        .await
        .expect("rewind finished")
        .expect("rewind reply");
    assert_eq!(report.message, "rewound");

    let shutdown_started = Arc::new(Notify::new());
    let shutdown_release = Arc::new(Notify::new());
    handle.set_shutdown_test_hold(Some(ShutdownTestHold {
        started: shutdown_started.clone(),
        release: shutdown_release.clone(),
        fail_with: None,
    }));
    let handle = Arc::new(handle);
    let waiting = {
        let handle = Arc::clone(&handle);
        tokio::spawn(async move { handle.shutdown().await })
    };
    timeout(Duration::from_secs(2), shutdown_started.notified())
        .await
        .expect("cleanup started");
    assert!(!waiting.is_finished());
    shutdown_release.notify_one();
    let first = timeout(Duration::from_secs(2), waiting)
        .await
        .expect("shutdown joined")
        .expect("shutdown task");
    assert!(first.is_ok());
    assert!(handle.shutdown().await.is_ok());
    let rejected = handle.submit_prompt("after-exit".into());
    assert!(rejected.is_err());
    assert_eq!(rejected.unwrap_err(), "session actor closed");

    unsampleable_route_refuses_snapshot().await;
    cleanup_error_is_returned().await;
}

async fn unsampleable_route_refuses_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let startup = route_snapshot(
        "startup",
        endpoint(
            "startup-model",
            "https://startup.example/v1",
            100_000,
            1_024,
            None,
        ),
        false,
        None,
    );
    let beta = route_snapshot(
        "beta",
        endpoint(
            "beta-model",
            "https://beta.example/v1",
            222_000,
            2_048,
            None,
        ),
        false,
        None,
    );
    let live = Arc::new(Mutex::new(startup.clone()));
    let wiring = SessionWiring::new(protocol::ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ))
    .with_route_catalog(vec![startup.clone(), beta.clone()], ThinkingLevel::Medium)
    .with_route_slots(startup.clone(), live.clone())
    .with_active_route(startup);
    let chat = chat::ChatStateHandle::spawn(cwd.join("blocked.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(vec![completed("ok")]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        wiring,
    );
    let outcome = prompt(&handle, "first").await;
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    handle
        .set_route("beta".into(), "beta-model".into())
        .await
        .unwrap();
    probe.reject_endpoint_updates.store(true, Ordering::SeqCst);
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    let report = timeout(Duration::from_secs(2), rx)
        .await
        .expect("blocked rewind")
        .expect("rewind reply");
    assert_eq!(report.message, "rewound");
    let blocked = prompt(&handle, "blocked").await;
    assert_eq!(
        blocked,
        TurnOutcome::Error {
            message: "model switch failed".into()
        }
    );
    let refused = timeout(Duration::from_secs(2), handle.snapshot_for_subagent())
        .await
        .expect("snapshot reply")
        .expect_err("unsampleable route");
    assert_eq!(refused, "route is not sampleable");
    assert!(!refused.contains("startup-model"));
    let kept = live.lock().unwrap().clone();
    assert_eq!(kept.model_id, "beta-model");
    assert_ne!(kept.model_id, "startup-model");
    handle.shutdown().await.unwrap();
}

async fn cleanup_error_is_returned() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = chat::ChatStateHandle::spawn(cwd.join("cleanup.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(protocol::ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "startup-model",
        )),
    );
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    handle.set_shutdown_test_hold(Some(ShutdownTestHold {
        started,
        release: release.clone(),
        fail_with: Some("cleanup failed".into()),
    }));
    let pending = handle.shutdown();
    tokio::pin!(pending);
    release.notify_one();
    let result = timeout(Duration::from_secs(2), pending)
        .await
        .expect("cleanup shutdown");
    assert_eq!(result.unwrap_err(), "cleanup failed");
    assert_eq!(handle.shutdown().await.unwrap_err(), "cleanup failed");
}

async fn submit_races_shutdown_returns_no_false_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let chat = chat::ChatStateHandle::spawn(cwd.join("race.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(AtomicPermission::deny_by_default()),
        SessionWiring::new(protocol::ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "startup-model",
        )),
    );
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    handle.set_shutdown_test_hold(Some(ShutdownTestHold {
        started: started.clone(),
        release: release.clone(),
        fail_with: None,
    }));
    let handle = Arc::new(handle);
    let waiting = {
        let handle = Arc::clone(&handle);
        tokio::spawn(async move { handle.shutdown().await })
    };
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("shutdown parked in cleanup");
    let submitted = handle
        .submit_prompt("not-yet-queued".into())
        .expect("channel accepts the write");
    let mut accepted = submitted.accepted;
    assert!(
        poll_once(Pin::new(&mut accepted)).is_pending(),
        "accept receipt must wait until the actor enqueues"
    );
    release.notify_one();
    let shutdown_result = timeout(Duration::from_secs(2), waiting)
        .await
        .expect("race shutdown")
        .expect("task");
    assert!(shutdown_result.is_ok());
    let receipt = timeout(Duration::from_secs(2), accepted)
        .await
        .expect("receipt")
        .expect("actor answers");
    assert_eq!(receipt.unwrap_err(), "session shut down");
}

async fn submit_during_rewind_or_compact_stays_queued() {
    submit_during_rewind_stays_queued().await;
    submit_during_compact_stays_queued().await;
}

async fn submit_during_rewind_stays_queued() {
    let dir = tempfile::tempdir().unwrap();
    let (handle, probe) = scripted_session(
        dir.path(),
        "rewind.jsonl",
        vec![completed("ok"), completed("after-rewind")],
        None,
    )
    .await;
    let mut ev = handle.subscribe().unwrap();
    let first = prompt(&handle, "seed").await;
    assert!(matches!(first, TurnOutcome::Completed { .. }));
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    handle.set_rewind_test_hold(Some(RewindTestHold {
        started: started.clone(),
        release: release.clone(),
    }));
    let (rewind_tx, rewind_rx) = oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: rewind_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("rewind started");
    let submitted = handle
        .submit_prompt("during-rewind".into())
        .expect("channel");
    let prompt_id = submitted.prompt_id.clone();
    let mut completion = submitted.completion;
    let receipt = timeout(Duration::from_secs(2), submitted.accepted)
        .await
        .expect("rewind accept")
        .expect("actor");
    assert_eq!(receipt, Ok(prompt_id.clone()));
    assert!(
        stays_queued(&mut ev, &prompt_id).await,
        "rewind must enqueue the submit and must not start it"
    );
    assert!(
        poll_once(Pin::new(&mut completion)).is_pending(),
        "the queued submit must not finish while rewind runs"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    release.notify_one();
    let report = timeout(Duration::from_secs(2), rewind_rx)
        .await
        .expect("rewind finished")
        .expect("rewind reply");
    assert_eq!(report.message, "rewound");
    let outcome = timeout(Duration::from_secs(2), completion)
        .await
        .expect("queued submit")
        .expect("actor");
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after-rewind".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
    timeout(Duration::from_secs(2), handle.shutdown())
        .await
        .expect("shutdown")
        .expect("shutdown task");
}

async fn submit_during_compact_stays_queued() {
    let dir = tempfile::tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (handle, probe) = scripted_session(
        dir.path(),
        "compact.jsonl",
        vec![
            ScriptedResponse::Gated {
                started: started.clone(),
                release: release.clone(),
                events: vec![summary_event()],
            },
            completed("after-compact"),
        ],
        None,
    )
    .await;
    handle
        .push_item(ConversationItem::user("earlier question"))
        .await
        .unwrap();
    handle
        .push_item(ConversationItem::assistant(
            "earlier answer ".repeat(40),
            Vec::<ToolCall>::new(),
        ))
        .await
        .unwrap();
    let mut ev = handle.subscribe().unwrap();
    let (compact_tx, compact_rx) = oneshot::channel();
    handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: compact_tx,
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("compact sampling started");
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    let submitted = handle
        .submit_prompt("during-compact".into())
        .expect("channel");
    let prompt_id = submitted.prompt_id.clone();
    let mut completion = submitted.completion;
    let receipt = timeout(Duration::from_secs(2), submitted.accepted)
        .await
        .expect("compact accept")
        .expect("actor");
    assert_eq!(receipt, Ok(prompt_id.clone()));
    assert!(
        stays_queued(&mut ev, &prompt_id).await,
        "compact must enqueue the submit and must not start it"
    );
    assert!(
        poll_once(Pin::new(&mut completion)).is_pending(),
        "the queued submit must not finish while compact runs"
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    release.notify_one();
    let compact_result = timeout(Duration::from_secs(2), compact_rx)
        .await
        .expect("compact finished")
        .expect("actor");
    assert_eq!(compact_result, Ok(true));
    let outcome = timeout(Duration::from_secs(2), completion)
        .await
        .expect("queued submit")
        .expect("actor");
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "after-compact".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
    timeout(Duration::from_secs(2), handle.shutdown())
        .await
        .expect("shutdown")
        .expect("shutdown task");
}

async fn submit_during_cancel_is_cancelled() {
    submit_during_running_cancel_is_cancelled().await;
    submit_during_cancel_completion_is_cancelled().await;
}

async fn submit_during_running_cancel_is_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let pause_at = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let (handle, probe) = scripted_session(
        dir.path(),
        "cancel-running.jsonl",
        vec![completed("next-ok")],
        None,
    )
    .await;
    handle.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: None,
        after_empty_lease: Some(pause_at.clone()),
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let mut ev = handle.subscribe().unwrap();
    let running = send_prompt(&handle, "R", "running");
    timeout(Duration::from_secs(2), pause_at.notified())
        .await
        .expect("worker paused before sampling");
    let (cancel_tx, cancel_rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    let submitted = handle
        .submit_prompt("during-cancel".into())
        .expect("channel");
    let prompt_id = submitted.prompt_id.clone();
    let receipt = timeout(Duration::from_secs(2), submitted.accepted)
        .await
        .expect("cancel accept")
        .expect("actor");
    assert_eq!(receipt.unwrap_err(), "cancelled");
    let outcome = timeout(Duration::from_secs(2), submitted.completion)
        .await
        .expect("cancel completion before the worker resumes")
        .expect("actor");
    assert_eq!(outcome, TurnOutcome::Cancelled);
    assert!(!saw_prompt_started(&mut ev, &prompt_id));
    resume.notify_one();
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("cancel ack")
        .expect("actor");
    assert_eq!(
        timeout(Duration::from_secs(2), running)
            .await
            .expect("running prompt")
            .expect("actor"),
        TurnOutcome::Cancelled
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 0);
    assert!(!saw_prompt_started(&mut ev, &prompt_id));
    handle.set_inject_test_pause(None);
    let next = prompt(&handle, "next").await;
    assert_eq!(
        next,
        TurnOutcome::Completed {
            final_text: "next-ok".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    assert!(!saw_prompt_started(&mut ev, &prompt_id));
    timeout(Duration::from_secs(2), handle.shutdown())
        .await
        .expect("shutdown")
        .expect("shutdown task");
}

async fn submit_during_cancel_completion_is_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let after_usage = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let (handle, probe) = scripted_session(
        dir.path(),
        "cancel-completion.jsonl",
        vec![
            ScriptedResponse::Gated {
                started: started.clone(),
                release: Arc::new(Notify::new()),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("unused", Vec::<ToolCall>::new()),
                }],
            },
            completed("next-ok"),
        ],
        None,
    )
    .await;
    let mut ev = handle.subscribe().unwrap();
    let running = send_prompt(&handle, "R", "running");
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("running sample started");
    handle.set_inject_test_pause(Some(InjectTestPause {
        after_lease: None,
        after_persist: None,
        after_empty_lease: None,
        after_usage: Some(after_usage.clone()),
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let (cancel_tx, cancel_rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    timeout(Duration::from_secs(2), after_usage.notified())
        .await
        .expect("completion paused after usage");
    let mut submitted = handle
        .submit_prompt("during-cancel-ack".into())
        .expect("channel");
    let prompt_id = submitted.prompt_id.clone();
    assert!(
        poll_once(Pin::new(&mut submitted.accepted)).is_pending(),
        "the accept receipt waits until the cancel episode absorbs the mailbox"
    );
    resume.notify_one();
    let receipt = timeout(Duration::from_secs(2), submitted.accepted)
        .await
        .expect("absorbed accept")
        .expect("actor");
    assert_eq!(receipt.unwrap_err(), "cancelled");
    let outcome = timeout(Duration::from_secs(2), submitted.completion)
        .await
        .expect("absorbed completion")
        .expect("actor");
    assert_eq!(outcome, TurnOutcome::Cancelled);
    timeout(Duration::from_secs(2), cancel_rx)
        .await
        .expect("cancel ack")
        .expect("actor");
    assert_eq!(
        timeout(Duration::from_secs(2), running)
            .await
            .expect("running prompt")
            .expect("actor"),
        TurnOutcome::Cancelled
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 1);
    assert!(!saw_prompt_started(&mut ev, &prompt_id));
    handle.set_inject_test_pause(None);
    let next = prompt(&handle, "next").await;
    assert_eq!(
        next,
        TurnOutcome::Completed {
            final_text: "next-ok".into()
        }
    );
    assert_eq!(probe.submits.load(Ordering::SeqCst), 2);
    assert!(!saw_prompt_started(&mut ev, &prompt_id));
    timeout(Duration::from_secs(2), handle.shutdown())
        .await
        .expect("shutdown")
        .expect("shutdown task");
}

async fn submit_after_exit_begins_is_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let started = Arc::new(Notify::new());
    let release_sample = Arc::new(Notify::new());
    let after_lease = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let (handle, _) = scripted_session(
        dir.path(),
        "exit-window.jsonl",
        vec![ScriptedResponse::Gated {
            started: started.clone(),
            release: release_sample.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("draft", Vec::<ToolCall>::new()),
            }],
        }],
        None,
    )
    .await;
    handle.set_inject_test_pause(Some(InjectTestPause {
        after_lease: Some(after_lease.clone()),
        after_persist: None,
        after_empty_lease: None,
        after_usage: None,
        after_config_commit: None,
        resume: resume.clone(),
    }));
    let mut ev = handle.subscribe().unwrap();
    let _running = send_prompt(&handle, "A", "first");
    timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("sample started");
    let key = running_key(&mut ev, "A").await;
    let _steer = send_steer(&handle, "S", "steer-me", key);
    assert!(timeout(Duration::from_secs(2), async {
        loop {
            let event = ev.recv().await.expect("event channel");
            if let SessionEvent::PromptQueueState { queued, .. } = event {
                if queued.iter().any(|row| row.prompt_id == "S" && row.inject) {
                    return true;
                }
            }
        }
    })
    .await
    .expect("steer queued"));
    release_sample.notify_one();
    timeout(Duration::from_secs(2), after_lease.notified())
        .await
        .expect("lease held");
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    handle.send(SessionCommand::ConfirmShutdown {
        respond_to: shutdown_tx,
    });
    let submitted = handle.submit_prompt("during-exit".into()).expect("channel");
    let prompt_id = submitted.prompt_id.clone();
    let receipt = timeout(Duration::from_secs(2), submitted.accepted)
        .await
        .expect("exit accept")
        .expect("actor");
    assert_eq!(receipt.unwrap_err(), "session shut down");
    let outcome = timeout(Duration::from_secs(2), submitted.completion)
        .await
        .expect("exit completion")
        .expect("actor");
    assert_eq!(outcome, TurnOutcome::Cancelled);
    assert!(!saw_prompt_queued(&mut ev, &prompt_id));
    resume.notify_one();
    let shutdown_result = timeout(Duration::from_secs(2), shutdown_rx)
        .await
        .expect("shutdown finished")
        .expect("actor");
    assert!(shutdown_result.is_ok());
    assert!(!saw_prompt_queued(&mut ev, &prompt_id));
    assert!(!saw_prompt_started(&mut ev, &prompt_id));
}

async fn persisted_policy_round_trips_permission_rules() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let root = cwd.join("writes");
    let rules = vec![
        tools::PermissionRule {
            action: tools::RuleAction::Deny,
            tool: tools::RuleTool::Read,
            pattern: Some("**/.env".into()),
        },
        tools::PermissionRule {
            action: tools::RuleAction::Ask,
            tool: tools::RuleTool::Bash,
            pattern: Some("rm *".into()),
        },
    ];
    let policy = tools::SessionPolicy {
        policy: tools::PermissionPolicy::compile(&rules).unwrap(),
        writable_roots: vec![root.clone()],
        enforce_workspace_boundary: true,
        bash_enforcement: tools::BashEnforcement::RequireSandbox,
        sandbox_available: false,
    };
    let (handle, _) =
        scripted_session(dir.path(), "policy.jsonl", vec![], Some(policy.clone())).await;
    let expected_root = canonicalize_nearest_existing(&root).unwrap();
    let snap = timeout(Duration::from_secs(2), handle.snapshot_for_subagent())
        .await
        .expect("snapshot")
        .expect("sampleable");
    assert_eq!(snap.policy.policy.source_rules(), rules);
    assert_eq!(snap.policy.writable_roots, vec![expected_root.clone()]);
    assert_eq!(
        snap.policy.bash_enforcement,
        tools::BashEnforcement::RequireSandbox
    );
    let encoded = serde_json::to_string(&snap.reload_spec.policy).unwrap();
    assert!(encoded.contains("**/.env"));
    assert!(encoded.contains("rm *"));
    assert!(encoded.contains("require_sandbox"));
    for secret in [SECRET, QUERY_SECRET, MCP_ENV_SECRET] {
        assert!(!encoded.contains(secret), "{secret} leaked into {encoded}");
    }
    let decoded: PersistedSessionPolicy = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.rules, rules);
    assert_eq!(decoded.writable_roots, vec![expected_root.clone()]);
    let restored = decoded.to_policy().expect("rules rebuild");
    assert_eq!(restored.policy.source_rules(), rules);
    assert_eq!(restored.writable_roots, vec![expected_root]);
    assert!(restored.enforce_workspace_boundary);
    assert_eq!(
        restored.bash_enforcement,
        tools::BashEnforcement::RequireSandbox
    );
    assert!(!restored.sandbox_available);
    assert!(matches!(
        restored
            .policy
            .evaluate(&tools::ToolAccess::Read(Some(cwd.join(".env"))), &cwd),
        Some(tools::PolicyVerdict::Deny(_))
    ));
    let ask = restored
        .policy
        .evaluate(&tools::ToolAccess::Bash("rm -rf /tmp/x".into()), &cwd);
    assert!(matches!(ask, Some(tools::PolicyVerdict::Ask(_))));
    timeout(Duration::from_secs(2), handle.shutdown())
        .await
        .expect("shutdown")
        .expect("shutdown task");
}

async fn scripted_session(
    dir: &std::path::Path,
    name: &str,
    scripts: Vec<ScriptedResponse>,
    policy: Option<tools::SessionPolicy>,
) -> (SessionHandle, ScriptedProbe) {
    let cwd = dir.to_path_buf();
    let chat = chat::ChatStateHandle::spawn(cwd.join(name), "sys".into())
        .await
        .unwrap();
    let (sampler, probe) = scripted_handle(scripts);
    let mut wiring = SessionWiring::new(protocol::ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ));
    if let Some(policy) = policy {
        wiring = wiring.with_policy(policy);
    }
    let handle = AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(tools::AtomicPermission::deny_by_default()),
        wiring,
    );
    (handle, probe)
}

fn send_prompt(handle: &SessionHandle, id: &str, text: &str) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: id.into(),
        text: text.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
    });
    rx
}

fn send_steer(
    handle: &SessionHandle,
    id: &str,
    text: &str,
    expected_target: TurnKey,
) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: id.into(),
        text: text.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::SteerCurrent { expected_target },
        respond_to: tx,
    });
    rx
}

async fn running_key(ev: &mut SessionEventReceiver, prompt_id: &str) -> TurnKey {
    timeout(Duration::from_secs(2), async {
        loop {
            let event = ev.recv().await.expect("event channel");
            if let SessionEvent::PromptQueueState {
                running_key: Some(key),
                ..
            } = event
            {
                if key.prompt_id == prompt_id {
                    return key;
                }
            }
        }
    })
    .await
    .expect("running key")
}

async fn stays_queued(ev: &mut SessionEventReceiver, prompt_id: &str) -> bool {
    timeout(Duration::from_secs(2), async {
        loop {
            let event = ev.recv().await.expect("event channel");
            match event {
                SessionEvent::PromptStarted {
                    prompt_id: started, ..
                } if started == prompt_id => {
                    return false;
                }
                SessionEvent::PromptQueueState {
                    running_prompt_id,
                    queued,
                    ..
                } if running_prompt_id.is_none()
                    && queued.iter().any(|row| row.prompt_id == prompt_id) =>
                {
                    return true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("queue observation")
}

fn saw_prompt_started(ev: &mut SessionEventReceiver, prompt_id: &str) -> bool {
    let mut saw = false;
    while let Ok(event) = ev.try_recv() {
        if let SessionEvent::PromptStarted {
            prompt_id: started, ..
        } = event
        {
            if started == prompt_id {
                saw = true;
            }
        }
    }
    saw
}

fn saw_prompt_queued(ev: &mut SessionEventReceiver, prompt_id: &str) -> bool {
    let mut saw = false;
    while let Ok(event) = ev.try_recv() {
        match event {
            SessionEvent::PromptQueued {
                prompt_id: queued, ..
            } if queued == prompt_id => {
                saw = true;
            }
            SessionEvent::PromptQueueState { queued, .. } => {
                if queued.iter().any(|row| row.prompt_id == prompt_id) {
                    saw = true;
                }
            }
            SessionEvent::PromptStarted {
                prompt_id: started, ..
            } if started == prompt_id => {
                saw = true;
            }
            _ => {}
        }
    }
    saw
}

fn summary_event() -> SamplingEvent {
    let body = format!(
        "<summary>\n{}\n</summary>",
        sampler::scripted::summary_body(520)
    );
    SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(body, Vec::<ToolCall>::new()),
    }
}

async fn child_boot_preserves_parent_permission() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let parent_path = cwd.join("parent.jsonl");
    std::fs::write(&parent_path, "").unwrap();
    let permission = Arc::new(CountingPermission::new());
    let permission_handle: Arc<dyn PermissionHandle> = permission.clone();
    let factory = ChildSessionFactory::new(permission_handle.clone(), dir.path().join("children"))
        .with_sampler_factory(|_| scripted_handle(vec![]).0);
    let mut children = Vec::new();
    for (idx, mode) in ["default", "accept_edits", "auto", "bypass_permissions"]
        .into_iter()
        .enumerate()
    {
        let config = plain_child_config(cwd.clone(), mode, BTreeMap::new());
        let (child, _spawned) = factory
            .create(spawn_req(
                config,
                parent_path.clone(),
                &format!("perm_{idx}"),
            ))
            .await
            .expect("child");
        children.push(child);
    }
    assert_eq!(permission.bypass_sets(), 0);
    assert_eq!(permission.accept_sets(), 0);
    assert_eq!(permission.auto_sets(), 0);
    assert!(!permission.bypass());
    assert!(!permission.accept_edits());
    assert!(!permission.auto_approve());
    permission.set_accept_edits(true);
    for child in &children {
        assert!(child.permission().accept_edits());
        assert!(!child.permission().bypass());
        assert!(!child.permission().auto_approve());
    }
    permission.set_auto_approve(true);
    for child in &children {
        assert!(child.permission().auto_approve());
    }
    permission.set_bypass(true);
    for child in &children {
        assert!(child.permission().bypass());
    }
    assert_eq!(permission.bypass_sets(), 1);
    assert_eq!(permission.accept_sets(), 1);
    assert_eq!(permission.auto_sets(), 1);
    for child in &children {
        child.permission().set_bypass(false);
        child.permission().set_accept_edits(false);
        child.permission().set_auto_approve(false);
    }
    assert_eq!(permission.bypass_sets(), 1);
    assert_eq!(permission.accept_sets(), 1);
    assert_eq!(permission.auto_sets(), 1);
    assert!(permission.bypass());
    assert!(!permission.accept_edits());
    assert!(!permission.auto_approve());
    for child in children {
        child.shutdown().await.unwrap();
    }
}

async fn child_slots_and_extensions_are_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let permission = Arc::new(CountingPermission::new());
    let permission_handle: Arc<dyn PermissionHandle> = permission.clone();
    let lock = FileOpLock::new();
    let parent_ops = ExtensionOps::disabled();
    parent_ops.mark_dirty();
    let startup = route_snapshot(
        "startup",
        endpoint(
            "startup-model",
            "https://startup.example/v1",
            100_000,
            1_024,
            None,
        ),
        false,
        None,
    );
    let later = route_snapshot(
        "later",
        endpoint(
            "later-model",
            "https://later.example/v1",
            333_000,
            3_072,
            None,
        ),
        false,
        None,
    );
    let live = Arc::new(Mutex::new(startup.clone()));
    let mut parent_mcp = BTreeMap::new();
    parent_mcp.insert("docs".into(), shell::McpServerConfig::stdio("docs", "echo"));
    let wiring = SessionWiring::new(protocol::ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ))
    .with_route_catalog(vec![startup.clone(), later.clone()], ThinkingLevel::Medium)
    .with_route_slots(startup.clone(), live.clone())
    .with_active_route(startup)
    .with_extension_ops(parent_ops.clone())
    .with_mcp_servers(parent_mcp)
    .with_file_op_lock(lock.clone());
    let parent_path = cwd.join("parent.jsonl");
    let chat = chat::ChatStateHandle::spawn(parent_path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let parent = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        permission_handle.clone(),
        wiring,
    );
    assert!(parent.extensions().same_runtime(&parent.extensions()));
    assert!(!parent.extension_snapshot().dirty);

    let factory = ChildSessionFactory::new(permission_handle, dir.path().join("children"))
        .with_sampler_factory(|_| scripted_handle(vec![]).0);
    let (empty_child, _) = factory
        .create(spawn_req(
            plain_child_config(cwd.clone(), "bypass_permissions", BTreeMap::new()),
            parent_path.clone(),
            "empty_child",
        ))
        .await
        .unwrap();
    assert!(!empty_child.extensions().same_runtime(&parent_ops));
    assert!(!empty_child.extension_snapshot().dirty);
    assert!(empty_child.mcp_status().is_empty());
    let empty_child_lock = empty_child.file_op_lock().expect("child lock");
    assert!(!FileOpLock::ptr_eq(&lock, &empty_child_lock));
    let child_slot = empty_child.live_route_slot().expect("child route slot");
    assert!(!Arc::ptr_eq(&live, &child_slot));
    assert_eq!(child_slot.lock().unwrap().model_id, "child-model");

    let mut child_mcp = BTreeMap::new();
    child_mcp.insert(
        "docs".into(),
        shell::McpServerConfig::stdio("docs", "child-echo"),
    );
    let (busy_child, _) = factory
        .create(spawn_req(
            plain_child_config(cwd.clone(), "accept_edits", child_mcp),
            parent_path.clone(),
            "busy_child",
        ))
        .await
        .unwrap();
    let busy_child_lock = busy_child.file_op_lock().expect("busy child lock");
    assert!(!FileOpLock::ptr_eq(&empty_child_lock, &busy_child_lock));
    assert!(!busy_child.extensions().same_runtime(&parent.extensions()));
    assert!(!busy_child.mcp_status().is_empty());
    assert!(!parent.mcp_status().is_empty());
    parent
        .set_route("later".into(), "later-model".into())
        .await
        .unwrap();
    assert_eq!(live.lock().unwrap().model_id, "later-model");
    assert_eq!(child_slot.lock().unwrap().model_id, "child-model");
    assert_eq!(permission.bypass_sets(), 0);
    assert_eq!(permission.accept_sets(), 0);

    let saved = plain_child_config(cwd, "default", BTreeMap::new());
    let (created, spawned) = factory
        .create(spawn_req(saved.clone(), parent_path, "keep_child"))
        .await
        .unwrap();
    let path = created.session_path();
    let id = created.session_id();
    created
        .push_item(ConversationItem::user("keep-this-transcript"))
        .await
        .unwrap();
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(before.contains("keep-this-transcript"));
    created.shutdown().await.unwrap();
    created.shutdown_history().await.unwrap();
    let reloaded = factory
        .reload(ReloadRequest {
            pending_task_cache_key: None,
            config: spawned.config,
            origins: Default::default(),
            session_path: path.clone(),
            root_session_id: "root-test".into(),
            parent_session_id: "root-test".into(),
            session_id: id.clone(),
            agent_path: "/root/keep_child".into(),
            role_catalog: agent::RoleCatalog::builtin(),
            shared_role_catalog: None,
            live_root_policy: None,
            caller_taint: None,
            inbox_drainer: None,
            waiting_counter: None,
            waiting_notifier: None,
            child_control_slot: None,
        })
        .await
        .unwrap();
    assert_eq!(reloaded.session_id(), id);
    assert_eq!(reloaded.session_path(), path);
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.contains("keep-this-transcript"));
    assert!(after.len() >= before.len());
    let jsonl_count = std::fs::read_dir(dir.path().join("children"))
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .ok()
                .and_then(|entry| entry.path().extension().map(|ext| ext == "jsonl"))
                .unwrap_or(false)
        })
        .count();
    assert_eq!(jsonl_count, 3);
    let items = reloaded.items().await.unwrap();
    assert!(items.iter().any(|item| matches!(
        item,
        ConversationItem::User(user) if user.content == "keep-this-transcript"
    )));
    let kept = reloaded.live_route_slot().unwrap();
    assert_eq!(kept.lock().unwrap().model_id, "child-model");
    assert_ne!(kept.lock().unwrap().model_id, "later-model");

    empty_child.shutdown().await.unwrap();
    busy_child.shutdown().await.unwrap();
    reloaded.shutdown().await.unwrap();
    parent.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_tools_are_not_blocked_by_parent_tool_lock() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let permission = Arc::new(CountingPermission::new());
    let permission_handle: Arc<dyn PermissionHandle> = permission.clone();
    let lock = FileOpLock::new();
    let startup = route_snapshot(
        "startup",
        endpoint(
            "startup-model",
            "https://startup.example/v1",
            100_000,
            1_024,
            None,
        ),
        false,
        None,
    );
    let live = Arc::new(Mutex::new(startup.clone()));
    let wiring = SessionWiring::new(protocol::ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ))
    .with_route_catalog(vec![startup.clone()], ThinkingLevel::Medium)
    .with_route_slots(startup.clone(), live)
    .with_active_route(startup)
    .with_file_op_lock(lock.clone());
    let parent_path = cwd.join("parent.jsonl");
    let chat = chat::ChatStateHandle::spawn(parent_path.clone(), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let parent = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        permission_handle.clone(),
        wiring,
    );

    let factory = ChildSessionFactory::new(permission_handle, dir.path().join("children"))
        .with_sampler_factory(|_| scripted_handle(vec![]).0);

    let _parent_excl = parent.file_op_lock().unwrap().wait_for_exclusive().await;

    let (child, _) = factory
        .create(spawn_req(
            plain_child_config(cwd, "default", BTreeMap::new()),
            parent_path,
            "lock_child",
        ))
        .await
        .unwrap();

    let child_lock = child.file_op_lock().expect("child lock");
    let child_exclusive = timeout(Duration::from_millis(100), child_lock.wait_for_exclusive())
        .await
        .expect("child exclusive lock acquisition did not time out");
    drop(child_exclusive);

    let _child_path = timeout(
        Duration::from_millis(100),
        child_lock.wait_for_path("child.txt"),
    )
    .await
    .expect("child path lock acquisition did not time out");

    child.shutdown().await.unwrap();
    parent.shutdown().await.unwrap();
}

async fn child_reload_config_preserves_source() {
    let raw = format!("api_key = \"{SECRET}\"\napi_key_env = \"SUBAGENT_TEST_TOKEN\"\n");
    let revision = definition_fingerprint(&raw);
    assert_eq!(revision, definition_fingerprint(&raw));
    assert_eq!(revision.len(), 64);
    assert!(revision.chars().all(|ch| ch.is_ascii_hexdigit()));
    assert_eq!(revision, revision.to_ascii_lowercase());
    assert!(!revision.contains(SECRET));
    assert_ne!(definition_fingerprint("other"), revision);

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("provider.toml");
    std::fs::write(&source, &raw).unwrap();
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let secrets = [
        SECRET,
        QUERY_SECRET,
        MCP_ENV_SECRET,
        MCP_ARG_SECRET,
        MCP_HEADER_SECRET,
        MCP_URL_SECRET,
    ];
    let config = secret_child_config(cwd, source.clone(), revision.clone());
    let body = serde_json::to_string(&config.reload_spec).unwrap();
    let disk = dir.path().join("reload-spec.json");
    std::fs::write(&disk, &body).unwrap();
    let stored = std::fs::read_to_string(&disk).unwrap();
    assert_eq!(stored, body);
    for secret in secrets {
        assert!(
            !stored.contains(secret),
            "{secret} leaked into reload spec: {stored}"
        );
    }
    assert!(stored.contains(&revision));
    assert!(stored.contains("switched.example"));
    let parsed: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(parsed["version"], AGENT_RECORD_VERSION);
    assert_no_secret_revisions(&parsed, &secrets);
    assert!(!stored.contains("Bearer sk-test-secret"));
    assert!(!stored.contains("child-echo"));

    let resolver = FakeResolver {
        original: config.clone(),
        revision: revision.clone(),
        source: source.clone(),
        credentials: Mutex::new(BTreeMap::from([("SUBAGENT_TEST_TOKEN".into(), true)])),
    };
    let rebuilt = resolver.resolve(&config.reload_spec).await.unwrap();
    assert_eq!(rebuilt.route.model_id, "switched-model");
    assert_ne!(rebuilt.route.model_id, "parent-current-model");
    assert_eq!(rebuilt.route.endpoint.context_window, 123_456);
    assert_eq!(rebuilt.route.endpoint.max_completion_tokens, 4_096);
    assert_eq!(rebuilt.route.endpoint.api_key.as_deref(), Some(SECRET));
    assert_eq!(rebuilt.thinking_level, Some(ThinkingLevel::High));
    assert!(rebuilt.policy.enforce_workspace_boundary);
    assert_eq!(
        rebuilt.policy.writable_roots,
        vec![dir.path().join("project").join("writes")]
    );
    assert_eq!(rebuilt.skills.paths, vec!["skills/kept".to_string()]);
    assert_eq!(
        rebuilt.mcp_servers["docs"]
            .env
            .get("API_TOKEN")
            .map(String::as_str),
        Some(MCP_ENV_SECRET)
    );
    assert_eq!(
        rebuilt.mcp_servers["docs"].args,
        vec![format!("--token={MCP_ARG_SECRET}")]
    );
    assert_eq!(rebuilt.max_turns, 100);
    assert_eq!(rebuilt.auto_compact_threshold_percent, 42);

    let mut changed = config.reload_spec.clone();
    changed.provider.revision = definition_fingerprint("edited definition");
    assert_eq!(
        resolver.resolve(&changed).await.unwrap_err(),
        ReloadConfigError::ConfigChanged
    );
    let mut missing = config.reload_spec.clone();
    missing.provider.source = ConfigSourceRef::File {
        path: dir.path().join("gone.toml"),
    };
    assert_eq!(
        resolver.resolve(&missing).await.unwrap_err(),
        ReloadConfigError::SourceMissing
    );
    let mut creds = config.reload_spec.clone();
    creds.credential_refs = vec![CredentialRef::Env {
        name: "MISSING_SUBAGENT_TOKEN".into(),
    }];
    assert_eq!(
        resolver.resolve(&creds).await.unwrap_err(),
        ReloadConfigError::CredentialMissing
    );
    let mut unavailable = config.reload_spec.clone();
    unavailable.credential_refs = vec![CredentialRef::Unavailable];
    assert_eq!(
        resolver.resolve(&unavailable).await.unwrap_err(),
        ReloadConfigError::CredentialMissing
    );
    let mut ephemeral = config.reload_spec.clone();
    ephemeral.provider.source = ConfigSourceRef::Ephemeral;
    assert_eq!(
        resolver.resolve(&ephemeral).await.unwrap_err(),
        ReloadConfigError::EphemeralConfig
    );
    for (error, text) in [
        (ReloadConfigError::SourceMissing, "\"source_missing\""),
        (ReloadConfigError::ConfigChanged, "\"config_changed\""),
        (
            ReloadConfigError::CredentialMissing,
            "\"credential_missing\"",
        ),
        (ReloadConfigError::EphemeralConfig, "\"ephemeral_config\""),
    ] {
        let encoded = serde_json::to_string(&error).unwrap();
        assert_eq!(encoded, text);
        assert_eq!(error.as_str(), &text[1..text.len() - 1]);
        for secret in secrets {
            assert!(!encoded.contains(secret));
        }
    }
}

async fn child_snapshot_preserves_parallel_tool_calls() {
    let mut route = secret_route();
    route.parallel_tool_calls = Some(false);
    let persisted = PersistedRouteSettings::from_route(&route, None);
    assert_eq!(persisted.parallel_tool_calls, Some(false));

    let json = serde_json::to_string(&persisted).unwrap();
    assert!(json.contains("\"parallel_tool_calls\":false"));
    let restored: PersistedRouteSettings = serde_json::from_str(&json).unwrap();
    assert_eq!(restored.parallel_tool_calls, Some(false));

    let json_absent = json.replace(",\"parallel_tool_calls\":false", "");
    let legacy: PersistedRouteSettings = serde_json::from_str(&json_absent).unwrap();
    assert_eq!(legacy.parallel_tool_calls, None);

    route.parallel_tool_calls = Some(true);
    let persisted_true = PersistedRouteSettings::from_route(&route, None);
    assert_eq!(persisted_true.parallel_tool_calls, Some(true));
}

fn assert_snapshot_matches_switch(
    snap: &ChildSessionConfig,
    cwd: &std::path::Path,
    user_skills: &std::path::Path,
    config_skills: &std::path::Path,
) {
    assert_eq!(
        snap.route.endpoint.base_url,
        format!("https://user:{SECRET}@switched.example/v1?api_key={SECRET}")
    );
    assert_eq!(snap.route.endpoint.api_key.as_deref(), Some(SECRET));
    assert_eq!(snap.route.endpoint.auth_scheme, AuthScheme::Bearer);
    assert_eq!(
        snap.route.endpoint.headers,
        vec![("Authorization".into(), format!("Bearer {SECRET}"))]
    );
    assert_eq!(
        snap.route.endpoint.query_params,
        vec![("token".into(), QUERY_SECRET.into())]
    );
    assert_eq!(snap.route.route_name, "switched");
    assert_eq!(snap.route.model_id, "switched-model");
    assert_eq!(snap.route.endpoint.api_backend, ApiBackend::ChatCompletions);
    assert_eq!(snap.route.endpoint.context_window, 123_456);
    assert_eq!(snap.route.endpoint.max_completion_tokens, 4_096);
    assert!(snap.route.endpoint.context_window_overridden);
    assert!(snap.route.endpoint.max_completion_tokens_overridden);
    assert_eq!(snap.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(snap.route.startup_thinking, Some(ThinkingLevel::High));
    // Each child segment caps at 100 sampling loops, not the parent limit of 17.
    assert_eq!(snap.max_turns, 100);
    assert_eq!(snap.auto_compact_threshold_percent, 42);
    assert!(snap.policy.enforce_workspace_boundary);
    assert_eq!(
        snap.policy.writable_roots,
        vec![canonicalize_nearest_existing(&cwd.join("policy-root")).unwrap()]
    );
    assert_eq!(snap.skills.paths, vec!["extra-skills".to_string()]);
    assert_eq!(snap.discovery_roots.cwd, cwd);
    assert_eq!(snap.discovery_roots.user_dir.as_deref(), Some(user_skills));
    assert_eq!(
        snap.discovery_roots.config_dir.as_deref(),
        Some(config_skills)
    );
    assert_eq!(
        snap.mcp_servers["docs"]
            .env
            .get("API_TOKEN")
            .map(String::as_str),
        Some(MCP_ENV_SECRET)
    );
    assert!(snap.mcp_servers["docs"]
        .url
        .as_deref()
        .unwrap()
        .contains(MCP_URL_SECRET));
    assert_ne!(snap.route.model_id, "startup-model");
}

fn assert_spec_has_no_secrets(spec: &PersistedChildConfig) {
    let body = serde_json::to_string(spec).unwrap();
    for secret in [
        SECRET,
        QUERY_SECRET,
        MCP_ENV_SECRET,
        MCP_ARG_SECRET,
        MCP_HEADER_SECRET,
        MCP_URL_SECRET,
    ] {
        assert!(!body.contains(secret), "{secret} leaked into {body}");
    }
    assert!(body.contains("switched.example"));
    assert_eq!(spec.route.model_id, "switched-model");
    assert_eq!(spec.route.provider_id, "switched");
    assert_eq!(spec.route.context_window, 123_456);
    assert_eq!(spec.route.max_completion_tokens, 4_096);
    assert_eq!(spec.route.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(spec.route.auth_scheme, AuthScheme::Bearer);
    assert!(!spec.route.base_url.contains(SECRET));
    assert!(!spec.route.base_url.contains('?'));
    assert!(!spec.route.base_url.contains('@'));
}

fn assert_no_secret_revisions(value: &Value, secrets: &[&str]) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if key == "revision" {
                    let text = child.as_str().expect("revision string");
                    for secret in secrets {
                        assert!(!text.contains(secret));
                    }
                }
                assert_no_secret_revisions(child, secrets);
            }
        }
        Value::Array(items) => {
            for child in items {
                assert_no_secret_revisions(child, secrets);
            }
        }
        _ => {}
    }
}

fn secret_child_config(cwd: PathBuf, source: PathBuf, revision: String) -> ChildSessionConfig {
    let route = secret_route();
    let mut docs = shell::McpServerConfig::http(
        "docs",
        format!("http://user:{MCP_URL_SECRET}@127.0.0.1:9/mcp?key={MCP_URL_SECRET}"),
    );
    docs.command = Some("child-echo".into());
    docs.args = vec![format!("--token={MCP_ARG_SECRET}")];
    docs.env.insert("API_TOKEN".into(), MCP_ENV_SECRET.into());
    docs.headers
        .insert("X-Api-Key".into(), MCP_HEADER_SECRET.into());
    let mut mcp_servers = BTreeMap::new();
    mcp_servers.insert("docs".into(), docs);
    let skills = SkillsConfig {
        enabled: true,
        paths: vec!["skills/kept".into()],
        ignore: Vec::new(),
        disabled: Vec::new(),
    };
    let discovery_roots = DiscoveryRoots {
        cwd: cwd.clone(),
        git_root: None,
        user_dir: None,
        home: None,
        config_dir: None,
    };
    let policy = marker_policy(cwd.join("writes"));
    let definition = agent::PromptProfile::default();
    let provider = ConfigRef {
        source: ConfigSourceRef::File { path: source },
        selector: "provider.main".into(),
        revision: revision.clone(),
    };
    let mcp_ref = ConfigRef {
        source: ConfigSourceRef::Builtin {
            name: "docs".into(),
            version: "1".into(),
        },
        selector: "mcp.docs".into(),
        revision: revision.clone(),
    };
    let mut mcp = BTreeMap::new();
    mcp.insert("docs".into(), mcp_ref);
    let role = shell::default_child_role();
    let reload_spec = PersistedChildConfig {
        version: AGENT_RECORD_VERSION,
        cwd: cwd.clone(),
        definition: PersistedAgentDefinition::from_prompt_profile(&definition),
        policy: PersistedSessionPolicy::from_policy(&policy),
        skills: skills.clone(),
        discovery_roots: discovery_roots.clone(),
        auto_compact_threshold_percent: 42,
        max_turns: 100,
        route: PersistedRouteSettings::from_route(&route, Some(ThinkingLevel::High)),
        provider,
        mcp,
        credential_refs: vec![CredentialRef::Env {
            name: "SUBAGENT_TEST_TOKEN".into(),
        }],
        role_name: role.name.clone(),
        role_instructions: role.instructions.clone(),
        effective_tool_scope: tools::ToolScope::All,
        tools_config: tools::ToolsConfig::default(),
        can_delegate: role.can_delegate,
        can_background_bash: role.can_background_bash,
        fork_turns: tools::ForkTurns::None,
        output: None,
        fork_surface_path: None,
        wait_bounds: tools::WaitBounds::default(),
        max_resident_subagents: shell::DEFAULT_MAX_RESIDENT_SUBAGENTS,
    };
    ChildSessionConfig {
        cwd,
        prompt_profile: definition,
        route: route.clone(),
        routes: vec![route],
        thinking_level: Some(ThinkingLevel::High),
        policy,
        mcp_servers,
        skills,
        discovery_roots,
        auto_compact_threshold_percent: 42,
        max_turns: 100,
        role: role.clone(),
        effective_tool_scope: tools::ToolScope::All,
        can_background_bash: role.can_background_bash,
        initial_items: None,
        fork_surface: None,
        reload_spec,
    }
}

fn plain_child_config(
    cwd: PathBuf,
    permission_mode_str: &str,
    mcp_servers: BTreeMap<String, shell::McpServerConfig>,
) -> ChildSessionConfig {
    let route = route_snapshot(
        "child",
        endpoint("child-model", "https://child.example/v1", 50_000, 512, None),
        false,
        None,
    );
    let definition = agent::PromptProfile::default();
    let policy = SessionPolicy::default();
    let skills = SkillsConfig::default();
    let discovery_roots = DiscoveryRoots {
        cwd: cwd.clone(),
        ..DiscoveryRoots::default()
    };
    let role = shell::default_child_role();
    let mut persisted_definition = PersistedAgentDefinition::from_prompt_profile(&definition);
    persisted_definition.permission_mode = permission_mode_str.to_string();
    let reload_spec = PersistedChildConfig {
        version: AGENT_RECORD_VERSION,
        cwd: cwd.clone(),
        definition: persisted_definition,
        policy: PersistedSessionPolicy::from_policy(&policy),
        skills: skills.clone(),
        discovery_roots: discovery_roots.clone(),
        auto_compact_threshold_percent: 85,
        max_turns: 100,
        route: PersistedRouteSettings::from_route(&route, None),
        provider: ConfigRef {
            source: ConfigSourceRef::Ephemeral,
            selector: "child-model".into(),
            revision: definition_fingerprint("child"),
        },
        mcp: BTreeMap::new(),
        credential_refs: Vec::new(),
        role_name: role.name.clone(),
        role_instructions: role.instructions.clone(),
        effective_tool_scope: tools::ToolScope::All,
        tools_config: tools::ToolsConfig::default(),
        can_delegate: role.can_delegate,
        can_background_bash: role.can_background_bash,
        fork_turns: tools::ForkTurns::None,
        output: None,
        fork_surface_path: None,
        wait_bounds: tools::WaitBounds::default(),
        max_resident_subagents: shell::DEFAULT_MAX_RESIDENT_SUBAGENTS,
    };
    ChildSessionConfig {
        cwd,
        prompt_profile: definition,
        route: route.clone(),
        routes: vec![route],
        thinking_level: None,
        policy,
        mcp_servers,
        skills,
        discovery_roots,
        auto_compact_threshold_percent: 85,
        max_turns: 100,
        role: role.clone(),
        effective_tool_scope: tools::ToolScope::All,
        can_background_bash: role.can_background_bash,
        initial_items: None,
        fork_surface: None,
        reload_spec,
    }
}

fn fast_wait_bounds() -> WaitBounds {
    WaitBounds {
        min_ms: 1,
        default_ms: 1_000,
        max_ms: 60_000,
    }
}

fn spawn_req(
    parent_config: ChildSessionConfig,
    parent_session_path: PathBuf,
    task_name: &str,
) -> SpawnRequest {
    SpawnRequest {
        parent_cache_lineage: Default::default(),
        parent_cache_seed: None,
        parent_config,
        parent_origins: Default::default(),
        parent_items: Vec::new(),
        parent_is_mid_turn: false,
        parent_session_path,
        parent_session_id: "root-test".into(),
        parent_path: "/root".into(),
        root_session_id: "root-test".into(),
        agent_path: format!("/root/{task_name}"),
        initial_task: "task".into(),
        agent_type: None,
        fork_turns: ForkTurns::None,
        fork_surface: None,
        model: None,
        reasoning_effort: None,
        role_catalog: agent::RoleCatalog::builtin(),
        shared_role_catalog: None,
        default_thinking_level: ThinkingLevel::Medium,
        live_root_policy: None,
        caller_taint: None,
        inbox_drainer: None,
        waiting_counter: None,
        waiting_notifier: None,
        child_control_slot: None,
    }
}

fn secret_route() -> RouteSnapshot {
    let mut endpoint = endpoint(
        "switched-model",
        &format!("https://user:{SECRET}@switched.example/v1?api_key={SECRET}"),
        123_456,
        4_096,
        Some(SECRET.into()),
    );
    endpoint.auth_scheme = AuthScheme::Bearer;
    endpoint.headers = vec![("Authorization".into(), format!("Bearer {SECRET}"))];
    endpoint.query_params = vec![("token".into(), QUERY_SECRET.into())];
    let mut thinking_map = BTreeMap::new();
    thinking_map.insert(ThinkingLevel::High, "high-wire".into());
    RouteSnapshot {
        route_name: "switched".into(),
        model_id: "switched-model".into(),
        parallel_tool_calls: None,
        endpoint,
        reasoning: true,
        startup_thinking: Some(ThinkingLevel::High),
        thinking_map,
    }
}

fn marker_policy(root: PathBuf) -> tools::SessionPolicy {
    tools::SessionPolicy {
        policy: tools::PermissionPolicy::default(),
        writable_roots: vec![root],
        enforce_workspace_boundary: true,
        bash_enforcement: tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    }
}

fn endpoint(
    model: &str,
    base_url: &str,
    context_window: u64,
    max_completion_tokens: u32,
    api_key: Option<String>,
) -> EndpointUpdate {
    EndpointUpdate {
        base_url: base_url.into(),
        api_key,
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::None,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        model: model.into(),
        context_window,
        max_completion_tokens,
        context_window_overridden: true,
        max_completion_tokens_overridden: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
    }
}

fn route_snapshot(
    route_name: &str,
    endpoint: EndpointUpdate,
    reasoning: bool,
    startup: Option<ThinkingLevel>,
) -> RouteSnapshot {
    RouteSnapshot {
        route_name: route_name.into(),
        model_id: endpoint.model.clone(),
        parallel_tool_calls: endpoint.parallel_tool_calls,
        endpoint,
        reasoning,
        startup_thinking: startup,
        thinking_map: BTreeMap::new(),
    }
}

fn completed(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, Vec::<ToolCall>::new()),
    }])
}

async fn prompt(handle: &SessionHandle, text: &str) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: format!("prompt-{text}"),
        text: text.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
    });
    timeout(Duration::from_secs(3), rx)
        .await
        .expect("prompt")
        .expect("actor")
}

fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
    let waker = std::task::Waker::noop();
    let mut cx = Context::from_waker(waker);
    future.poll(&mut cx)
}

struct CountingPermission {
    inner: AtomicPermission,
    requests: AtomicUsize,
    bypass_sets: AtomicUsize,
    accept_sets: AtomicUsize,
    auto_sets: AtomicUsize,
}

impl CountingPermission {
    fn new() -> Self {
        Self {
            inner: AtomicPermission::deny_by_default(),
            requests: AtomicUsize::new(0),
            bypass_sets: AtomicUsize::new(0),
            accept_sets: AtomicUsize::new(0),
            auto_sets: AtomicUsize::new(0),
        }
    }

    fn bypass_sets(&self) -> usize {
        self.bypass_sets.load(Ordering::SeqCst)
    }

    fn accept_sets(&self) -> usize {
        self.accept_sets.load(Ordering::SeqCst)
    }

    fn auto_sets(&self) -> usize {
        self.auto_sets.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PermissionHandle for CountingPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.inner.request(name, summary, grant).await
    }

    fn set_bypass(&self, on: bool) {
        self.bypass_sets.fetch_add(1, Ordering::SeqCst);
        self.inner.set_bypass(on);
    }

    fn bypass(&self) -> bool {
        self.inner.bypass()
    }

    fn set_accept_edits(&self, on: bool) {
        self.accept_sets.fetch_add(1, Ordering::SeqCst);
        self.inner.set_accept_edits(on);
    }

    fn accept_edits(&self) -> bool {
        self.inner.accept_edits()
    }

    fn set_auto_approve(&self, on: bool) {
        self.auto_sets.fetch_add(1, Ordering::SeqCst);
        self.inner.set_auto_approve(on);
    }

    fn auto_approve(&self) -> bool {
        self.inner.auto_approve()
    }

    fn grant(&self, grant: PermissionGrant) {
        self.inner.grant(grant);
    }

    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.inner.is_granted(grant)
    }
}

struct FakeResolver {
    original: ChildSessionConfig,
    revision: String,
    source: PathBuf,
    credentials: Mutex<BTreeMap<String, bool>>,
}

#[async_trait]
impl ChildConfigResolver for FakeResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        match &saved.provider.source {
            ConfigSourceRef::Ephemeral => return Err(ReloadConfigError::EphemeralConfig),
            ConfigSourceRef::File { path } => {
                if !path.exists() {
                    return Err(ReloadConfigError::SourceMissing);
                }
            }
            ConfigSourceRef::Builtin { .. } => {}
        }
        if saved.provider.revision != self.revision {
            return Err(ReloadConfigError::ConfigChanged);
        }
        for credential in &saved.credential_refs {
            match credential {
                CredentialRef::Unavailable => {
                    return Err(ReloadConfigError::CredentialMissing);
                }
                CredentialRef::Env { name } => {
                    let available = self.credentials.lock().expect("credentials");
                    if !available.get(name).copied().unwrap_or(false) {
                        return Err(ReloadConfigError::CredentialMissing);
                    }
                }
                CredentialRef::ConfigEntry {
                    source, revision, ..
                } => {
                    if matches!(source, ConfigSourceRef::Ephemeral) {
                        return Err(ReloadConfigError::EphemeralConfig);
                    }
                    if let ConfigSourceRef::File { path } = source {
                        if !path.exists() {
                            return Err(ReloadConfigError::SourceMissing);
                        }
                    }
                    if revision != &self.revision {
                        return Err(ReloadConfigError::ConfigChanged);
                    }
                }
            }
        }
        for mcp in saved.mcp.values() {
            if mcp.revision != self.revision {
                return Err(ReloadConfigError::ConfigChanged);
            }
            if matches!(mcp.source, ConfigSourceRef::Ephemeral) {
                return Err(ReloadConfigError::EphemeralConfig);
            }
        }
        let _ = &self.source;
        let mut rebuilt = self.original.clone();
        rebuilt.reload_spec = saved.clone();
        Ok(rebuilt)
    }
}

struct ObservedChild {
    tool_names: Vec<String>,
    subagents_enabled: bool,
    permission: Arc<dyn PermissionHandle>,
    probe: ActorExitProbe,
    session_id: String,
    session_path: PathBuf,
}

struct RejectResolver;

#[async_trait]
impl ChildConfigResolver for RejectResolver {
    async fn resolve(
        &self,
        _saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        Err(ReloadConfigError::EphemeralConfig)
    }
}

struct ParentFixture {
    handle: Arc<SessionHandle>,
    chat: chat::ChatStateHandle,
    turn_started: Arc<Notify>,
    release_turn: Arc<Notify>,
    prompt_done: Mutex<Option<oneshot::Receiver<TurnOutcome>>>,
    prompt_seq: AtomicUsize,
    call_seq: AtomicUsize,
    counting: Arc<CountingPermission>,
    store_dir: PathBuf,
    factory: ChildSessionFactory,
    saw_taint_at_factory: Arc<AtomicBool>,
    seen_models: Arc<Mutex<Vec<String>>>,
    observed: Arc<Mutex<Vec<ObservedChild>>>,
    resolver: Arc<dyn ChildConfigResolver>,
    root_drainer_slot: Arc<AgentInboxDrainerSlot>,
    next_shutdown_hold: Arc<Mutex<Option<ShutdownTestHold>>>,
    _dir: tempfile::TempDir,
}

impl ParentFixture {
    // Admission and eviction scripts fill four slots before the fifth spawn.
    const RESIDENT_LIMIT: usize = 4;

    async fn boot() -> Self {
        Self::boot_with(1, vec![completed("child-ok")]).await
    }

    async fn boot_with_turns(turns: usize) -> Self {
        Self::boot_with(turns, vec![completed("child-ok")]).await
    }

    async fn boot_with(turns: usize, child_scripts: Vec<ScriptedResponse>) -> Self {
        Self::boot_with_scripts(turns, vec![child_scripts]).await
    }

    async fn boot_with_scripts(turns: usize, child_scripts: Vec<Vec<ScriptedResponse>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().to_path_buf();
        let counting = Arc::new(CountingPermission::new());
        let permission_handle: Arc<dyn PermissionHandle> = counting.clone();
        let lock = FileOpLock::new();
        let startup = route_snapshot(
            "startup",
            endpoint(
                "startup-model",
                "https://startup.example/v1",
                100_000,
                1_024,
                None,
            ),
            false,
            None,
        );
        let switched = secret_route();
        let live = Arc::new(Mutex::new(startup.clone()));
        let mut docs = shell::McpServerConfig::http(
            "docs",
            format!("http://user:{MCP_URL_SECRET}@127.0.0.1:9/mcp?key={MCP_URL_SECRET}"),
        );
        docs.args = vec![format!("--token={MCP_ARG_SECRET}")];
        docs.env.insert("API_TOKEN".into(), MCP_ENV_SECRET.into());
        docs.headers
            .insert("X-Api-Key".into(), MCP_HEADER_SECRET.into());
        let mut mcp_servers = BTreeMap::new();
        mcp_servers.insert("docs".into(), docs);
        let root_drainer_slot = AgentInboxDrainerSlot::new();
        let wiring = SessionWiring::new(protocol::ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "startup-model",
        ))
        .with_route_catalog(
            vec![startup.clone(), switched.clone()],
            ThinkingLevel::Medium,
        )
        .with_route_slots(startup.clone(), live)
        .with_active_route(startup)
        .with_policy(marker_policy(cwd.clone()))
        .with_mcp_servers(mcp_servers)
        .with_file_op_lock(lock.clone())
        .with_max_resident_subagents(Self::RESIDENT_LIMIT)
        .with_wait_bounds(fast_wait_bounds())
        .with_inbox_drainer(Arc::clone(&root_drainer_slot) as Arc<dyn AgentInboxDrainer>)
        .with_subagents(true);
        let turn_started = Arc::new(Notify::new());
        let release_turn = Arc::new(Notify::new());
        let scripts = (0..turns.max(1))
            .map(|_| ScriptedResponse::Gated {
                started: Arc::clone(&turn_started),
                release: Arc::clone(&release_turn),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("parent-ok", Vec::<ToolCall>::new()),
                }],
            })
            .collect();
        let (sampler, _) = scripted_handle(scripts);
        let chat = chat::ChatStateHandle::spawn(cwd.join("parent.jsonl"), "sys".into())
            .await
            .unwrap();
        let handle = Arc::new(AgentHost::new_session_with_handles_and_max_turns(
            cwd,
            sampler,
            chat.clone(),
            permission_handle.clone(),
            wiring,
            Some(100),
        ));
        handle
            .set_route("switched".into(), "switched-model".into())
            .await
            .unwrap();
        handle.set_effort(ThinkingLevel::High).await.unwrap();
        let store = SubagentStore::open(handle.session_path()).unwrap();
        let expected = handle
            .session_path()
            .parent()
            .unwrap()
            .join("subagents")
            .join(handle.session_path().file_stem().unwrap());
        assert_eq!(store.directory(), expected.as_path());
        let store_dir = store.directory().to_path_buf();
        let saw_taint_at_factory = Arc::new(AtomicBool::new(false));
        let saw = Arc::clone(&saw_taint_at_factory);
        let parent = Arc::clone(&handle);
        let observed = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&observed);
        let resolver: Arc<dyn ChildConfigResolver> = Arc::new(RejectResolver);
        let child_script_queue = Arc::new(Mutex::new(child_scripts));
        let seen_models = Arc::new(Mutex::new(Vec::new()));
        let seen_for_factory = Arc::clone(&seen_models);
        let next_shutdown_hold = Arc::new(Mutex::new(None::<ShutdownTestHold>));
        let shutdown_for_child = Arc::clone(&next_shutdown_hold);
        let factory = ChildSessionFactory::new(
            Arc::clone(&counting) as Arc<dyn PermissionHandle>,
            store_dir.clone(),
        )
        .with_sampler_factory(move |config| {
            seen_for_factory
                .lock()
                .expect("models")
                .push(config.route.model_id.clone());
            let taints = parent.open_checkpoint_taints().unwrap_or_default();
            if taints.iter().any(|taint| {
                matches!(
                    taint,
                    CheckpointTaint::Subagent { reason } if reason == SUBAGENT_TAINT_REASON
                )
            }) {
                saw.store(true, Ordering::SeqCst);
            }
            assert!(
                !taints
                    .iter()
                    .any(|taint| matches!(taint, CheckpointTaint::IncompleteCheckpoint { .. })),
                "subagent mark must not be IncompleteCheckpoint"
            );
            let scripts = {
                let mut queue = child_script_queue.lock().expect("child scripts");
                if queue.is_empty() {
                    vec![completed("child-ok")]
                } else {
                    queue.remove(0)
                }
            };
            let (sampler, _) = scripted_handle_with_limits(scripts, 1_000_000, 8_192);
            sampler
        })
        .on_created(move |child| {
            if let Some(hold) = shutdown_for_child.lock().expect("shutdown hold").take() {
                child.set_shutdown_test_hold(Some(hold));
            }
            seen.lock().expect("observed").push(ObservedChild {
                tool_names: child.tool_names(),
                subagents_enabled: child.subagents_enabled(),
                permission: child.permission(),
                probe: child.actor_exit_probe(),
                session_id: child.session_id(),
                session_path: child.session_path(),
            });
        });
        let _ = store;
        Self {
            _dir: dir,
            handle,
            chat,
            turn_started,
            release_turn,
            prompt_done: Mutex::new(None),
            prompt_seq: AtomicUsize::new(0),
            call_seq: AtomicUsize::new(0),
            counting,
            store_dir,
            factory,
            saw_taint_at_factory,
            seen_models,
            observed,
            resolver,
            root_drainer_slot,
            next_shutdown_hold,
        }
    }

    fn manager(&self) -> AgentTreeManager {
        self.manager_with_boot(
            SubagentBoot::empty(SubagentStore::open(self.handle.session_path()).unwrap()),
            Arc::clone(&self.resolver),
        )
    }

    fn manager_with_boot(
        &self,
        boot: SubagentBoot,
        resolver: Arc<dyn ChildConfigResolver>,
    ) -> AgentTreeManager {
        let manager = AgentTreeManager::new(
            &self.handle,
            self.factory.clone(),
            boot,
            resolver,
            AgentTreeManagerConfig {
                max_resident_subagents: Self::RESIDENT_LIMIT,
                wait_bounds: fast_wait_bounds(),
                ..AgentTreeManagerConfig::default()
            },
        );
        self.root_drainer_slot
            .bind(manager.drainer_for_session(&self.handle.session_id()));
        manager
    }

    fn next_call_id(&self) -> String {
        let seq = self.call_seq.fetch_add(1, Ordering::SeqCst);
        format!("test-call-{seq}")
    }

    fn open_idle_checkpoint(&self) {
        let seq = self.prompt_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.handle.begin_idle_checkpoint_for_test(seq as u64);
    }

    async fn open_checkpoint(&self) {
        let (tx, rx) = oneshot::channel();
        let seq = self.prompt_seq.fetch_add(1, Ordering::SeqCst);
        self.handle.send(SessionCommand::Prompt {
            accepted_to: None,
            client_submission: None,
            prompt_id: format!("parent-open-{seq}"),
            text: "hold the checkpoint".into(),
            image_spans: Vec::new(),
            route: FollowUpRoute::Queue,
            respond_to: tx,
        });
        timeout(Duration::from_secs(3), self.turn_started.notified())
            .await
            .expect("parent checkpoint opened");
        *self.prompt_done.lock().expect("prompt") = Some(rx);
    }

    async fn close(&self) {
        self.release_turn.notify_waiters();
        crate::temp_session::retire_test_session(&self.handle).await;
    }

    async fn finish_turn(&self) -> Vec<CheckpointTaint> {
        self.release_turn.notify_waiters();
        let rx = self
            .prompt_done
            .lock()
            .expect("prompt")
            .take()
            .expect("checkpoint was not open");
        let outcome = timeout(Duration::from_secs(3), rx)
            .await
            .expect("parent turn")
            .expect("parent reply");
        assert!(
            matches!(outcome, TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );
        let points = load_points(&rewind_points_path(&self.handle.session_path()))
            .await
            .expect("rewind points");
        points.into_iter().flat_map(|point| point.taints).collect()
    }
}

fn has_subagent_taint(taints: &[CheckpointTaint]) -> bool {
    taints
        .iter()
        .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. }))
}

async fn cancel_before_observed_taint_receipt_leaves_no_mark() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let root_id = fixture.handle.session_id();
    let before = gate(SpawnPause::BeforeTaint);
    manager.set_test_gate(Some(before.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let call_id = fixture.next_call_id();
    let task = tokio::spawn(async move {
        task_manager
            .spawn_agent(
                &task_root,
                "queued_mark",
                "queued mark".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t-open"),
                &call_id,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), before.entered.notified())
        .await
        .expect("paused before taint");
    let hold_started = Arc::new(Notify::new());
    let hold_release = Arc::new(Notify::new());
    fixture
        .handle
        .set_subagent_taint_test_hold(Some(shell::session::SubagentTaintTestHold {
            started: Arc::clone(&hold_started),
            release: Arc::clone(&hold_release),
        }));
    let (block_tx, block_rx) = oneshot::channel();
    fixture.handle.send(SessionCommand::MarkSubagentTaint {
        reason: "block mailbox".into(),
        rollback: false,
        target_checkpoint: None,
        preserve: None,
        max_epoch: None,
        epoch_out: None,
        respond_to: block_tx,
    });
    timeout(Duration::from_secs(3), hold_started.notified())
        .await
        .expect("parent mailbox held");
    manager.set_test_gate(None);
    before.release.notify_waiters();
    tokio::task::yield_now().await;
    assert_no_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default());
    cancel.cancel();
    fixture.handle.set_subagent_taint_test_hold(None);
    hold_release.notify_waiters();
    drop(block_rx);
    let error = timeout(Duration::from_secs(3), task)
        .await
        .expect("queued cancel")
        .expect("join")
        .expect_err("cancelled");
    assert_eq!(error, SubagentError::Cancelled);
    assert_no_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default());
    assert!(!manager.has_open_agents());
    fixture.close().await;
}

async fn sticky_mark_does_not_cover_the_next_checkpoint() {
    let fixture = ParentFixture::boot_with_turns(2).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let root_id = fixture.handle.session_id();
    let call_a = fixture.next_call_id();
    let spawned = manager
        .spawn_agent(
            &root_id,
            "sticky_child",
            "sticky".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-a"),
            &call_a,
            &CancellationToken::new(),
        )
        .await
        .expect("spawn A");
    assert_eq!(spawned.task_name, "/root/sticky_child");
    assert!(
        has_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default()),
        "checkpoint A was not marked"
    );
    let persisted = fixture.finish_turn().await;
    assert!(
        has_subagent_taint(&persisted),
        "persisted A lost the mark: {persisted:?}"
    );
    let _ = manager.shutdown_descendants().await.unwrap();
    assert!(!manager.has_open_agents());

    fixture.open_checkpoint().await;
    assert_no_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default());
    let pause = gate(SpawnPause::BeforeFactoryReturn);
    fixture.factory.set_return_gate(Some(pause.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let call_b = fixture.next_call_id();
    let task = tokio::spawn(async move {
        task_manager
            .spawn_agent(
                &task_root,
                "checkpoint_b",
                "checkpoint B".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("turn-b"),
                &call_b,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("paused in factory on B");
    assert!(
        has_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default()),
        "checkpoint B was not marked before cancel"
    );
    cancel.cancel();
    fixture.factory.set_return_gate(None);
    pause.release.notify_waiters();
    let error = timeout(Duration::from_secs(3), task)
        .await
        .expect("cancel B")
        .expect("join")
        .expect_err("cancelled");
    assert_eq!(error, SubagentError::Cancelled);
    wait_until(|| {
        !has_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default())
    })
    .await;
    let points = load_points(&rewind_points_path(&fixture.handle.session_path()))
        .await
        .expect("points");
    assert!(
        points.iter().any(|point| has_subagent_taint(&point.taints)),
        "checkpoint A lost its mark: {points:?}"
    );
    assert!(!manager.has_open_agents());
    fixture.close().await;
}

async fn cancel_after_accept_sent_commits_registered_child_and_taint() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let root_id = fixture.handle.session_id();
    let pause = gate(SpawnPause::BeforeAcceptObserve);
    manager.set_test_gate(Some(pause.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task_manager = manager.clone();
    let task_root = root_id.clone();
    let call_id = fixture.next_call_id();
    let task = tokio::spawn(async move {
        task_manager
            .spawn_agent(
                &task_root,
                "accept_in_flight",
                "accept in flight".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t-accept"),
                &call_id,
                &task_cancel,
            )
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("before accept observe");
    tokio::time::sleep(Duration::from_millis(20)).await;
    cancel.cancel();
    let error = timeout(Duration::from_secs(3), task)
        .await
        .expect("accept cancel")
        .expect("join")
        .expect_err("cancelled");
    assert_eq!(error, SubagentError::Cancelled);
    manager.set_test_gate(None);
    assert!(
        fixture
            .handle
            .open_checkpoint_taints()
            .unwrap_or_default()
            .iter()
            .any(|taint| {
                matches!(taint, CheckpointTaint::Subagent { reason } if reason == SUBAGENT_TAINT_REASON)
            }),
        "accepted child must keep subagent taint"
    );
    assert!(manager
        .resolve_target(&root_id, "/root/accept_in_flight")
        .is_ok());
    let _ = manager.shutdown_descendants().await.unwrap();
    assert!(!manager.has_open_agents());
    wait_until(|| {
        let observed = fixture.observed.lock().expect("observed");
        !observed.is_empty() && observed.iter().all(|child| child.probe.exited())
    })
    .await;
    fixture.close().await;
}

fn gate(phase: SpawnPause) -> SpawnTestGate {
    SpawnTestGate::new(phase)
}

fn assert_no_subagent_taint(taints: &[CheckpointTaint]) {
    assert!(
        !taints
            .iter()
            .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. })),
        "unexpected subagent taint: {taints:?}"
    );
}

fn assert_rfc3339(value: &str) {
    assert!(value.len() >= 20, "{value}");
    assert!(value.contains('T'), "{value}");
    assert!(value.ends_with('Z'), "{value}");
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    timeout(Duration::from_secs(3), async {
        loop {
            if ready() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("condition");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_spawn_admission() {
    capacity_admits_four_and_rolls_back().await;
    admitted_child_is_owned_and_explorer_cannot_spawn().await;
    mark_subagent_taint_precedes_factory().await;
    cancel_before_observed_taint_receipt_leaves_no_mark().await;
    sticky_mark_does_not_cover_the_next_checkpoint().await;
}

async fn capacity_admits_four_and_rolls_back() {
    let hangs = (0..12)
        .map(|_| vec![ScriptedResponse::HangUntilCancel])
        .collect();
    let fixture = ParentFixture::boot_with_scripts(1, hangs).await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let root_id = fixture.handle.session_id();
    let pause = gate(SpawnPause::BeforeFactoryReturn);
    fixture.factory.set_return_gate(Some(pause.clone()));
    let outcomes = Arc::new(Mutex::new(vec![None; 8]));
    let mut tokens = Vec::new();
    let mut tasks = Vec::new();
    for index in 0..8 {
        let token = CancellationToken::new();
        tokens.push(token.clone());
        let manager = manager.clone();
        let outcomes = Arc::clone(&outcomes);
        let root_id = root_id.clone();
        let call_id = fixture.next_call_id();
        tasks.push(tokio::spawn(async move {
            let result = manager
                .spawn_agent(
                    &root_id,
                    &format!("concurrent_{index}"),
                    format!("concurrent-{index}"),
                    None,
                    Some(ForkTurns::None),
                    None,
                    None,
                    Some("t-cap"),
                    &call_id,
                    &token,
                )
                .await;
            outcomes.lock().expect("outcomes")[index] = Some(result);
        }));
    }
    wait_until(|| {
        let done = outcomes.lock().expect("outcomes");
        let rejected = done
            .iter()
            .filter(|item| matches!(item, Some(Err(SubagentError::CapacityExceeded))))
            .count();
        rejected == 4 && pause.entered_count.load(Ordering::SeqCst) == 4
    })
    .await;
    let winners: Vec<usize> = (0..8)
        .filter(|index| outcomes.lock().expect("outcomes")[*index].is_none())
        .collect();
    assert_eq!(winners.len(), 4);
    assert!(manager.has_open_agents());
    tokens[winners[0]].cancel();
    wait_until(|| {
        matches!(
            outcomes.lock().expect("outcomes")[winners[0]],
            Some(Err(SubagentError::Cancelled))
        )
    })
    .await;
    let before = pause.entered_count.load(Ordering::SeqCst);
    let replacement = CancellationToken::new();
    let manager_for_replacement = manager.clone();
    let root_for_replacement = root_id.clone();
    let repl_call = fixture.next_call_id();
    let replacement_task = tokio::spawn(async move {
        manager_for_replacement
            .spawn_agent(
                &root_for_replacement,
                "after_rollback",
                "after-rollback".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t-cap"),
                &repl_call,
                &replacement,
            )
            .await
    });
    wait_until(|| pause.entered_count.load(Ordering::SeqCst) > before).await;
    pause.release.notify_waiters();
    fixture.factory.set_return_gate(None);
    let replacement_result = timeout(Duration::from_secs(3), replacement_task)
        .await
        .expect("replacement")
        .expect("task");
    assert!(
        replacement_result.is_ok(),
        "rolled-back slot was not reusable: {replacement_result:?}"
    );
    for task in tasks {
        timeout(Duration::from_secs(3), task)
            .await
            .expect("spawn task")
            .expect("join");
    }
    {
        let finished = outcomes.lock().expect("outcomes");
        let admitted = finished
            .iter()
            .filter(|item| matches!(item, Some(Ok(_))))
            .count();
        let rejected = finished
            .iter()
            .filter(|item| matches!(item, Some(Err(SubagentError::CapacityExceeded))))
            .count();
        let cancelled = finished
            .iter()
            .filter(|item| matches!(item, Some(Err(SubagentError::Cancelled))))
            .count();
        assert_eq!(admitted, 3);
        assert_eq!(rejected, 4);
        assert_eq!(cancelled, 1);
    }
    assert!(manager.has_open_agents());
    let overflow = manager
        .spawn_agent(
            &root_id,
            "fifth_resident",
            "fifth-resident".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t-cap"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await;
    assert!(matches!(overflow, Err(SubagentError::CapacityExceeded)));
    let _ = manager.shutdown_descendants().await.unwrap();
    fixture.close().await;
}

async fn admitted_child_is_owned_and_explorer_cannot_spawn() {
    let fixture = ParentFixture::boot_with_scripts(
        1,
        vec![vec![completed("owned-ok")], vec![completed("explorer-ok")]],
    )
    .await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let root_id = fixture.handle.session_id();
    let spawned = manager
        .spawn_agent(
            &root_id,
            "owned_child",
            "owned child".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t-own"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    assert_eq!(spawned.task_name, "/root/owned_child");
    let child_sid = manager
        .resolve_target(&root_id, "/root/owned_child")
        .expect("child sid");
    assert!(child_sid.len() > 8);

    let explorer = manager
        .spawn_agent(
            &root_id,
            "read_only",
            "read only".into(),
            Some("explorer"),
            Some(ForkTurns::None),
            None,
            None,
            Some("t-own"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect("explorer spawn");
    assert_eq!(explorer.task_name, "/root/read_only");
    let explorer_sid = manager
        .resolve_target(&root_id, "/root/read_only")
        .expect("explorer sid");
    {
        let observed = fixture.observed.lock().expect("observed");
        let explorer_obs = observed
            .iter()
            .find(|c| c.session_id == explorer_sid)
            .expect("explorer observed");
        assert!(!explorer_obs.subagents_enabled);
        for name in COORD_TOOLS {
            assert!(
                !explorer_obs.tool_names.iter().any(|tool| tool == name),
                "explorer bridge registered {name}"
            );
        }
    }
    let creates_before_denied = fixture.factory.create_count();
    let explorer_ctrl = manager.child_control_for(
        &explorer_sid,
        AgentPath::parse_absolute("/root/read_only").unwrap(),
    );
    let denied = explorer_ctrl
        .spawn_agent(
            "nested_child",
            "child must not spawn".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "nested-call-1",
            &CancellationToken::new(),
        )
        .await
        .expect_err("explorer spawn");
    assert!(
        matches!(denied, SubagentError::InvalidArguments(_)),
        "{denied:?}"
    );
    assert!(!format!("{denied:?}").contains(SECRET));
    assert_eq!(fixture.factory.create_count(), creates_before_denied);

    let listed = manager
        .list_agents(&root_id, Some("/root/owned_child"))
        .await
        .expect("list");
    assert_eq!(listed.agents.len(), 1);
    assert_eq!(listed.agents[0].agent_name, "/root/owned_child");
    assert!(matches!(
        listed.agents[0].agent_status,
        AgentStatus::Running | AgentStatus::Completed
    ));
    let snaps = manager.snapshots().await.expect("snapshots");
    let child_snap = snaps
        .iter()
        .find(|s| s.session_id == child_sid)
        .expect("child snapshot");
    assert!(child_snap.resident);
    assert!(child_snap.resumable);
    assert_eq!(child_snap.canonical_path, "/root/owned_child");
    let child_obs_path = {
        let observed = fixture.observed.lock().expect("observed");
        observed
            .iter()
            .find(|c| c.session_id == child_sid)
            .unwrap()
            .session_path
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(
        child_snap.session_path.as_deref(),
        Some(child_obs_path.as_str())
    );

    let meta_path = fixture.store_dir.join(format!("{child_sid}.meta.json"));
    let raw = std::fs::read_to_string(&meta_path).expect("meta");
    for secret in [
        SECRET,
        QUERY_SECRET,
        MCP_ENV_SECRET,
        MCP_ARG_SECRET,
        MCP_HEADER_SECRET,
        MCP_URL_SECRET,
    ] {
        assert!(!raw.contains(secret), "{secret} leaked into {raw}");
    }
    assert!(!raw.contains("mcp_servers"), "{raw}");
    assert!(!raw.contains("api_key"), "{raw}");
    let record: AgentRecord = serde_json::from_str(&raw).expect("record");
    assert_eq!(record.version, AGENT_RECORD_VERSION);
    assert_eq!(record.root_session_id, root_id);
    assert_eq!(record.parent_session_id, root_id);
    assert_eq!(record.canonical_path, "/root/owned_child");
    assert!(record.resumable);
    assert!(record.reload_failure.is_none());
    assert_rfc3339(&record.created_at);
    assert_rfc3339(&record.updated_at);
    assert_eq!(record.snapshot.session_id, child_sid);
    assert!(matches!(
        record.snapshot.status,
        AgentStatus::Running | AgentStatus::Completed
    ));
    assert!(record.snapshot.session_path.is_some());
    assert_spec_has_no_secrets(&record.creation_config);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&meta_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let dir_mode = std::fs::metadata(&fixture.store_dir)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700);
    }

    let other = ParentFixture::boot().await;
    let other_manager = other.manager();
    assert!(other_manager.snapshot(&child_sid).is_none());
    assert!(matches!(
        manager.read_transcript("../other").unwrap_err(),
        SubagentError::InvalidArguments(_)
    ));
    assert!(matches!(
        manager
            .read_transcript("0193a2b4-1234-7000-8000-000000000001")
            .unwrap_err(),
        SubagentError::NotFound
    ));
    assert!(matches!(
        manager.read_transcript(".").unwrap_err(),
        SubagentError::NotFound | SubagentError::InvalidArguments(_)
    ));
    let _ = manager.shutdown_descendants().await.unwrap();
    other.close().await;
    fixture.close().await;
}

async fn mark_subagent_taint_precedes_factory() {
    let fixture = ParentFixture::boot().await;
    let manager = fixture.manager();
    let root_id = fixture.handle.session_id();
    let points = rewind_points_path(&fixture.handle.session_path());
    let idle = manager
        .spawn_agent(
            &root_id,
            "no_checkpoint",
            "no checkpoint".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-missing"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("idle spawn");
    match idle {
        SubagentError::Runtime(message) => {
            assert!(message.contains("checkpoint"), "{message}");
        }
        other => panic!("expected checkpoint failure, got {other:?}"),
    }
    assert_eq!(fixture.factory.create_count(), 0);
    assert!(!points.exists(), "idle spawn created a checkpoint");
    assert!(!manager.has_open_agents());

    fixture.open_checkpoint().await;
    let baseline = fixture.factory.create_count();
    let pause = gate(SpawnPause::BeforeTaint);
    manager.set_test_gate(Some(pause.clone()));
    let manager_for_cancel = manager.clone();
    let root_for_cancel = root_id.clone();
    let cancel = CancellationToken::new();
    let cancel_for_task = cancel.clone();
    let cancel_call = fixture.next_call_id();
    let cancel_task = tokio::spawn(async move {
        manager_for_cancel
            .spawn_agent(
                &root_for_cancel,
                "cancel_before_taint",
                "cancel before taint".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t-mark"),
                &cancel_call,
                &cancel_for_task,
            )
            .await
    });
    timeout(Duration::from_secs(3), pause.entered.notified())
        .await
        .expect("paused before taint");
    assert_eq!(fixture.factory.create_count(), baseline);
    assert_no_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default());
    cancel.cancel();
    let cancelled = timeout(Duration::from_secs(3), cancel_task)
        .await
        .expect("cancel task")
        .expect("join")
        .expect_err("cancelled spawn");
    assert_eq!(cancelled, SubagentError::Cancelled);
    assert_eq!(fixture.factory.create_count(), baseline);
    assert_no_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default());
    assert!(!manager.has_open_agents());
    manager.set_test_gate(None);

    fixture.saw_taint_at_factory.store(false, Ordering::SeqCst);
    let hold_started = Arc::new(Notify::new());
    let hold_release = Arc::new(Notify::new());
    fixture
        .handle
        .set_subagent_taint_test_hold(Some(shell::session::SubagentTaintTestHold {
            started: Arc::clone(&hold_started),
            release: Arc::clone(&hold_release),
        }));
    let factory_gate = gate(SpawnPause::BeforeFactoryReturn);
    fixture.factory.set_return_gate(Some(factory_gate.clone()));
    let ordering_cancel = CancellationToken::new();
    let ordering_for_task = ordering_cancel.clone();
    let ordering_manager = manager.clone();
    let ordering_root = root_id.clone();
    let ordering_call = fixture.next_call_id();
    let ordering = tokio::spawn(async move {
        ordering_manager
            .spawn_agent(
                &ordering_root,
                "ordering_task",
                "ordering".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t-mark"),
                &ordering_call,
                &ordering_for_task,
            )
            .await
    });
    timeout(Duration::from_secs(3), hold_started.notified())
        .await
        .expect("taint handler");
    assert_eq!(fixture.factory.create_count(), baseline);
    assert!(!fixture.saw_taint_at_factory.load(Ordering::SeqCst));
    assert_no_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default());
    hold_release.notify_one();
    timeout(Duration::from_secs(3), factory_gate.entered.notified())
        .await
        .expect("factory entered");
    assert!(fixture.saw_taint_at_factory.load(Ordering::SeqCst));
    assert!(fixture.factory.create_count() > baseline);
    ordering_cancel.cancel();
    fixture.factory.set_return_gate(None);
    factory_gate.release.notify_waiters();
    let ordering_result = timeout(Duration::from_secs(3), ordering)
        .await
        .expect("ordering")
        .expect("join")
        .expect_err("cancelled after taint");
    assert_eq!(ordering_result, SubagentError::Cancelled);
    wait_until(|| {
        !has_subagent_taint(&fixture.handle.open_checkpoint_taints().unwrap_or_default())
    })
    .await;
    fixture.handle.set_subagent_taint_test_hold(None);

    fixture.factory.shutdown_child_before_return(true);
    let submit_failed = manager
        .spawn_agent(
            &root_id,
            "submit_fails",
            "submit fails".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t-mark"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("submit");
    assert!(matches!(submit_failed, SubagentError::Runtime(_)));
    assert!(!manager.has_open_agents());
    fixture.factory.shutdown_child_before_return(false);

    let creates_before_fail = fixture.factory.create_count();
    fixture.factory.fail_next_creates(1);
    let factory_failed = manager
        .spawn_agent(
            &root_id,
            "factory_fails",
            "factory fails".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t-mark"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("factory");
    assert!(matches!(factory_failed, SubagentError::Runtime(_)));
    assert_eq!(fixture.factory.create_count(), creates_before_fail + 1);
    assert!(!manager.has_open_agents());

    let again = manager
        .spawn_agent(
            &root_id,
            "after_factory_failure",
            "after factory failure".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t-mark"),
            &fixture.next_call_id(),
            &CancellationToken::new(),
        )
        .await;
    assert!(
        again.is_ok(),
        "factory failure did not release the slot: {again:?}"
    );
    assert!(manager
        .resolve_target(&root_id, "/root/after_factory_failure")
        .is_ok());

    let taints = fixture.finish_turn().await;
    assert!(
        taints.iter().any(|taint| {
            matches!(taint, CheckpointTaint::Subagent { reason } if reason == SUBAGENT_TAINT_REASON)
        }),
        "taint missing after committed child: {taints:?}"
    );
    assert!(
        !taints
            .iter()
            .any(|taint| matches!(taint, CheckpointTaint::IncompleteCheckpoint { .. })),
        "subagent was recorded as IncompleteCheckpoint: {taints:?}"
    );
    let _ = manager.shutdown_descendants().await.unwrap();
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_during_spawn_leaks_no_child() {
    let fixture = ParentFixture::boot().await;
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let root_id = fixture.handle.session_id();
    cancel_uncommitted_phase(&fixture, &manager, SpawnPause::BeforeTaint, false).await;
    cancel_uncommitted_phase(&fixture, &manager, SpawnPause::BeforeFactoryReturn, false).await;
    cancel_uncommitted_phase(&fixture, &manager, SpawnPause::BeforeFactoryReturn, true).await;

    manager.set_test_gate(None);
    fixture.factory.set_return_gate(None);
    let token = CancellationToken::new();
    let spawned = manager
        .spawn_agent(
            &root_id,
            "committed_child",
            "committed".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t-cancel"),
            &fixture.next_call_id(),
            &token,
        )
        .await
        .expect("committed spawn");
    assert_eq!(spawned.task_name, "/root/committed_child");
    token.cancel();
    assert!(manager
        .resolve_target(&root_id, "/root/committed_child")
        .is_ok());
    assert!(manager.has_open_agents());
    assert!(!fixture
        .observed
        .lock()
        .expect("observed")
        .last()
        .unwrap()
        .probe
        .exited());
    let _ = manager.shutdown_descendants().await.unwrap();
    fixture.close().await;
    cancel_after_accept_sent_commits_registered_child_and_taint().await;
}

async fn cancel_uncommitted_phase(
    fixture: &ParentFixture,
    manager: &AgentTreeManager,
    phase: SpawnPause,
    drop_future: bool,
) {
    let pause = gate(phase);
    match phase {
        SpawnPause::BeforeFactoryReturn => fixture.factory.set_return_gate(Some(pause.clone())),
        _ => manager.set_test_gate(Some(pause.clone())),
    }
    let probes_before = fixture.observed.lock().expect("observed").len();
    let creates_before = fixture.factory.create_count();
    let token = CancellationToken::new();
    let root_id = fixture.handle.session_id();
    let call_id = fixture.next_call_id();
    let task_name = format!(
        "cancel_{}_{}",
        if drop_future { "drop" } else { "tok" },
        fixture.call_seq.load(Ordering::SeqCst)
    );
    if drop_future {
        let mut fut = Box::pin(manager.spawn_agent(
            &root_id,
            &task_name,
            "drop".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t-cancel"),
            &call_id,
            &token,
        ));
        tokio::select! {
            result = &mut fut => panic!("spawn finished before the gate: {result:?}"),
            _ = pause.entered.notified() => {}
        }
        drop(fut);
    } else {
        let manager_for_task = manager.clone();
        let token_for_task = token.clone();
        let root_for_task = root_id.clone();
        let task_name_owned = task_name.clone();
        let task = tokio::spawn(async move {
            manager_for_task
                .spawn_agent(
                    &root_for_task,
                    &task_name_owned,
                    "cancel".into(),
                    None,
                    Some(ForkTurns::None),
                    None,
                    None,
                    Some("t-cancel"),
                    &call_id,
                    &token_for_task,
                )
                .await
        });
        timeout(Duration::from_secs(3), pause.entered.notified())
            .await
            .unwrap_or_else(|_| panic!("did not reach {phase:?}"));
        token.cancel();
        let error = timeout(Duration::from_secs(3), task)
            .await
            .unwrap_or_else(|_| panic!("cancel hung at {phase:?}"))
            .expect("join")
            .expect_err("cancelled");
        assert_eq!(error, SubagentError::Cancelled);
    }
    pause.release.notify_waiters();
    manager.set_test_gate(None);
    fixture.factory.set_return_gate(None);
    wait_until(|| !manager.has_open_agents()).await;
    assert_eq!(manager.resident_subagent_count(), 0);
    if phase == SpawnPause::BeforeFactoryReturn || creates_before < fixture.factory.create_count() {
        wait_until(|| {
            let observed = fixture.observed.lock().expect("observed");
            observed.len() > probes_before
                && observed[probes_before..]
                    .iter()
                    .all(|child| child.probe.exited())
        })
        .await;
    }
}

#[path = "../subagent_modules/subagent_task4.rs"]
mod task4;
#[path = "../subagent_modules/subagent_task5.rs"]
mod task5;
#[path = "../subagent_modules/subagent_task6.rs"]
mod task6;
#[path = "../subagent_modules/subagent_task8.rs"]
mod task8;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_permission_waits_for_resident_publication_or_cancel() {
    for rollback_before_commit in [false, true] {
        let child_response = ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: "real-child-permission".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({"command":"touch permission-must-not-run"})
                        .to_string(),
                }],
            ),
        }]);
        let fixture = ParentFixture::boot_with(1, vec![child_response]).await;
        // The parent probes its inbox before the first gated sample.
        let manager = fixture.manager();
        fixture.open_checkpoint().await;
        let root_id = fixture.handle.session_id();
        let gate = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
        struct Release(Arc<Notify>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.notify_waiters();
            }
        }
        let _release = Release(gate.release.clone());
        manager.set_test_gate(Some(gate.clone()));
        let cancel = CancellationToken::new();
        let call_id = fixture.next_call_id();
        let task = tokio::spawn({
            let manager = manager.clone();
            let root_id = root_id.clone();
            let cancel = cancel.clone();
            async move {
                manager
                    .spawn_agent(
                        &root_id,
                        "fast_child",
                        "fast child permission".into(),
                        None,
                        Some(ForkTurns::None),
                        None,
                        None,
                        Some("t-perm"),
                        &call_id,
                        &cancel,
                    )
                    .await
            }
        });
        timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("actual child accepted before resident publication");
        let permission = fixture
            .observed
            .lock()
            .unwrap()
            .first()
            .unwrap()
            .permission
            .clone();
        wait_until(|| permission.child_permission_waiters_for_test() == 1).await;
        assert_eq!(
            fixture.counting.requests.load(Ordering::SeqCst),
            0,
            "the actual child permission is held until its identity is resident"
        );
        assert!(!fixture
            .handle
            .cwd()
            .join("permission-must-not-run")
            .exists());
        if rollback_before_commit {
            manager.mark_node_shutdown_for_test(&root_id);
            gate.release.notify_one();
            let result = timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    result,
                    Err(SubagentError::ShuttingDown | SubagentError::Cancelled)
                ),
                "{result:?}"
            );
            wait_until(|| permission.child_permission_waiters_for_test() == 0).await;
            assert_eq!(
                fixture.counting.requests.load(Ordering::SeqCst),
                0,
                "rolling back the pending child cannot emit a late permission request"
            );
        } else {
            gate.release.notify_one();
            let result = timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(result.task_name, "/root/fast_child");
            assert!(manager
                .snapshots()
                .await
                .unwrap()
                .into_iter()
                .any(|snap| snap.task_name == "fast_child" && snap.resident));
            wait_until(|| fixture.counting.requests.load(Ordering::SeqCst) == 1).await;
            assert!(
                !fixture
                    .handle
                    .cwd()
                    .join("permission-must-not-run")
                    .exists(),
                "the real parent denial must prevent execution"
            );
        }
        manager.set_test_gate(None);
        manager.shutdown_descendants().await.unwrap();
        fixture.finish_turn().await;
        fixture.close().await;
    }
}

struct CountChildReads {
    inner: Arc<dyn tools::FileBackend>,
    reads: Arc<AtomicUsize>,
}

#[async_trait]
impl tools::FileBackend for CountChildReads {
    fn authority(&self) -> tools::BackendAuthorityId {
        self.inner.authority()
    }
    async fn resolve(
        &self,
        path: &Path,
        intent: tools::FileIntent,
        op: &tools::BackendOperationContext,
    ) -> tools::BackendResult<tools::PathIdentity> {
        self.inner.resolve(path, intent, op).await
    }
    async fn read_text(
        &self,
        path: &tools::PathIdentity,
        op: &tools::BackendOperationContext,
    ) -> tools::BackendResult<tools::TextSnapshot> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read_text(path, op).await
    }
    async fn write_text(
        &self,
        path: &tools::PathIdentity,
        text: &str,
        precondition: tools::WritePrecondition,
        op: &tools::BackendOperationContext,
    ) -> tools::BackendResult<tools::WriteReceipt> {
        self.inner.write_text(path, text, precondition, op).await
    }
    async fn read_binary(
        &self,
        path: &tools::PathIdentity,
        op: &tools::BackendOperationContext,
    ) -> tools::BackendResult<Vec<u8>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read_binary(path, op).await
    }
    async fn list_dir(
        &self,
        path: &tools::PathIdentity,
        op: &tools::BackendOperationContext,
    ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
        self.inner.list_dir(path, op).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn child_file_read_waits_for_publication_and_cannot_run_after_cancel() {
    for rollback_before_commit in [false, true] {
        let child_response = ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: "child-early-read".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"file_path":"child-read.txt"}).to_string(),
                }],
            ),
        }]);
        let fixture = ParentFixture::boot_with(1, vec![child_response, completed("done")]).await;
        std::fs::write(fixture.handle.cwd().join("child-read.txt"), "CHILD_READ").unwrap();
        fixture.open_checkpoint().await;
        let root_id = fixture.handle.session_id();
        let workspace = protocol::WorkspaceIdentity::new(
            "native".into(),
            fixture.handle.cwd().to_path_buf(),
            vec![],
        )
        .unwrap();
        let native: Arc<dyn tools::FileBackend> = Arc::new(tools::NativeFileBackend::new(
            workspace.clone(),
            tools::SessionPolicy::default(),
            fixture.handle.file_op_lock().unwrap(),
        ));
        let reads = Arc::new(AtomicUsize::new(0));
        let inherited = shell::SessionInheritance {
            authorized_workspace: Some(workspace.clone()),
            workspace,
            backends: shell::ToolBackends {
                files: Arc::new(CountChildReads {
                    inner: native.clone(),
                    reads: reads.clone(),
                }),
                discovery_files: native,
                commands: Arc::new(tools::NativeCommandBackend::new()),
            },
            native_shell_files: None,
            budget: None,
            discovery: None,
            interaction: None,
        };
        let store = SubagentStore::open(fixture.handle.session_path()).unwrap();
        let manager = AgentTreeManager::new(
            &fixture.handle,
            fixture.factory.clone().with_inherited(inherited),
            SubagentBoot::empty(store),
            Arc::clone(&fixture.resolver),
            AgentTreeManagerConfig {
                wait_bounds: fast_wait_bounds(),
                ..AgentTreeManagerConfig::default()
            },
        );
        fixture
            .root_drainer_slot
            .bind(manager.drainer_for_session(&root_id));
        let gate = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
        struct Release(Arc<Notify>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.notify_waiters();
            }
        }
        let _release = Release(gate.release.clone());
        manager.set_test_gate(Some(gate.clone()));
        let cancel = CancellationToken::new();
        let call_id = fixture.next_call_id();
        let task = tokio::spawn({
            let manager = manager.clone();
            let root_id = root_id.clone();
            let cancel = cancel.clone();
            async move {
                manager
                    .spawn_agent(
                        &root_id,
                        "early_read",
                        "early child file read".into(),
                        None,
                        Some(ForkTurns::None),
                        None,
                        None,
                        Some("t-read"),
                        &call_id,
                        &cancel,
                    )
                    .await
            }
        });
        timeout(Duration::from_secs(5), gate.entered.notified())
            .await
            .expect("child accepted before manager publication");
        let permission = fixture
            .observed
            .lock()
            .unwrap()
            .first()
            .unwrap()
            .permission
            .clone();
        wait_until(|| permission.child_permission_waiters_for_test() == 1).await;
        assert_eq!(
            reads.load(Ordering::SeqCst),
            0,
            "no backend read before publication"
        );
        if rollback_before_commit {
            manager.mark_node_shutdown_for_test(&root_id);
            gate.release.notify_one();
            let result = timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    result,
                    Err(SubagentError::ShuttingDown | SubagentError::Cancelled)
                ),
                "{result:?}"
            );
            wait_until(|| permission.child_permission_waiters_for_test() == 0).await;
            assert_eq!(
                reads.load(Ordering::SeqCst),
                0,
                "cancelled waiter cannot read late"
            );
        } else {
            gate.release.notify_one();
            let result = timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(result.task_name, "/root/early_read");
            assert!(manager
                .snapshots()
                .await
                .unwrap()
                .into_iter()
                .any(|snap| snap.task_name == "early_read" && snap.resident));
            wait_until(|| reads.load(Ordering::SeqCst) > 0).await;
        }
        manager.set_test_gate(None);
        manager.shutdown_descendants().await.unwrap();
        fixture.finish_turn().await;
        fixture.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_cancel_drops_followups_cleans_owned_legacy_bash_and_accepts_a_human_turn() {
    let interrupted_started = Arc::new(Notify::new());
    let fixture = ParentFixture::boot_with(
        1,
        vec![
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(
                    "",
                    vec![ToolCall {
                        id: "start-background".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({
                            "command": "exec sleep 30",
                            "block_until_ms": 0,
                        })
                        .to_string(),
                    }],
                ),
            }]),
            ScriptedResponse::Gated {
                started: interrupted_started.clone(),
                release: Arc::new(Notify::new()),
                events: vec![],
            },
            completed("human result"),
        ],
    )
    .await;
    fixture.counting.set_bypass(true);
    fixture.open_checkpoint().await;
    let manager = fixture.manager();
    let root = fixture.handle.session_id();
    let target = "/root/worker";
    let cancel = CancellationToken::new();
    manager
        .spawn_agent(
            &root,
            "worker",
            "launch background work".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("model-turn"),
            &fixture.next_call_id(),
            &cancel,
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), interrupted_started.notified())
        .await
        .expect("worker did not return from background launch");
    let child = manager.resolve_target(&root, target).unwrap();
    fixture
        .handle
        .tasks()
        .unwrap()
        .restore_child_service_for_test(target);
    let interrupted_turn = manager.snapshot(&child).unwrap().active_turn_id.unwrap();
    let tasks = manager.list_tree_tasks().await.unwrap();
    let task = tasks
        .iter()
        .find(|task| {
            task.owner_session_id.as_deref() == Some(&child)
                && task.tool_call_id.as_deref() == Some("start-background")
        })
        .expect("registered background Bash");
    assert_eq!(task.phase, tools::TaskPhase::Running);
    let mut dropped = Vec::new();
    for (mode, body) in [
        (tools::AgentMessageMode::Queue, "discard queued work"),
        (tools::AgentMessageMode::Note, "retain note"),
        (tools::AgentMessageMode::Steer, "discard pending steer"),
    ] {
        let receipt = manager
            .send_agent_message(
                &root,
                target,
                mode,
                body.into(),
                Some("model-turn"),
                &fixture.next_call_id(),
                &cancel,
            )
            .await
            .unwrap();
        if mode != tools::AgentMessageMode::Note {
            dropped.push(receipt.message_id);
        }
    }
    assert_eq!(manager.pending_inbox_len(&child), 3);

    // A legacy detached marker cannot exempt a command from trusted host
    // cancellation. Preserve the earlier fixture and require the original ID.
    assert!(task.detached);
    let (outcome, report) = manager
        .cancel_agent_turn_with_report(&root, &child, Some(&interrupted_turn))
        .await
        .unwrap();
    assert_eq!(outcome, tools::HostCancelOutcome::Confirmed);
    let [closed] = report.as_slice() else {
        panic!("{report:?}")
    };
    assert_eq!(closed.id, task.id);
    assert_eq!(closed.owner_session_id.as_ref(), Some(&child));
    assert_eq!(closed.tool_call_id, task.tool_call_id);
    assert_eq!(
        closed.provenance.as_ref().unwrap().started_turn_id,
        interrupted_turn
    );
    assert_eq!(
        closed.confirmed_termination(),
        Some(&tools::TerminationReason::SessionClosed)
    );
    assert!(!closed.output_drain_incomplete && !closed.cleanup_unconfirmed);
    let stopped = manager.snapshot(&child).unwrap();
    assert_eq!(stopped.status, AgentStatus::Interrupted);
    assert!(stopped.resident && stopped.resumable);
    assert_eq!(stopped.active_turn_id, None);
    assert_eq!(stopped.last_turn_id.as_ref(), Some(&interrupted_turn));
    assert_eq!(
        manager.pending_inbox_len(&child),
        1,
        "only the note remains"
    );
    let after = manager.list_tree_tasks().await.unwrap();
    let current = after
        .iter()
        .find(|current| current.id == task.id)
        .expect("terminal legacy command");
    assert_eq!(current.owner_session_id, closed.owner_session_id);
    assert_eq!(
        current.confirmed_termination(),
        closed.confirmed_termination()
    );
    assert!(fixture
        .handle
        .tasks()
        .unwrap()
        .record_snapshot(&task.id)
        .is_none());
    wait_until(|| manager.pending_inbox_len(&root) == 3).await;
    let wait = manager
        .wait_agent(&root, Some(1000), &cancel)
        .await
        .unwrap();
    assert!(!wait.timed_out);
    for id in dropped {
        assert_eq!(wait.message.matches(&id).count(), 1, "{wait:?}");
    }
    assert_eq!(wait.message.matches("cancelled").count(), 2);
    assert_eq!(
        manager
            .cancel_agent_turn(&root, &child, Some(&interrupted_turn))
            .await
            .unwrap(),
        tools::HostCancelOutcome::StaleOrIdle
    );

    let outcome = manager
        .submit_user_message(&root, &child, "new direction".into(), vec![], None)
        .await
        .unwrap();
    let tools::SubagentUserSubmitOutcome::StartedTurn {
        turn_id: human_turn,
    } = outcome
    else {
        panic!("expected a new human turn, got {outcome:?}");
    };
    assert_ne!(human_turn, interrupted_turn);
    let listed = timeout(Duration::from_secs(5), async {
        loop {
            let listed = manager.list_agents(&root, Some(target)).await.unwrap();
            if listed.agents[0].last_turn_id.as_deref() == Some(&human_turn)
                && listed.agents[0].last_message.is_some()
            {
                break listed;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the new completed turn should be readable through list_agents");
    assert_eq!(listed.agents.len(), 1);
    assert_eq!(listed.agents[0].agent_status, AgentStatus::Completed);
    assert_eq!(
        listed.agents[0].last_message.as_deref(),
        Some("human result")
    );
    assert_eq!(listed.agents[0].truncated, Some(false));
    assert_eq!(
        manager.pending_inbox_len(&root),
        3,
        "the human turn owes no parent result"
    );
    manager.shutdown_descendants().await.unwrap();
    fixture.finish_turn().await;
    fixture.handle.shutdown().await.unwrap();
    fixture.handle.shutdown_history().await.unwrap();
}
