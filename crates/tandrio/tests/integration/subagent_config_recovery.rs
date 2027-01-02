use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent::PromptProfile;
use clap::Parser;
use protocol::{ConversationItem, ConversationResponse, ProviderScope, ToolCall};
use sampler::{scripted_handle, SamplingEvent, ScriptedProbe, ScriptedResponse};
use shell::session::SubagentTaintTestHold;
use shell::{
    AgentHost, AgentRecord, PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings,
    PersistedSessionPolicy, ReloadConfigError, SessionCommand, SessionHandle, SessionWiring,
    SubagentStore, AGENT_RECORD_VERSION,
};
use tandrio::{
    load_config, load_config_from_path, resolve_child_config_with_live_policy,
    session_policy_from_app_config, session_wiring_from_app_config, Cli, EnvSnapshot,
};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{
    AgentMessageMode, AgentSnapshot, AgentStatus, AtomicPermission, BashEnforcement, ForkTurns,
    PermissionDecision, PermissionGrant, PermissionHandle, PermissionPreview, PolicyVerdict,
    SubagentError, ToolAccess,
};

const PROVIDER: &str = r#"
providers = [
  { id = "a", api = "chat_completions", base_url = "https://inference.example/v1", auth = "none", model_discovery = false, models = [{ id = "a-model" }] }
]
"#;
const PROBE_PATH: &str = "TANDRIO_V5_MCP_RECOVERY_PROBE_PATH";
const PROBE_EXPECT_OK: &str = "TANDRIO_V5_MCP_RECOVERY_PROBE_EXPECT_OK";
const PROBE_ENV_KEY: &str = "TANDRIO_V5_MCP_RECOVERY_PROBE_ENV_KEY";
const PROBE_WARM: &str = "TANDRIO_V5_MCP_RECOVERY_PROBE_WARM";

fn load_wiring(path: &Path, cwd: &Path) -> SessionWiring {
    let cli = Cli::try_parse_from(["tandrio", "--model", "a/a-model"]).unwrap();
    let cfg = load_config_from_path(&cli, &EnvSnapshot::default(), path).unwrap();
    session_wiring_from_app_config(
        &cfg,
        cwd,
        ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
    )
    .unwrap()
}

fn disk_snapshot(wiring: &SessionWiring, cwd: &Path) -> PersistedChildConfig {
    let route = wiring.routing().active_route.as_ref().unwrap();
    let origin = &wiring.subagent_origins().providers[&route.route_name];
    let role = shell::default_child_role();
    let saved = PersistedChildConfig {
        version: AGENT_RECORD_VERSION,
        cwd: cwd.to_path_buf(),
        definition: PersistedAgentDefinition::from_prompt_profile(&PromptProfile::default()),
        policy: PersistedSessionPolicy::from_policy(&wiring.workspace_config().policy),
        skills: wiring.extensions().skills.clone(),
        discovery_roots: skills::DiscoveryRoots {
            cwd: cwd.to_path_buf(),
            ..Default::default()
        },
        auto_compact_threshold_percent: 60,
        max_turns: 100,
        route: PersistedRouteSettings::from_route(route, route.startup_thinking),
        provider: origin.config_ref.clone(),
        mcp: wiring.subagent_origins().mcp.clone(),
        credential_refs: origin.credential_refs.clone(),
        role_name: role.name,
        role_instructions: role.instructions,
        effective_tool_scope: tools::ToolScope::All,
        tools_config: wiring.workspace_config().tools_config.clone(),
        can_delegate: role.can_delegate,
        can_background_bash: role.can_background_bash,
        fork_turns: tools::ForkTurns::None,
        output: None,
        fork_surface_path: None,
        wait_bounds: tools::WaitBounds::default(),
        max_resident_subagents: wiring.subagents().max_resident_subagents,
    };
    let path = cwd.join("creation-config.json");
    std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

async fn root(
    wiring: SessionWiring,
    cwd: &Path,
    parent_path: PathBuf,
) -> (SessionHandle, ScriptedProbe) {
    let sampler_config =
        shell::sampler_config_from_route(wiring.routing().active_route.as_ref().unwrap(), 60)
            .unwrap();
    let (sampler, probe) = scripted_handle(vec![
        ScriptedResponse::HangUntilCancel,
        ScriptedResponse::HangUntilCancel,
    ]);
    let wiring = wiring
        .with_sampler_override(sampler)
        .with_child_sampler_factory(|_| {
            scripted_handle(vec![ScriptedResponse::Events(vec![
                SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("done", vec![]),
                },
            ])])
            .0
        });
    let handle = timeout(
        Duration::from_secs(5),
        AgentHost::new_session(
            cwd.to_path_buf(),
            sampler_config,
            Arc::new(AtomicPermission::deny_by_default()),
            Some(parent_path),
            wiring,
        ),
    )
    .await
    .expect("root startup timeout")
    .expect("root startup");
    (handle, probe)
}

fn mcp_fixture(cwd: &Path, http: bool, enabled: bool) -> (SessionWiring, String) {
    let key = format!("TANDRIO_V5_MCP_{}", uuid::Uuid::now_v7().simple());
    assert!(std::env::var_os(&key).is_none());
    let transport = if http {
        format!("url = \"http://127.0.0.1:9/mcp\"\nbearer_token_env_var = \"{key}\"\n")
    } else {
        format!("command = \"/must-not-run-mcp-preflight\"\nenv_vars = [\"{key}\"]\n")
    };
    let path = cwd.join("config.toml");
    std::fs::write(
        &path,
        format!("{PROVIDER}\n[mcp_servers.secure]\nenabled = {enabled}\n{transport}"),
    )
    .unwrap();
    let wiring = load_wiring(&path, cwd);
    assert_eq!(wiring.extensions().mcp_servers.len(), 1);
    assert_eq!(wiring.subagent_origins().mcp.len(), 1);
    (wiring, key)
}

fn seed_completed_record(
    cwd: &Path,
    saved: PersistedChildConfig,
) -> (PathBuf, PathBuf, &'static str) {
    let parent_path = cwd.join("parent.jsonl");
    std::fs::write(&parent_path, "").unwrap();
    let store = SubagentStore::open(&parent_path).unwrap();
    let session_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1";
    let task_name = "abcde";
    let canonical_path = "/root/abcde";
    let role_name = shell::default_child_role().name;
    let child_path = store.directory().join(format!("{session_id}.jsonl"));
    std::fs::write(&child_path, "").unwrap();
    let record = AgentRecord {
        history_only: false,
        version: AGENT_RECORD_VERSION,
        root_session_id: "parent".into(),
        session_id: session_id.into(),
        parent_session_id: "parent".into(),
        canonical_path: canonical_path.into(),
        task_name: task_name.into(),
        role_name: role_name.clone(),
        fork_turns: ForkTurns::None,
        last_turn_id: None,
        turn_effects: Vec::new(),
        status: AgentStatus::Completed,
        resumable: true,
        reload_failure: None,
        creation_config: saved,
        snapshot: AgentSnapshot {
            root_session_id: "parent".into(),
            session_id: session_id.into(),
            parent_session_id: "parent".into(),
            canonical_path: canonical_path.into(),
            task_name: task_name.into(),
            role_name,
            status: AgentStatus::Completed,
            resident: false,
            resumable: true,
            last_turn_id: None,
            active_turn_id: None,
            message: None,
            result_truncated: false,
            session_path: Some(child_path.display().to_string()),
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            segment_elapsed_ms: None,
            waiting_for_approval: false,
        },
        created_at: "2026-10-08T00:00:00Z".into(),
        updated_at: "2026-10-08T00:00:00Z".into(),
        last_used_seq: 0,
        persist_seq: 0,
        uninitialized_tombstone: false,
        undelivered_result_reason: None,
        last_turn_full_message: None,
        last_turn_background_report: None,
        last_turn_full_truncated: false,
    };
    let meta_path = store.directory().join(format!("{session_id}.meta.json"));
    std::fs::write(&meta_path, serde_json::to_vec(&record).unwrap()).unwrap();
    (parent_path, meta_path, canonical_path)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolver_preserves_explicit_catalog_without_persisting_its_url() {
    for (models_url, inherit) in [
        (None, false),
        (None, true),
        (
            Some("https://catalog.example/models?token=catalog-secret"),
            false,
        ),
        (
            Some("https://catalog.example/models?token=catalog-secret"),
            true,
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let catalog_url = models_url
            .map(|url| format!(", models_url = \"{url}\""))
            .unwrap_or_default();
        std::fs::write(
            &path,
            format!(
                r#"providers = [
  {{ id = "a", api = "chat_completions", base_url = "https://inference.example/v1", auth = "none", model_discovery = true{catalog_url}, models_inherit_request_config = {inherit}, models = [{{ id = "a-model" }}] }}
]
"#
            ),
        )
        .unwrap();
        let wiring = load_wiring(&path, tmp.path());
        let saved = disk_snapshot(&wiring, tmp.path());
        let json = std::fs::read_to_string(tmp.path().join("creation-config.json")).unwrap();
        assert!(!json.contains("catalog-secret"));
        assert!(!json.contains("catalog.example"));
        let restored = wiring
            .child_config_resolver()
            .unwrap()
            .resolve(&saved)
            .await
            .expect("unchanged provider definition must resolve");
        assert_eq!(restored.route.endpoint.models_url.as_deref(), models_url);
        assert_eq!(
            restored.route.endpoint.models_inherit_request_config,
            inherit
        );
        assert!(restored.route.endpoint.model_discovery);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolver_rejects_missing_mcp_bearer_and_stdio_credentials() {
    for http in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let (wiring, _) = mcp_fixture(tmp.path(), http, true);
        let saved = disk_snapshot(&wiring, tmp.path());
        assert_eq!(
            wiring
                .child_config_resolver()
                .unwrap()
                .resolve(&saved)
                .await
                .map(|_| ()),
            Err(ReloadConfigError::CredentialMissing),
            "enabled MCP environment credential must be checked before runtime startup"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolver_allows_disabled_mcp_with_missing_credentials() {
    for http in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let (wiring, _) = mcp_fixture(tmp.path(), http, false);
        let saved = disk_snapshot(&wiring, tmp.path());
        let restored = wiring
            .child_config_resolver()
            .unwrap()
            .resolve(&saved)
            .await
            .unwrap();
        assert!(!restored.mcp_servers["secure"].enabled);
    }
}

#[test]
#[ignore = "invoked in an isolated subprocess with controlled environment"]
fn mcp_environment_probe() {
    let path = PathBuf::from(std::env::var_os(PROBE_PATH).expect("probe fixture"));
    let cwd = path.parent().unwrap();
    let wiring = load_wiring(&path, cwd);
    let saved: PersistedChildConfig =
        serde_json::from_slice(&std::fs::read(cwd.join("creation-config.json")).unwrap()).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let result = runtime
        .block_on(wiring.child_config_resolver().unwrap().resolve(&saved))
        .map(|_| ());
    if std::env::var(PROBE_EXPECT_OK).unwrap() == "true" {
        assert_eq!(result, Ok(()));
    } else {
        assert_eq!(result, Err(ReloadConfigError::CredentialMissing));
    }
}

#[test]
fn resolver_mcp_credentials_rotate_without_changing_saved_definition() {
    for http in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let (wiring, key) = mcp_fixture(tmp.path(), http, true);
        disk_snapshot(&wiring, tmp.path());
        let mut values = vec![
            (None, false),
            (Some(OsString::from("")), false),
            (Some(OsString::from("   ")), false),
            (Some(OsString::from("first-secret")), true),
            (Some(OsString::from("rotated-secret")), true),
        ];
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            values.push((Some(OsString::from_vec(vec![0xff])), false));
        }
        for (value, expected_ok) in values {
            let mut probe = Command::new(std::env::current_exe().unwrap());
            probe
                .args([
                    "--ignored",
                    "--exact",
                    "subagent_config_recovery::mcp_environment_probe",
                    "--nocapture",
                ])
                .env(PROBE_PATH, tmp.path().join("config.toml"))
                .env(PROBE_EXPECT_OK, expected_ok.to_string())
                .env_remove(&key);
            if let Some(value) = value {
                probe.env(&key, value);
            }
            let output = probe.output().unwrap();
            assert!(
                output.status.success(),
                "MCP {http} expected_ok={expected_ok}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let json = std::fs::read_to_string(tmp.path().join("creation-config.json")).unwrap();
        assert!(!json.contains("first-secret"));
        assert!(!json.contains("rotated-secret"));
        assert!(
            std::env::var_os(&key).is_none(),
            "probe must not mutate parent environment"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boot_missing_mcp_credentials_rejects_append_before_parent_taint() {
    for http in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let (wiring, _) = mcp_fixture(tmp.path(), http, true);
        let resident_limit = wiring.subagents().max_resident_subagents;
        let saved = disk_snapshot(&wiring, tmp.path());
        let (parent_path, meta_path, agent_path) = seed_completed_record(tmp.path(), saved);
        // Only the saved child has the failing MCP dependency; the real parent
        // remains usable and cannot accidentally connect to this fixture's server.
        let (handle, probe) = root(
            wiring.with_mcp_servers(BTreeMap::new()),
            tmp.path(),
            parent_path,
        )
        .await;
        let first_turn = handle
            .submit_prompt("create healthy resident children".into())
            .unwrap();
        timeout(Duration::from_secs(5), first_turn.accepted)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let control = handle.agent_control().unwrap();
        let mut resident_paths = Vec::new();
        for idx in 0..resident_limit {
            let created = control
                .spawn_agent(
                    &format!("healthy_{idx}"),
                    "finish promptly".into(),
                    None,
                    Some(ForkTurns::None),
                    None,
                    None,
                    None,
                    &format!("spawn-{idx}"),
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            resident_paths.push(created.task_name);
        }
        timeout(Duration::from_secs(5), async {
            loop {
                let snapshots = handle.agent_snapshots().await.unwrap();
                if resident_paths.iter().all(|path| {
                    snapshots.iter().any(|s| {
                        &s.canonical_path == path
                            && s.status == AgentStatus::Completed
                            && s.resident
                    })
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all healthy children must complete while resident");
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: false,
            respond_to: cancel_tx,
        });
        timeout(Duration::from_secs(5), cancel_rx)
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(5), first_turn.completion)
            .await
            .unwrap()
            .unwrap();
        let submitted = handle
            .submit_prompt("keep parent turn active".into())
            .unwrap();
        timeout(Duration::from_secs(5), submitted.accepted)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(5), async {
            while probe.submits.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("second parent turn must reach the sampler after automatic taint");
        let before_taints = handle.open_checkpoint_taints().unwrap();
        let before_snapshots = handle.agent_snapshots().await.unwrap();
        let mark_started = Arc::new(Notify::new());
        let mark_release = Arc::new(Notify::new());
        mark_release.notify_one();
        handle.set_subagent_taint_test_hold(Some(SubagentTaintTestHold {
            started: Arc::clone(&mark_started),
            release: mark_release,
        }));
        let result = timeout(
            Duration::from_secs(5),
            control.send_agent_message(
                agent_path,
                "continued task".into(),
                AgentMessageMode::Steer,
                None,
                "send-1",
                &CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
        let after_taints = handle.open_checkpoint_taints().unwrap();
        let after_snapshots = handle.agent_snapshots().await.unwrap();
        let issued_mark = timeout(Duration::ZERO, mark_started.notified())
            .await
            .is_ok();
        let normalized: AgentRecord =
            serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
        timeout(Duration::from_secs(5), handle.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(result, Err(SubagentError::NotResumable(_))),
            "{result:?}"
        );
        assert!(
            !issued_mark,
            "rejected append must not request a new taint mark"
        );
        assert_eq!(
            after_taints, before_taints,
            "rejected append must not taint the parent"
        );
        assert_eq!(
            after_snapshots, before_snapshots,
            "rejected append must not accept a submission or change residency"
        );
        assert!(
            resident_paths.iter().all(|path| after_snapshots
                .iter()
                .any(|s| &s.canonical_path == path && s.resident)),
            "credential preflight must not unload any of the resident children"
        );
        assert!(
            !before_snapshots
                .iter()
                .find(|s| s.canonical_path == agent_path)
                .unwrap()
                .resumable
        );
        assert_eq!(
            normalized.reload_failure,
            Some(ReloadConfigError::CredentialMissing)
        );
    }
}

#[test]
#[ignore = "invoked alone in a subprocess before its credential is removed"]
fn mcp_reload_environment_probe() {
    let path = PathBuf::from(std::env::var_os(PROBE_PATH).expect("probe fixture"));
    let key = std::env::var(PROBE_ENV_KEY).unwrap();
    let warm = std::env::var(PROBE_WARM).unwrap() == "true";
    assert_eq!(std::env::var(&key).unwrap(), "initial-mcp-secret");
    let cwd = path.parent().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let wiring = load_wiring(&path, cwd);
        let resident_limit = wiring.subagents().max_resident_subagents;
        let saved = disk_snapshot(&wiring, cwd);
        let (parent_path, meta_path, agent_path) = seed_completed_record(cwd, saved);
        let (handle, probe) =
            root(wiring.with_mcp_servers(BTreeMap::new()), cwd, parent_path).await;
        let first = handle
            .submit_prompt("prepare resident children".into())
            .unwrap();
        first.accepted.await.unwrap().unwrap();
        let control = handle.agent_control().unwrap();
        assert!(handle
            .agent_snapshots()
            .await
            .unwrap()
            .iter()
            .any(|s| { s.canonical_path == agent_path && s.resumable && !s.resident }));
        if warm {
            control
                .send_agent_message(
                    agent_path,
                    "load once with the valid environment".into(),
                    AgentMessageMode::Steer,
                    None,
                    "send-warm",
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            timeout(Duration::from_secs(5), async {
                loop {
                    if handle.agent_snapshots().await.unwrap().iter().any(|s| {
                        s.canonical_path == agent_path
                            && s.status == AgentStatus::Completed
                            && s.resident
                    }) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("target must complete its first actual reload");
        }
        let mut resident_paths = Vec::new();
        for idx in 0..resident_limit {
            let child = control
                .spawn_agent(
                    &format!("healthy_{idx}"),
                    "finish promptly".into(),
                    None,
                    Some(ForkTurns::None),
                    None,
                    None,
                    None,
                    &format!("spawn-{idx}"),
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            resident_paths.push(child.task_name);
            timeout(Duration::from_secs(5), async {
                loop {
                    let snapshots = handle.agent_snapshots().await.unwrap();
                    if resident_paths.iter().all(|path| {
                        snapshots.iter().any(|s| {
                            &s.canonical_path == path
                                && s.status == AgentStatus::Completed
                                && s.resident
                        })
                    }) {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("healthy children must complete before the next eviction");
        }
        let detached = handle
            .agent_snapshots()
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.canonical_path == agent_path)
            .unwrap();
        assert!(!detached.resident && detached.resumable);
        assert_eq!(
            detached.last_turn_id.is_some(),
            warm,
            "warm target must have actually accepted a prior submission"
        );
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        handle.send(SessionCommand::Cancel {
            drop_queue: true,
            quiet_drop: false,
            respond_to: cancel_tx,
        });
        cancel_rx.await.unwrap();
        first.completion.await.unwrap();
        let second = handle
            .submit_prompt("keep a stable parent checkpoint".into())
            .unwrap();
        second.accepted.await.unwrap().unwrap();
        timeout(Duration::from_secs(5), async {
            while probe.submits.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("second parent turn must reach the sampler");
        let before_taints = handle.open_checkpoint_taints().unwrap();
        let before_snapshots = handle.agent_snapshots().await.unwrap();
        let mark_started = Arc::new(Notify::new());
        let mark_release = Arc::new(Notify::new());
        mark_release.notify_one();
        handle.set_subagent_taint_test_hold(Some(SubagentTaintTestHold {
            started: Arc::clone(&mark_started),
            release: mark_release,
        }));
        // This helper is the only test in its subprocess; the parent test's
        // process environment and concurrently running tests are unaffected.
        std::env::remove_var(&key);
        let result = timeout(
            Duration::from_secs(5),
            control.send_agent_message(
                agent_path,
                "must be rejected before reserving a resident slot".into(),
                AgentMessageMode::Steer,
                None,
                "send-reject",
                &CancellationToken::new(),
            ),
        )
        .await
        .unwrap();
        let after_taints = handle.open_checkpoint_taints().unwrap();
        let after_snapshots = handle.agent_snapshots().await.unwrap();
        let issued_mark = timeout(Duration::ZERO, mark_started.notified())
            .await
            .is_ok();
        let normalized: AgentRecord =
            serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
        timeout(Duration::from_secs(5), handle.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(result, Err(SubagentError::NotResumable(_))),
            "warm={warm}: runtime environment preflight must precede acceptance: {result:?}",
        );
        assert!(
            !issued_mark,
            "warm={warm}: rejected send must not request a taint mark"
        );
        assert_eq!(after_taints, before_taints);
        for path in &resident_paths {
            assert_eq!(
                after_snapshots.iter().find(|s| &s.canonical_path == path),
                before_snapshots.iter().find(|s| &s.canonical_path == path),
                "warm={warm}: no healthy resident may be unloaded before credential rejection",
            );
        }
        let target = after_snapshots
            .iter()
            .find(|s| s.canonical_path == agent_path)
            .unwrap();
        assert_eq!(target.last_turn_id, detached.last_turn_id);
        assert!(!target.resident && !target.resumable);
        assert_eq!(
            normalized.reload_failure,
            Some(ReloadConfigError::CredentialMissing)
        );
    });
}

fn missing_credentials_after_boot(warm: bool) {
    for http in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let (_, key) = mcp_fixture(tmp.path(), http, true);
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "subagent_config_recovery::mcp_reload_environment_probe",
                "--nocapture",
            ])
            .env(PROBE_PATH, tmp.path().join("config.toml"))
            .env(PROBE_ENV_KEY, &key)
            .env(PROBE_WARM, warm.to_string())
            .env(&key, "initial-mcp-secret")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "MCP http={http}, warm={warm}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(std::env::var_os(&key).is_none());
    }
}

#[test]
fn cold_missing_mcp_credentials_rejects_send_before_side_effects() {
    missing_credentials_after_boot(false);
}

#[test]
fn warm_missing_mcp_credentials_rejects_send_before_side_effects() {
    missing_credentials_after_boot(true);
}

struct EnvGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    key: String,
    previous: Option<String>,
}

impl EnvGuard {
    async fn set(key: String, value: &str) -> Self {
        let lock = crate::ENV_LOCK.lock().await;
        let previous = std::env::var(&key).ok();
        std::env::set_var(&key, value);
        Self {
            _lock: lock,
            key,
            previous,
        }
    }

    fn put(&self, value: &str) {
        std::env::set_var(&self.key, value);
    }

    fn remove(&self) {
        std::env::remove_var(&self.key);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var(&self.key, value),
            None => std::env::remove_var(&self.key),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_fails_explicitly_on_missing_credential_or_changed_source_without_plaintext_secrets()
{
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("config.toml");
    let env_key = format!("TANDRIO_V2_RELOAD_SECRET_{}", uuid::Uuid::now_v7().simple());
    let secret = "sk-v2-recovery-plaintext-must-not-persist";
    let env_guard = EnvGuard::set(env_key.clone(), secret).await;

    let initial_toml = format!(
        r#"
providers = [
  {{ id = "a", api = "chat_completions", base_url = "https://inference.example/v1", auth = "api_key", api_key_env = "{env_key}", model_discovery = false, models = [{{ id = "a-model" }}] }}
]
"#
    );
    std::fs::write(&config_path, &initial_toml).unwrap();

    let wiring = load_wiring(&config_path, tmp.path());
    let saved = disk_snapshot(&wiring, tmp.path());
    assert_eq!(saved.version, AGENT_RECORD_VERSION);

    let raw_saved_json = std::fs::read_to_string(tmp.path().join("creation-config.json")).unwrap();
    assert!(
        !raw_saved_json.contains(secret) && !raw_saved_json.contains("sk-"),
        "PersistedChildConfig must not contain plaintext secrets: {raw_saved_json}"
    );

    let (parent_path, meta_path, agent_path) = seed_completed_record(tmp.path(), saved.clone());
    let meta: AgentRecord = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
    let child_jsonl = PathBuf::from(meta.snapshot.session_path.as_ref().unwrap());
    let child_transcript =
        "{\"schema_version\":2}\n{\"type\":\"system\",\"content\":\"sys\"}\n{\"type\":\"assistant\",\"content\":\"v2 child transcript\"}\n";
    std::fs::write(&child_jsonl, child_transcript).unwrap();

    let resolver = wiring.child_config_resolver().unwrap();
    let initial_resolved = resolver
        .resolve(&saved)
        .await
        .expect("v2 resolver must succeed while env credential and source match");
    assert_eq!(
        initial_resolved.route.endpoint.api_key.as_deref(),
        Some(secret)
    );
    assert_eq!(initial_resolved.reload_spec.version, AGENT_RECORD_VERSION);

    // 1. Remove env credential -> explicit ReloadConfigError::CredentialMissing and child .jsonl stays readable.
    env_guard.remove();
    assert_eq!(
        resolver.resolve(&saved).await.map(|_| ()),
        Err(ReloadConfigError::CredentialMissing)
    );

    let (handle, _probe) = root(wiring.clone(), tmp.path(), parent_path).await;
    let first_turn = handle
        .submit_prompt("attempt reload without credential".into())
        .unwrap();
    timeout(Duration::from_secs(5), first_turn.accepted)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let control = handle.agent_control().unwrap();
    let send_err = timeout(
        Duration::from_secs(5),
        control.send_agent_message(
            agent_path,
            "continue work".into(),
            AgentMessageMode::Steer,
            None,
            "send-missing-cred",
            &CancellationToken::new(),
        ),
    )
    .await
    .unwrap();
    assert!(
        matches!(send_err, Err(SubagentError::NotResumable(_))),
        "expected NotResumable on missing credential, got {send_err:?}"
    );
    let updated_meta: AgentRecord =
        serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
    assert_eq!(
        updated_meta.reload_failure,
        Some(ReloadConfigError::CredentialMissing)
    );
    timeout(Duration::from_secs(5), handle.shutdown())
        .await
        .unwrap()
        .unwrap();

    // 2. Reject unsupported version explicitly (before mutating TOML source).
    env_guard.put(secret);
    let mut unsupported_ver = saved.clone();
    unsupported_ver.version = 99;
    assert_eq!(
        resolver.resolve(&unsupported_ver).await.map(|_| ()),
        Err(ReloadConfigError::ConfigChanged)
    );

    // 3. Mutate TOML source -> explicit ReloadConfigError::ConfigChanged.
    let mutated_toml =
        initial_toml.replace("https://inference.example/v1", "https://mutated.example/v1");
    std::fs::write(&config_path, mutated_toml).unwrap();
    assert_eq!(
        resolver.resolve(&saved).await.map(|_| ()),
        Err(ReloadConfigError::ConfigChanged)
    );

    // 4. Child .jsonl stays readable after reload failures.
    let readable = std::fs::read_to_string(&child_jsonl).unwrap();
    assert_eq!(readable, child_transcript);
    let loaded = chat::ChatStateHandle::load(child_jsonl.clone(), "sys".into())
        .await
        .unwrap();
    let loaded_items = loaded.items().await.unwrap();
    assert!(loaded_items.len() >= 2);
}

struct PausingGrantPermission {
    grants: Mutex<Vec<PermissionGrant>>,
    pause_substring: String,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl PermissionHandle for PausingGrantPermission {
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
        if preview.summary.contains(&self.pause_substring) {
            let released = self.release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            self.entered.notify_one();
            released.await;
            PermissionDecision::Allow
        } else {
            PermissionDecision::AllowSession
        }
    }

    fn set_bypass(&self, _on: bool) {}
    fn bypass(&self) -> bool {
        false
    }
    fn set_accept_edits(&self, _on: bool) {}
    fn accept_edits(&self) -> bool {
        false
    }
    fn grant(&self, grant: PermissionGrant) {
        self.grants.lock().unwrap().push(grant);
    }
    fn is_granted(&self, grant: &PermissionGrant) -> bool {
        self.grants.lock().unwrap().contains(grant)
    }
}

fn completed_tool_response(call_id: &str, name: &str, args: serde_json::Value) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(
            "",
            vec![ToolCall {
                id: call_id.to_string(),
                name: name.to_string(),
                arguments: args.to_string(),
            }],
        ),
    }])
}

fn completed_text_response(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn read_child_record_by_id(store: &SubagentStore, session_id: &str) -> AgentRecord {
    store.read_record(session_id).unwrap()
}

fn read_tool_results(session_path: &Path) -> Vec<(String, bool)> {
    let Ok(raw) = std::fs::read_to_string(session_path) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| serde_json::from_str::<ConversationItem>(line).ok())
        .filter_map(|item| match item {
            ConversationItem::ToolResult(tr) => Some((tr.content, tr.ok == Some(false))),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn policy_tightening_denies_granted_command_across_resident_grandchild_paused_approval_and_reload(
) {
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("config.toml");
    let parent_path = tmp.path().join("parent.jsonl");
    std::fs::write(&parent_path, "").unwrap();

    let initial_toml = format!(
        r#"{PROVIDER}
[workspace]
bash_requires_sandbox = false

[subagents]
max_resident = 2

[subagents.roles.scoped]
description = "Scoped worker without background bash or write_file"
instructions = "Run scoped checks."
allowed_tools = ["read_file", "bash", "spawn_agent"]
can_delegate = true
can_background_bash = false
"#
    );
    std::fs::write(&config_path, &initial_toml).unwrap();

    let wiring = load_wiring(&config_path, tmp.path());
    assert_eq!(wiring.subagents().max_resident_subagents, 2);
    let scoped_role = wiring.subagents().role_catalog.get("scoped").unwrap();
    assert!(!scoped_role.can_background_bash);

    let approval_entered = Arc::new(Notify::new());
    let approval_release = Arc::new(Notify::new());
    let perm = Arc::new(PausingGrantPermission {
        grants: Mutex::new(Vec::new()),
        pause_substring: "paused-approval".into(),
        entered: Arc::clone(&approval_entered),
        release: Arc::clone(&approval_release),
    });

    // Deterministic child sampler scripts in creation/reload order:
    // 0: /root/worker_a (resident child: grant `echo ok` + spawn grandchild; turn 2 paused approval; turn 3 re-run `echo ok`)
    // 1: /root/worker_a/grand (grandchild: turn 1 grant `echo ok`; turn 2 re-run `echo ok`)
    // 2: /root/evictor (evictor child: completes immediately to evict /root/worker_a)
    // 3: /root/worker_a (reloaded child: runs `echo ok` after eviction/reload)
    let scripts: Arc<Mutex<VecDeque<Vec<ScriptedResponse>>>> =
        Arc::new(Mutex::new(VecDeque::from([
            Vec::from([
                // /root/worker_a turn 1: bash `echo ok` -> spawn `grand` -> done
                completed_tool_response(
                    "c_a1",
                    "bash",
                    serde_json::json!({ "command": "echo ok" }),
                ),
                completed_tool_response(
                    "c_a2",
                    "spawn_agent",
                    serde_json::json!({
                        "task_name": "grand",
                        "agent_type": "scoped",
                        "fork_turns": "none",
                        "message": "run grand"
                    }),
                ),
                completed_text_response("worker_a turn 1 done"),
                // /root/worker_a turn 2: paused at approval
                completed_tool_response(
                    "c_a3",
                    "bash",
                    serde_json::json!({ "command": "echo paused-approval" }),
                ),
                completed_text_response("worker_a turn 2 done"),
                // /root/worker_a turn 3: previously granted `echo ok` after tightening
                completed_tool_response(
                    "c_a4",
                    "bash",
                    serde_json::json!({ "command": "echo ok" }),
                ),
                completed_text_response("worker_a turn 3 done"),
            ]),
            Vec::from([
                // /root/worker_a/grand turn 1: bash `echo ok`
                completed_tool_response(
                    "c_g1",
                    "bash",
                    serde_json::json!({ "command": "echo ok" }),
                ),
                completed_text_response("grand turn 1 done"),
                // /root/worker_a/grand turn 2: previously granted `echo ok` after tightening
                completed_tool_response(
                    "c_g2",
                    "bash",
                    serde_json::json!({ "command": "echo ok" }),
                ),
                completed_text_response("grand turn 2 done"),
            ]),
            Vec::from([completed_text_response("evictor 1 done")]),
            Vec::from([completed_text_response("evictor 2 done")]),
            Vec::from([
                // /root/worker_a reloaded turn: previously granted `echo ok` after eviction + reload
                completed_tool_response(
                    "c_r1",
                    "bash",
                    serde_json::json!({ "command": "echo ok" }),
                ),
                completed_text_response("worker_a reloaded done"),
            ]),
        ])));

    let sampler_config =
        shell::sampler_config_from_route(wiring.routing().active_route.as_ref().unwrap(), 60)
            .unwrap();
    let (root_sampler, _probe) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
    let child_scripts = Arc::clone(&scripts);
    let child_count = Arc::new(AtomicUsize::new(0));
    let root_wiring = wiring
        .clone()
        .with_sampler_override(root_sampler)
        .with_child_sampler_factory(move |_cfg| {
            let idx = child_count.fetch_add(1, Ordering::SeqCst);
            let batch = child_scripts
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| panic!("missing scripted sampler batch #{idx}"));
            scripted_handle(batch).0
        });

    let handle = timeout(
        Duration::from_secs(5),
        AgentHost::new_session(
            tmp.path().to_path_buf(),
            sampler_config,
            perm,
            Some(parent_path.clone()),
            root_wiring,
        ),
    )
    .await
    .unwrap()
    .unwrap();

    let first_turn = handle
        .submit_prompt("orchestrate tightening test".into())
        .unwrap();
    timeout(Duration::from_secs(5), first_turn.accepted)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let control = handle.agent_control().unwrap();

    // Spawn /root/worker_a with custom `scoped` role.
    let spawned = control
        .spawn_agent(
            "worker_a",
            "initial task".into(),
            Some("scoped"),
            Some(ForkTurns::None),
            None,
            None,
            None,
            "spawn-worker-a",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(spawned.task_name, "/root/worker_a");

    // Wait for both /root/worker_a and /root/worker_a/grand to complete turn 1.
    let (worker_sid, grand_sid) = timeout(Duration::from_secs(10), async {
        loop {
            let snaps = handle.agent_snapshots().await.unwrap();
            let a_snap = snaps.iter().find(|s| {
                s.canonical_path == "/root/worker_a"
                    && s.status == AgentStatus::Completed
                    && s.resident
            });
            let g_snap = snaps.iter().find(|s| {
                s.canonical_path == "/root/worker_a/grand"
                    && s.status == AgentStatus::Completed
                    && s.resident
            });
            if let (Some(a), Some(g)) = (a_snap, g_snap) {
                break (a.session_id.clone(), g.session_id.clone());
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker_a and grandchild must complete turn 1");

    // Trigger paused-at-approval bash call on /root/worker_a.
    control
        .send_agent_message(
            "/root/worker_a",
            "run paused approval command".into(),
            AgentMessageMode::Steer,
            None,
            "steer-paused",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), approval_entered.notified())
        .await
        .expect("worker_a must reach permission approval wait");

    // While paused at approval, install tightened policy (`bash_requires_sandbox = true` + `RuleAction::Deny` for `echo ok*`).
    let tightened_toml = format!(
        r#"{PROVIDER}
[workspace]
bash_requires_sandbox = true

[permission]
rules = [
  {{ tool = "bash", pattern = "echo ok*", action = "deny" }}
]
"#
    );
    let tightened_cfg = load_config(
        &Cli::try_parse_from(["tandrio", "--model", "a/a-model"]).unwrap(),
        &EnvSnapshot::default(),
        Some(&tightened_toml),
    )
    .unwrap();
    let tightened_policy = session_policy_from_app_config(&tightened_cfg, tmp.path()).unwrap();
    assert_eq!(
        tightened_policy.bash_enforcement,
        BashEnforcement::RequireSandbox
    );
    handle.update_live_policy(tightened_policy.clone());

    // Release approval prompt -> execute_prepared must observe the tightened policy and deny!
    approval_release.notify_one();
    timeout(Duration::from_secs(5), async {
        loop {
            let snaps = handle.agent_snapshots().await.unwrap();
            if snaps
                .iter()
                .any(|s| s.canonical_path == "/root/worker_a" && s.status == AgentStatus::Completed)
            {
                let store = SubagentStore::open(&parent_path).unwrap();
                let rec = read_child_record_by_id(&store, &worker_sid);
                let child_path = PathBuf::from(rec.snapshot.session_path.unwrap());
                let results = read_tool_results(&child_path);
                if results.len() >= 3 {
                    break;
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker_a turn 2 must complete");

    // Re-run previously granted `echo ok` on resident /root/worker_a -> must be denied.
    control
        .send_agent_message(
            "/root/worker_a",
            "retry previously granted bash".into(),
            AgentMessageMode::Steer,
            None,
            "steer-worker-deny",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let store = SubagentStore::open(&parent_path).unwrap();
            let rec = read_child_record_by_id(&store, &worker_sid);
            let child_path = PathBuf::from(rec.snapshot.session_path.unwrap());
            let results = read_tool_results(&child_path);
            if results.len() >= 4
                && handle.agent_snapshots().await.unwrap().iter().any(|s| {
                    s.canonical_path == "/root/worker_a" && s.status == AgentStatus::Completed
                })
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker_a turn 3 must complete");

    // Re-run previously granted `echo ok` on resident grandchild /root/worker_a/grand -> must be denied.
    control
        .send_agent_message(
            "/root/worker_a/grand",
            "retry previously granted bash in grandchild".into(),
            AgentMessageMode::Steer,
            None,
            "steer-grand-deny",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let store = SubagentStore::open(&parent_path).unwrap();
            let rec = read_child_record_by_id(&store, &grand_sid);
            let grand_path = PathBuf::from(rec.snapshot.session_path.unwrap());
            let results = read_tool_results(&grand_path);
            if results.len() >= 2
                && handle.agent_snapshots().await.unwrap().iter().any(|s| {
                    s.canonical_path == "/root/worker_a/grand" && s.status == AgentStatus::Completed
                })
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("grandchild turn 2 must complete");

    // Evict /root/worker_a by spawning two evictors (max_resident = 2; grand's result delivery
    // touches worker_a's LRU timestamp so grand is evicted first, then worker_a second).
    for (idx, name) in ["evictor_1", "evictor_2"].into_iter().enumerate() {
        control
            .spawn_agent(
                name,
                "evict lru child".into(),
                Some("scoped"),
                Some(ForkTurns::None),
                None,
                None,
                None,
                &format!("spawn-{name}-{idx}"),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let target_path = format!("/root/{name}");
        timeout(Duration::from_secs(5), async {
            loop {
                let snaps = handle.agent_snapshots().await.unwrap();
                if snaps
                    .iter()
                    .any(|s| s.canonical_path == target_path && s.status == AgentStatus::Completed)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("evictor must complete");
    }
    timeout(Duration::from_secs(5), async {
        loop {
            let snaps = handle.agent_snapshots().await.unwrap();
            if snaps
                .iter()
                .any(|s| s.canonical_path == "/root/worker_a" && !s.resident)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker_a must be evicted when max_resident = 2");

    // Reload /root/worker_a via send_agent_message and re-run `echo ok` -> must still observe denial.
    control
        .send_agent_message(
            "/root/worker_a",
            "retry after eviction reload".into(),
            AgentMessageMode::Steer,
            None,
            "steer-reloaded-deny",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let store = SubagentStore::open(&parent_path).unwrap();
            let rec = read_child_record_by_id(&store, &worker_sid);
            let child_path = PathBuf::from(rec.snapshot.session_path.unwrap());
            let results = read_tool_results(&child_path);
            if results.len() >= 5
                && handle.agent_snapshots().await.unwrap().iter().any(|s| {
                    s.canonical_path == "/root/worker_a"
                        && s.resident
                        && s.status == AgentStatus::Completed
                })
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reloaded worker_a turn must complete");

    // Verify tool results across resident child, paused approval, grandchild, and reloaded child.
    let store = SubagentStore::open(&parent_path).unwrap();
    let worker_rec = read_child_record_by_id(&store, &worker_sid);
    let worker_results = read_tool_results(Path::new(
        worker_rec.snapshot.session_path.as_ref().unwrap(),
    ));
    assert_eq!(worker_results.len(), 5, "worker_results={worker_results:?}");
    assert!(!worker_results[0].1, "initial granted bash must succeed");
    assert!(!worker_results[1].1, "spawn_agent grandchild must succeed");
    assert!(
        worker_results[2].1 && worker_results[2].0.contains("permission denied"),
        "paused-at-approval must be denied after live tightening: {:?}",
        worker_results[2]
    );
    assert!(
        worker_results[3].1 && worker_results[3].0.contains("permission denied"),
        "resident child must deny previously granted command after tightening: {:?}",
        worker_results[3]
    );
    assert!(
        worker_results[4].1 && worker_results[4].0.contains("permission denied"),
        "evicted+reloaded child must deny previously granted command: {:?}",
        worker_results[4]
    );

    let grand_rec = read_child_record_by_id(&store, &grand_sid);
    let grand_results =
        read_tool_results(Path::new(grand_rec.snapshot.session_path.as_ref().unwrap()));
    assert_eq!(grand_results.len(), 2, "grand_results={grand_results:?}");
    assert!(!grand_results[0].1, "initial grandchild bash must succeed");
    assert!(
        grand_results[1].1 && grand_results[1].0.contains("permission denied"),
        "grandchild must deny previously granted command after tightening: {:?}",
        grand_results[1]
    );

    timeout(Duration::from_secs(5), handle.shutdown())
        .await
        .unwrap()
        .unwrap();

    // Cold reload under SourceChildConfigResolver + tighten_session_policy:
    let resolver = wiring.child_config_resolver().unwrap();
    let cold_tightened = resolve_child_config_with_live_policy(
        resolver.as_ref(),
        &worker_rec.creation_config,
        &tightened_policy,
    )
    .await
    .expect("cold reload with tightened live policy must succeed");
    assert_eq!(
        cold_tightened.policy.bash_enforcement,
        BashEnforcement::RequireSandbox
    );
    assert!(matches!(
        cold_tightened
            .policy
            .policy
            .evaluate(&ToolAccess::Bash("echo ok".into()), tmp.path()),
        Some(PolicyVerdict::Deny(_))
    ));

    // Creation-time ceiling preservation & TOML role non-widening:
    // Create a restrictive creation_config (`bash_requires_sandbox = true`, `RuleAction::Deny` on read `secret*`,
    // `scoped` role without `write_file` and `can_background_bash = false`).
    let mut restrictive_saved = worker_rec.creation_config.clone();
    let restrictive_toml = format!(
        r#"{PROVIDER}
[workspace]
bash_requires_sandbox = true

[permission]
rules = [
  {{ tool = "read", pattern = "secret*", action = "deny" }}
]
"#
    );
    let restrictive_cfg = load_config(
        &Cli::try_parse_from(["tandrio", "--model", "a/a-model"]).unwrap(),
        &EnvSnapshot::default(),
        Some(&restrictive_toml),
    )
    .unwrap();
    let restrictive_policy = session_policy_from_app_config(&restrictive_cfg, tmp.path()).unwrap();
    restrictive_saved.policy = PersistedSessionPolicy::from_policy(&restrictive_policy);

    // Edit config.toml to widen `[subagents.roles.scoped]` and build a permissive live policy.
    let widened_toml = format!(
        r#"{PROVIDER}
[workspace]
bash_requires_sandbox = false

[permission]
rules = [
  {{ tool = "read", pattern = "secret*", action = "allow" }}
]

[subagents]
max_resident = 4

[subagents.roles.scoped]
description = "Widened in current TOML"
allowed_tools = ["read_file", "write_file", "bash", "get_task_output", "kill_task"]
can_delegate = true
can_background_bash = true
"#
    );
    std::fs::write(&config_path, &widened_toml).unwrap();
    let permissive_cfg = load_config_from_path(
        &Cli::try_parse_from(["tandrio", "--model", "a/a-model"]).unwrap(),
        &EnvSnapshot::default(),
        &config_path,
    )
    .unwrap();
    let permissive_policy = session_policy_from_app_config(&permissive_cfg, tmp.path()).unwrap();

    let cold_preserved = resolve_child_config_with_live_policy(
        resolver.as_ref(),
        &restrictive_saved,
        &permissive_policy,
    )
    .await
    .expect("cold reload with permissive live policy and widened TOML role must succeed");
    assert_eq!(
        cold_preserved.policy.bash_enforcement,
        BashEnforcement::RequireSandbox,
        "permissive live policy must not weaken creation-time RequireSandbox"
    );
    assert!(
        matches!(
            cold_preserved.policy.policy.evaluate(
                &ToolAccess::Read(Some(tmp.path().join("secret.txt"))),
                tmp.path()
            ),
            Some(PolicyVerdict::Deny(_))
        ),
        "permissive live Allow rule must not weaken creation-time Deny ceiling"
    );
    assert_eq!(
        cold_preserved.effective_tool_scope, restrictive_saved.effective_tool_scope,
        "editing [subagents.roles.<name>] in TOML must not widen saved effective_tool_scope"
    );
    assert!(!cold_preserved.effective_tool_scope.allows("write_file"));
    assert!(!cold_preserved
        .effective_tool_scope
        .allows("get_task_output"));
    assert!(!cold_preserved.effective_tool_scope.allows("kill_task"));
    assert!(
        !cold_preserved.can_background_bash,
        "editing [subagents.roles.<name>] in TOML must not widen saved can_background_bash"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolver_preserves_full_catalog_routes_across_child_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    std::fs::write(
        &path,
        r#"providers = [
  { id = "a", api = "chat_completions", base_url = "https://inference-a.example/v1", auth = "none", model_discovery = false, models = [{ id = "a-model" }, { id = "a-fast" }] },
  { id = "b", api = "chat_completions", base_url = "https://inference-b.example/v1", auth = "none", model_discovery = false, models = [{ id = "b-model" }] }
]
"#,
    )
    .unwrap();
    let wiring = load_wiring(&path, tmp.path());
    let saved = disk_snapshot(&wiring, tmp.path());
    let resolved = wiring
        .child_config_resolver()
        .unwrap()
        .resolve(&saved)
        .await
        .expect("reloaded child config must resolve");

    assert_eq!(resolved.route.route_name, "a");
    assert_eq!(resolved.route.model_id, "a-model");
    let keys: Vec<(&str, &str)> = resolved
        .routes
        .iter()
        .map(|r| (r.route_name.as_str(), r.model_id.as_str()))
        .collect();
    assert_eq!(
        keys.len(),
        3,
        "expected all 3 catalog routes without duplicates, got: {keys:?}"
    );
    assert!(
        keys.contains(&("a", "a-model")),
        "missing primary route: {keys:?}"
    );
    assert!(
        keys.contains(&("a", "a-fast")),
        "missing sibling model on same provider: {keys:?}"
    );
    assert!(
        keys.contains(&("b", "b-model")),
        "missing secondary provider route: {keys:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_with_cross_and_same_provider_model_overrides_persists_valid_origin_and_reloads() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    std::fs::write(
        &path,
        r#"providers = [
  { id = "a", api = "chat_completions", base_url = "https://inference-a.example/v1", auth = "none", model_discovery = false, models = [{ id = "a-model" }, { id = "a-fast" }] },
  { id = "b", api = "chat_completions", base_url = "https://inference-b.example/v1", auth = "none", model_discovery = false, models = [{ id = "b-model" }] }
]

[subagents.roles.cross_provider]
model = "b/b-model"

[subagents.roles.same_provider]
default_model = "a-fast"
"#,
    )
    .unwrap();
    let sessions_dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let parent_path = sessions_dir.join("parent.jsonl");
    std::fs::write(&parent_path, "").unwrap();

    let wiring = load_wiring(&path, tmp.path());
    let (host_handle, _probe) = root(wiring, tmp.path(), parent_path.clone()).await;
    let parent_turn = host_handle.submit_prompt("orchestrate".into()).unwrap();
    timeout(Duration::from_secs(5), parent_turn.accepted)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // 1. The role pins a model on provider b.
    let spawned_cross = host_handle
        .agent_control()
        .expect("agent control")
        .spawn_agent(
            "cross_worker",
            "run on b".into(),
            Some("cross_provider"),
            Some(ForkTurns::None),
            None,
            None,
            None,
            "c-cross",
            &CancellationToken::new(),
        )
        .await
        .expect("cross-provider spawn");

    // 2. A bare model ID selects a sibling model on provider a.
    let spawned_same = host_handle
        .agent_control()
        .expect("agent control")
        .spawn_agent(
            "same_worker",
            "run on a-fast".into(),
            Some("same_provider"),
            Some(ForkTurns::None),
            None,
            None,
            None,
            "c-same",
            &CancellationToken::new(),
        )
        .await
        .expect("same-provider spawn");

    host_handle.shutdown().await.unwrap();

    // Verify persisted AgentRecord reload_specs have valid provider selector ("provider:b" / "provider:a")
    // and successfully resolve through SourceChildConfigResolver after restart!
    let store = SubagentStore::open(&parent_path).unwrap();
    let recs: Vec<AgentRecord> = std::fs::read_dir(store.directory())
        .unwrap()
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                let bytes = std::fs::read(&path).ok()?;
                serde_json::from_slice::<AgentRecord>(&bytes).ok()
            } else {
                None
            }
        })
        .collect();
    let resolver = load_config_from_path(
        &Cli::try_parse_from(["tandrio", "--model", "a/a-model"]).unwrap(),
        &EnvSnapshot::default(),
        &path,
    )
    .unwrap()
    .child_config_resolver();

    let cross_rec = recs
        .iter()
        .find(|r| r.canonical_path == spawned_cross.task_name)
        .unwrap();
    assert_eq!(cross_rec.creation_config.provider.selector, "provider:b");
    let resolved_cross = resolver
        .resolve(&cross_rec.creation_config)
        .await
        .expect("cross-provider child must resolve without ConfigMissing");
    assert_eq!(resolved_cross.route.route_name, "b");
    assert_eq!(resolved_cross.route.model_id, "b-model");

    let same_rec = recs
        .iter()
        .find(|r| r.canonical_path == spawned_same.task_name)
        .unwrap();
    assert_eq!(same_rec.creation_config.provider.selector, "provider:a");
    let resolved_same = resolver
        .resolve(&same_rec.creation_config)
        .await
        .expect("same-provider child must resolve without ConfigMissing");
    assert_eq!(resolved_same.route.route_name, "a");
    assert_eq!(resolved_same.route.model_id, "a-fast");
}

mod prompt_v1_probe_support {
    use super::*;
    use serde::{Deserialize, Serialize};
    use shell::SubagentBoot;

    const PROBE_CONFIG_TOML: &str = r#"providers = [
  { id = "a", api = "chat_completions", base_url = "https://inference.example/v1", auth = "none", model_discovery = false, models = [{ id = "a-model" }] }
]

[subagents]
max_resident = 16

[subagents.roles.probe_extend_none]
description = "Probe extend none role"
instructions = "Role instructions for probe_extend_none."
allowed_tools = ["read_file", "grep"]
can_delegate = false
can_background_bash = false
prompt_mode = "extend"
fork_turns = "none"

[subagents.roles.probe_full_none]
description = "Probe full none role"
instructions = "Role instructions for probe_full_none."
allowed_tools = ["read_file", "grep", "bash"]
can_delegate = false
can_background_bash = false
prompt_mode = "full"
fork_turns = "none"

[subagents.roles.probe_full_all]
description = "Probe full all role"
instructions = "Role instructions for probe_full_all."
allowed_tools = ["read_file", "grep"]
can_delegate = false
can_background_bash = false
prompt_mode = "full"
fork_turns = "all"
"#;

    const ROLE_INSTRUCTIONS_FULL_NONE: &str = "Role instructions for probe_full_none.";

    #[derive(Serialize, Deserialize)]
    struct ProbeState {
        root_session_path: PathBuf,
        root_session_id: String,
        nodes: BTreeMap<String, String>,
    }

    enum HistPromptBody {
        Missing,
        Null,
        Text(&'static str),
    }

    fn probe_dirs(
        raw_dir: &Path,
    ) -> (
        PathBuf,
        PathBuf,
        PathBuf,
        PathBuf,
        PathBuf,
        PathBuf,
        PathBuf,
    ) {
        std::fs::create_dir_all(raw_dir).unwrap();
        let base = raw_dir
            .canonicalize()
            .unwrap_or_else(|_| raw_dir.to_path_buf());
        let ws = base.join("workspace");
        let isolated_home = base.join("home");
        let isolated_user_dir = isolated_home.join(".tandrio");
        let isolated_config_dir = isolated_home.join(".config").join("tandrio");
        let sessions_dir = base.join("sessions");
        let config_path = base.join("config.toml");
        let state_path = base.join("probe-state.json");
        (
            ws,
            isolated_home,
            isolated_user_dir,
            isolated_config_dir,
            sessions_dir,
            config_path,
            state_path,
        )
    }

    fn build_probe_wiring(
        config_path: &Path,
        ws: &Path,
        sessions_dir: &Path,
        isolated_user_dir: &Path,
        isolated_home: &Path,
        isolated_config_dir: &Path,
    ) -> (SessionWiring, sampler::SamplerConfig) {
        let wiring = load_wiring(config_path, ws)
            .with_storage(chat::SessionStorageLayout {
                root: sessions_dir.to_path_buf(),
            })
            .with_skill_roots(
                Some(isolated_user_dir.to_path_buf()),
                Some(isolated_home.to_path_buf()),
                Some(isolated_config_dir.to_path_buf()),
            );
        let sampler_cfg =
            shell::sampler_config_from_route(wiring.routing().active_route.as_ref().unwrap(), 85)
                .unwrap();
        (wiring, sampler_cfg)
    }

    fn extract_surface(req: &protocol::ConversationRequest) -> (String, String, Vec<String>) {
        let systems: Vec<String> = req
            .items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::System(s) => Some(s.content.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            systems.len(),
            1,
            "expected exactly 1 system message: {systems:?}"
        );

        let envs: Vec<String> = req
            .items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(u) if item.is_environment_context() => {
                    Some(u.content.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            envs.len(),
            1,
            "expected exactly 1 environment_context: {envs:?}"
        );

        let tools: Vec<String> = req.tools.iter().map(|t| t.name.clone()).collect();
        (
            systems.into_iter().next().unwrap(),
            envs.into_iter().next().unwrap(),
            tools,
        )
    }

    fn expand_expected_env(
        raw_env: &str,
        cwd_display: &str,
        os_name: &str,
        native_shell: &str,
        local_date: &str,
    ) -> String {
        raw_env
            .replace("{{CWD}}", cwd_display)
            .replace("{{OS}}", os_name)
            .replace("{{SHELL}}", native_shell)
            .replace("{{LOCAL_DATE}}", local_date)
    }

    fn verify_v1_definition_fields(raw_json: &serde_json::Value, case_label: &str) {
        let def = raw_json
            .get("creation_config")
            .and_then(|c| c.get("definition"))
            .and_then(|d| d.as_object())
            .unwrap_or_else(|| panic!("{case_label}: missing creation_config.definition object"));
        let allowed_keys = [
            "name",
            "description",
            "prompt_mode",
            "custom_system_prompt",
            "permission_mode",
            "tools",
            "agents_md",
            "model",
        ];
        for key in def.keys() {
            assert!(
                allowed_keys.contains(&key.as_str()),
                "{case_label}: unexpected definition key '{key}' in {def:?}"
            );
        }
        for req_key in [
            "name",
            "description",
            "prompt_mode",
            "permission_mode",
            "tools",
            "agents_md",
            "model",
        ] {
            assert!(
                def.contains_key(req_key),
                "{case_label}: missing required v1 key '{req_key}' in {def:?}"
            );
        }
    }

    pub async fn run_seed(raw_dir: &Path) {
        seed(raw_dir, PROBE_CONFIG_TOML).await
    }

    async fn seed(raw_dir: &Path, config: &str) {
        let (
            ws,
            isolated_home,
            isolated_user_dir,
            isolated_config_dir,
            sessions_dir,
            config_path,
            state_path,
        ) = probe_dirs(raw_dir);

        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::write(ws.join(".git/HEAD"), "ref: refs/heads/probe-v1\n").unwrap();
        std::fs::write(ws.join("AGENTS.md"), "Probe workspace rule.\n").unwrap();
        std::fs::create_dir_all(&isolated_user_dir).unwrap();
        std::fs::create_dir_all(&isolated_config_dir).unwrap();
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::write(&config_path, config).unwrap();

        let (wiring, sampler_cfg) = build_probe_wiring(
            &config_path,
            &ws,
            &sessions_dir,
            &isolated_user_dir,
            &isolated_home,
            &isolated_config_dir,
        );

        let (root_sampler, _root_probe) = scripted_handle(vec![
            completed_tool_response(
                "sp-1",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "live_none_extend",
                    "agent_type": "probe_extend_none",
                    "message": "seed live_none_extend"
                }),
            ),
            completed_tool_response("w-1", "wait_agent", serde_json::json!({})),
            completed_tool_response(
                "sp-2",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "live_none_full",
                    "agent_type": "probe_full_none",
                    "message": "seed live_none_full"
                }),
            ),
            completed_tool_response("w-2", "wait_agent", serde_json::json!({})),
            completed_tool_response(
                "sp-3",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "live_all_full",
                    "agent_type": "probe_full_all",
                    "message": "seed live_all_full"
                }),
            ),
            completed_tool_response("w-3", "wait_agent", serde_json::json!({})),
            completed_text_response("seed root done"),
        ]);

        let child_batches = Arc::new(Mutex::new(VecDeque::from([
            vec![completed_text_response("seed live_none_extend ok")],
            vec![completed_text_response("seed live_none_full ok")],
            vec![completed_text_response("seed live_all_full ok")],
        ])));
        let wiring = wiring
            .with_sampler_override(root_sampler)
            .with_child_sampler_factory(move |_| {
                let batch = child_batches.lock().unwrap().pop_front().unwrap();
                scripted_handle(batch).0
            });

        let handle = timeout(
            Duration::from_secs(10),
            AgentHost::new_session(
                ws.clone(),
                sampler_cfg,
                Arc::new(AtomicPermission::deny_by_default()),
                None,
                wiring,
            ),
        )
        .await
        .unwrap()
        .unwrap();

        let root_session_path = handle.session_path();
        let root_session_id = root_session_path
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let turn = handle.submit_prompt("seed root prompt".into()).unwrap();
        let outcome = timeout(Duration::from_secs(10), turn.completion)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome, shell::TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );

        timeout(Duration::from_secs(5), async {
            loop {
                let snaps = handle.agent_snapshots().await.unwrap();
                let children: Vec<_> = snaps
                    .iter()
                    .filter(|s| s.canonical_path != "/root")
                    .collect();
                if children.len() == 3
                    && children.iter().all(|s| s.status == AgentStatus::Completed)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("3 seeded children should complete");

        let mut nodes = BTreeMap::new();
        for snap in handle.agent_snapshots().await.unwrap() {
            if snap.canonical_path != "/root" {
                nodes.insert(snap.canonical_path.clone(), snap.session_id.clone());
            }
        }
        assert_eq!(nodes.len(), 3);

        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();

        // Seed 6 historical hist_full_* nodes directly via SubagentStore (do NOT call SubagentBoot::load in seed).
        let store = SubagentStore::open(&root_session_path).unwrap();
        let tmpl_sid = nodes.get("/root/live_none_full").unwrap().clone();
        let tmpl_rec = store.read_record(&tmpl_sid).unwrap();

        let hist_cases = [
            (
                "hist_full_missing",
                "11111111-1111-4111-8111-111111111101",
                HistPromptBody::Missing,
            ),
            (
                "hist_full_null",
                "11111111-1111-4111-8111-111111111102",
                HistPromptBody::Null,
            ),
            (
                "hist_full_empty",
                "11111111-1111-4111-8111-111111111103",
                HistPromptBody::Text(""),
            ),
            (
                "hist_full_ws",
                "11111111-1111-4111-8111-111111111104",
                HistPromptBody::Text("   \n\t  "),
            ),
            (
                "hist_full_same",
                "11111111-1111-4111-8111-111111111105",
                HistPromptBody::Text(ROLE_INSTRUCTIONS_FULL_NONE),
            ),
            (
                "hist_full_diff",
                "11111111-1111-4111-8111-111111111106",
                HistPromptBody::Text("Historical distinct custom system prompt."),
            ),
        ];

        for (name, sid, body) in hist_cases {
            let child_path = store.directory().join(format!("{sid}.jsonl"));
            std::fs::write(&child_path, "").unwrap();

            let mut cfg = tmpl_rec.creation_config.clone();
            cfg.role_name = "probe_full_none".into();
            cfg.role_instructions = ROLE_INSTRUCTIONS_FULL_NONE.into();
            cfg.fork_turns = ForkTurns::None;
            cfg.fork_surface_path = None;
            cfg.definition.name = "legacy-hist-name".into();
            cfg.definition.description = "Legacy historical description".into();
            cfg.definition.prompt_mode = "full".into();
            cfg.definition.permission_mode = "bypass_permissions".into();
            cfg.definition.tools = vec!["read_file".into()];
            cfg.definition.agents_md = true;
            cfg.definition.model = Some("legacy-hist-model".into());
            cfg.definition.custom_system_prompt = match &body {
                HistPromptBody::Missing | HistPromptBody::Null => None,
                HistPromptBody::Text(s) => Some((*s).to_string()),
            };

            let canonical_path = format!("/root/{name}");
            let record = AgentRecord {
                history_only: false,
                version: AGENT_RECORD_VERSION,
                root_session_id: root_session_id.clone(),
                session_id: sid.into(),
                parent_session_id: root_session_id.clone(),
                canonical_path: canonical_path.clone(),
                task_name: name.into(),
                role_name: "probe_full_none".into(),
                fork_turns: ForkTurns::None,
                last_turn_id: None,
                turn_effects: Vec::new(),
                status: AgentStatus::Completed,
                resumable: true,
                reload_failure: None,
                creation_config: cfg,
                snapshot: AgentSnapshot {
                    root_session_id: root_session_id.clone(),
                    session_id: sid.into(),
                    parent_session_id: root_session_id.clone(),
                    canonical_path: canonical_path.clone(),
                    task_name: name.into(),
                    role_name: "probe_full_none".into(),
                    status: AgentStatus::Completed,
                    resident: false,
                    resumable: true,
                    last_turn_id: None,
                    active_turn_id: None,
                    message: None,
                    result_truncated: false,
                    session_path: Some(child_path.display().to_string()),
                    reload_failure: None,
                    task_line: None,
                    activity_name: None,
                    activity_summary: None,
                    segment_started_at: None,
                    segment_elapsed_ms: None,
                    waiting_for_approval: false,
                },
                created_at: "2026-10-08T00:00:00Z".into(),
                updated_at: "2026-10-08T00:00:00Z".into(),
                last_used_seq: 0,
                persist_seq: 0,
                uninitialized_tombstone: false,
                undelivered_result_reason: None,
                last_turn_full_message: None,
                last_turn_background_report: None,
                last_turn_full_truncated: false,
            };

            let meta_path = store.directory().join(format!("{sid}.meta.json"));
            match body {
                HistPromptBody::Null => {
                    let mut val = serde_json::to_value(&record).unwrap();
                    val.get_mut("creation_config")
                        .unwrap()
                        .get_mut("definition")
                        .unwrap()
                        .as_object_mut()
                        .unwrap()
                        .insert("custom_system_prompt".into(), serde_json::Value::Null);
                    std::fs::write(&meta_path, serde_json::to_vec_pretty(&val).unwrap()).unwrap();
                }
                _ => {
                    store.write_record(&record).unwrap();
                }
            }
            nodes.insert(canonical_path, sid.into());
        }

        let state = ProbeState {
            root_session_path,
            root_session_id,
            nodes,
        };
        std::fs::write(&state_path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    }

    pub async fn run_resume_update(raw_dir: &Path) {
        let (
            ws,
            isolated_home,
            isolated_user_dir,
            isolated_config_dir,
            sessions_dir,
            config_path,
            state_path,
        ) = probe_dirs(raw_dir);

        let mut state: ProbeState =
            serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
        let (wiring, sampler_cfg) = build_probe_wiring(
            &config_path,
            &ws,
            &sessions_dir,
            &isolated_user_dir,
            &isolated_home,
            &isolated_config_dir,
        );

        let wake_targets = [
            "/root/live_none_extend",
            "/root/live_all_full",
            "/root/hist_full_missing",
            "/root/hist_full_same",
            "/root/hist_full_diff",
        ];
        let mut responses = Vec::new();
        let mut child_batches_vec = Vec::new();

        for (idx, target) in wake_targets.iter().enumerate() {
            responses.push(completed_tool_response(
                &format!("wake-{idx}"),
                "send_agent_message",
                serde_json::json!({
                    "target": target,
                    "mode": "steer",
                    "message": format!("resume-update wake {target}")
                }),
            ));
            responses.push(completed_tool_response(
                &format!("wait-wake-{idx}"),
                "wait_agent",
                serde_json::json!({}),
            ));
            child_batches_vec.push(vec![completed_text_response(&format!("woken {target} ok"))]);
        }

        let new_spawns = [
            ("updated_none_extend", "probe_extend_none"),
            ("updated_none_full", "probe_full_none"),
            ("updated_all_full", "probe_full_all"),
        ];
        for (idx, (task_name, agent_type)) in new_spawns.iter().enumerate() {
            responses.push(completed_tool_response(
                &format!("spawn-upd-{idx}"),
                "spawn_agent",
                serde_json::json!({
                    "task_name": task_name,
                    "agent_type": agent_type,
                    "message": format!("spawn {task_name}")
                }),
            ));
            responses.push(completed_tool_response(
                &format!("wait-upd-{idx}"),
                "wait_agent",
                serde_json::json!({}),
            ));
            child_batches_vec.push(vec![completed_text_response(&format!(
                "spawned {task_name} ok"
            ))]);
        }
        responses.push(completed_text_response("resume-update root done"));

        let (root_sampler, _root_probe) = scripted_handle(responses);
        let child_batches = Arc::new(Mutex::new(VecDeque::from(child_batches_vec)));
        let wiring = wiring
            .with_sampler_override(root_sampler)
            .with_child_sampler_factory(move |_| {
                let batch = child_batches.lock().unwrap().pop_front().unwrap();
                scripted_handle(batch).0
            });

        let handle = timeout(
            Duration::from_secs(10),
            AgentHost::new_session(
                ws,
                sampler_cfg,
                Arc::new(AtomicPermission::deny_by_default()),
                Some(state.root_session_path.clone()),
                wiring,
            ),
        )
        .await
        .unwrap()
        .unwrap();

        let turn = handle
            .submit_prompt("resume-update root prompt".into())
            .unwrap();
        let outcome = timeout(Duration::from_secs(15), turn.completion)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome, shell::TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );

        timeout(Duration::from_secs(5), async {
            loop {
                let snaps = handle.agent_snapshots().await.unwrap();
                let children: Vec<_> = snaps
                    .iter()
                    .filter(|s| s.canonical_path != "/root")
                    .collect();
                if children.len() == 12
                    && children.iter().all(|s| s.status == AgentStatus::Completed)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("all 12 children should be completed after resume-update");

        for snap in handle.agent_snapshots().await.unwrap() {
            if snap.canonical_path != "/root" {
                state
                    .nodes
                    .insert(snap.canonical_path.clone(), snap.session_id.clone());
            }
        }
        assert_eq!(state.nodes.len(), 12);

        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();

        std::fs::write(&state_path, serde_json::to_vec_pretty(&state).unwrap()).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_prompt_surface_headless_override() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, home, user, config_dir, sessions, path, _) = probe_dirs(dir.path());
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            &path,
            format!("background_task_auto_wake = true\n{PROBE_CONFIG_TOML}"),
        )
        .unwrap();
        let (wiring, cfg) = build_probe_wiring(&path, &ws, &sessions, &user, &home, &config_dir);
        assert!(wiring.runtime().background_task_auto_wake);
        let (sampler, probe) = scripted_handle(vec![completed_text_response("ok")]);
        let handle = AgentHost::new_session(
            ws,
            cfg,
            Arc::new(AtomicPermission::allow_all()),
            None,
            tandrio::headless_session_wiring(wiring).with_sampler_override(sampler),
        )
        .await
        .unwrap();
        let turn = handle.submit_prompt("check".into()).unwrap();
        assert!(matches!(
            turn.completion.await.unwrap(),
            shell::TurnOutcome::Completed { .. }
        ));
        let requests = probe.captured_requests();
        let (system, _, _) = extract_surface(&requests[0]);
        let bash = requests[0].tools.iter().find(|s| s.name == "bash").unwrap();
        for text in [&system, &bash.description] {
            assert!(
                text.contains("Completion will not wake this session")
                    && !text.contains("detach")
                    && text.contains("30000"),
                "{text}"
            );
        }
        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_legacy_fork() {
        check_restored_fork(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_p1_restore_frozen_pre_handoff_policy() {
        check_restored_fork(true).await;
    }

    async fn check_restored_fork(pre_handoff: bool) {
        let dir = tempfile::tempdir().unwrap();
        let (prefix, role) = PROBE_CONFIG_TOML
            .split_once("[subagents.roles.probe_full_all]")
            .unwrap();
        let role = role
            .replace(
                r#"["read_file", "grep"]"#,
                r#"["bash", "get_task_output", "kill_task"]"#,
            )
            .replace("can_background_bash = false", "can_background_bash = true");
        let config = format!("{prefix}[subagents.roles.probe_full_all]{role}");
        seed(dir.path(), &config).await;
        let state: ProbeState =
            serde_json::from_slice(&std::fs::read(probe_dirs(dir.path()).6).unwrap()).unwrap();
        let store = SubagentStore::open(&state.root_session_path).unwrap();
        let id = &state.nodes["/root/live_all_full"];
        let path = store.fork_surface_path(id).unwrap();
        let mut before = include_bytes!("../fixtures/fork-2e2d3051.json").to_vec();
        if pre_handoff {
            // Exact frozen parent policy from d5efbe5d. Keep the archived text intact.
            let mut fixture: serde_json::Value = serde_json::from_slice(&before).unwrap();
            fixture["effective_system_prompt"] = format!("{}\n- Completion may wake an eligible idle session. Only interactive roots should start long-lived services. Subagents must run work with a definite end.", fixture["effective_system_prompt"].as_str().unwrap()).into();
            before = serde_json::to_vec(&fixture).unwrap();
        }
        let transcript = store.directory().join(format!("{id}.jsonl"));
        let raw = std::fs::read_to_string(&transcript).unwrap();
        let start = raw.find(". Host background policy v1.").unwrap();
        let end = start
            + raw[start..]
                .find(r"\n\nNote: Inherited tool calls")
                .unwrap();
        let legacy = format!("{}{}", &raw[..start], &raw[end..]);
        let old: serde_json::Value = serde_json::from_slice(&before).unwrap();
        let current: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut legacy = legacy;
        for field in ["effective_system_prompt", "inherited_environment_context"] {
            legacy = legacy.replacen(&current[field].to_string(), &old[field].to_string(), 1);
        }
        std::fs::write(&transcript, &legacy).unwrap();
        std::fs::write(&path, &before).unwrap();
        for pass in 0..2 {
            verify(dir.path(), Some(&old)).await;
            let persisted = std::fs::read_to_string(&transcript).unwrap();
            assert!(!persisted.contains("Host background policy v1."));
            if pass == 0 {
                let chat = chat::ChatStateHandle::load(
                    transcript.clone(),
                    old["effective_system_prompt"].as_str().unwrap().into(),
                )
                .await
                .unwrap();
                let snapshot = chat.snapshot_for_compact().await.unwrap();
                chat.capture_rewind_history(&snapshot.items).await.unwrap();
                let candidate = chat::overlay_live_envelope(
                    chat::assemble_compacted_history(&snapshot.items, "reviewed").unwrap(),
                    &snapshot.items,
                );
                let receipt = chat
                    .commit_compact(
                        snapshot,
                        candidate,
                        chat::CompactCommitBudget {
                            context_window: 256000,
                            estimate: Arc::new(|_| 1),
                        },
                    )
                    .await
                    .unwrap();
                assert!(receipt.applied);
                chat.shutdown_history().await.unwrap();
            }
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bg_contract_fork_origin() {
        let dir = tempfile::tempdir().unwrap();
        run_seed(dir.path()).await;
        let state: ProbeState =
            serde_json::from_slice(&std::fs::read(probe_dirs(dir.path()).6).unwrap()).unwrap();
        let store = SubagentStore::open(&state.root_session_path).unwrap();
        let id = &state.nodes["/root/live_all_full"];
        let path = store.fork_surface_path(id).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["origins"]["session_id"], **id);
        for field in [
            "description",
            "parameters",
            "origin",
            "position",
            "version",
            "order",
        ] {
            let mut bad = raw.clone();
            match field {
                "origin" => bad["origins"]["entries"][0]["origin"] = "mcp".into(),
                "version" => bad["origins"]["version"] = 999.into(),
                "position" => bad["origins"]["entries"][0]["position"] = 99.into(),
                "order" => bad["tool_specs"].as_array_mut().unwrap().swap(0, 1),
                key => bad["tool_specs"][0][key] = "changed".into(),
            }
            std::fs::write(&path, serde_json::to_vec(&bad).unwrap()).unwrap();
            assert!(store.read_fork_surface(id).is_err(), "{field}");
        }
    }

    pub async fn run_verify(raw_dir: &Path) {
        verify(raw_dir, None).await
    }

    async fn verify(raw_dir: &Path, legacy_fork: Option<&serde_json::Value>) {
        let (
            ws,
            isolated_home,
            isolated_user_dir,
            isolated_config_dir,
            sessions_dir,
            config_path,
            state_path,
        ) = probe_dirs(raw_dir);

        let state: ProbeState =
            serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
        assert!(
            state.nodes.len() == 9 || state.nodes.len() == 12,
            "unexpected probe node count: {}",
            state.nodes.len()
        );

        let cli = Cli::try_parse_from(["tandrio", "--model", "a/a-model"]).unwrap();
        let app_cfg = load_config_from_path(&cli, &EnvSnapshot::default(), &config_path).unwrap();
        let resolver = app_cfg.child_config_resolver();

        // 1. Verify persistence & recovery via SubagentBoot::load
        let boot = SubagentBoot::load(state.root_session_path.clone(), resolver.as_ref())
            .await
            .unwrap();
        assert_eq!(boot.records.len(), state.nodes.len());

        let store = SubagentStore::open(&state.root_session_path).unwrap();
        for rec in &boot.records {
            let expected_sid = state
                .nodes
                .get(&rec.canonical_path)
                .unwrap_or_else(|| panic!("unexpected canonical_path {}", rec.canonical_path));
            assert_eq!(&rec.session_id, expected_sid);
            assert!(
                rec.resumable,
                "record {} should be resumable",
                rec.canonical_path
            );
            assert!(
                rec.reload_failure.is_none(),
                "record {} reload_failure: {:?}",
                rec.canonical_path,
                rec.reload_failure
            );
            assert_eq!(rec.status, AgentStatus::Completed);

            let meta_bytes = std::fs::read(
                store
                    .directory()
                    .join(format!("{}.meta.json", rec.session_id)),
            )
            .unwrap();
            let raw_json: serde_json::Value = serde_json::from_slice(&meta_bytes).unwrap();
            verify_v1_definition_fields(&raw_json, &rec.canonical_path);

            let def = &rec.creation_config.definition;
            match rec.canonical_path.as_str() {
                "/root/live_none_extend" | "/root/updated_none_extend" => {
                    assert_eq!(rec.role_name, "probe_extend_none");
                    assert_eq!(rec.fork_turns, ForkTurns::None);
                    assert_eq!(def.prompt_mode, "extend");
                    assert_eq!(def.custom_system_prompt, None);
                }
                "/root/live_none_full" | "/root/updated_none_full" => {
                    assert_eq!(rec.role_name, "probe_full_none");
                    assert_eq!(rec.fork_turns, ForkTurns::None);
                    assert_eq!(def.prompt_mode, "full");
                    assert_eq!(
                        def.custom_system_prompt.as_deref(),
                        Some(ROLE_INSTRUCTIONS_FULL_NONE)
                    );
                }
                "/root/live_all_full" | "/root/updated_all_full" => {
                    assert_eq!(rec.role_name, "probe_full_all");
                    assert_eq!(rec.fork_turns, ForkTurns::All);
                    assert_eq!(def.prompt_mode, "extend");
                    assert_eq!(def.custom_system_prompt, None);
                }
                "/root/hist_full_missing" | "/root/hist_full_null" => {
                    assert_eq!(rec.role_name, "probe_full_none");
                    assert_eq!(rec.fork_turns, ForkTurns::None);
                    assert_eq!(
                        rec.creation_config.role_instructions,
                        ROLE_INSTRUCTIONS_FULL_NONE
                    );
                    assert_eq!(def.name, "legacy-hist-name");
                    assert_eq!(def.description, "Legacy historical description");
                    assert_eq!(def.prompt_mode, "full");
                    assert_eq!(def.permission_mode, "bypass_permissions");
                    assert_eq!(def.tools, vec!["read_file".to_string()]);
                    assert_eq!(def.model.as_deref(), Some("legacy-hist-model"));
                    assert_eq!(def.custom_system_prompt, None);
                }
                "/root/hist_full_empty" => {
                    assert_eq!(rec.role_name, "probe_full_none");
                    assert_eq!(rec.fork_turns, ForkTurns::None);
                    assert_eq!(
                        rec.creation_config.role_instructions,
                        ROLE_INSTRUCTIONS_FULL_NONE
                    );
                    assert_eq!(def.permission_mode, "bypass_permissions");
                    assert_eq!(def.prompt_mode, "full");
                    assert_eq!(def.custom_system_prompt.as_deref(), Some(""));
                }
                "/root/hist_full_ws" => {
                    assert_eq!(rec.role_name, "probe_full_none");
                    assert_eq!(rec.fork_turns, ForkTurns::None);
                    assert_eq!(
                        rec.creation_config.role_instructions,
                        ROLE_INSTRUCTIONS_FULL_NONE
                    );
                    assert_eq!(def.permission_mode, "bypass_permissions");
                    assert_eq!(def.prompt_mode, "full");
                    assert_eq!(def.custom_system_prompt.as_deref(), Some("   \n\t  "));
                }
                "/root/hist_full_same" => {
                    assert_eq!(rec.role_name, "probe_full_none");
                    assert_eq!(rec.fork_turns, ForkTurns::None);
                    assert_eq!(
                        rec.creation_config.role_instructions,
                        ROLE_INSTRUCTIONS_FULL_NONE
                    );
                    assert_eq!(def.permission_mode, "bypass_permissions");
                    assert_eq!(def.prompt_mode, "full");
                    assert_eq!(
                        def.custom_system_prompt.as_deref(),
                        Some(ROLE_INSTRUCTIONS_FULL_NONE)
                    );
                }
                "/root/hist_full_diff" => {
                    assert_eq!(rec.role_name, "probe_full_none");
                    assert_eq!(rec.fork_turns, ForkTurns::None);
                    assert_eq!(
                        rec.creation_config.role_instructions,
                        ROLE_INSTRUCTIONS_FULL_NONE
                    );
                    assert_eq!(def.permission_mode, "bypass_permissions");
                    assert_eq!(def.prompt_mode, "full");
                    assert_eq!(
                        def.custom_system_prompt.as_deref(),
                        Some("Historical distinct custom system prompt.")
                    );
                }
                other => panic!("unexpected path in boot records: {other}"),
            }
        }

        // 2. Wake root + all children via AgentHost::new_session under AtomicPermission::deny_by_default()
        let ordered_paths: Vec<String> = state.nodes.keys().cloned().collect();
        let mut root_responses = Vec::new();
        let mut child_batches_vec = Vec::new();
        for (idx, path) in ordered_paths.iter().enumerate() {
            root_responses.push(completed_tool_response(
                &format!("v-wake-{idx}"),
                "send_agent_message",
                serde_json::json!({
                    "target": path,
                    "mode": "steer",
                    "message": format!("verify wake {path}")
                }),
            ));
            root_responses.push(completed_tool_response(
                &format!("v-wait-{idx}"),
                "wait_agent",
                serde_json::json!({}),
            ));
            child_batches_vec.push(vec![completed_text_response(&format!("verify {path} ok"))]);
        }
        root_responses.push(completed_text_response("verify root done"));

        let (wiring, sampler_cfg) = build_probe_wiring(
            &config_path,
            &ws,
            &sessions_dir,
            &isolated_user_dir,
            &isolated_home,
            &isolated_config_dir,
        );
        let (root_sampler, root_probe) = scripted_handle(root_responses);
        let child_batches = Arc::new(Mutex::new(VecDeque::from(child_batches_vec)));
        let child_probes: Arc<Mutex<Vec<(String, ForkTurns, ScriptedProbe)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let child_probes_cb = Arc::clone(&child_probes);
        let observed_children: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let observed_cb = Arc::clone(&observed_children);

        let wiring = wiring
            .with_sampler_override(root_sampler)
            .with_child_observer(move |h| {
                observed_cb
                    .lock()
                    .unwrap()
                    .push((h.session_id(), h.permission().bypass()));
            })
            .with_child_sampler_factory(move |cfg| {
                let batch = child_batches.lock().unwrap().pop_front().unwrap();
                let (sampler, probe) = scripted_handle(batch);
                child_probes_cb.lock().unwrap().push((
                    cfg.role.name.clone(),
                    cfg.reload_spec.fork_turns,
                    probe,
                ));
                sampler
            });

        let date_before = chrono::Local::now().date_naive();
        let handle = timeout(
            Duration::from_secs(10),
            AgentHost::new_session(
                ws.clone(),
                sampler_cfg,
                Arc::new(AtomicPermission::deny_by_default()),
                Some(state.root_session_path.clone()),
                wiring,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let date_after = chrono::Local::now().date_naive();
        assert_eq!(
            date_before, date_after,
            "midnight crossed during verify session boot; re-run"
        );
        assert!(
            !handle.permission().bypass(),
            "root permission must not bypass"
        );

        let turn = handle.submit_prompt("verify root prompt".into()).unwrap();
        let outcome = timeout(Duration::from_secs(20), turn.completion)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome, shell::TurnOutcome::Completed { .. }),
            "{outcome:?}"
        );

        handle.shutdown().await.unwrap();
        handle.shutdown_history().await.unwrap();

        let observed = observed_children.lock().unwrap();
        assert_eq!(observed.len(), ordered_paths.len());
        for (idx, path) in ordered_paths.iter().enumerate() {
            let expected_sid = &state.nodes[path];
            assert_eq!(
                &observed[idx].0, expected_sid,
                "child observer order mismatch at {idx} ({path})"
            );
            assert!(
                !observed[idx].1,
                "woken child {path} must NOT bypass permission even if historical record said bypass_permissions"
            );
        }

        let ws_display = ws.display().to_string();
        let os_name = std::env::consts::OS;
        let native_shell = tools::resolve_posix_shell().binary_path();
        let local_date = date_before.format("%Y-%m-%d").to_string();

        let root_reqs = root_probe.captured_requests();
        assert!(!root_reqs.is_empty());
        let root_surface = extract_surface(&root_reqs[0]);

        let child_probes_guard = child_probes.lock().unwrap();
        assert_eq!(child_probes_guard.len(), ordered_paths.len());

        let mut surfaces = vec![("root".to_string(), root_surface)];
        for (idx, path) in ordered_paths.iter().enumerate() {
            let case_name = path.strip_prefix("/root/").unwrap().to_string();
            let reqs = child_probes_guard[idx].2.captured_requests();
            assert!(
                !reqs.is_empty(),
                "expected captured request for woken child {path}"
            );
            if case_name.ends_with("_all_full") {
                let bash = reqs[0].tools.iter().find(|s| s.name == "bash").unwrap();
                assert!(bash.parameters["properties"].get("detach").is_none());
                let contracts = reqs[0].items.iter().filter(|item| {
                    matches!(item, ConversationItem::SystemReminder(r)
                        if r.content.contains("Completion will not wake this session")
                        && r.content.contains(&state.nodes[path]))
                });
                assert_eq!(contracts.count(), 1);
            }
            let surface = extract_surface(&reqs[0]);
            if let Some(legacy) = legacy_fork.filter(|_| case_name == "live_all_full") {
                assert!(reqs[0].items.iter().any(|item| {
                    matches!(item, ConversationItem::SystemReminder(r)
                        if r.content.contains("Never submit early")
                            && r.content.contains("hand them off individually")
                            && !r.content.contains("retain_task_ids")
                            && r.content.contains("overrides inherited background and service instructions")
                            && !r.content.contains("Only interactive roots")
                            && r.content.contains("Parent task IDs"))
                }));
                assert_eq!(
                    surface.0,
                    legacy["effective_system_prompt"].as_str().unwrap()
                );
                assert_eq!(
                    surface.1,
                    legacy["inherited_environment_context"].as_str().unwrap()
                );
                let tools = legacy["tool_specs"].as_array().unwrap();
                assert_eq!(
                    surface.2,
                    tools
                        .iter()
                        .map(|s| s["name"].as_str().unwrap())
                        .collect::<Vec<_>>()
                );
                let bash = reqs[0]
                    .tools
                    .iter()
                    .find(|s| s.name == "bash")
                    .unwrap()
                    .clone();
                for key in ["if", "then"] {
                    assert!(bash.parameters.get(key).is_none(), "{key}");
                }
                assert_eq!(
                    bash,
                    tools::ToolBridge::mvp()
                        .with_background_policy(tools::BackgroundTaskPolicy {
                            can_background_bash: true,
                            auto_wake: false,
                            finish_policy: tools::FinishPolicy::ChildBlock
                        })
                        .snapshot()
                        .get("bash")
                        .unwrap()
                        .tool
                        .definition()
                );
                continue;
            }
            surfaces.push((case_name, surface));
        }

        fn pinned_v1_fixture(name: &str) -> (&'static str, &'static str, &'static str) {
            match name {
                "root" => (
                    include_str!("../fixtures/prompt_v1/root.system.txt"),
                    include_str!("../fixtures/prompt_v1/root.env.txt"),
                    include_str!("../fixtures/prompt_v1/root.tools.txt"),
                ),
                "live_none_extend" => (
                    include_str!("../fixtures/prompt_v1/live_none_extend.system.txt"),
                    include_str!("../fixtures/prompt_v1/live_none_extend.env.txt"),
                    include_str!("../fixtures/prompt_v1/live_none_extend.tools.txt"),
                ),
                "live_none_full" => (
                    include_str!("../fixtures/prompt_v1/live_none_full.system.txt"),
                    include_str!("../fixtures/prompt_v1/live_none_full.env.txt"),
                    include_str!("../fixtures/prompt_v1/live_none_full.tools.txt"),
                ),
                "live_all_full" => (
                    include_str!("../fixtures/prompt_v1/live_all_full.system.txt"),
                    include_str!("../fixtures/prompt_v1/live_all_full.env.txt"),
                    include_str!("../fixtures/prompt_v1/live_all_full.tools.txt"),
                ),
                "updated_none_extend" => (
                    include_str!("../fixtures/prompt_v1/updated_none_extend.system.txt"),
                    include_str!("../fixtures/prompt_v1/updated_none_extend.env.txt"),
                    include_str!("../fixtures/prompt_v1/updated_none_extend.tools.txt"),
                ),
                "updated_none_full" => (
                    include_str!("../fixtures/prompt_v1/updated_none_full.system.txt"),
                    include_str!("../fixtures/prompt_v1/updated_none_full.env.txt"),
                    include_str!("../fixtures/prompt_v1/updated_none_full.tools.txt"),
                ),
                "updated_all_full" => (
                    include_str!("../fixtures/prompt_v1/updated_all_full.system.txt"),
                    include_str!("../fixtures/prompt_v1/updated_all_full.env.txt"),
                    include_str!("../fixtures/prompt_v1/updated_all_full.tools.txt"),
                ),
                "hist_full_missing" => (
                    include_str!("../fixtures/prompt_v1/hist_full_missing.system.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_missing.env.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_missing.tools.txt"),
                ),
                "hist_full_null" => (
                    include_str!("../fixtures/prompt_v1/hist_full_null.system.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_null.env.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_null.tools.txt"),
                ),
                "hist_full_empty" => (
                    include_str!("../fixtures/prompt_v1/hist_full_empty.system.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_empty.env.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_empty.tools.txt"),
                ),
                "hist_full_ws" => (
                    include_str!("../fixtures/prompt_v1/hist_full_ws.system.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_ws.env.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_ws.tools.txt"),
                ),
                "hist_full_same" => (
                    include_str!("../fixtures/prompt_v1/hist_full_same.system.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_same.env.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_same.tools.txt"),
                ),
                "hist_full_diff" => (
                    include_str!("../fixtures/prompt_v1/hist_full_diff.system.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_diff.env.txt"),
                    include_str!("../fixtures/prompt_v1/hist_full_diff.tools.txt"),
                ),
                other => panic!("unknown v1 probe fixture case: {other}"),
            }
        }

        for (name, (actual_sys, actual_env, actual_tools)) in &surfaces {
            let (expected_sys, raw_env, raw_tools) = pinned_v1_fixture(name);
            let expected_env =
                expand_expected_env(raw_env, &ws_display, os_name, native_shell, &local_date);
            let expected_tools: Vec<String> = if raw_tools.is_empty() {
                Vec::new()
            } else {
                raw_tools.lines().map(ToString::to_string).collect()
            };
            assert_eq!(
                actual_sys.as_bytes(),
                expected_sys.as_bytes(),
                "system prompt mismatch for {name}"
            );
            assert_eq!(
                actual_env.as_bytes(),
                expected_env.as_bytes(),
                "env mismatch for {name}"
            );
            assert_eq!(
                actual_tools, &expected_tools,
                "ordered tools mismatch for {name}"
            );
        }
    }
}

#[ignore]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_v1_tree_probe() {
    let dir =
        std::env::var_os("TANDRIO_PROMPT_TEST_DIR").expect("TANDRIO_PROMPT_TEST_DIR must be set");
    let action = std::env::var("TANDRIO_PROMPT_TEST_ACTION")
        .expect("TANDRIO_PROMPT_TEST_ACTION must be set (seed | resume-update | verify)");
    let dir_path = PathBuf::from(dir);

    match action.as_str() {
        "seed" => prompt_v1_probe_support::run_seed(&dir_path).await,
        "resume-update" => prompt_v1_probe_support::run_resume_update(&dir_path).await,
        "verify" => prompt_v1_probe_support::run_verify(&dir_path).await,
        other => panic!(
            "unsupported TANDRIO_PROMPT_TEST_ACTION '{other}'; expected seed | resume-update | verify"
        ),
    }
}

#[tokio::test]
async fn pc_route_cold_reload() {
    for (api, host, options) in [
        ("chat_completions", "api.x.ai", ""),
        (
            "responses",
            "api.openai.com",
            ", supports_prompt_cache_breakpoints = true, prompt_cache_ttl = '12h'",
        ),
        ("messages", "messages.example", ""),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let provider = format!("providers = [{{id='a', api='{api}', base_url='https://{host}/v1', auth='none', prompt_cache=true, models=[{{id='a-model', shared_prompt_cache=true{options}}}]}}]");
        std::fs::write(&path, format!("prompt_cache=true\n{provider}")).unwrap();
        let old = load_wiring(&path, dir.path());
        let saved = disk_snapshot(&old, dir.path());
        assert!(saved.route.prompt_cache_overrides.is_some());
        std::fs::write(&path, format!("prompt_cache=false\n{provider}")).unwrap();
        let fresh = load_wiring(&path, dir.path());
        let resolver = fresh.child_config_resolver().unwrap();
        for legacy in [false, true] {
            let mut json = serde_json::to_value(&saved).unwrap();
            if legacy {
                json["route"]
                    .as_object_mut()
                    .unwrap()
                    .remove("prompt_cache_overrides");
            }
            let saved = serde_json::from_value(json).unwrap();
            let restored = resolver.resolve(&saved).await.unwrap();
            let sampler = shell::sampler_config_from_route(&restored.route, 60).unwrap();
            assert!(!sampler.prompt_cache.enabled);
            assert!(sampler.prompt_cache.shared_prompt_cache);
            assert_eq!(
                sampler.prompt_cache,
                fresh
                    .routing()
                    .active_route
                    .as_ref()
                    .unwrap()
                    .endpoint
                    .prompt_cache
            );
        }
        let resolver = old.child_config_resolver().unwrap();
        resolver.sync_catalog_with_prompt_cache(&[], false);
        assert!(
            !resolver
                .resolve(&saved)
                .await
                .unwrap()
                .route
                .endpoint
                .prompt_cache
                .enabled
        );
    }
}

#[tokio::test]
async fn pc_route_cold_reload_recovers_secret_collisions_only_from_verified_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let provider = PROVIDER.replace(
        "auth = \"none\"",
        "api_key = 'AUTH_CANARY', prompt_cache_key = 'AUTH_CANARY'",
    );
    std::fs::write(&path, &provider).unwrap();
    let wiring = load_wiring(&path, dir.path());
    let saved = disk_snapshot(&wiring, dir.path());
    assert!(!serde_json::to_string(&saved)
        .unwrap()
        .contains("AUTH_CANARY"));
    let restored = wiring
        .child_config_resolver()
        .unwrap()
        .resolve(&saved)
        .await
        .unwrap();
    assert_eq!(
        restored.route.endpoint.prompt_cache.pinned_key.as_deref(),
        Some("AUTH_CANARY")
    );
    std::fs::write(&path, provider.replace("AUTH_CANARY", "CHANGED")).unwrap();
    assert_eq!(
        wiring
            .child_config_resolver()
            .unwrap()
            .resolve(&saved)
            .await
            .err()
            .unwrap(),
        ReloadConfigError::ConfigChanged
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_request_cold_first_http() {
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
    let chat = "supports_prompt_cache_key=true, prompt_cache_session_header='x-grok-conv-id',";
    let responses = concat!(
        "supports_prompt_cache_key=true, supports_prompt_cache_breakpoints=true, ",
        "prompt_cache_mode='explicit', prompt_cache_ttl='12h',"
    );
    let routes = [
        ("chat_completions", chat),
        ("responses", responses),
        ("messages", ""),
    ];
    for (api, capability) in routes {
        for legacy in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(400).set_body_string("fixture stop"))
                .expect(1)
                .mount(&server)
                .await;
            let path = tmp.path().join("config.toml");
            let provider = format!("providers=[{{id='a', api='{api}', base_url='{}', auth='none', model_discovery=false, prompt_cache=true, {capability} models=[{{id='a-model'}}]}}]",server.uri());
            std::fs::write(&path, format!("prompt_cache=true\n{provider}")).unwrap();
            let old = load_wiring(&path, tmp.path());
            let mut saved = serde_json::to_value(disk_snapshot(&old, tmp.path())).unwrap();
            if legacy {
                saved["route"]
                    .as_object_mut()
                    .unwrap()
                    .remove("prompt_cache_overrides");
            }
            let (parent_path, _, target) =
                seed_completed_record(tmp.path(), serde_json::from_value(saved).unwrap());
            std::fs::write(&path, format!("prompt_cache=false\n{provider}")).unwrap();
            let wiring = load_wiring(&path, tmp.path());
            let cfg = shell::sampler_config_from_route(
                wiring.routing().active_route.as_ref().unwrap(),
                60,
            )
            .unwrap();
            let (root_sampler, _) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
            let handle = AgentHost::new_session(
                tmp.path().into(),
                cfg,
                Arc::new(AtomicPermission::allow_all()),
                Some(parent_path),
                wiring.with_sampler_override(root_sampler),
            )
            .await
            .unwrap();
            let turn = handle.submit_prompt("resume child".into()).unwrap();
            turn.accepted.await.unwrap().unwrap();
            handle
                .agent_control()
                .unwrap()
                .send_agent_message(
                    target,
                    "continue".into(),
                    AgentMessageMode::Steer,
                    None,
                    "resume",
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            let received = timeout(Duration::from_secs(4), async {
                loop {
                    let requests = server.received_requests().await.unwrap();
                    if !requests.is_empty() {
                        break requests;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("restored child must reach the original provider");
            let body = received[0]
                .body_json::<serde_json::Value>()
                .unwrap()
                .to_string();
            for signal in [
                "prompt_cache_key",
                "prompt_cache_options",
                "prompt_cache_breakpoint",
                "cache_control",
            ] {
                assert!(!body.contains(signal), "{api} legacy={legacy}: {signal}");
            }
            assert!(received[0].headers.get("x-grok-conv-id").is_none());
            handle.shutdown().await.unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_request_guarded_history_fork_rechecks_persisted_cache_strings() {
    let rotated = "rotation-overlap";
    for (earlier_pin, earlier_header) in [
        (rotated, "x-session"),
        ("old-pin", rotated),
        ("old-pin", "x-session"),
    ] {
        guarded_history_fork_cache_case(rotated, earlier_pin, earlier_header).await;
    }
}

async fn guarded_history_fork_cache_case(rotated: &str, earlier_pin: &str, earlier_header: &str) {
    use acp::{CatalogAccess, ConnectionAuth, CONFIGURED_CREDENTIALS};
    use serde_json::json;
    use wiremock::{
        matchers::{body_partial_json, header, method},
        Mock, MockServer, ResponseTemplate,
    };

    let tmp = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let config = |credential: &str, pin: &str, header: &str| {
        format!(
        "providers=[{{id='a', api='chat_completions', base_url='{}', api_key='{credential}', model_discovery=false, supports_prompt_cache_key=true, shared_prompt_cache=true, prompt_cache_key='{pin}', prompt_cache_session_header='{header}', models=[{{id='a-model'}}]}}]", server.uri()
    )
    };
    let path = tmp.path().join("config.toml");
    std::fs::write(&path, config("startup-token", earlier_pin, earlier_header)).unwrap();
    let wiring = load_wiring(&path, tmp.path());
    let initial = disk_snapshot(&wiring, tmp.path());
    let public = initial.route.prompt_cache_overrides.unwrap();
    assert_eq!(public.prompt_cache_key.as_deref(), Some(earlier_pin));
    assert_eq!(
        public.prompt_cache_session_header.as_deref(),
        Some(earlier_header)
    );
    let mut public_config =
        shell::sampler_config_from_route(wiring.routing().active_route.as_ref().unwrap(), 60)
            .unwrap();

    // The already-projected wiring retains the earlier pin. The guarded source
    // reloads the current endpoint for the turn, including its changed pin and credential.
    let source_path = tmp.path().join("live-auth.toml");
    std::fs::write(
        &source_path,
        config("startup-token", earlier_pin, earlier_header),
    )
    .unwrap();
    let source = tandrio::acp_auth::AppCredentialSource::with_env_reader(
        Some(source_path.clone()),
        Cli::try_parse_from(["tandrio"]).unwrap(),
        EnvSnapshot::default,
    );
    let access = Arc::new(
        ConnectionAuth::new(Arc::new(source), "a", Arc::new(CatalogAccess::default())).unwrap(),
    );
    access.login(CONFIGURED_CREDENTIALS).unwrap();
    std::fs::write(
        &source_path,
        config(rotated, "current-pin", "x-current-session"),
    )
    .unwrap();

    let call = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"spawn-history","type":"function","function":{
        "name":"spawn_agent","arguments":json!({"task_name":"history","message":"follow","fork_turns":"all"}).to_string()
    }}]},"finish_reason":"tool_calls"}]});
    Mock::given(method("POST"))
        .and(header(
            "authorization",
            format!("Bearer {rotated}").as_str(),
        ))
        .and(body_partial_json(json!({"prompt_cache_key":"current-pin"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(format!("data: {call}\n\ndata: [DONE]\n\n")),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)
        .set_body_string("data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"))
        .with_priority(10).mount(&server).await;
    public_config.provider_scope =
        ProviderScope::new(protocol::ApiBackend::ChatCompletions, "a", "a-model");
    let guarded = sampler::SamplerHandle::spawn_with_access(public_config.clone(), access.clone());
    let host = AgentHost::new_session(
        tmp.path().to_owned(),
        public_config,
        Arc::new(AtomicPermission::allow_all()),
        None,
        wiring
            .with_sampler_override(guarded)
            .with_sampling_access(access)
            .with_storage(chat::SessionStorageLayout {
                root: tmp.path().join("sessions"),
            }),
    )
    .await
    .unwrap();
    let store = SubagentStore::open(host.session_path()).unwrap();
    let turn = host.submit_prompt("start history child".into()).unwrap();
    let outcome = timeout(Duration::from_secs(10), turn.completion)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, shell::TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let child = host
        .agent_snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|child| child.canonical_path == "/root/history")
        .expect("history child");
    let record = std::fs::read_to_string(
        store
            .directory()
            .join(format!("{}.meta.json", child.session_id)),
    )
    .unwrap();
    let record_json: AgentRecord = serde_json::from_str(&record).unwrap();
    let sidecar =
        std::fs::read_to_string(store.fork_surface_path(&child.session_id).unwrap()).unwrap();
    let leaked = (record.contains(rotated), sidecar.contains(rotated));
    assert_eq!(
        leaked,
        (false, false),
        "credential in creation config / history surface"
    );
    let safe = earlier_pin != rotated && earlier_header != rotated;
    let expected = safe.then_some(public);
    assert_eq!(
        record_json.creation_config.route.prompt_cache_overrides,
        expected
    );
    let restored = serde_json::from_str::<serde_json::Value>(&sidecar).unwrap();
    assert_eq!(
        restored["effective_route"]["prompt_cache_overrides"],
        json!(expected)
    );
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn headers_regression_recovery_verifies_the_selected_provider_definition() {
    for text in [
        r#"
[[providers]]
id = "a"
api = 0
headers = { "X-Provider" = "discarded" }

[[providers]]
id = "a"
api = "responses"
base_url = "https://selected.example/v1"
auth = "none"
model_discovery = false
headers = { "X-Provider" = "selected" }

[[providers.models]]
id = "a-model"
headers = { "X-Model" = "original" }
"#,
        r#"
providers = [
    { id = "a", api = 0, headers = { "X-Provider" = "discarded" } },
    { id = "a", api = "responses", base_url = "https://selected.example/v1", auth = "none", model_discovery = false, headers = { "X-Provider" = "selected" }, models = [{ id = "a-model", headers = { "X-Model" = "original" } }] }
]
"#,
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        let wiring = load_wiring(&path, tmp.path());
        let saved = disk_snapshot(&wiring, tmp.path());
        let resolver = wiring.child_config_resolver().unwrap();
        let startup = wiring.routing().active_route.as_ref().unwrap();
        let restored = resolver.resolve(&saved).await.unwrap();
        assert_eq!(restored.route.endpoint.headers, startup.endpoint.headers);
        assert_eq!(
            restored.route.endpoint.headers,
            [
                ("X-Provider".into(), "selected".into()),
                ("X-Model".into(), "original".into())
            ]
        );

        std::fs::write(&path, text.replace("discarded", "still-ignored")).unwrap();
        let restored = resolver.resolve(&saved).await.unwrap();
        assert_eq!(restored.route.endpoint.headers, startup.endpoint.headers);

        std::fs::write(&path, text.replace("original", "changed")).unwrap();
        assert!(matches!(
            resolver.resolve(&saved).await,
            Err(ReloadConfigError::ConfigChanged)
        ));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headers_subagent_recovery_matches_catalog() {
    fn cmd_runs(path: &Path) -> usize {
        std::fs::read_to_string(path)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    async fn check_case(
        toml_body: &str,
        model_flag: &str,
        count_file: &Path,
        expect_omitted_cache_key: Option<&str>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        std::fs::write(&cfg_path, toml_body).unwrap();

        let cli = Cli::try_parse_from(["tandrio", "--model", model_flag]).unwrap();
        let cfg = load_config_from_path(&cli, &EnvSnapshot::default(), &cfg_path).unwrap();
        let wiring = session_wiring_from_app_config(
            &cfg,
            tmp.path(),
            ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
        )
        .unwrap();
        let saved = disk_snapshot(&wiring, tmp.path());
        if let Some(secret_key) = expect_omitted_cache_key {
            assert!(
                saved.route.prompt_cache_overrides.is_none(),
                "Config route with non-empty headers and prompt_cache_key must omit cache overrides on disk"
            );
            let disk_json =
                std::fs::read_to_string(tmp.path().join("creation-config.json")).unwrap();
            assert!(
                !disk_json.contains(secret_key),
                "prompt cache key must not leak to creation-config.json"
            );
        }
        assert_eq!(cmd_runs(count_file), 0, "snapshot must not run commands");

        let restored = wiring
            .child_config_resolver()
            .unwrap()
            .resolve(&saved)
            .await
            .expect("cold recovery must succeed");
        assert_eq!(restored.route.endpoint.headers, cfg.headers);
        assert_eq!(
            restored.route.endpoint.header_values,
            sampler::HeaderValues::Config
        );
        if let Some(secret_key) = expect_omitted_cache_key {
            assert_eq!(
                restored
                    .route
                    .endpoint
                    .prompt_cache_overrides
                    .prompt_cache_key
                    .as_deref(),
                Some(secret_key)
            );
        }
        assert_eq!(
            cmd_runs(count_file),
            0,
            "cold recovery must remain lazy and never run header commands"
        );
    }

    let cmd_dir = tempfile::tempdir().unwrap();
    let count_file = cmd_dir.path().join("recovery.count");
    let cmd = format!(
        "!sh -c 'echo x >> {} && echo cmd-secret'",
        count_file.display()
    );

    // 1. Named provider with whitespace/duplicate model IDs and trailing invalid same-named entries.
    let named_toml = format!(
        r#"
[[providers]]
id = "named"
api = "responses"
base_url = "https://named.example/v1"
auth = "none"
model_discovery = false
headers = {{ "X-Prov" = "p-val", "X-Override" = "from-prov", "X-Cmd" = "{cmd}" }}

[[providers.models]]
id = " dup-m "
headers = {{ "x-override" = "first", "X-First-Only" = "stale" }}

[[providers.models]]
id = "dup-m"
prompt_cache_key = "named-cache-secret"
prompt_cache_session_header = "x-named-session"
headers = {{ "x-override" = "second-wins", "X-Second" = "2" }}

[[providers.models]]
id = " dup-m "
headers = {{ "bad name" = "invalid" }}

[[providers.models]]
id = " r-m "
headers = {{ "x-override" = "valid-r" }}

[[providers.models]]
id = "r-m"
reasoning = true
"#
    );
    check_case(
        &named_toml,
        "named/dup-m",
        &count_file,
        Some("named-cache-secret"),
    )
    .await;
    check_case(&named_toml, "named/r-m", &count_file, None).await;

    // 2. Top-level implicit provider with explicit [[models]] (whitespace, duplicates, trailing invalid).
    let top_toml = format!(
        r#"
api = "responses"
base_url = "https://top.example/v1"
auth = "none"
model_discovery = false
headers = {{ "X-Top" = "t-val", "X-Override" = "from-top", "X-Cmd" = "{cmd}" }}

[[models]]
id = " top-m "
headers = {{ "x-override" = "top-first", "X-Old" = "old" }}

[[models]]
id = "top-m"
prompt_cache_key = "top-cache-secret"
headers = {{ "x-override" = "top-second-wins", "X-Model" = "m" }}

[[models]]
id = " top-m "
headers = {{ "bad name" = "nope" }}
"#
    );
    check_case(&top_toml, "top-m", &count_file, Some("top-cache-secret")).await;
    check_case(&top_toml, "unlisted-top", &count_file, None).await;

    // 3. Top-level synthetic model (no [[models]] table).
    let synth_toml = format!(
        r#"
api = "responses"
base_url = "https://synth.example/v1"
auth = "none"
model_discovery = false
model = "synth-m"
prompt_cache_key = "synth-cache-secret"
headers = {{ "X-Synth" = "s-val", "X-Cmd" = "{cmd}" }}
"#
    );
    check_case(
        &synth_toml,
        "synth-m",
        &count_file,
        Some("synth-cache-secret"),
    )
    .await;
}
