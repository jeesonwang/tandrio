use std::path::Path;
use std::sync::atomic::AtomicU8;
use std::sync::Arc;

use agent::AgentDefinition;
use clap::Parser;
use protocol::{ConversationResponse, ProviderScope};
use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{
    sampler_config_from_route, AgentHost, AgentRecordV2, ConfigSourceRef, CredentialRef,
    PersistedChildConfig, ReloadConfigError, RewindTestHold, SessionCommand,
};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tools::AtomicPermission;

use super::*;
use crate::session_ui::session_ops::{host_session_factory, wait_cancel_ack};
use crate::tui::NullView;
use crate::{load_config_from_path, session_wiring_from_app_config, Cli, EnvSnapshot};

const INITIAL_PROVIDER: &str = r#"
providers = [
  { id = "a", api = "chat_completions", base_url = "https://initial.example/v1", auth_scheme = "none", model_discovery = false, models = [{ id = "a-model" }] }
]
"#;

fn status_for(route: &shell::RouteSnapshot) -> StatusSnapshot {
    StatusSnapshot {
        model: route.model_id.clone(),
        route_name: route.route_name.clone(),
        model_id: route.model_id.clone(),
        reasoning: route.reasoning,
        thinking: route.startup_thinking,
        thinking_map: route.thinking_map.clone(),
        accepts_images: route.endpoint.accepts_images,
        max_completion_tokens: route.endpoint.max_completion_tokens,
        used_tokens: None,
        context_window: route.endpoint.context_window,
        auto_compact_threshold_percent: 60,
        base_url: route.endpoint.base_url.clone(),
    }
}

async fn model_command(
    handle: &SessionHandle,
    selected: Option<&str>,
    path: &Path,
    catalog: &mut ProviderCatalog,
    memory: &mut RouteMemory,
    status: &mut StatusSnapshot,
) {
    timeout(
        Duration::from_secs(5),
        handle_model_command(
            handle,
            selected.map(str::to_string),
            &PromptQueueView::default(),
            &None,
            &None,
            &None,
            Some(path),
            catalog,
            memory,
            status,
            &mut NullView::default(),
        ),
    )
    .await
    .expect("/model command timeout");
}

async fn assert_file_refresh(updated: &str, selected: &str, expected_url: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let parent_path = tmp.path().join("parent.jsonl");
    std::fs::write(&path, INITIAL_PROVIDER).unwrap();
    std::fs::write(&parent_path, "").unwrap();
    let cli = Cli::try_parse_from(["tandrio", "--model", "a/a-model"]).unwrap();
    let cfg = load_config_from_path(&cli, &EnvSnapshot::default(), &path).unwrap();
    let mut catalog = cfg.catalog.clone();
    let wiring = session_wiring_from_app_config(
        &cfg,
        tmp.path(),
        ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
    )
    .unwrap()
    .with_sampler_override(scripted_handle(vec![ScriptedResponse::HangUntilCancel]).0)
    .with_child_sampler_factory(|_| scripted_handle(vec![ScriptedResponse::HangUntilCancel]).0);
    let route = wiring.active_route.clone().unwrap();
    let mut status = status_for(&route);
    let sampler = sampler_config_from_route(&route, 60).unwrap();
    let mut memory = RouteMemory::from_wiring(&wiring, &sampler);
    memory.endpoint_inputs = ProcessEndpointInputs::from_startup(&cli, &EnvSnapshot::default());
    let resolver = wiring.child_config_resolver().unwrap();
    let (permission, _asks) = InteractivePermission::pair();
    let factory = host_session_factory(
        tmp.path().to_path_buf(),
        AgentDefinition::builtin(),
        memory.clone(),
        permission,
        None,
        wiring.clone(),
        Arc::new(AtomicU8::new(60)),
    );
    let handle = AgentHost::new_session(
        tmp.path().to_path_buf(),
        AgentDefinition::builtin(),
        sampler,
        Arc::new(AtomicPermission::deny_by_default()),
        Some(parent_path),
        wiring,
    )
    .await
    .unwrap();

    // Keep one actual child identity from the original generation. A later
    // catalog update must not rewrite its durable creation configuration.
    let parent_turn = handle.submit_prompt("create old child".into()).unwrap();
    parent_turn.accepted.await.unwrap().unwrap();
    let old_child = handle
        .agent_control()
        .unwrap()
        .spawn_agent(
            "old_child",
            "old configuration".into(),
            None,
            tools::ForkTurns::None,
            None,
            None,
            None,
            "call-old-child",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let old_snap = handle
        .agent_snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.canonical_path == old_child.task_name)
        .expect("old child snapshot");
    let store = shell::SubagentStore::open(handle.session_path()).unwrap();
    let old_meta = store
        .directory()
        .join(format!("{}.meta.json", old_snap.session_id));
    let before: AgentRecordV2 = serde_json::from_slice(&std::fs::read(&old_meta).unwrap()).unwrap();
    wait_cancel_ack(&handle).await;
    parent_turn.completion.await.unwrap();

    std::fs::write(&path, updated).unwrap();
    // Exercise the production command both when refreshing the picker and
    // selecting its resulting entry; no hand-built replacement config.
    model_command(&handle, None, &path, &mut catalog, &mut memory, &mut status).await;
    let unselected = handle.snapshot_for_subagent().await.unwrap();
    assert_eq!(
        unselected.route.endpoint.base_url,
        "https://initial.example/v1"
    );
    assert_eq!(
        unselected.reload_spec.provider, before.creation_config.provider,
        "refreshing the picker must keep the origin paired with the still-active endpoint"
    );
    assert_eq!(
        unselected.reload_spec.credential_refs,
        before.creation_config.credential_refs
    );
    let mut unselected_new = timeout(Duration::from_secs(5), factory(None))
        .await
        .unwrap()
        .unwrap();
    let unselected_new_handle = unselected_new.guard.take().unwrap();
    let unselected_new_snapshot = unselected_new_handle.snapshot_for_subagent().await.unwrap();
    timeout(Duration::from_secs(5), unselected_new_handle.delete())
        .await
        .unwrap()
        .unwrap();
    unselected_new_handle.send(SessionCommand::Shutdown);
    assert_eq!(
        unselected_new_snapshot.route.endpoint.base_url,
        "https://initial.example/v1"
    );
    assert_eq!(
        unselected_new_snapshot.reload_spec.provider, unselected.reload_spec.provider,
        "/new after only refreshing must preserve the source paired with the live endpoint"
    );
    assert_eq!(
        unselected_new_snapshot.reload_spec.credential_refs,
        unselected.reload_spec.credential_refs
    );
    model_command(
        &handle,
        Some(selected),
        &path,
        &mut catalog,
        &mut memory,
        &mut status,
    )
    .await;
    let snapshot = handle.snapshot_for_subagent().await.unwrap();
    assert_eq!(snapshot.route.endpoint.base_url, expected_url);
    let disk_path = tmp.path().join("refreshed-child.json");
    std::fs::write(
        &disk_path,
        serde_json::to_vec(&snapshot.reload_spec).unwrap(),
    )
    .unwrap();
    let saved: PersistedChildConfig =
        serde_json::from_slice(&std::fs::read(disk_path).unwrap()).unwrap();
    let restored = resolver.resolve(&saved).await;
    let after: AgentRecordV2 = serde_json::from_slice(&std::fs::read(&old_meta).unwrap()).unwrap();
    assert_eq!(after.creation_config, before.creation_config);
    timeout(Duration::from_secs(5), handle.shutdown())
        .await
        .unwrap()
        .unwrap();
    let restored =
        restored.expect("new child after /model refresh must remain file-backed and reloadable");
    assert_eq!(restored.route.endpoint.base_url, expected_url);
    assert_eq!(
        restored.route.endpoint.api_key.as_deref(),
        Some("updated-file-secret")
    );
    assert!(
        restored
            .routes
            .iter()
            .any(|r| r.route_name == selected.split('/').next().unwrap_or("")
                && format!("{}/{}", r.route_name, r.model_id) == selected),
        "live resolver must synchronize refreshed catalog routes after /model: {:?}",
        restored.routes
    );
    let old_reloaded_after_model = resolver
        .resolve(&before.creation_config)
        .await;
    if let Ok(old_resolved) = old_reloaded_after_model {
        assert!(
            old_resolved
                .routes
                .iter()
                .any(|r| format!("{}/{}", r.route_name, r.model_id) == selected),
            "existing child resolver must expose newly loaded model routes: {:?}",
            old_resolved.routes
        );
    }
    assert!(matches!(
        saved.provider.source,
        ConfigSourceRef::File { .. }
    ));
    assert!(matches!(
        saved.credential_refs.as_slice(),
        [CredentialRef::ConfigEntry { .. }]
    ));

    // `/new` consumes the same captured factory after the parent is replaced.
    let mut created = timeout(Duration::from_secs(5), factory(None))
        .await
        .unwrap()
        .unwrap();
    let new_handle = created.guard.take().unwrap();
    let from_new = new_handle.snapshot_for_subagent().await.unwrap();
    let from_new_saved: PersistedChildConfig =
        serde_json::from_slice(&serde_json::to_vec(&from_new.reload_spec).unwrap()).unwrap();
    let from_new_restored = resolver.resolve(&from_new_saved).await;
    timeout(Duration::from_secs(5), new_handle.delete())
        .await
        .unwrap()
        .unwrap();
    new_handle.send(SessionCommand::Shutdown);
    let from_new_restored =
        from_new_restored.expect("/new factory must use refreshed provider origins");
    assert_eq!(from_new_restored.route.endpoint.base_url, expected_url);
    assert_eq!(from_new_saved.provider, saved.provider);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_refresh_added_provider_is_reloadable_in_parent_and_new_session() {
    assert_file_refresh(
        r#"
providers = [
  { id = "a", api = "chat_completions", base_url = "https://initial.example/v1", auth_scheme = "none", model_discovery = false, models = [{ id = "a-model" }] },
  { id = "b", api = "chat_completions", base_url = "https://added.example/v1", auth_scheme = "bearer", api_key = "updated-file-secret", model_discovery = false, models = [{ id = "b-model" }] }
]
"#,
        "b/b-model",
        "https://added.example/v1",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_refresh_changed_provider_keeps_current_revision_and_credentials() {
    assert_file_refresh(
        r#"
providers = [
  { id = "a", api = "chat_completions", base_url = "https://changed.example/v1", auth_scheme = "bearer", api_key = "updated-file-secret", model_discovery = false, models = [{ id = "a-model" }] }
]
"#,
        "a/a-model",
        "https://changed.example/v1",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_refresh_process_endpoint_override_remains_ephemeral() {
    for cli_override in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let parent_path = tmp.path().join("parent.jsonl");
        let text = "base_url = \"https://file.example/v1\"\nauth_scheme = \"none\"\nmodel_discovery = false\nmodel = \"m\"\n";
        std::fs::write(&path, text).unwrap();
        std::fs::write(&parent_path, "").unwrap();
        let mut cli = Cli::try_parse_from(["tandrio"]).unwrap();
        let mut env = EnvSnapshot::default();
        if cli_override {
            cli.base_url = Some("https://process.example/v1".into());
        } else {
            env.base_url = Some("https://process.example/v1".into());
        }
        let cfg = load_config_from_path(&cli, &env, &path).unwrap();
        let mut catalog = cfg.catalog.clone();
        let wiring = session_wiring_from_app_config(
            &cfg,
            tmp.path(),
            ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
        )
        .unwrap()
        .with_sampler_override(scripted_handle(vec![]).0);
        let route = wiring.active_route.clone().unwrap();
        let sampler = sampler_config_from_route(&route, 60).unwrap();
        let mut status = status_for(&route);
        let mut memory = RouteMemory::from_wiring(&wiring, &sampler);
        memory.endpoint_inputs = ProcessEndpointInputs::from_startup(&cli, &env);
        let resolver = wiring.child_config_resolver().unwrap();
        let handle = AgentHost::new_session(
            tmp.path().to_path_buf(),
            AgentDefinition::builtin(),
            sampler,
            Arc::new(AtomicPermission::deny_by_default()),
            Some(parent_path),
            wiring,
        )
        .await
        .unwrap();
        model_command(&handle, None, &path, &mut catalog, &mut memory, &mut status).await;
        model_command(
            &handle,
            Some("m"),
            &path,
            &mut catalog,
            &mut memory,
            &mut status,
        )
        .await;
        let snapshot = handle.snapshot_for_subagent().await.unwrap();
        timeout(Duration::from_secs(5), handle.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            snapshot.route.endpoint.base_url,
            "https://process.example/v1"
        );
        assert_eq!(
            snapshot.reload_spec.provider.source,
            ConfigSourceRef::Ephemeral
        );
        assert_eq!(
            resolver.resolve(&snapshot.reload_spec).await.map(|_| ()),
            Err(ReloadConfigError::EphemeralConfig)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_refresh_during_rewind_keeps_bound_generation_and_effective_mcp_source() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config.toml");
    let parent_path = tmp.path().join("parent.jsonl");
    let initial = r#"
providers = [
  { id = "a", api = "chat_completions", base_url = "https://a.example/v1", auth_scheme = "none", model_discovery = false, models = [{ id = "a-model" }] },
  { id = "b", api = "chat_completions", base_url = "https://old-b.example/v1", auth_scheme = "none", model_discovery = false, models = [{ id = "b-model" }] }
]
[mcp_servers.unused]
enabled = false
command = "/original-mcp-command"
"#;
    std::fs::write(&path, initial).unwrap();
    std::fs::write(&parent_path, "").unwrap();
    let cli = Cli::try_parse_from(["tandrio", "--model", "a/a-model"]).unwrap();
    let cfg = load_config_from_path(&cli, &EnvSnapshot::default(), &path).unwrap();
    let mut catalog = cfg.catalog.clone();
    let wiring = session_wiring_from_app_config(
        &cfg,
        tmp.path(),
        ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
    )
    .unwrap()
    .with_sampler_override(
        scripted_handle(vec![ScriptedResponse::Events(vec![
            SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("done", vec![]),
            },
        ])])
        .0,
    );
    let route = wiring.active_route.clone().unwrap();
    let sampler = sampler_config_from_route(&route, 60).unwrap();
    let mut status = status_for(&route);
    let mut memory = RouteMemory::from_wiring(&wiring, &sampler);
    memory.endpoint_inputs = ProcessEndpointInputs::from_startup(&cli, &EnvSnapshot::default());
    let (permission, _) = InteractivePermission::pair();
    let factory = host_session_factory(
        tmp.path().to_path_buf(),
        AgentDefinition::builtin(),
        memory.clone(),
        permission,
        None,
        wiring.clone(),
        Arc::new(AtomicU8::new(60)),
    );
    let handle = AgentHost::new_session(
        tmp.path().to_path_buf(),
        AgentDefinition::builtin(),
        sampler,
        Arc::new(AtomicPermission::deny_by_default()),
        Some(parent_path),
        wiring,
    )
    .await
    .unwrap();
    model_command(
        &handle,
        Some("b/b-model"),
        &path,
        &mut catalog,
        &mut memory,
        &mut status,
    )
    .await;
    let old_b = handle.snapshot_for_subagent().await.unwrap();
    let turn = handle
        .submit_prompt("checkpoint under the old b provider".into())
        .unwrap();
    turn.accepted.await.unwrap().unwrap();
    timeout(Duration::from_secs(5), turn.completion)
        .await
        .unwrap()
        .unwrap();
    model_command(
        &handle,
        Some("a/a-model"),
        &path,
        &mut catalog,
        &mut memory,
        &mut status,
    )
    .await;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    handle.set_rewind_test_hold(Some(RewindTestHold {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    }));
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target: None,
        respond_to: tx,
    });
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let updated = initial
        .replace("old-b.example", "new-b.example")
        .replace("/original-mcp-command", "/new-unused-mcp-command");
    std::fs::write(&path, updated).unwrap();
    let updated_cfg = load_config_from_path(&cli, &EnvSnapshot::default(), &path).unwrap();
    model_command(&handle, None, &path, &mut catalog, &mut memory, &mut status).await;
    let during = handle.snapshot_for_subagent().await.unwrap();
    assert_eq!(during.route.route_name, "a");
    release.notify_one();
    let report = timeout(Duration::from_secs(5), rx).await.unwrap().unwrap();
    assert_eq!(report.message, "rewound");
    let rebound = handle.snapshot_for_subagent().await.unwrap();
    assert_eq!(rebound.route.endpoint.base_url, "https://old-b.example/v1");
    assert_eq!(
        rebound.reload_spec.provider, old_b.reload_spec.provider,
        "rewind must bind the source from the route generation it actually applied"
    );
    assert_eq!(
        rebound.mcp_servers["unused"].command.as_deref(),
        Some("/original-mcp-command")
    );
    assert_eq!(
        rebound.reload_spec.mcp,
        cfg.subagent_origins().mcp,
        "/model changes provider routes while the existing MCP runtime stays in effect"
    );
    assert_ne!(rebound.reload_spec.mcp, updated_cfg.subagent_origins().mcp);
    let mut fresh = timeout(Duration::from_secs(5), factory(None))
        .await
        .unwrap()
        .unwrap();
    let fresh_handle = fresh.guard.take().unwrap();
    let inherited = fresh_handle.snapshot_for_subagent().await.unwrap();
    timeout(Duration::from_secs(5), fresh_handle.delete())
        .await
        .unwrap()
        .unwrap();
    fresh_handle.send(SessionCommand::Shutdown);
    assert_eq!(
        inherited.route.endpoint.base_url,
        rebound.route.endpoint.base_url
    );
    assert_eq!(inherited.reload_spec.provider, rebound.reload_spec.provider);
    assert_eq!(
        inherited.mcp_servers["unused"].command.as_deref(),
        Some("/original-mcp-command")
    );
    assert_eq!(inherited.reload_spec.mcp, rebound.reload_spec.mcp);
    model_command(
        &handle,
        Some("b/b-model"),
        &path,
        &mut catalog,
        &mut memory,
        &mut status,
    )
    .await;
    let selected = handle.snapshot_for_subagent().await.unwrap();
    assert_eq!(selected.route.endpoint.base_url, "https://new-b.example/v1");
    assert_eq!(
        selected.reload_spec.provider,
        updated_cfg.subagent_origins().providers["b"].config_ref
    );
    assert_eq!(selected.reload_spec.mcp, rebound.reload_spec.mcp);
    timeout(Duration::from_secs(5), handle.shutdown())
        .await
        .unwrap()
        .unwrap();
}
