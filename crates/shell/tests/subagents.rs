use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationResponse, ThinkingLevel, ToolCall,
};
use sampler::{scripted_handle, EndpointUpdate, SamplingEvent, ScriptedProbe, ScriptedResponse};
use serde_json::Value;
use shell::session::{
    InjectTestPause, RewindTestHold, SessionEvent, SessionEventReceiver, ShutdownTestHold, TurnKey,
};
use shell::{
    definition_fingerprint, AgentHost, ChildConfigResolver, ChildSessionConfig,
    ChildSessionFactory, ConfigRef, ConfigSourceRef, CredentialRef, ExtensionOps, FollowUpRoute,
    PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings, PersistedSessionPolicy,
    ReloadConfigError, RouteSnapshot, SessionCommand, SessionHandle, SessionWiring, TurnOutcome,
};
use skills::{DiscoveryRoots, SkillsConfig};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tools::{
    AtomicPermission, FileOpLock, PermissionDecision, PermissionGrant, PermissionHandle,
    SessionPolicy,
};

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
}

fn assert_session_flags() {
    let wiring = SessionWiring::new(protocol::ProviderScope::new(
        ApiBackend::ChatCompletions,
        "test",
        "startup-model",
    ));
    assert!(wiring.subagents_enabled);
    assert!(!wiring.with_subagents(false).subagents_enabled);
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
        agent_definition(agent::PermissionMode::Default),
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
        agent_definition(agent::PermissionMode::Default),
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
        agent_definition(agent::PermissionMode::Default),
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
    assert!(handle.shutdown().await.is_ok());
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
        agent_definition(agent::PermissionMode::Default),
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
    assert_eq!(receipt, Ok(()));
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
            "earlier answer",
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
    assert_eq!(receipt, Ok(()));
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
    let snap = timeout(Duration::from_secs(2), handle.snapshot_for_subagent())
        .await
        .expect("snapshot")
        .expect("sampleable");
    assert_eq!(snap.policy.policy.source_rules(), rules);
    assert_eq!(snap.policy.writable_roots, vec![root.clone()]);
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
    assert_eq!(decoded.writable_roots, vec![root]);
    let restored = decoded.to_policy().expect("rules rebuild");
    assert_eq!(restored.policy.source_rules(), rules);
    assert_eq!(restored.writable_roots, policy.writable_roots);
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
        agent_definition(agent::PermissionMode::Default),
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
    let body = format!("<summary>\n{}\n</summary>", "y".repeat(520));
    SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(body, Vec::<ToolCall>::new()),
    }
}

async fn child_boot_preserves_parent_permission() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let permission = Arc::new(CountingPermission::new());
    let permission_handle: Arc<dyn PermissionHandle> = permission.clone();
    let lock = FileOpLock::new();
    let factory =
        ChildSessionFactory::new(permission_handle.clone(), lock, dir.path().join("children"))
            .with_sampler_factory(|_| scripted_handle(vec![]).0);
    let mut children = Vec::new();
    for mode in [
        agent::PermissionMode::Default,
        agent::PermissionMode::AcceptEdits,
        agent::PermissionMode::BypassPermissions,
    ] {
        let config = plain_child_config(cwd.clone(), mode, BTreeMap::new());
        children.push(factory.create(config).await.expect("child"));
    }
    assert_eq!(permission.bypass_sets(), 0);
    assert_eq!(permission.accept_sets(), 0);
    assert!(!permission.bypass());
    assert!(!permission.accept_edits());
    permission.set_accept_edits(true);
    for child in &children {
        assert!(child.permission().accept_edits());
        assert!(Arc::ptr_eq(&permission_handle, &child.permission()));
    }
    permission.set_bypass(true);
    for child in &children {
        assert!(child.permission().bypass());
    }
    assert_eq!(permission.bypass_sets(), 1);
    assert_eq!(permission.accept_sets(), 1);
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
    let chat = chat::ChatStateHandle::spawn(cwd.join("parent.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![]);
    let parent = AgentHost::new_session_with_handles(
        cwd.clone(),
        agent_definition(agent::PermissionMode::Default),
        sampler,
        chat,
        permission_handle.clone(),
        wiring,
    );
    assert!(parent.extensions().same_runtime(&parent.extensions()));
    assert!(!parent.extension_snapshot().dirty);

    let factory =
        ChildSessionFactory::new(permission_handle, lock.clone(), dir.path().join("children"))
            .with_sampler_factory(|_| scripted_handle(vec![]).0);
    let empty_child = factory
        .create(plain_child_config(
            cwd.clone(),
            agent::PermissionMode::BypassPermissions,
            BTreeMap::new(),
        ))
        .await
        .unwrap();
    assert!(!empty_child.extensions().same_runtime(&parent_ops));
    assert!(!empty_child.extension_snapshot().dirty);
    assert!(empty_child.mcp_status().is_empty());
    assert!(FileOpLock::ptr_eq(
        &lock,
        &empty_child.file_op_lock().expect("child lock")
    ));
    let child_slot = empty_child.live_route_slot().expect("child route slot");
    assert!(!Arc::ptr_eq(&live, &child_slot));
    assert_eq!(child_slot.lock().unwrap().model_id, "child-model");

    let mut child_mcp = BTreeMap::new();
    child_mcp.insert(
        "docs".into(),
        shell::McpServerConfig::stdio("docs", "child-echo"),
    );
    let busy_child = factory
        .create(plain_child_config(
            cwd.clone(),
            agent::PermissionMode::AcceptEdits,
            child_mcp,
        ))
        .await
        .unwrap();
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

    let saved = plain_child_config(cwd, agent::PermissionMode::Default, BTreeMap::new());
    let created = factory.create(saved.clone()).await.unwrap();
    let path = created.session_path();
    let id = created.session_id();
    created
        .push_item(ConversationItem::user("keep-this-transcript"))
        .await
        .unwrap();
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(before.contains("keep-this-transcript"));
    created.shutdown().await.unwrap();
    let reloaded = factory.reload(saved.clone(), path.clone()).await.unwrap();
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
    assert_eq!(parsed["version"], 1);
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
    changed.provider.revision = definition_fingerprint("edited definition").into();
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
    assert_eq!(snap.max_turns, 17);
    assert_eq!(snap.auto_compact_threshold_percent, 42);
    assert!(snap.policy.enforce_workspace_boundary);
    assert_eq!(snap.policy.writable_roots, vec![cwd.join("policy-root")]);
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
    let definition = agent_definition(agent::PermissionMode::Default);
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
    let reload_spec = PersistedChildConfig {
        version: 1,
        cwd: cwd.clone(),
        definition: PersistedAgentDefinition::from_definition(&definition),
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
    };
    ChildSessionConfig {
        cwd,
        definition,
        route,
        thinking_level: Some(ThinkingLevel::High),
        policy,
        mcp_servers,
        skills,
        discovery_roots,
        auto_compact_threshold_percent: 42,
        max_turns: 100,
        reload_spec,
    }
}

fn plain_child_config(
    cwd: PathBuf,
    mode: agent::PermissionMode,
    mcp_servers: BTreeMap<String, shell::McpServerConfig>,
) -> ChildSessionConfig {
    let route = route_snapshot(
        "child",
        endpoint("child-model", "https://child.example/v1", 50_000, 512, None),
        false,
        None,
    );
    let definition = agent_definition(mode);
    let policy = SessionPolicy::default();
    let skills = SkillsConfig::default();
    let discovery_roots = DiscoveryRoots {
        cwd: cwd.clone(),
        ..DiscoveryRoots::default()
    };
    let reload_spec = PersistedChildConfig {
        version: 1,
        cwd: cwd.clone(),
        definition: PersistedAgentDefinition::from_definition(&definition),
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
    };
    ChildSessionConfig {
        cwd,
        definition,
        route,
        thinking_level: None,
        policy,
        mcp_servers,
        skills,
        discovery_roots,
        auto_compact_threshold_percent: 85,
        max_turns: 100,
        reload_spec,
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

fn agent_definition(mode: agent::PermissionMode) -> agent::AgentDefinition {
    let mut definition = agent::AgentDefinition::builtin();
    definition.permission_mode = mode;
    definition.name = "parent-agent".into();
    definition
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
        query_params: Vec::new(),
        model: model.into(),
        context_window,
        max_completion_tokens,
        context_window_overridden: true,
        max_completion_tokens_overridden: true,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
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
    let mut cx = Context::from_waker(&waker);
    future.poll(&mut cx)
}

struct CountingPermission {
    inner: AtomicPermission,
    bypass_sets: AtomicUsize,
    accept_sets: AtomicUsize,
}

impl CountingPermission {
    fn new() -> Self {
        Self {
            inner: AtomicPermission::deny_by_default(),
            bypass_sets: AtomicUsize::new(0),
            accept_sets: AtomicUsize::new(0),
        }
    }

    fn bypass_sets(&self) -> usize {
        self.bypass_sets.load(Ordering::SeqCst)
    }

    fn accept_sets(&self) -> usize {
        self.accept_sets.load(Ordering::SeqCst)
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
