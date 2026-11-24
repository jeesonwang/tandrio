use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use agent::AgentDefinition;
use clap::Parser;
use protocol::{ConversationResponse, ProviderScope};
use sampler::{scripted_handle, SamplingEvent, ScriptedProbe, ScriptedResponse};
use shell::session::SubagentTaintTestHold;
use shell::{
    AgentHost, AgentRecordV2, PersistedAgentDefinition, PersistedChildConfig,
    PersistedRouteSettings, PersistedSessionPolicy, ReloadConfigError, SessionCommand,
    SessionHandle, SessionWiring, SubagentStore, AGENT_RECORD_V2_VERSION,
};
use tandrio::{load_config_from_path, session_wiring_from_app_config, Cli, EnvSnapshot};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::{
    AgentMessageMode, AgentSnapshotV2, AgentStatus, AtomicPermission, ForkTurns, SubagentError,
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
        version: 2,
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
        can_delegate: role.can_delegate,
        can_background_bash: role.can_background_bash,
        fork_turns: tools::ForkTurns::None,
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
    let record = AgentRecordV2 {
        version: AGENT_RECORD_V2_VERSION,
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
        snapshot: AgentSnapshotV2 {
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
                    ForkTurns::None,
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
        let normalized: AgentRecordV2 =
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
                    ForkTurns::None,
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
        let normalized: AgentRecordV2 =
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
