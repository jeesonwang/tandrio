//! Task 6: enabled-root assembly, prompts, permission attribution, and resume.
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use protocol::{
    ApiBackend, AuthScheme, ConversationItem, ConversationRequest, ConversationResponse,
    InvocationOutcome, ThinkingLevel, ToolCall,
};
use sampler::{
    scripted_handle, EndpointUpdate, SamplerConfig, SamplingEvent, ScriptedProbe, ScriptedResponse,
};
use shell::{
    definition_fingerprint, AgentHost, AgentRecord, ChildConfigResolver, ChildSessionConfig,
    ConfigRef, ConfigSourceRef, CredentialRef, FollowUpRoute, PersistedAgentDefinition,
    PersistedChildConfig, PersistedRouteSettings, PersistedSessionPolicy, ProviderOrigin,
    ReloadConfigError, RouteSnapshot, SessionCommand, SessionEvent, SessionHandle, SessionWiring,
    SubagentBoot, SubagentOrigins, SubagentStore, TurnOutcome, AGENT_RECORD_VERSION,
};
use skills::{DiscoveryRoots, SkillsConfig};
use tokio::sync::{oneshot, Notify};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{
    canonicalize_nearest_existing, AgentMessageMode, AgentSnapshot, AgentStatus, AtomicPermission,
    FileOpLock, ForkTurns, PermissionDecision, PermissionGrant, PermissionHandle,
    PermissionPreview, SubagentError,
};

const ROOT_PHRASES: [&str; 9] = [
    "# Multi-Agent Coordination",
    "Your canonical path in this agent tree is `/root`.",
    "`spawn_agent`:",
    "`send_agent_message`:",
    "`wait_agent`:",
    "`interrupt_agent`:",
    "`list_agents`:",
    "Shared workspace: all agents in this tree operate in the same project directory.",
    "Per-session shell isolation:",
];
const CHILD_BODY: &str = "CHILD-BODY-UNIQUE";
const NOTICE_BODY: &str = "NOTICE-BODY-UNIQUE";

fn test_uuid(index: u128) -> String {
    format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        (index >> 96) as u32,
        ((index >> 80) & 0xffff) as u16,
        ((index >> 64) & 0x0fff) as u16,
        ((index >> 48) & 0x0fff) as u16,
        index & 0xffff_ffff_ffff
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_effective_config_and_permissions() {
    let dir = tempfile::tempdir().expect("temp");
    let cwd = dir.path().to_path_buf();
    let origin = cwd.join("origin.txt");
    std::fs::write(&origin, "switched-def").unwrap();
    let revision = definition_fingerprint("switched-def");
    let mut switched = plain_route("switched", "switched-model", true);
    switched.startup_thinking = Some(ThinkingLevel::Medium);
    switched
        .thinking_map
        .insert(ThinkingLevel::Medium, "medium".into());
    switched
        .thinking_map
        .insert(ThinkingLevel::High, "high".into());
    let origins = origins_for(&origin, "switched", &revision, "docs");
    let resolver = Arc::new(SpecResolver);
    let configs = Arc::new(Mutex::new(Vec::<ChildSessionConfig>::new()));
    let plans = Arc::new(Mutex::new(VecDeque::from([
        ChildPlan::WritesThen(CHILD_BODY.into()),
        ChildPlan::Done("explorer-done".into()),
    ])));
    let child_tools = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let child_ext = Arc::new(Mutex::new(None));
    let permission = Arc::new(ScriptedPermission::new(vec![
        PermissionDecision::Deny,
        PermissionDecision::Cancelled,
    ]));
    let parent_release = Arc::new(Notify::new());
    let (parent_sampler, parent_probe) = scripted_handle(vec![gated_done(
        Arc::new(Notify::new()),
        Arc::clone(&parent_release),
        "parent-done",
    )]);
    let wiring = root_wiring(
        cwd.clone(),
        vec![
            plain_route("startup", "startup-model", false),
            switched.clone(),
        ],
        plain_route("startup", "startup-model", false),
        docs_mcp(),
        Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>,
        origins,
        capturing_factory(
            Arc::clone(&configs),
            Arc::clone(&plans),
            Arc::new(Mutex::new(Vec::new())),
        ),
        {
            let child_tools = Arc::clone(&child_tools);
            let child_ext = Arc::clone(&child_ext);
            move |child: &SessionHandle| {
                child_tools.lock().expect("tools").push(child.tool_names());
                *child_ext.lock().expect("ext") = Some(child.extensions());
            }
        },
        parent_sampler,
    )
    .with_policy(super::marker_policy(cwd.clone()));
    let handle = open_root(
        &cwd,
        wiring,
        Arc::clone(&permission) as Arc<dyn PermissionHandle>,
        None,
    )
    .await;
    handle
        .set_route("switched".into(), "switched-model".into())
        .await
        .expect("model");
    handle
        .set_effort(ThinkingLevel::High)
        .await
        .expect("effort");
    handle.extensions().set_skill_enabled("demo", false);
    let events = Arc::new(Mutex::new(Vec::<SessionEvent>::new()));
    {
        let events = Arc::clone(&events);
        let mut rx = handle.subscribe().expect("events");
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                events.lock().expect("events").push(event);
            }
        });
    }
    let prompt = begin_prompt(&handle, "parent-turn");
    wait_submits(&parent_probe, 1).await;
    let control = handle.agent_control().expect("root control");
    assert!(five_tools_present(&handle.tool_names()));
    let spawned = control
        .spawn_agent(
            "note_worker",
            "write the note".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("parent-turn"),
            "call-spawn-1",
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    let path = spawned.task_name.clone();
    assert_eq!(path, "/root/note_worker");
    let child_sid = control
        .snapshots()
        .await
        .expect("snapshots")
        .into_iter()
        .find(|snap| snap.canonical_path == path)
        .expect("child snap")
        .session_id;
    let waited = timeout(
        Duration::from_secs(15),
        control.wait_agent(10_000, &CancellationToken::new()),
    )
    .await
    .expect("wait timeout")
    .expect("wait");
    assert!(!waited.timed_out, "{waited:?}");

    control
        .send_agent_message(
            &path,
            "write it again".into(),
            AgentMessageMode::Steer,
            Some("parent-turn"),
            "call-send-2",
            &CancellationToken::new(),
        )
        .await
        .expect("append after deny");
    let waited_again = timeout(
        Duration::from_secs(15),
        control.wait_agent(10_000, &CancellationToken::new()),
    )
    .await
    .expect("second wait timeout")
    .expect("second wait");
    assert!(!waited_again.timed_out, "{waited_again:?}");

    // Also spawn an explorer child to confirm read-only role disables coordination tools.
    control
        .spawn_agent(
            "explorer_child",
            "inspect workspace".into(),
            Some("explorer"),
            Some(ForkTurns::None),
            None,
            None,
            Some("parent-turn"),
            "call-spawn-explorer",
            &CancellationToken::new(),
        )
        .await
        .expect("explorer spawn");

    parent_release.notify_one();
    let outcome = timeout(Duration::from_secs(10), prompt)
        .await
        .expect("parent prompt")
        .expect("parent actor");
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );

    let captured = configs.lock().expect("configs").clone();
    assert!(!captured.is_empty(), "child config missing");
    let child = &captured[0];
    assert_eq!(child.route.model_id, "switched-model");
    assert_eq!(child.route.route_name, "switched");
    assert_ne!(child.route.model_id, "startup-model");
    assert_eq!(child.thinking_level, Some(ThinkingLevel::High));
    assert!(child.skills.disabled.iter().any(|name| name == "demo"));
    assert!(child.mcp_servers.contains_key("docs"));
    assert!(matches!(
        child.reload_spec.provider.source,
        ConfigSourceRef::File { .. }
    ));
    assert_eq!(child.reload_spec.provider.selector, "provider:switched");
    assert_eq!(child.reload_spec.provider.revision, revision);
    assert!(child.reload_spec.mcp.contains_key("docs"));

    let previews = permission.previews();
    assert!(previews.len() >= 2, "{previews:?}");
    for preview in &previews {
        assert_eq!(preview.source_agent_path.as_deref(), Some(path.as_str()));
        assert_eq!(
            preview.source_session_id.as_deref(),
            Some(child_sid.as_str())
        );
        assert!(preview.summary.contains(&path), "{}", preview.summary);
    }
    let child_path = control
        .snapshots()
        .await
        .expect("snapshots")
        .into_iter()
        .find(|snap| snap.canonical_path == path)
        .and_then(|snap| snap.session_path)
        .expect("child path");
    let outcomes = tool_outcomes(Path::new(&child_path));
    assert!(
        outcomes.contains(&InvocationOutcome::Denied),
        "{outcomes:?}"
    );
    assert!(
        outcomes.contains(&InvocationOutcome::Cancelled),
        "{outcomes:?}"
    );
    assert!(!cwd.join("child-write.txt").exists());
    assert_eq!(permission.bypass_sets(), 0);
    assert_eq!(permission.accept_sets(), 0);

    let seen = events.lock().expect("events").clone();
    assert!(seen.iter().any(|event| matches!(
        event,
        SessionEvent::SubagentUpdated { snapshot } if snapshot.canonical_path == path
    )));
    assert!(!seen.iter().any(|event| matches!(
        event,
        SessionEvent::TextDelta { text } if text.contains(CHILD_BODY)
    )));
    let child_names = child_tools.lock().expect("tools").clone();
    assert!(child_names.len() >= 2);
    assert!(five_tools_present(&child_names[0]));
    assert!(!five_tools_present(&child_names[1]));
    let child_extensions = child_ext.lock().expect("ext").clone().expect("child ext");
    assert!(!handle.extensions().same_runtime(&child_extensions));
    let parent_names_before: Vec<_> = handle
        .mcp_status()
        .into_iter()
        .map(|info| info.name)
        .collect();
    handle.shutdown_subagents().await.expect("child shutdown");
    let parent_names_after: Vec<_> = handle
        .mcp_status()
        .into_iter()
        .map(|info| info.name)
        .collect();
    assert_eq!(parent_names_before, parent_names_after);
    assert!(parent_names_after.iter().any(|name| name == "docs"));
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_parent_cancel_preserves_started_child() {
    let dir = tempfile::tempdir().expect("temp");
    let cwd = dir.path().to_path_buf();
    let origin = cwd.join("origin.txt");
    std::fs::write(&origin, "cancel-def").unwrap();
    let revision = definition_fingerprint("cancel-def");
    let child_started = Arc::new(Notify::new());
    let child_release = Arc::new(Notify::new());
    let plans = Arc::new(Mutex::new(VecDeque::from([ChildPlan::GatedThenDone {
        started: Arc::clone(&child_started),
        release: Arc::clone(&child_release),
        first: "child-kept".into(),
        second: "child-appended".into(),
    }])));
    let child_tools = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let turn_b_started = Arc::new(Notify::new());
    let turn_b_release = Arc::new(Notify::new());
    let (sampler, probe) = scripted_handle(vec![
        ScriptedResponse::HangUntilCancel,
        gated_done(
            Arc::clone(&turn_b_started),
            Arc::clone(&turn_b_release),
            "turn-b",
        ),
    ]);
    let wiring = root_wiring(
        cwd.clone(),
        vec![plain_route("startup", "startup-model", false)],
        plain_route("startup", "startup-model", false),
        BTreeMap::new(),
        Arc::new(SpecResolver),
        origins_for(&origin, "startup", &revision, "docs"),
        capturing_factory(
            Arc::new(Mutex::new(Vec::new())),
            plans,
            Arc::new(Mutex::new(Vec::new())),
        ),
        {
            let child_tools = Arc::clone(&child_tools);
            move |child: &SessionHandle| {
                child_tools.lock().expect("tools").push(child.tool_names());
            }
        },
        sampler,
    );
    let permission = Arc::new(AtomicPermission::deny_by_default());
    let handle = open_root(&cwd, wiring, permission, None).await;
    assert!(five_tools_present(&handle.tool_names()));
    let prompt_a = begin_prompt(&handle, "turn-a");
    wait_submits(&probe, 1).await;
    let control = handle.agent_control().expect("control");
    let spawned = control
        .spawn_agent(
            "kept_worker",
            "stay running".into(),
            Some("explorer"),
            Some(ForkTurns::None),
            None,
            None,
            Some("turn-a"),
            "call-spawn-kept",
            &CancellationToken::new(),
        )
        .await
        .expect("spawn");
    timeout(Duration::from_secs(10), child_started.notified())
        .await
        .expect("child stayed in flight");
    let (cancel_tx, cancel_rx) = oneshot::channel();
    handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: false,
        respond_to: cancel_tx,
    });
    timeout(Duration::from_secs(10), cancel_rx)
        .await
        .expect("cancel timeout")
        .expect("cancel actor");
    let outcome_a = timeout(Duration::from_secs(10), prompt_a)
        .await
        .expect("turn a")
        .expect("turn a actor");
    assert!(matches!(outcome_a, TurnOutcome::Cancelled), "{outcome_a:?}");
    child_release.notify_one();
    let waited = timeout(
        Duration::from_secs(10),
        control.wait_agent(10_000, &CancellationToken::new()),
    )
    .await
    .expect("wait timeout")
    .expect("wait");
    assert!(!waited.timed_out, "{waited:?}");
    assert!(waited.message.contains("kept_worker"), "{waited:?}");
    let prompt_b = begin_prompt(&handle, "turn-b");
    timeout(Duration::from_secs(10), turn_b_started.notified())
        .await
        .expect("turn b");
    let sent = control
        .send_agent_message(
            &spawned.task_name,
            "append after cancel".into(),
            AgentMessageMode::Steer,
            Some("turn-b"),
            "call-send-kept",
            &CancellationToken::new(),
        )
        .await
        .expect("follow-up");
    assert!(sent.accepted && !sent.message_id.is_empty());
    turn_b_release.notify_one();
    timeout(Duration::from_secs(10), prompt_b)
        .await
        .expect("turn b done")
        .expect("turn b actor");
    let names = child_tools.lock().expect("tools").clone();
    assert!(!names.is_empty());
    assert!(!five_tools_present(&names[0]));

    let disabled = open_root(
        &cwd,
        disabled_wiring(cwd.clone()),
        Arc::new(AtomicPermission::deny_by_default()),
        None,
    )
    .await;
    assert!(disabled.agent_control().is_none());
    assert!(!five_tools_present(&disabled.tool_names()));
    disabled.shutdown().await.expect("disabled shutdown");
    handle
        .shutdown_subagents()
        .await
        .expect("shutdown children");
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_resume_loads_records() {
    let dir = tempfile::tempdir().expect("temp");
    let cwd = canonicalize_nearest_existing(dir.path()).unwrap();
    let origin = cwd.join("origin.txt");
    std::fs::write(&origin, "resume-def").unwrap();
    let good_rev = definition_fingerprint("resume-def");
    let parent_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
    let parent_path = cwd.join(format!("{parent_id}.jsonl"));
    write_parent_jsonl(&parent_path);
    let store = SubagentStore::open(&parent_path).expect("store");
    let seed_cfg = seed_config(&cwd, &origin, &good_rev);
    let bad_cfg = seed_config(&cwd, &origin, "rev-bad");

    let sid1 = test_uuid(0x01);
    let sid2 = test_uuid(0x02);
    let sid3 = test_uuid(0x03);
    let sid4 = test_uuid(0x04);
    let sid5 = test_uuid(0x05);
    let sid6 = test_uuid(0x06);
    for file in [
        "running.jsonl",
        "completed.jsonl",
        "errored.jsonl",
        "changed.jsonl",
        "shutdown.jsonl",
    ] {
        std::fs::write(store.directory().join(file), "{\"schema_version\":4}\n").unwrap();
    }

    store
        .write_record(&seeded_record(
            parent_id,
            &sid1,
            "pending_no_tx",
            AgentStatus::PendingInit,
            false,
            None,
            &seed_cfg,
        ))
        .unwrap();
    store
        .write_record(&seeded_record(
            parent_id,
            &sid2,
            "was_running",
            AgentStatus::Running,
            true,
            Some(store.directory().join("running.jsonl")),
            &seed_cfg,
        ))
        .unwrap();
    store
        .write_record(&seeded_record(
            parent_id,
            &sid3,
            "was_completed",
            AgentStatus::Completed,
            true,
            Some(store.directory().join("completed.jsonl")),
            &seed_cfg,
        ))
        .unwrap();
    store
        .write_record(&seeded_record(
            parent_id,
            &sid4,
            "was_errored",
            AgentStatus::Errored,
            true,
            Some(store.directory().join("errored.jsonl")),
            &seed_cfg,
        ))
        .unwrap();
    store
        .write_record(&seeded_record(
            parent_id,
            &sid5,
            "bad_cfg",
            AgentStatus::Completed,
            true,
            Some(store.directory().join("changed.jsonl")),
            &bad_cfg,
        ))
        .unwrap();
    store
        .write_record(&seeded_record(
            parent_id,
            &sid6,
            "was_shutdown",
            AgentStatus::Shutdown,
            false,
            Some(store.directory().join("shutdown.jsonl")),
            &seed_cfg,
        ))
        .unwrap();

    let creates = Arc::new(AtomicUsize::new(0));
    let seeded_handle = open_root(
        &cwd,
        counting_wiring(cwd.clone(), &origin, &good_rev, Arc::clone(&creates)),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(parent_path.clone()),
    )
    .await;
    assert_eq!(creates.load(Ordering::SeqCst), 0);
    let control = seeded_handle.agent_control().expect("seeded control");
    let snaps = control.snapshots().await.expect("seeded snapshots");
    assert_snapshot(&snaps, &sid1, AgentStatus::Interrupted, false);
    assert_snapshot(&snaps, &sid2, AgentStatus::Interrupted, true);
    assert_snapshot(&snaps, &sid3, AgentStatus::Completed, true);
    assert_snapshot(&snaps, &sid4, AgentStatus::Errored, true);
    assert_snapshot(&snaps, &sid6, AgentStatus::Shutdown, false);
    let bad = snaps
        .iter()
        .find(|snap| snap.session_id == sid5)
        .expect("bad");
    assert_eq!(bad.status, AgentStatus::Completed);
    assert!(!bad.resumable);
    assert!(!bad.resident);
    assert_eq!(bad.reload_failure.as_deref(), Some("config_changed"));
    seeded_handle
        .shutdown_subagents()
        .await
        .expect("seed shutdown");
    seeded_handle.shutdown().await.expect("seed session");

    let corrupt_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2";
    let corrupt_path = cwd.join(format!("{corrupt_id}.jsonl"));
    write_parent_jsonl(&corrupt_path);
    let corrupt_store = SubagentStore::open(&corrupt_path).expect("corrupt store");
    std::fs::write(
        corrupt_store
            .directory()
            .join(format!("{}.meta.json", test_uuid(0x99))),
        "{ \"secret\": \"sk-corrupt-secret\"",
    )
    .unwrap();
    let corrupt = AgentHost::new_session_with_max_turns(
        cwd.clone(),
        dummy_sampler("startup-model"),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(corrupt_path),
        None,
        counting_wiring(
            cwd.clone(),
            &origin,
            &good_rev,
            Arc::new(AtomicUsize::new(0)),
        )
        .with_sampler_override(scripted_handle(vec![super::completed("unused")]).0),
    )
    .await;
    match corrupt {
        Ok(handle) => {
            let _ = handle.shutdown().await;
            panic!("corrupt metadata opened a session");
        }
        Err(error) => {
            let text = error.to_string();
            assert!(!text.contains("sk-corrupt-secret"), "{text}");
            assert!(
                text.contains("persistence") || text.contains("subagent") || text.contains("EOF"),
                "{text}"
            );
        }
    }

    let marker = "MARKER-UNTRUNCATED-BODY-0123456789".repeat(32);
    let live_dir = tempfile::tempdir().expect("live");
    let live_cwd = canonicalize_nearest_existing(live_dir.path()).unwrap();
    let live_origin = live_cwd.join("origin.txt");
    std::fs::write(&live_origin, "live-def").unwrap();
    let live_rev = definition_fingerprint("live-def");
    let live_parent = live_cwd.join("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa3.jsonl");
    write_parent_jsonl(&live_parent);
    let mut original = plain_route("original", "original-model", true);
    original.startup_thinking = Some(ThinkingLevel::Medium);
    original
        .thinking_map
        .insert(ThinkingLevel::Medium, "medium".into());
    original
        .thinking_map
        .insert(ThinkingLevel::High, "high".into());
    let later = plain_route("later", "later-model", false);
    let live_plans = Arc::new(Mutex::new(VecDeque::from([ChildPlan::Done(
        "created".into(),
    )])));
    let live_release = Arc::new(Notify::new());
    let (live_sampler, live_probe) = scripted_handle(vec![gated_done(
        Arc::new(Notify::new()),
        Arc::clone(&live_release),
        "live-parent",
    )]);
    let live = open_root(
        &live_cwd,
        root_wiring(
            live_cwd.clone(),
            vec![
                plain_route("startup", "startup-model", false),
                original.clone(),
            ],
            plain_route("startup", "startup-model", false),
            named_mcp("original-docs"),
            Arc::new(SpecResolver),
            origins_for(&live_origin, "original", &live_rev, "original-docs"),
            capturing_factory(
                Arc::new(Mutex::new(Vec::new())),
                live_plans,
                Arc::new(Mutex::new(Vec::new())),
            ),
            |_child| {},
            live_sampler,
        ),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(live_parent.clone()),
    )
    .await;
    live.set_route("original".into(), "original-model".into())
        .await
        .expect("original model");
    live.set_effort(ThinkingLevel::High).await.expect("effort");
    live.extensions().set_skill_enabled("demo", false);
    let live_prompt = begin_prompt(&live, "create-child");
    wait_submits(&live_probe, 1).await;
    let created = live
        .agent_control()
        .expect("live control")
        .spawn_agent(
            "resumable_child",
            marker.clone(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("create-child"),
            "call-create-child",
            &CancellationToken::new(),
        )
        .await
        .expect("create child");
    timeout(
        Duration::from_secs(10),
        live.agent_control()
            .expect("live control")
            .wait_agent(10_000, &CancellationToken::new()),
    )
    .await
    .expect("create wait")
    .expect("create wait result");
    live_release.notify_one();
    timeout(Duration::from_secs(10), live_prompt)
        .await
        .expect("live prompt")
        .expect("live actor");
    live.shutdown_subagents().await.expect("unload child");
    let unloaded_child = live
        .subagent_control()
        .expect("live control")
        .snapshots()
        .await
        .expect("unloaded snaps")
        .into_iter()
        .find(|snap| snap.task_name == created.task_name)
        .and_then(|snap| snap.session_path);
    live.shutdown().await.expect("close live");
    live.shutdown_history().await.expect("close live history");
    drop(live);
    if let Some(path) = unloaded_child.as_deref() {
        super::wait_history_writer_released(Path::new(path)).await;
    }
    super::wait_history_writer_released(&live_parent).await;

    let resumed_configs = Arc::new(Mutex::new(Vec::<ChildSessionConfig>::new()));
    let resumed_started = Arc::new(Notify::new());
    let resumed_release = Arc::new(Notify::new());
    let resumed_probes = Arc::new(Mutex::new(Vec::<ScriptedProbe>::new()));
    let resumed_plans = Arc::new(Mutex::new(VecDeque::from([ChildPlan::Gated {
        started: Arc::clone(&resumed_started),
        release: Arc::clone(&resumed_release),
        text: "appended".into(),
    }])));
    let parent_started = Arc::new(Notify::new());
    let parent_release = Arc::new(Notify::new());
    let (resumed_sampler, _resumed_probe) = scripted_handle(vec![gated_done(
        Arc::clone(&parent_started),
        Arc::clone(&parent_release),
        "resumed-parent",
    )]);
    let resumed = open_root(
        &live_cwd,
        root_wiring(
            live_cwd.clone(),
            vec![later.clone()],
            later,
            named_mcp("replaced-docs"),
            Arc::new(SpecResolver),
            origins_for(&live_origin, "later", &live_rev, "replaced-docs"),
            capturing_factory(
                Arc::clone(&resumed_configs),
                resumed_plans,
                Arc::clone(&resumed_probes),
            ),
            |_child| {},
            resumed_sampler,
        ),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(live_parent.clone()),
    )
    .await;
    let resumed_control = resumed.agent_control().expect("resumed control");
    let snaps = resumed_control
        .snapshots()
        .await
        .expect("snaps before send");
    let row = snaps
        .iter()
        .find(|row| row.canonical_path == created.task_name)
        .expect("old child");
    assert!(row.resumable);
    assert!(!row.resident);
    assert!(resumed_configs.lock().expect("configs").is_empty());
    let resumed_prompt = begin_prompt(&resumed, "append");
    timeout(Duration::from_secs(10), parent_started.notified())
        .await
        .expect("resumed checkpoint");
    let child_wait = resumed_started.notified();
    tokio::pin!(child_wait);
    resumed_control
        .send_agent_message(
            &created.task_name,
            "follow the old transcript".into(),
            AgentMessageMode::Steer,
            Some("append"),
            "call-reload-old",
            &CancellationToken::new(),
        )
        .await
        .expect("append");
    timeout(Duration::from_secs(10), child_wait)
        .await
        .expect("resumed child request");
    let request = resumed_probes
        .lock()
        .expect("probes")
        .last()
        .expect("probe")
        .captured_requests()
        .last()
        .cloned()
        .expect("child request");
    let request_blob = format!("{request:?}");
    assert!(request_blob.contains(&marker), "transcript was truncated");
    let captured = resumed_configs.lock().expect("configs").clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].route.model_id, "original-model");
    assert_ne!(captured[0].route.model_id, "later-model");
    assert!(captured[0]
        .skills
        .disabled
        .iter()
        .any(|name| name == "demo"));
    assert!(captured[0].mcp_servers.contains_key("original-docs"));
    assert!(!captured[0].mcp_servers.contains_key("replaced-docs"));
    assert_eq!(
        captured[0].mcp_servers["original-docs"].command.as_deref(),
        Some("original-cmd")
    );
    let child_path = resumed_control
        .snapshots()
        .await
        .expect("resumed snaps")
        .into_iter()
        .find(|snap| snap.canonical_path == created.task_name)
        .and_then(|snap| snap.session_path)
        .expect("child session");
    let child_file = std::fs::read_to_string(&child_path).expect("child jsonl");
    assert!(child_file.contains(&marker));
    let parent_dir = live_parent.parent().expect("parent dir");
    let listed_sessions = chat::list_session_paths(parent_dir).expect("sessions");
    assert!(listed_sessions
        .iter()
        .all(|path| path != Path::new(&child_path)));
    resumed_release.notify_one();
    parent_release.notify_one();
    timeout(Duration::from_secs(10), resumed_prompt)
        .await
        .expect("resumed prompt")
        .expect("resumed actor");
    resumed
        .shutdown_subagents()
        .await
        .expect("resumed children");
    resumed.shutdown().await.expect("resumed session");

    let fresh_dir = tempfile::tempdir().expect("fresh");
    let fresh = open_root(
        fresh_dir.path(),
        counting_wiring(
            fresh_dir.path().to_path_buf(),
            &origin,
            &good_rev,
            Arc::new(AtomicUsize::new(0)),
        ),
        Arc::new(AtomicPermission::deny_by_default()),
        None,
    )
    .await;
    let fresh_rows = fresh
        .agent_control()
        .expect("fresh control")
        .list_agents(None)
        .await
        .expect("fresh list");
    assert_eq!(fresh_rows.agents.len(), 1);
    assert_eq!(fresh_rows.agents[0].agent_name, "/root");
    fresh.delete().await.expect("delete fresh");

    let bind_dir = tempfile::tempdir().expect("bind");
    let bind_chat =
        chat::ChatStateHandle::spawn(bind_dir.path().join("parent.jsonl"), "sys".into())
            .await
            .expect("bind chat");
    let bind_store = shell::SubagentStore::open(bind_chat.path()).expect("bind store");
    let (bind_sampler, _bind_probe) = scripted_handle(vec![super::completed("unused")]);
    let bind_wiring = SessionWiring::new(protocol::ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_active_route(plain_route("startup", "startup-model", false))
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(Arc::new(SpecResolver))
    .with_prepared_subagent_boot(SubagentBoot::empty(bind_store))
    .with_fail_subagent_bind();
    let bind_handle = AgentHost::new_session_with_handles_and_max_turns(
        bind_dir.path().to_path_buf(),
        bind_sampler,
        bind_chat,
        Arc::new(AtomicPermission::deny_by_default()),
        bind_wiring,
        None,
    );
    let rejected = bind_handle.submit_prompt("after-bind-failure".into());
    assert_eq!(rejected.unwrap_err(), "session actor closed");
    let unbound = bind_handle
        .agent_control()
        .expect("slot stays registered")
        .list_agents(None)
        .await
        .unwrap_err();
    match unbound {
        SubagentError::Runtime(message) => {
            assert!(message.contains("not bound"), "{message}");
        }
        other => panic!("unbound list returned {other:?}"),
    }
    let shutdown_error = bind_handle.shutdown().await.unwrap_err();
    assert!(
        shutdown_error.contains("cleanup could be confirmed"),
        "{shutdown_error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reload_failure_emits_when_cache_is_full() {
    let dir = tempfile::tempdir().expect("temp");
    let cwd = canonicalize_nearest_existing(dir.path()).unwrap();
    let origin = cwd.join("origin.txt");
    std::fs::write(&origin, "resume-def").unwrap();
    let revision = definition_fingerprint("resume-def");
    let parent_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaa10";
    let parent_path = parent_file(&cwd, parent_id);
    let store = SubagentStore::open(&parent_path).expect("store");
    let config = seed_config(&cwd, &origin, &revision);
    let target_sid = test_uuid(0x1000);
    std::fs::write(
        store.directory().join("target.jsonl"),
        "{\"schema_version\":4}\n",
    )
    .unwrap();
    let mut target_record = seeded_record(
        parent_id,
        &target_sid,
        "target",
        AgentStatus::Completed,
        true,
        Some(store.directory().join("target.jsonl")),
        &config,
    );
    target_record.updated_at = "2026-10-07T00:00:00Z".into();
    store.write_record(&target_record).unwrap();
    for index in 1..=64u128 {
        let id = test_uuid(0x2000 + index);
        let jpath = store.directory().join(format!("{index:04x}.jsonl"));
        std::fs::write(&jpath, "{\"schema_version\":4}\n").unwrap();
        let mut record = seeded_record(
            parent_id,
            &id,
            &format!("peer_{index}"),
            AgentStatus::Completed,
            true,
            Some(jpath),
            &config,
        );
        record.updated_at = "2026-10-08T00:00:00Z".into();
        store.write_record(&record).unwrap();
    }
    let fail = Arc::new(AtomicBool::new(false));
    let (sampler, _probe) = scripted_handle(vec![super::completed("seed")]);
    let handle = open_root(
        &cwd,
        root_wiring(
            cwd.clone(),
            vec![plain_route("startup", "startup-model", false)],
            plain_route("startup", "startup-model", false),
            BTreeMap::new(),
            Arc::new(GateResolver {
                fail: Arc::clone(&fail),
            }),
            origins_for(&origin, "startup", &revision, "docs"),
            capturing_factory(
                Arc::new(Mutex::new(Vec::new())),
                Arc::new(Mutex::new(VecDeque::new())),
                Arc::new(Mutex::new(Vec::new())),
            ),
            |_child| {},
            sampler,
        ),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(parent_path),
    )
    .await;
    let control = handle.agent_control().expect("control");
    let before = control.snapshots().await.expect("all records");
    assert_eq!(before.len(), 66); // /root + target + 64 peers
    fail.store(true, Ordering::SeqCst);
    let mut events = handle.subscribe().expect("events");
    let failed = control
        .send_agent_message(
            "/root/target",
            "reload the child".into(),
            AgentMessageMode::Queue,
            None,
            "call-reload-fail",
            &CancellationToken::new(),
        )
        .await
        .expect_err("resolver failure");
    assert!(
        matches!(failed, SubagentError::NotResumable(_)),
        "resolver failure aborted with {failed:?}"
    );
    let snaps = control.snapshots().await.expect("snapshots");
    assert_eq!(snaps.len(), 66, "reload failure evicted sibling records");
    let kept = snaps
        .iter()
        .find(|snap| snap.session_id == target_sid)
        .expect("target kept");
    assert_eq!(kept.reload_failure.as_deref(), Some("config_changed"));
    assert!(!kept.resumable);
    assert!(
        snaps
            .iter()
            .any(|snap| snap.canonical_path == "/root/peer_2" && snap.resumable),
        "resolver failure affected sibling"
    );
    let mut updated = None;
    while let Ok(event) = events.try_recv() {
        if let SessionEvent::SubagentUpdated { snapshot } = event {
            if snapshot.session_id == target_sid {
                updated = Some(snapshot);
            }
        }
    }
    let updated = updated.expect("missing SubagentUpdated");
    assert_eq!(updated.reload_failure.as_deref(), Some("config_changed"));
    handle.shutdown_subagents().await.expect("children");
    handle.shutdown().await.expect("parent");
}

struct GateResolver {
    fail: Arc<AtomicBool>,
}

#[async_trait]
impl ChildConfigResolver for GateResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(ReloadConfigError::ConfigChanged);
        }
        SpecResolver.resolve(saved).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_prompt_matches_runtime_tools() {
    let public_prompt = include_str!("../../../agent/templates/prompt.md");
    assert!(!public_prompt.contains("spawn_subagent"));
    assert!(!public_prompt.contains("spawn_agent"));

    let enabled = capture_root_prompt(true, true).await;
    assert_prompt_tools(&enabled, true);
    let disabled = capture_root_prompt(false, true).await;
    assert_prompt_tools(&disabled, false);
    let unresolved = capture_root_prompt(true, false).await;
    assert_prompt_tools(&unresolved, false);

    let dir = tempfile::tempdir().expect("temp");
    let cwd = dir.path().to_path_buf();
    let origin = cwd.join("origin.txt");
    std::fs::write(&origin, "prompt-def").unwrap();
    let revision = definition_fingerprint("prompt-def");
    let child_started = Arc::new(Notify::new());
    let child_release = Arc::new(Notify::new());
    let probes = Arc::new(Mutex::new(Vec::<ScriptedProbe>::new()));
    let plans = Arc::new(Mutex::new(VecDeque::from([ChildPlan::Gated {
        started: Arc::clone(&child_started),
        release: Arc::clone(&child_release),
        text: "worker".into(),
    }])));
    let parent_release = Arc::new(Notify::new());
    let (sampler, probe) = scripted_handle(vec![gated_done(
        Arc::new(Notify::new()),
        Arc::clone(&parent_release),
        "parent",
    )]);
    let parent = open_root(
        &cwd,
        root_wiring(
            cwd.clone(),
            vec![plain_route("startup", "startup-model", false)],
            plain_route("startup", "startup-model", false),
            BTreeMap::new(),
            Arc::new(SpecResolver),
            origins_for(&origin, "startup", &revision, "docs"),
            capturing_factory(Arc::new(Mutex::new(Vec::new())), plans, Arc::clone(&probes)),
            |_child| {},
            sampler,
        ),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(parent_file(&cwd, "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa4")),
    )
    .await;
    let prompt = begin_prompt(&parent, "hold");
    wait_submits(&probe, 1).await;
    parent
        .agent_control()
        .expect("control")
        .spawn_agent(
            "ro_explorer",
            "work".into(),
            Some("explorer"),
            Some(ForkTurns::None),
            None,
            None,
            Some("hold"),
            "call-ro-explorer",
            &CancellationToken::new(),
        )
        .await
        .expect("child");
    timeout(Duration::from_secs(10), child_started.notified())
        .await
        .expect("child prompt");
    let child_request = probes
        .lock()
        .expect("probes")
        .last()
        .expect("child probe")
        .captured_requests()
        .last()
        .cloned()
        .expect("child request");
    let child_system = system_text(&child_request);
    let child_tools = serde_json::to_string(&child_request.tools).unwrap();
    assert!(
        !child_system.contains("# Multi-Agent Coordination"),
        "{child_system}"
    );
    assert!(!child_system.contains("spawn_agent"), "{child_system}");
    assert!(!child_system.contains("spawn_subagent"), "{child_system}");
    for name in super::COORD_TOOLS {
        assert!(!child_tools.contains(name), "{child_tools}");
    }
    child_release.notify_one();
    parent_release.notify_one();
    timeout(Duration::from_secs(10), prompt)
        .await
        .expect("parent")
        .expect("parent actor");
    let resumed_path = parent.session_path();
    parent.shutdown_subagents().await.expect("children");
    let child_path = parent
        .subagent_control()
        .expect("control")
        .snapshots()
        .await
        .expect("child path")
        .into_iter()
        .find_map(|snap| snap.session_path);
    parent.shutdown().await.expect("parent");
    parent.shutdown_history().await.expect("parent history");
    drop(parent);
    if let Some(path) = child_path.as_deref() {
        super::wait_history_writer_released(Path::new(path)).await;
    }
    super::wait_history_writer_released(&resumed_path).await;
    let resumed = capture_existing_prompt(&cwd, &resumed_path, &origin, &revision).await;
    let resumed_system = system_text(&resumed);
    assert!(resumed_system.contains("spawn_agent"), "{resumed_system}");
    for phrase in ROOT_PHRASES {
        assert!(
            resumed_system.contains(phrase),
            "resumed missing {phrase}: {resumed_system}"
        );
    }
    assert!(
        !resumed_system.contains("spawn_subagent"),
        "{resumed_system}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_prompt_wait_notice_tool_pairing() {
    let dir = tempfile::tempdir().expect("temp");
    let cwd = dir.path().to_path_buf();
    let origin = cwd.join("origin.txt");
    std::fs::write(&origin, "wait-def").unwrap();
    let revision = definition_fingerprint("wait-def");
    let child_release = Arc::new(Notify::new());
    let plans = Arc::new(Mutex::new(VecDeque::from([ChildPlan::Gated {
        started: Arc::new(Notify::new()),
        release: Arc::clone(&child_release),
        text: NOTICE_BODY.into(),
    }])));
    let next_started = Arc::new(Notify::new());
    let next_release = Arc::new(Notify::new());
    let (sampler, probe) = scripted_handle(vec![
        tool_call_response(
            "call-spawn",
            "spawn_agent",
            r#"{"task_name":"worker_a","message":"child-task","fork_turns":"none"}"#,
        ),
        tool_call_response("call-wait", "wait_agent", r#"{"timeout_ms":30000}"#),
        gated_done(
            Arc::clone(&next_started),
            Arc::clone(&next_release),
            "after-wait",
        ),
    ]);
    let parent = open_root(
        &cwd,
        root_wiring(
            cwd.clone(),
            vec![plain_route("startup", "startup-model", false)],
            plain_route("startup", "startup-model", false),
            BTreeMap::new(),
            Arc::new(SpecResolver),
            origins_for(&origin, "startup", &revision, "docs"),
            capturing_factory(
                Arc::new(Mutex::new(Vec::new())),
                plans,
                Arc::new(Mutex::new(Vec::new())),
            ),
            |_child| {},
            sampler,
        ),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(parent_file(&cwd, "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa5")),
    )
    .await;
    let mut events = parent.subscribe().expect("events");
    let prompt = begin_prompt(&parent, "use-wait");
    timeout(Duration::from_secs(15), async {
        loop {
            match events.recv().await {
                Some(SessionEvent::ToolStarted { name, .. }) if name == "wait_agent" => break,
                Some(_) => {}
                None => panic!("events ended before wait"),
            }
        }
    })
    .await
    .expect("wait tool");
    child_release.notify_one();
    timeout(Duration::from_secs(15), next_started.notified())
        .await
        .expect("request after wait");
    let request = probe
        .captured_requests()
        .last()
        .cloned()
        .expect("post-wait request");
    let mut saw_wait = false;
    let mut saw_msg = false;
    for item in &request.items {
        match item {
            ConversationItem::ToolResult(result) => {
                assert_ne!(result.content, "interrupted");
                if result.tool_call_id == "call-wait" {
                    saw_wait = true;
                    assert!(
                        !result.content.contains(NOTICE_BODY),
                        "TurnResult body leaked into wait json: {}",
                        result.content
                    );
                }
            }
            ConversationItem::AgentMessage(msg) if msg.body.contains(NOTICE_BODY) => {
                saw_msg = true;
            }
            _ => {}
        }
    }
    assert!(saw_wait, "wait tool result missing: {request:?}");
    assert!(saw_msg, "parent AgentMessage missing: {request:?}");
    for encoded in [
        protocol::messages::encode_messages(&request).expect("messages"),
        protocol::encode_chat_completions(&request).expect("chat"),
        protocol::responses::encode_responses(&request).expect("responses"),
    ] {
        let blob = serde_json::to_string(&encoded).unwrap();
        assert!(blob.contains(NOTICE_BODY), "{blob}");
        assert!(blob.contains("<agent_message"), "{blob}");
        assert!(!blob.contains("\"content\":\"interrupted\""), "{blob}");
        assert!(!blob.contains("\"content\": \"interrupted\""), "{blob}");
    }
    next_release.notify_one();
    timeout(Duration::from_secs(15), prompt)
        .await
        .expect("prompt")
        .expect("actor");
    parent.shutdown_subagents().await.expect("children");
    parent.shutdown().await.expect("shutdown");
}

fn assert_prompt_tools(request: &ConversationRequest, enabled: bool) {
    let system = system_text(request);
    let tools = serde_json::to_string(&request.tools).unwrap();
    let blob = format!("{system}\n{tools}");
    assert!(!blob.contains("spawn_subagent"), "{blob}");
    assert!(!blob.contains("wait_subagent"), "{blob}");
    if enabled {
        for name in super::COORD_TOOLS {
            assert!(system.contains(name), "system missing {name}: {system}");
            assert!(tools.contains(name), "schema missing {name}: {tools}");
        }
        for phrase in ROOT_PHRASES {
            assert!(system.contains(phrase), "missing {phrase}: {system}");
        }
        assert!(system.contains("get_task_output"), "{system}");
    } else {
        assert!(!system.contains("spawn_agent"), "{system}");
        assert!(!tools.contains("spawn_agent"), "{tools}");
        assert!(!system.contains("# Multi-Agent Coordination"), "{system}");
    }
}

async fn capture_root_prompt(enabled: bool, with_resolver: bool) -> protocol::RequestPayload {
    let dir = tempfile::tempdir().expect("temp");
    let cwd = dir.path().to_path_buf();
    let origin = cwd.join("origin.txt");
    std::fs::write(&origin, "capture-def").unwrap();
    let revision = definition_fingerprint("capture-def");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (sampler, probe) = scripted_handle(vec![gated_done(
        Arc::clone(&started),
        Arc::clone(&release),
        "captured",
    )]);
    let mut wiring = if with_resolver {
        root_wiring(
            cwd.clone(),
            vec![plain_route("startup", "startup-model", false)],
            plain_route("startup", "startup-model", false),
            BTreeMap::new(),
            Arc::new(SpecResolver),
            origins_for(&origin, "startup", &revision, "docs"),
            capturing_factory(
                Arc::new(Mutex::new(Vec::new())),
                Arc::new(Mutex::new(VecDeque::new())),
                Arc::new(Mutex::new(Vec::new())),
            ),
            |_child| {},
            sampler,
        )
    } else {
        SessionWiring::new(protocol::ProviderScope::new(
            ApiBackend::ChatCompletions,
            "startup",
            "startup-model",
        ))
        .with_active_route(plain_route("startup", "startup-model", false))
        .with_sampler_override(sampler)
    };
    if !enabled {
        wiring = wiring.with_subagents(false);
    }
    let handle = open_root(
        &cwd,
        wiring,
        Arc::new(AtomicPermission::deny_by_default()),
        Some(parent_file(&cwd, "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa6")),
    )
    .await;
    let prompt = begin_prompt(&handle, "capture");
    timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("capture");
    let request = probe.captured_requests().last().cloned().expect("request");
    release.notify_one();
    timeout(Duration::from_secs(10), prompt)
        .await
        .expect("capture prompt")
        .expect("capture actor");
    handle.shutdown().await.expect("capture shutdown");
    let _ = dir;
    request
}

async fn capture_existing_prompt(
    cwd: &Path,
    path: &Path,
    origin: &Path,
    revision: &str,
) -> protocol::RequestPayload {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (sampler, probe) = scripted_handle(vec![gated_done(
        Arc::clone(&started),
        Arc::clone(&release),
        "resumed",
    )]);
    let handle = open_root(
        cwd,
        root_wiring(
            cwd.to_path_buf(),
            vec![plain_route("startup", "startup-model", false)],
            plain_route("startup", "startup-model", false),
            BTreeMap::new(),
            Arc::new(SpecResolver),
            origins_for(origin, "startup", revision, "docs"),
            capturing_factory(
                Arc::new(Mutex::new(Vec::new())),
                Arc::new(Mutex::new(VecDeque::new())),
                Arc::new(Mutex::new(Vec::new())),
            ),
            |_child| {},
            sampler,
        ),
        Arc::new(AtomicPermission::deny_by_default()),
        Some(path.to_path_buf()),
    )
    .await;
    let prompt = begin_prompt(&handle, "resumed-capture");
    timeout(Duration::from_secs(10), started.notified())
        .await
        .expect("resumed capture");
    let request = probe.captured_requests().last().cloned().expect("request");
    release.notify_one();
    timeout(Duration::from_secs(10), prompt)
        .await
        .expect("resumed prompt")
        .expect("resumed actor");
    handle.shutdown_subagents().await.expect("resumed children");
    handle.shutdown().await.expect("resumed shutdown");
    request
}

fn system_text(request: &ConversationRequest) -> String {
    request
        .items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::System(system) => Some(system.content.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn five_tools_present(names: &[String]) -> bool {
    super::COORD_TOOLS
        .iter()
        .all(|name| names.iter().any(|have| have == name))
}

fn parent_file(cwd: &Path, id: &str) -> PathBuf {
    let path = cwd.join(format!("{id}.jsonl"));
    write_parent_jsonl(&path);
    path
}

fn write_parent_jsonl(path: &Path) {
    let line = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
    std::fs::write(path, format!("{line}\n")).unwrap();
}

fn tool_outcomes(path: &Path) -> Vec<InvocationOutcome> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut outcomes = Vec::new();
    for line in text.lines() {
        if let Ok(ConversationItem::ToolResult(result)) =
            serde_json::from_str::<ConversationItem>(line)
        {
            if let Some(outcome) = result.outcome {
                outcomes.push(outcome);
            }
        }
    }
    outcomes
}

fn assert_snapshot(snaps: &[AgentSnapshot], sid: &str, status: AgentStatus, resumable: bool) {
    let snap = snaps.iter().find(|snap| snap.session_id == sid).expect(sid);
    assert_eq!(snap.status, status, "{sid}");
    assert_eq!(snap.resumable, resumable, "{sid}");
    assert!(!snap.resident, "{sid}");
}

async fn open_root(
    cwd: &std::path::Path,
    wiring: SessionWiring,
    permission: Arc<dyn PermissionHandle>,
    resume: Option<PathBuf>,
) -> SessionHandle {
    AgentHost::new_session_with_max_turns(
        cwd.to_path_buf(),
        dummy_sampler("startup-model"),
        permission,
        resume,
        None,
        wiring,
    )
    .await
    .expect("session")
}

fn begin_prompt(handle: &SessionHandle, name: &str) -> oneshot::Receiver<TurnOutcome> {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: format!("prompt-{name}"),
        text: name.into(),
        image_spans: Vec::new(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
    });
    rx
}

async fn wait_submits(probe: &ScriptedProbe, count: u32) {
    let start = std::time::Instant::now();
    while probe.submits.load(Ordering::SeqCst) < count {
        if start.elapsed() > Duration::from_secs(10) {
            panic!(
                "sampler submits stayed at {}",
                probe.submits.load(Ordering::SeqCst)
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn dummy_sampler(model: &str) -> SamplerConfig {
    SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: None,
        model: model.into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::None,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: 32_000,
        context_window_overridden: true,
        max_completion_tokens: 1_024,
        max_completion_tokens_overridden: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: protocol::ProviderScope::new(ApiBackend::ChatCompletions, "startup", model),
    }
}

fn plain_route(name: &str, model: &str, reasoning: bool) -> RouteSnapshot {
    super::route_snapshot(
        name,
        super::endpoint(
            model,
            &format!("https://{name}.example/v1"),
            32_000,
            1_024,
            None,
        ),
        reasoning,
        None,
    )
}

fn docs_mcp() -> BTreeMap<String, shell::McpServerConfig> {
    named_mcp("docs")
}

fn named_mcp(name: &str) -> BTreeMap<String, shell::McpServerConfig> {
    let mut server = shell::McpServerConfig::http(name, "http://127.0.0.1:9/mcp");
    server.startup_timeout_sec = 1;
    server.tool_timeout_sec = 1;
    let mut servers = BTreeMap::new();
    servers.insert(name.to_string(), server);
    servers
}

fn origins_for(path: &Path, route: &str, revision: &str, mcp_name: &str) -> SubagentOrigins {
    let config_ref = ConfigRef {
        source: ConfigSourceRef::File {
            path: path.to_path_buf(),
        },
        selector: format!("provider:{route}"),
        revision: revision.to_string(),
    };
    let mut providers = BTreeMap::new();
    providers.insert(
        route.to_string(),
        ProviderOrigin {
            config_ref,
            credential_refs: Vec::new(),
        },
    );
    let mut mcp = BTreeMap::new();
    mcp.insert(
        mcp_name.to_string(),
        ConfigRef {
            source: ConfigSourceRef::File {
                path: path.to_path_buf(),
            },
            selector: format!("mcp:{mcp_name}"),
            revision: revision.to_string(),
        },
    );
    SubagentOrigins { providers, mcp }
}

// Keep the independently varied fixture snapshots explicit.
#[allow(clippy::too_many_arguments)]
fn root_wiring(
    _cwd: PathBuf,
    routes: Vec<RouteSnapshot>,
    active: RouteSnapshot,
    mcp: BTreeMap<String, shell::McpServerConfig>,
    resolver: Arc<dyn ChildConfigResolver>,
    origins: SubagentOrigins,
    factory: impl Fn(&ChildSessionConfig) -> sampler::SamplerHandle + Send + Sync + 'static,
    observer: impl Fn(&SessionHandle) + Send + Sync + 'static,
    sampler: sampler::SamplerHandle,
) -> SessionWiring {
    SessionWiring::new(protocol::ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_route_catalog(routes, ThinkingLevel::Medium)
    .with_active_route(active)
    .with_mcp_servers(mcp)
    .with_file_op_lock(FileOpLock::new())
    .with_child_config_resolver(resolver)
    .with_subagent_origins(origins)
    .with_child_sampler_factory(factory)
    .with_child_observer(observer)
    .with_sampler_override(sampler)
}

fn disabled_wiring(cwd: PathBuf) -> SessionWiring {
    let (sampler, _probe) = scripted_handle(vec![super::completed("disabled")]);
    SessionWiring::new(protocol::ProviderScope::new(
        ApiBackend::ChatCompletions,
        "startup",
        "startup-model",
    ))
    .with_subagents(false)
    .with_active_route(plain_route("startup", "startup-model", false))
    .with_file_op_lock(FileOpLock::new())
    .with_sampler_override(sampler)
    .with_policy(super::marker_policy(cwd))
}

fn counting_wiring(
    cwd: PathBuf,
    origin: &Path,
    revision: &str,
    creates: Arc<AtomicUsize>,
) -> SessionWiring {
    let (sampler, _probe) = scripted_handle(vec![super::completed("seed")]);
    let plans = Arc::new(Mutex::new(VecDeque::new()));
    root_wiring(
        cwd,
        vec![plain_route("startup", "startup-model", false)],
        plain_route("startup", "startup-model", false),
        BTreeMap::new(),
        Arc::new(SpecResolver),
        origins_for(origin, "startup", revision, "docs"),
        {
            let creates = Arc::clone(&creates);
            move |config| {
                creates.fetch_add(1, Ordering::SeqCst);
                capturing_factory(
                    Arc::new(Mutex::new(Vec::new())),
                    Arc::clone(&plans),
                    Arc::new(Mutex::new(Vec::new())),
                )(config)
            }
        },
        |_child| {},
        sampler,
    )
}

fn capturing_factory(
    configs: Arc<Mutex<Vec<ChildSessionConfig>>>,
    plans: Arc<Mutex<VecDeque<ChildPlan>>>,
    probes: Arc<Mutex<Vec<ScriptedProbe>>>,
) -> impl Fn(&ChildSessionConfig) -> sampler::SamplerHandle + Send + Sync {
    move |config| {
        configs.lock().expect("configs").push(config.clone());
        let plan = plans
            .lock()
            .expect("plans")
            .pop_front()
            .unwrap_or(ChildPlan::Done("done".into()));
        let (handle, probe) = scripted_handle(plan.scripts());
        probes.lock().expect("probes").push(probe);
        handle
    }
}

enum ChildPlan {
    Done(String),
    Gated {
        started: Arc<Notify>,
        release: Arc<Notify>,
        text: String,
    },
    GatedThenDone {
        started: Arc<Notify>,
        release: Arc<Notify>,
        first: String,
        second: String,
    },
    WritesThen(String),
}

impl ChildPlan {
    fn scripts(self) -> Vec<ScriptedResponse> {
        match self {
            Self::Done(text) => vec![super::completed(&text)],
            Self::Gated {
                started,
                release,
                text,
            } => vec![gated_done(started, release, &text)],
            Self::GatedThenDone {
                started,
                release,
                first,
                second,
            } => vec![
                gated_done(started, release, &first),
                super::completed(&second),
            ],
            Self::WritesThen(text) => vec![
                tool_call_response(
                    "call-write-1",
                    "write_file",
                    "{\"file_path\":\"child-write.txt\",\"content\":\"one\"}",
                ),
                tool_call_response(
                    "call-write-2",
                    "write_file",
                    "{\"file_path\":\"child-write.txt\",\"content\":\"two\"}",
                ),
                super::completed(&text),
            ],
        }
    }
}

fn gated_done(started: Arc<Notify>, release: Arc<Notify>, text: &str) -> ScriptedResponse {
    ScriptedResponse::Gated {
        started,
        release,
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(text, Vec::new()),
        }],
    }
}

fn tool_call_response(id: &str, name: &str, arguments: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments: arguments.into(),
            }],
        ),
    }])
}

fn seed_config(cwd: &Path, origin: &Path, revision: &str) -> PersistedChildConfig {
    let route = plain_route("seed", "seed-model", false);
    let definition = agent::PromptProfile::default();
    let policy = tools::SessionPolicy::default();
    let role = shell::default_child_role();
    PersistedChildConfig {
        version: AGENT_RECORD_VERSION,
        cwd: cwd.to_path_buf(),
        definition: PersistedAgentDefinition::from_prompt_profile(&definition),
        policy: PersistedSessionPolicy::from_policy(&policy),
        skills: SkillsConfig::default(),
        discovery_roots: DiscoveryRoots {
            cwd: cwd.to_path_buf(),
            ..DiscoveryRoots::default()
        },
        auto_compact_threshold_percent: 85,
        max_turns: 100,
        route: PersistedRouteSettings::from_route(&route, None),
        provider: ConfigRef {
            source: ConfigSourceRef::File {
                path: origin.to_path_buf(),
            },
            selector: "provider:seed".into(),
            revision: revision.to_string(),
        },
        mcp: BTreeMap::new(),
        credential_refs: Vec::new(),
        role_name: role.name,
        role_instructions: role.instructions,
        effective_tool_scope: tools::ToolScope::All,
        tools_config: tools::ToolsConfig::default(),
        can_delegate: role.can_delegate,
        can_background_bash: role.can_background_bash,
        fork_turns: tools::ForkTurns::None,
        output: None,
        fork_surface_path: None,
        wait_bounds: tools::WaitBounds::default(),
        max_resident_subagents: shell::DEFAULT_MAX_RESIDENT_SUBAGENTS,
    }
}

fn seeded_record(
    parent_id: &str,
    session_id: &str,
    task_name: &str,
    status: AgentStatus,
    resumable: bool,
    session_path: Option<PathBuf>,
    config: &PersistedChildConfig,
) -> AgentRecord {
    let canonical_path = format!("/root/{task_name}");
    let session_path_str = session_path.map(|path| path.display().to_string());
    AgentRecord {
        history_only: false,
        version: AGENT_RECORD_VERSION,
        root_session_id: parent_id.into(),
        session_id: session_id.into(),
        parent_session_id: parent_id.into(),
        canonical_path: canonical_path.clone(),
        task_name: task_name.into(),
        role_name: config.role_name.clone(),
        fork_turns: ForkTurns::None,
        last_turn_id: None,
        turn_effects: Vec::new(),
        status,
        resumable,
        reload_failure: None,
        creation_config: config.clone(),
        snapshot: AgentSnapshot {
            root_session_id: parent_id.into(),
            session_id: session_id.into(),
            parent_session_id: parent_id.into(),
            canonical_path,
            task_name: task_name.into(),
            role_name: config.role_name.clone(),
            status,
            resident: false,
            resumable,
            last_turn_id: None,
            active_turn_id: None,
            message: None,
            result_truncated: false,
            session_path: session_path_str,
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            segment_elapsed_ms: None,
            waiting_for_approval: false,
        },
        created_at: "2026-10-08T00:00:00.000Z".into(),
        updated_at: "2026-10-08T00:00:00.000Z".into(),
        last_used_seq: 0,
        persist_seq: 0,
        uninitialized_tombstone: false,
        undelivered_result_reason: None,
        last_turn_full_message: None,
        last_turn_background_report: None,
        last_turn_full_truncated: false,
    }
}

struct SpecResolver;

#[async_trait]
impl ChildConfigResolver for SpecResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        check_ref(&saved.provider)?;
        for mcp_ref in saved.mcp.values() {
            check_ref(mcp_ref)?;
        }
        for credential in &saved.credential_refs {
            match credential {
                CredentialRef::Unavailable => return Err(ReloadConfigError::CredentialMissing),
                CredentialRef::Env { .. } => {}
                CredentialRef::ConfigEntry {
                    source, revision, ..
                } => {
                    check_ref(&ConfigRef {
                        source: source.clone(),
                        selector: String::new(),
                        revision: revision.clone(),
                    })?;
                }
            }
        }
        let mut mcp_servers = BTreeMap::new();
        for name in saved.mcp.keys() {
            let mut server = shell::McpServerConfig::stdio(name, "original-cmd");
            server.startup_timeout_sec = 1;
            server.tool_timeout_sec = 1;
            mcp_servers.insert(name.clone(), server);
        }
        let route = route_from_saved(&saved.route);
        let definition = agent::PromptProfile::default();
        Ok(ChildSessionConfig {
            cwd: saved.cwd.clone(),
            prompt_profile: definition,
            route: route.clone(),
            routes: vec![route],
            thinking_level: saved.route.thinking_level,
            policy: saved.policy.to_policy().expect("policy"),
            mcp_servers,
            skills: saved.skills.clone(),
            discovery_roots: saved.discovery_roots.clone(),
            auto_compact_threshold_percent: saved.auto_compact_threshold_percent,
            max_turns: saved.max_turns,
            role: saved.to_role(),
            effective_tool_scope: saved.effective_tool_scope.clone(),
            can_background_bash: saved.can_background_bash,
            service_handoff: false,
            initial_items: None,
            fork_surface: None,
            reload_spec: saved.clone(),
        })
    }
}

fn check_ref(config_ref: &ConfigRef) -> Result<(), ReloadConfigError> {
    match &config_ref.source {
        ConfigSourceRef::Ephemeral => return Err(ReloadConfigError::EphemeralConfig),
        ConfigSourceRef::File { path } => {
            if !path.exists() {
                return Err(ReloadConfigError::SourceMissing);
            }
        }
        ConfigSourceRef::Builtin { .. } => {}
    }
    if config_ref.revision == "rev-bad" {
        return Err(ReloadConfigError::ConfigChanged);
    }
    Ok(())
}

fn route_from_saved(route: &PersistedRouteSettings) -> RouteSnapshot {
    RouteSnapshot {
        route_name: route.provider_id.clone(),
        model_id: route.model_id.clone(),
        endpoint: EndpointUpdate {
            base_url: route.base_url.clone(),
            api_key: None,
            api_backend: route.api_backend,
            auth_scheme: route.auth_scheme,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: route.model_id.clone(),
            context_window: route.context_window,
            max_completion_tokens: route.max_completion_tokens,
            context_window_overridden: route.context_window_overridden,
            max_completion_tokens_overridden: route.max_completion_tokens_overridden,
            parallel_tool_calls: route.parallel_tool_calls,
            parallel_tool_calls_overridden: route.parallel_tool_calls.is_some(),
            model_discovery: route.model_discovery,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: route.include_stream_options,
            accepts_images: route.accepts_images,
        },
        parallel_tool_calls: route.parallel_tool_calls,
        reasoning: route.reasoning,
        startup_thinking: route.thinking_level,
        thinking_map: route.thinking_map.clone(),
    }
}

struct ScriptedPermission {
    decisions: Mutex<VecDeque<PermissionDecision>>,
    previews: Mutex<Vec<PermissionPreview>>,
    inner: AtomicPermission,
    bypass_sets: AtomicUsize,
    accept_sets: AtomicUsize,
}

impl ScriptedPermission {
    fn new(decisions: Vec<PermissionDecision>) -> Self {
        Self {
            decisions: Mutex::new(VecDeque::from(decisions)),
            previews: Mutex::new(Vec::new()),
            inner: AtomicPermission::deny_by_default(),
            bypass_sets: AtomicUsize::new(0),
            accept_sets: AtomicUsize::new(0),
        }
    }

    fn previews(&self) -> Vec<PermissionPreview> {
        self.previews.lock().expect("previews").clone()
    }

    fn bypass_sets(&self) -> usize {
        self.bypass_sets.load(Ordering::SeqCst)
    }

    fn accept_sets(&self) -> usize {
        self.accept_sets.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PermissionHandle for ScriptedPermission {
    async fn request(
        &self,
        name: &str,
        summary: &str,
        grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.request_preview(name, &PermissionPreview::new("", summary), grant)
            .await
    }

    async fn request_preview(
        &self,
        _name: &str,
        preview: &PermissionPreview,
        _grant: Option<PermissionGrant>,
    ) -> PermissionDecision {
        self.previews
            .lock()
            .expect("previews")
            .push(preview.clone());
        self.decisions
            .lock()
            .expect("decisions")
            .pop_front()
            .unwrap_or(PermissionDecision::Deny)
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
