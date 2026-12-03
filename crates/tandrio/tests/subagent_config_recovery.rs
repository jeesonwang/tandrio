use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent::AgentDefinition;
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
  { id = "a", api = "chat_completions", base_url = "https://inference.example/v1", auth_scheme = "none", model_discovery = false, models = [{ id = "a-model" }] }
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
    let route = wiring.active_route.as_ref().unwrap();
    let origin = &wiring.subagent_origins().providers[&route.route_name];
    let role = shell::default_child_role();
    let saved = PersistedChildConfig {
        version: AGENT_RECORD_VERSION,
        cwd: cwd.to_path_buf(),
        definition: PersistedAgentDefinition::from_definition(&AgentDefinition::builtin()),
        policy: PersistedSessionPolicy::from_policy(&wiring.policy),
        skills: wiring.skills.clone(),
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
        tools_config: wiring.tools_config.clone(),
        can_delegate: role.can_delegate,
        can_background_bash: role.can_background_bash,
        fork_turns: tools::ForkTurns::None,
        output: None,
        fork_surface_path: None,
        wait_bounds: tools::WaitBounds::default(),
        max_resident_subagents: shell::DEFAULT_MAX_RESIDENT_SUBAGENTS,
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
        shell::sampler_config_from_route(wiring.active_route.as_ref().unwrap(), 60).unwrap();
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
            AgentDefinition::builtin(),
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
    assert_eq!(wiring.mcp_servers.len(), 1);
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
            message: None,
            result_truncated: false,
            session_path: Some(child_path.display().to_string()),
            reload_failure: None,
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
        },
        created_at: "2026-10-08T00:00:00Z".into(),
        updated_at: "2026-10-08T00:00:00Z".into(),
        last_used_seq: 0,
        persist_seq: 0,
        uninitialized_tombstone: false,
        undelivered_result_reason: None,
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
  {{ id = "a", api = "chat_completions", base_url = "https://inference.example/v1", auth_scheme = "none", model_discovery = true{catalog_url}, models_inherit_request_config = {inherit}, models = [{{ id = "a-model" }}] }}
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
                    "mcp_environment_probe",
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
        for idx in 0..4 {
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
        .expect("four healthy children must complete while resident");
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
            "credential preflight must not unload any of the four resident children"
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
        for idx in 0..4 {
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
                "mcp_reload_environment_probe",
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

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    key: String,
    previous: Option<String>,
}

impl EnvGuard {
    async fn set(key: String, value: &str) -> Self {
        let lock = ENV_LOCK.lock().await;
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
  {{ id = "a", api = "chat_completions", base_url = "https://inference.example/v1", auth_scheme = "bearer", api_key_env = "{env_key}", model_discovery = false, models = [{{ id = "a-model" }}] }}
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
            self.entered.notify_one();
            self.release.notified().await;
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
    assert_eq!(wiring.max_resident_subagents, 2);
    let scoped_role = wiring.role_catalog.get("scoped").unwrap();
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
        shell::sampler_config_from_route(wiring.active_route.as_ref().unwrap(), 60).unwrap();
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
            AgentDefinition::builtin(),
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
  { id = "a", api = "chat_completions", base_url = "https://inference-a.example/v1", auth_scheme = "none", model_discovery = false, models = [{ id = "a-model" }, { id = "a-fast" }] },
  { id = "b", api = "chat_completions", base_url = "https://inference-b.example/v1", auth_scheme = "none", model_discovery = false, models = [{ id = "b-model" }] }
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
  { id = "a", api = "chat_completions", base_url = "https://inference-a.example/v1", auth_scheme = "none", model_discovery = false, models = [{ id = "a-model" }, { id = "a-fast" }] },
  { id = "b", api = "chat_completions", base_url = "https://inference-b.example/v1", auth_scheme = "none", model_discovery = false, models = [{ id = "b-model" }] }
]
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

    // 1. Cross-provider override "b/b-model"
    let spawned_cross = host_handle
        .agent_control()
        .expect("agent control")
        .spawn_agent(
            "cross_worker",
            "run on b".into(),
            Some("default"),
            Some(ForkTurns::None),
            Some("b/b-model"),
            None,
            None,
            "c-cross",
            &CancellationToken::new(),
        )
        .await
        .expect("cross-provider spawn");

    // 2. Same-provider override "a-fast"
    let spawned_same = host_handle
        .agent_control()
        .expect("agent control")
        .spawn_agent(
            "same_worker",
            "run on a-fast".into(),
            Some("default"),
            Some(ForkTurns::None),
            Some("a-fast"),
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
        let provider = format!("providers = [{{id='a', api='{api}', base_url='https://{host}/v1', auth_scheme='none', prompt_cache=true, models=[{{id='a-model', shared_prompt_cache=true{options}}}]}}]");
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
                fresh.active_route.as_ref().unwrap().endpoint.prompt_cache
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
        "auth_scheme = \"none\"",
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
            let provider = format!("providers=[{{id='a', api='{api}', base_url='{}', auth_scheme='none', model_discovery=false, prompt_cache=true, {capability} models=[{{id='a-model'}}]}}]",server.uri());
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
            let cfg = shell::sampler_config_from_route(wiring.active_route.as_ref().unwrap(), 60)
                .unwrap();
            let (root_sampler, _) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
            let handle = AgentHost::new_session(
                tmp.path().into(),
                AgentDefinition::builtin(),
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
        shell::sampler_config_from_route(wiring.active_route.as_ref().unwrap(), 60).unwrap();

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
        AgentDefinition::builtin(),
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
