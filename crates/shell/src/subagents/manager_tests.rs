use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent::{PromptProfile, RoleCatalog};
use async_trait::async_trait;
use chat::ChatStateHandle;
use protocol::{
    AgentMessageKind, ApiBackend, AuthScheme, BackgroundTaskNoticeDraft, BackgroundTaskNoticeEntry,
    BackgroundTaskNoticeStatus, ConversationItem, ConversationResponse, ProviderScope,
    ThinkingLevel,
};
use sampler::{scripted_handle, EndpointUpdate, SamplingEvent, ScriptedProbe, ScriptedResponse};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tools::{
    AgentControl, AgentMessageMode, AgentSpawnResult, AgentStatus, AtomicPermission, FileOpLock,
    ForkTurns, SubagentError, WaitBounds,
};

use super::{
    AgentInboxDrainerSlot, AgentTreeManager, AgentTreeManagerConfig, SpawnTestGate, WaitTestHooks,
};
use crate::session::{AgentInboxDrainer, RouteSnapshot, SessionRef};
use crate::subagents::config::{
    ChildConfigResolver, ChildSessionConfig, PersistedChildConfig, ReloadConfigError,
};
use crate::subagents::factory::ChildSessionFactory;
use crate::subagents::inbox::DeliveryTiming;
use crate::subagents::store::SubagentStore;
use crate::subagents::taint::{TurnEffectKind, TurnEffectState};
use crate::subagents::tree::{
    CachedOpResult, IdempotencyKey, OpAdmission, OpFingerprint, OpWaiter, PathEntry, TreeNode,
    TreeState,
};
use crate::subagents::SubagentBoot;
use crate::SpawnPause;
use crate::{AgentHost, SessionCommand, SessionHandle, SessionWiring};

fn test_route(model_id: &str) -> RouteSnapshot {
    RouteSnapshot {
        route_name: "test".to_string(),
        model_id: model_id.to_string(),
        endpoint: EndpointUpdate {
            base_url: "https://test.example/v1".to_string(),
            api_key: None,
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: model_id.to_string(),
            context_window: 128_000,
            max_completion_tokens: 1024,
            context_window_overridden: false,
            max_completion_tokens_overridden: false,
            parallel_tool_calls: None,
            parallel_tool_calls_overridden: false,
            model_discovery: false,
            models_url: None,
            models_inherit_request_config: false,
            prompt_cache: Default::default(),
            prompt_cache_overrides: Default::default(),
            include_stream_options: false,
            accepts_images: false,
        },
        parallel_tool_calls: None,
        reasoning: false,
        startup_thinking: None,
        thinking_map: BTreeMap::new(),
    }
}

struct ScriptedTestResolver {
    resolve_gate: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    resolve_calls: AtomicUsize,
}

impl ScriptedTestResolver {
    fn ok() -> Arc<Self> {
        Arc::new(Self {
            resolve_gate: Mutex::new(None),
            resolve_calls: AtomicUsize::new(0),
        })
    }

    fn set_resolve_gate(&self, gate: Option<(Arc<Notify>, Arc<Notify>)>) {
        *self.resolve_gate.lock().unwrap() = gate;
    }

    fn resolve_calls(&self) -> usize {
        self.resolve_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ChildConfigResolver for ScriptedTestResolver {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError> {
        self.resolve_calls.fetch_add(1, Ordering::SeqCst);
        let gate = self.resolve_gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            let rel = release.notified();
            tokio::pin!(rel);
            rel.as_mut().enable();
            entered.notify_one();
            rel.await;
        }
        let routes = if saved.route.model_id.starts_with("cache-") {
            cache_test_routes(&saved.route.model_id)
        } else {
            let mut route = test_route(&saved.route.model_id);
            route.endpoint.accepts_images = saved.route.accepts_images;
            vec![route]
        };
        let route = routes[0].clone();
        Ok(ChildSessionConfig {
            cwd: saved.cwd.clone(),
            prompt_profile: saved.definition.to_prompt_profile().unwrap(),
            route: route.clone(),
            routes,
            thinking_level: saved.route.thinking_level,
            policy: saved.policy.to_policy().unwrap(),
            mcp_servers: BTreeMap::new(),
            skills: saved.skills.clone(),
            discovery_roots: saved.discovery_roots.clone(),
            auto_compact_threshold_percent: saved.auto_compact_threshold_percent,
            max_turns: saved.max_turns,
            role: saved.to_role(),
            effective_tool_scope: saved.effective_tool_scope.clone(),
            can_background_bash: saved.can_background_bash,
            initial_items: None,
            fork_surface: None,
            reload_spec: saved.clone(),
        })
    }
}

struct TreeHarness {
    root_handle: SessionHandle,
    root_id: String,
    root_probe: ScriptedProbe,
    factory: ChildSessionFactory,
    resolver: Arc<ScriptedTestResolver>,
    manager: AgentTreeManager,
    child_probes: Arc<Mutex<HashMap<String, Vec<ScriptedProbe>>>>,
    child_handles: Arc<Mutex<HashMap<String, SessionRef>>>,
    created_count: Arc<AtomicUsize>,
    _dir: tempfile::TempDir,
}

fn completed_text_response(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::with_items(vec![ConversationItem::assistant(text, vec![])]),
    }])
}

fn catalog_with_custom_worker() -> RoleCatalog {
    let mut catalog = RoleCatalog::builtin();
    catalog
        .register(agent::AgentRole {
            name: "worker".to_string(),
            description: "Custom delegating test worker.".to_string(),
            can_delegate: true,
            can_background_bash: true,
            ..Default::default()
        })
        .unwrap();
    catalog
}

impl TreeHarness {
    async fn new(
        max_resident: usize,
        wait_bounds: WaitBounds,
        root_scripts: Vec<ScriptedResponse>,
        child_scripts: Vec<(&str, Vec<ScriptedResponse>)>,
    ) -> Self {
        let batches = child_scripts
            .into_iter()
            .map(|(role, items)| (role, items.into_iter().map(|r| vec![r]).collect()))
            .collect();
        Self::new_with_actor_batches(max_resident, wait_bounds, root_scripts, batches).await
    }

    async fn new_with_actor_batches(
        max_resident: usize,
        wait_bounds: WaitBounds,
        root_scripts: Vec<ScriptedResponse>,
        child_batches: Vec<(&str, Vec<Vec<ScriptedResponse>>)>,
    ) -> Self {
        Self::with_routes(
            max_resident,
            wait_bounds,
            root_scripts,
            child_batches,
            vec![test_route("test-model")],
            None,
            false,
        )
        .await
    }

    async fn with_routes(
        max_resident: usize,
        wait_bounds: WaitBounds,
        root_scripts: Vec<ScriptedResponse>,
        child_batches: Vec<(&str, Vec<Vec<ScriptedResponse>>)>,
        routes: Vec<RouteSnapshot>,
        small_model: Option<&str>,
        native_children: bool,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root-1.jsonl");
        let root_chat = ChatStateHandle::spawn(root_path.clone(), "sys".into())
            .await
            .unwrap();
        let (root_sampler, root_probe) = scripted_handle(root_scripts);
        let root_drainer_slot = AgentInboxDrainerSlot::new();
        let small_model = small_model.map_or(crate::SmallModelRoute::Unconfigured, |id| {
            crate::SmallModelRoute::Available(
                routes
                    .iter()
                    .find(|route| route.model_id == id)
                    .unwrap()
                    .clone(),
            )
        });
        let route = routes[0].clone();
        let scope = ProviderScope::new(ApiBackend::ChatCompletions, "test", route.model_id.clone());
        if route.model_id.starts_with("cache-") {
            root_sampler
                .update_endpoint_scoped(route.endpoint.clone(), scope.clone())
                .unwrap();
        }
        let wiring = SessionWiring::new(scope)
            .with_small_model(small_model.clone())
            .with_active_route(route.clone())
            .with_route_catalog(routes, ThinkingLevel::Medium)
            .with_file_op_lock(FileOpLock::new())
            .with_subagents(false)
            .with_inbox_drainer(Arc::clone(&root_drainer_slot) as Arc<dyn AgentInboxDrainer>);
        let root_handle = AgentHost::new_session_with_handles(
            dir.path().to_path_buf(),
            root_sampler,
            root_chat,
            Arc::new(AtomicPermission::allow_all()),
            wiring,
        );
        let root_id = root_handle.session_id();
        let store = SubagentStore::open(&root_path).unwrap();
        let resolver = ScriptedTestResolver::ok();
        let boot = SubagentBoot::load(root_path, resolver.as_ref())
            .await
            .unwrap();

        let script_queues: Arc<Mutex<HashMap<String, VecDeque<Vec<ScriptedResponse>>>>> =
            Arc::new(Mutex::new(
                child_batches
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), VecDeque::from(v)))
                    .collect(),
            ));
        let child_probes: Arc<Mutex<HashMap<String, Vec<ScriptedProbe>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let child_handles: Arc<Mutex<HashMap<String, SessionRef>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let created_count = Arc::new(AtomicUsize::new(0));

        let queues_for_factory = Arc::clone(&script_queues);
        let probes_for_factory = Arc::clone(&child_probes);
        let handles_for_observer = Arc::clone(&child_handles);
        let count_for_observer = Arc::clone(&created_count);

        let factory =
            ChildSessionFactory::new(root_handle.permission(), store.directory().to_path_buf())
                .with_small_model(small_model);
        let factory = if native_children {
            factory
        } else {
            factory.with_sampler_factory(move |cfg| {
                let key = cfg.role.name.clone();
                let mut map = queues_for_factory.lock().unwrap();
                let next_batch = map
                    .get_mut(&key)
                    .and_then(VecDeque::pop_front)
                    .or_else(|| map.get_mut("default").and_then(VecDeque::pop_front))
                    .unwrap_or_else(|| {
                        let n = if cfg.route.model_id.starts_with("cache-") {
                            12
                        } else {
                            1
                        };
                        (0..n)
                            .map(|_| completed_text_response("child-ok"))
                            .collect()
                    });
                let (sampler, probe) = scripted_handle(next_batch);
                if cfg.route.model_id.starts_with("cache-") {
                    sampler.update_endpoint(cfg.route.endpoint.clone()).unwrap();
                }
                probes_for_factory
                    .lock()
                    .unwrap()
                    .entry(key)
                    .or_default()
                    .push(probe);
                sampler
            })
        };
        let factory = factory.on_created(move |handle| {
            count_for_observer.fetch_add(1, Ordering::SeqCst);
            handles_for_observer
                .lock()
                .unwrap()
                .insert(handle.session_id(), handle.session_ref());
        });

        let manager = AgentTreeManager::new(
            &root_handle,
            factory.clone(),
            boot,
            Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>,
            AgentTreeManagerConfig {
                role_catalog: std::sync::Arc::new(std::sync::RwLock::new(RoleCatalog::builtin())),
                default_thinking_level: ThinkingLevel::Medium,
                max_resident_subagents: max_resident,
                wait_bounds,
                origins: Default::default(),
            },
        );
        root_drainer_slot.bind(manager.drainer_for_session(&root_id));

        Self {
            _dir: dir,
            root_handle,
            root_id,
            root_probe,
            factory,
            resolver,
            manager,
            child_probes,
            child_handles,
            created_count,
        }
    }

    async fn close(&self) {
        self.manager.shutdown_descendants().await.unwrap();
        self.root_handle.assert_clean_retirement().await;
    }

    async fn reboot_manager(&self) -> AgentTreeManager {
        let boot = SubagentBoot::load(self.root_handle.session_path(), self.resolver.as_ref())
            .await
            .unwrap();
        AgentTreeManager::new(
            &self.root_handle,
            self.factory.clone(),
            boot,
            self.resolver.clone(),
            AgentTreeManagerConfig {
                wait_bounds: WaitBounds {
                    min_ms: 1,
                    default_ms: 50,
                    max_ms: 500,
                },
                ..Default::default()
            },
        )
    }

    fn pending_op(&self, call_id: &str) -> Option<OpWaiter> {
        self.manager
            .shared
            .tree
            .lock()
            .unwrap()
            .in_flight_op_for_test(&IdempotencyKey::new(&self.root_id, call_id))
    }

    fn begin_root_checkpoint(&self, idx: u64) {
        self.root_handle
            .rewind_state()
            .expect("root rewind state")
            .begin_prompt(idx);
    }
}

// Inbox cleanup precedes async taint rollback. A fresh retry is only safe
// once the original operation has published its result and released the key.
async fn wait_for_op(mut waiter: OpWaiter) -> Result<CachedOpResult, SubagentError> {
    tokio::time::timeout(Duration::from_secs(3), waiter.wait())
        .await
        .expect("detached send cleanup did not settle the operation")
}

// Probe the actual foreground-only launch path, which takes no background
// capacity reservation. The harmless command must not start during a stop.
async fn foreground_probe(bridge: &tools::ToolBridge) -> tools::ToolRunResult {
    use tools::Tool;
    let dir = tempfile::tempdir().unwrap();
    let mut bash = tools::BashTool::new(
        bridge.bash.clone(),
        Arc::new(Mutex::new(tools::ShellState::new(dir.path().into()))),
        bridge.tasks.clone(),
    );
    bash.can_background_bash = false;
    let ctx = tools::ToolContext::new(dir.path().into(), CancellationToken::new());
    bash.run(
        &ctx,
        serde_json::from_value(serde_json::json!({"command":"printf admitted"})).unwrap(),
    )
    .await
}

async fn wait_for_status(
    manager: &AgentTreeManager,
    caller: &str,
    target: &str,
    expected: AgentStatus,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(sid) = manager.resolve_target(caller, target) {
            if let Some(snap) = manager.snapshot(&sid) {
                if snap.status == expected {
                    return;
                }
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {target} to reach {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_parked<T: std::fmt::Debug>(
    parked: &Notify,
    wait_task: &mut tokio::task::JoinHandle<T>,
    label: &str,
) {
    tokio::select! {
        biased;
        _ = parked.notified() => {}
        res = &mut *wait_task => {
            panic!("wait_agent exited before parking ({label}): {res:?}");
        }
        _ = tokio::time::sleep(Duration::from_secs(10)) => {
            panic!("timed out waiting for wait_agent to park ({label})");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_same_parent_duplicate_task_name_allows_at_most_one_and_hides_uncommitted_placeholder(
) {
    let h = TreeHarness::new(4, WaitBounds::default(), vec![], vec![]).await;
    h.begin_root_checkpoint(1);

    let gate = SpawnTestGate::new(SpawnPause::BeforeFactoryReturn);
    h.factory.set_return_gate(Some(gate.clone()));

    let cancel = CancellationToken::new();
    let manager1 = h.manager.clone();
    let root1 = h.root_id.clone();
    let cancel1 = cancel.clone();
    let spawn1 = tokio::spawn(async move {
        manager1
            .spawn_agent(
                &root1,
                "build",
                "first build task".to_string(),
                None,
                Some(ForkTurns::All),
                None,
                None,
                Some("turn-root-1"),
                "call-1",
                &cancel1,
            )
            .await
    });

    gate.entered.notified().await;

    // Second spawn with distinct call ID contends on reserved placeholder -> NameConflict.
    let spawn2_res = h
        .manager
        .spawn_agent(
            &h.root_id,
            "build",
            "second build task".to_string(),
            None,
            Some(ForkTurns::All),
            None,
            None,
            Some("turn-root-1"),
            "call-2",
            &cancel,
        )
        .await;
    assert!(
        matches!(spawn2_res, Err(SubagentError::NameConflict(_))),
        "expected NameConflict for duplicate task_name, got {spawn2_res:?}"
    );

    // Premature send to uncommitted placeholder -> NotFound.
    let premature_send = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Note,
            "premature note".to_string(),
            Some("turn-root-1"),
            "call-3",
            &cancel,
        )
        .await;
    assert_eq!(premature_send, Err(SubagentError::NotFound));

    // Release gate -> first spawn succeeds with resident count == 1.
    gate.release.notify_waiters();
    let res1 = spawn1.await.unwrap().expect("first spawn should succeed");
    assert_eq!(
        res1,
        AgentSpawnResult {
            task_name: "/root/build".to_string(),
        }
    );
    assert_eq!(h.manager.resident_subagent_count(), 1);
    assert_eq!(h.manager.reserved_slots(), 0);
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;

    // Repeat with first spawn Future dropped at BeforeFactoryReturn gate.
    let gate2 = SpawnTestGate::new(SpawnPause::BeforeFactoryReturn);
    h.factory.set_return_gate(Some(gate2.clone()));

    let manager_drop = h.manager.clone();
    let root_drop = h.root_id.clone();
    let cancel_drop = cancel.clone();
    let spawn_drop = tokio::spawn(async move {
        manager_drop
            .spawn_agent(
                &root_drop,
                "build_drop",
                "dropped spawn task".to_string(),
                None,
                Some(ForkTurns::All),
                None,
                None,
                Some("turn-root-1"),
                "call-4",
                &cancel_drop,
            )
            .await
    });

    gate2.entered.notified().await;
    let provisional_sid = h
        .child_handles
        .lock()
        .unwrap()
        .keys()
        .find(|sid| *sid != &h.manager.resolve_target(&h.root_id, "/root/build").unwrap())
        .cloned()
        .expect("provisional child handle created before gate");
    let provisional_exit = h.child_handles.lock().unwrap()[&provisional_sid].actor_exit_probe();
    let store_dir = h.manager.store_directory().to_path_buf();
    let provisional_jsonl = store_dir.join(format!("{provisional_sid}.jsonl"));
    let provisional_meta = store_dir.join(format!("{provisional_sid}.meta.json"));
    assert!(provisional_jsonl.exists());

    // Drop the Future by aborting the spawned wrapper task while paused at the gate!
    spawn_drop.abort();
    let _ = spawn_drop.await;
    gate2.release.notify_waiters();

    // PendingSpawnGuard detaches cleanup: stops provisional child, removes disk files, releases slot & placeholder.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let cleaned = provisional_exit.exited()
            && !provisional_jsonl.exists()
            && !provisional_meta.exists()
            && h.manager.reserved_slots() == 0
            && h.manager.resident_subagent_count() == 1
            && h.manager.resolve_target(&h.root_id, "/root/build").is_ok()
            && h.manager
                .resolve_target(&h.root_id, "/root/build_drop")
                .is_err();
        if cleaned {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "PendingSpawnGuard cleanup did not complete in time"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Placeholder was released, so a fresh spawn with "build_drop" now succeeds.
    h.factory.set_return_gate(None);
    let reused = h
        .manager
        .spawn_agent(
            &h.root_id,
            "build_drop",
            "fresh build_drop".to_string(),
            None,
            Some(ForkTurns::All),
            None,
            None,
            Some("turn-root-1"),
            "call-5",
            &cancel,
        )
        .await
        .expect("reusing cleaned task_name should succeed");
    assert_eq!(reused.task_name, "/root/build_drop");
    assert_eq!(h.manager.resident_subagent_count(), 2);

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_joins_inflight_and_recovers_accepted_receipt() {
    let h = TreeHarness::new(2, WaitBounds::default(), vec![], vec![]).await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    // 1. Spawn idempotency: overlap two attempts with same caller + call_id at gate, drop first reply, retry after eviction.
    let gate_spawn = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    h.manager.set_test_gate(Some(gate_spawn.clone()));

    let m1 = h.manager.clone();
    let r1 = h.root_id.clone();
    let c1 = cancel.clone();
    let (reply1_tx, reply1_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let res = m1
            .spawn_agent(
                &r1,
                "build",
                "initial build".to_string(),
                None,
                Some(ForkTurns::All),
                None,
                None,
                Some("t1"),
                "spawn-call-1",
                &c1,
            )
            .await;
        let _ = reply1_tx.send(res);
    });

    gate_spawn.entered.notified().await;

    // Overlapping retry with SAME caller + call_id joins in-flight OpWaiter!
    let m2 = h.manager.clone();
    let r2 = h.root_id.clone();
    let c2 = cancel.clone();
    let attempt2 = tokio::spawn(async move {
        m2.spawn_agent(
            &r2,
            "build",
            "initial build".to_string(),
            None,
            Some(ForkTurns::All),
            None,
            None,
            Some("t1"),
            "spawn-call-1",
            &c2,
        )
        .await
    });

    // Distinct call_id still contends for name -> NameConflict.
    let distinct = h
        .manager
        .spawn_agent(
            &h.root_id,
            "build",
            "initial build".to_string(),
            None,
            Some(ForkTurns::All),
            None,
            None,
            Some("t1"),
            "spawn-call-distinct",
            &cancel,
        )
        .await;
    assert!(matches!(distinct, Err(SubagentError::NameConflict(_))));

    // Drop the first reply channel before releasing the admission barrier.
    drop(reply1_rx);
    gate_spawn.release.notify_waiters();
    h.manager.set_test_gate(None);

    let res2 = attempt2
        .await
        .unwrap()
        .expect("waiter gets accepted receipt");
    assert_eq!(res2.task_name, "/root/build");
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();

    // 2. Send idempotency: overlap two sends with same caller + call_id, drop first reply, retry after traffic + eviction.
    let gate_send = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    h.manager.set_test_gate(Some(gate_send.clone()));

    let m_s1 = h.manager.clone();
    let r_s1 = h.root_id.clone();
    let c_s1 = cancel.clone();
    let (send_reply1_tx, send_reply1_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let res = m_s1
            .send_agent_message(
                &r_s1,
                "/root/build",
                AgentMessageMode::Note,
                "one-shot note".to_string(),
                Some("t1"),
                "send-call-1",
                &c_s1,
            )
            .await;
        let _ = send_reply1_tx.send(res);
    });

    gate_send.entered.notified().await;

    let m_s2 = h.manager.clone();
    let r_s2 = h.root_id.clone();
    let c_s2 = cancel.clone();
    let send_attempt2 = tokio::spawn(async move {
        m_s2.send_agent_message(
            &r_s2,
            "/root/build",
            AgentMessageMode::Note,
            "one-shot note".to_string(),
            Some("t1"),
            "send-call-1",
            &c_s2,
        )
        .await
    });

    drop(send_reply1_rx);
    gate_send.release.notify_waiters();
    h.manager.set_test_gate(None);

    let send_res2 = send_attempt2
        .await
        .unwrap()
        .expect("send waiter gets original receipt");
    assert!(send_res2.accepted);

    // Heavy unrelated traffic & eviction of /root/build (cap = 2 -> spawning alpha, beta, gamma evicts build).
    for idx in 0..4 {
        let name = format!("other_{idx}");
        h.manager
            .spawn_agent(
                &h.root_id,
                &name,
                format!("work {idx}"),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                &format!("other-spawn-{idx}"),
                &cancel,
            )
            .await
            .unwrap();
        wait_for_status(
            &h.manager,
            &h.root_id,
            &format!("/root/{name}"),
            AgentStatus::Completed,
        )
        .await;
    }
    assert!(
        !h.manager.snapshot(&build_sid).unwrap().resident,
        "/root/build should have been evicted under cap=2"
    );

    // Retry both spawn and send with original caller + call_id after eviction.
    let retry_spawn = h
        .manager
        .spawn_agent(
            &h.root_id,
            "build",
            "initial build".to_string(),
            None,
            Some(ForkTurns::All),
            None,
            None,
            Some("t1"),
            "spawn-call-1",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(retry_spawn, res2);

    let retry_send = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Note,
            "one-shot note".to_string(),
            Some("t1"),
            "send-call-1",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(retry_send, send_res2);

    // Exactly ONE node for /root/build, ONE note in its JSONL/inbox, and ONE Subagent checkpoint taint on /root.
    let taints = h.root_handle.open_checkpoint_taints().unwrap();
    let subagent_taints = taints
        .iter()
        .filter(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. }))
        .count();
    assert_eq!(
        subagent_taints, 1,
        "expected exactly 1 taint, got {taints:?}"
    );

    let build_jsonl = h
        .manager
        .store_directory()
        .join(format!("{build_sid}.jsonl"));
    let items = super::read_transcript_file(h.manager.store_directory(), &build_jsonl).unwrap();
    let note_matches = items
        .iter()
        .filter(|item| {
            matches!(
                item,
                ConversationItem::AgentMessage(msg)
                    if msg.message_id == send_res2.message_id && msg.body == "one-shot note"
            )
        })
        .count();
    assert_eq!(
        note_matches, 1,
        "expected exactly 1 note item in build transcript"
    );

    // Also test child caller TurnEffectRecorder deduplication on child wake retries.
    let gate_child_send = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    h.manager.set_test_gate(Some(gate_child_send.clone()));
    let other3_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/other_3")
        .unwrap();
    let m_c1 = h.manager.clone();
    let o1 = other3_sid.clone();
    let cc1 = cancel.clone();
    let c_t1 = tokio::spawn(async move {
        m_c1.send_agent_message(
            &o1,
            "/root/other_2",
            AgentMessageMode::Note,
            "sibling note".to_string(),
            Some("wake-turn-1"),
            "child-call-1",
            &cc1,
        )
        .await
    });
    gate_child_send.entered.notified().await;
    let c_t2 = h.manager.send_agent_message(
        &other3_sid,
        "/root/other_2",
        AgentMessageMode::Note,
        "sibling note".to_string(),
        Some("wake-turn-1"),
        "child-call-1",
        &cancel,
    );
    gate_child_send.release.notify_waiters();
    h.manager.set_test_gate(None);
    let (r_c1, r_c2) = tokio::join!(c_t1, c_t2);
    assert_eq!(r_c1.unwrap().unwrap(), r_c2.unwrap());
    let rec = h.manager.store().read_record(&other3_sid).unwrap();
    let accepted_effects: Vec<_> = rec
        .turn_effects
        .iter()
        .filter(|e| e.tool_call_id == "child-call-1")
        .collect();
    assert_eq!(accepted_effects.len(), 1);
    assert_eq!(accepted_effects[0].kind, TurnEffectKind::SendAgentMessage);
    assert_eq!(accepted_effects[0].state, TurnEffectState::Accepted);

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_reload_double_check_dead_actor_cleanup_and_note_resumable_validation() {
    let h = TreeHarness::new(1, WaitBounds::default(), vec![], vec![]).await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    // Spawn /root/build and wait for completion, then evict by spawning /root/other (cap=1).
    h.manager
        .spawn_agent(
            &h.root_id,
            "build",
            "initial build".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "c1",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();

    h.manager
        .spawn_agent(
            &h.root_id,
            "other",
            "evict build".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "c2",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/other",
        AgentStatus::Completed,
    )
    .await;
    assert!(!h.manager.snapshot(&build_sid).unwrap().resident);

    // 1. Two concurrent steer sends to evicted /root/build contend on per-node reload_lock.
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.resolver
        .set_resolve_gate(Some((Arc::clone(&entered), Arc::clone(&release))));
    let created_before = h.created_count.load(Ordering::SeqCst);

    let resolves_before = h.resolver.resolve_calls();
    let m1 = h.manager.clone();
    let r1 = h.root_id.clone();
    let c1 = cancel.clone();
    let steer1 = tokio::spawn(async move {
        m1.send_agent_message(
            &r1,
            "/root/build",
            AgentMessageMode::Steer,
            "steer 1".to_string(),
            Some("t1"),
            "steer-c1",
            &c1,
        )
        .await
    });

    entered.notified().await;

    let m2 = h.manager.clone();
    let r2 = h.root_id.clone();
    let c2 = cancel.clone();
    let steer2 = tokio::spawn(async move {
        m2.send_agent_message(
            &r2,
            "/root/build",
            AgentMessageMode::Steer,
            "steer 2".to_string(),
            Some("t1"),
            "steer-c2",
            &c2,
        )
        .await
    });

    // Give steer2 time to contend on reload_lock while steer1 holds it.
    tokio::time::sleep(Duration::from_millis(30)).await;
    release.notify_waiters();

    let (res1, res2) = tokio::join!(steer1, steer2);
    res1.unwrap().expect("steer 1 should succeed");
    res2.unwrap().expect("steer 2 should succeed");

    assert_eq!(
        h.created_count.load(Ordering::SeqCst) - created_before,
        1,
        "second concurrent steer must double-check and NOT reload twice"
    );
    assert_eq!(
        h.resolver.resolve_calls() - resolves_before,
        1,
        "second concurrent steer must double-check and NOT resolve twice"
    );
    assert_eq!(h.manager.reserved_slots(), 0);
    assert_eq!(h.manager.resident_subagent_count(), 1);
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;

    // 2. Force-closing a child actor channel causes next command observing "session actor closed"
    //    to release its slot, mark Errored, and persist AgentRecord.
    let build_handle = h.child_handles.lock().unwrap()[&build_sid].clone();
    let exit_probe = build_handle.actor_exit_probe();
    build_handle.send(SessionCommand::Shutdown);
    while !exit_probe.exited() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let err = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Steer,
            "after crash".to_string(),
            Some("t1"),
            "steer-dead",
            &cancel,
        )
        .await
        .expect_err("dead child channel must fail send");
    assert!(matches!(err, SubagentError::Runtime(_)), "got {err:?}");
    assert_eq!(h.manager.resident_subagent_count(), 0);
    let snap_after_crash = h.manager.snapshot(&build_sid).unwrap();
    assert_eq!(snap_after_crash.status, AgentStatus::Errored);
    assert!(!snap_after_crash.resident);
    let disk_after_crash = h.manager.store().read_record(&build_sid).unwrap();
    assert_eq!(disk_after_crash.status, AgentStatus::Errored);
    assert!(!disk_after_crash.snapshot.resident);

    // 3. Sending mode="note" to an unloaded Shutdown OR resumable == false node fails immediately
    //    with NotResumable(_) without enqueuing into its inbox.
    h.manager.mark_node_unresumable_for_test(
        &build_sid,
        AgentStatus::Errored,
        Some(ReloadConfigError::SourceMissing),
    );
    let unavailable = h
        .manager
        .list_agents(&h.root_id, Some("build"))
        .await
        .unwrap();
    assert!(unavailable.resumable_path.is_none());
    let note_unresumable = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Note,
            "note dead".to_string(),
            Some("t1"),
            "note-dead-1",
            &cancel,
        )
        .await;
    assert!(
        matches!(note_unresumable, Err(SubagentError::NotResumable(_))),
        "expected NotResumable for resumable=false node, got {note_unresumable:?}"
    );
    assert_eq!(h.manager.pending_inbox_len(&build_sid), 0);

    let other_sid = h.manager.resolve_target(&h.root_id, "/root/other").unwrap();
    h.manager
        .mark_node_unresumable_for_test(&other_sid, AgentStatus::Shutdown, None);
    let note_shutdown = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/other",
            AgentMessageMode::Note,
            "note shutdown".to_string(),
            Some("t1"),
            "note-dead-2",
            &cancel,
        )
        .await;
    assert!(
        matches!(note_shutdown, Err(SubagentError::NotResumable(_))),
        "expected NotResumable for Shutdown node, got {note_shutdown:?}"
    );
    assert_eq!(h.manager.pending_inbox_len(&other_sid), 0);

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evicting_idle_parent_allows_running_grandchild_to_deliver_result_and_idle_parent_persists_turn_result(
) {
    // Part A: Evicting idle parent (/root/build) allows running grandchild (/root/build/recovery)
    // to deliver TurnResult into /root/build's inbox, seen before new Queue message on reload.
    let gc_started = Arc::new(Notify::new());
    let gc_release = Arc::new(Notify::new());
    let h_a = TreeHarness::new(
        4,
        WaitBounds {
            min_ms: 20,
            ..WaitBounds::default()
        },
        vec![],
        vec![(
            "default",
            vec![
                completed_text_response("build-initial-done"),
                ScriptedResponse::Gated {
                    started: Arc::clone(&gc_started),
                    release: Arc::clone(&gc_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("recovery-grandchild-result", vec![]),
                        ]),
                    }],
                },
                completed_text_response("a-done"),
                completed_text_response("b-done"),
                completed_text_response("c-done"),
                completed_text_response("build-reloaded-done"),
            ],
        )],
    )
    .await;
    h_a.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    // 1. Spawn /root/build -> idle Completed.
    h_a.manager
        .spawn_agent(
            &h_a.root_id,
            "build",
            "build work".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "spawn-build",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h_a.manager,
        &h_a.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let build_sid = h_a
        .manager
        .resolve_target(&h_a.root_id, "/root/build")
        .unwrap();

    // 2. From /root/build, spawn /root/build/recovery (blocked on barrier).
    h_a.manager
        .spawn_agent(
            &build_sid,
            "recovery",
            "investigate recovery".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("wake-gc"),
            "spawn-gc",
            &cancel,
        )
        .await
        .unwrap();
    gc_started.notified().await;
    let gc_sid = h_a
        .manager
        .resolve_target(&h_a.root_id, "/root/build/recovery")
        .unwrap();

    // 3. Spawn /root/a and /root/b -> fills cap 4.
    for name in ["a", "b"] {
        h_a.manager
            .spawn_agent(
                &h_a.root_id,
                name,
                format!("task {name}"),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                &format!("spawn-{name}"),
                &cancel,
            )
            .await
            .unwrap();
        wait_for_status(
            &h_a.manager,
            &h_a.root_id,
            &format!("/root/{name}"),
            AgentStatus::Completed,
        )
        .await;
    }
    assert_eq!(h_a.manager.resident_subagent_count(), 4);

    // 4. Spawn /root/c -> evicts LRU idle /root/build!
    h_a.manager
        .spawn_agent(
            &h_a.root_id,
            "c",
            "task c".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "spawn-c",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h_a.manager,
        &h_a.root_id,
        "/root/c",
        AgentStatus::Completed,
    )
    .await;
    assert!(!h_a.manager.snapshot(&build_sid).unwrap().resident);
    assert_eq!(
        h_a.manager.snapshot(&gc_sid).unwrap().status,
        AgentStatus::Running
    );

    // 5. Release /root/build/recovery -> TurnResult delivered to evicted /root/build's inbox.
    gc_release.notify_waiters();
    wait_for_status(
        &h_a.manager,
        &h_a.root_id,
        "/root/build/recovery",
        AgentStatus::Completed,
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h_a.manager.pending_inbox_len(&build_sid) == 0 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!h_a.manager.snapshot(&build_sid).unwrap().resident);

    // The evicted parent can still observe its own activity, even with input pending on root.
    let build = h_a.manager.control_for_session(&build_sid).unwrap();
    let root_input = h_a.root_handle.session_ref().parent_input();
    root_input.set_pending(true);
    let result = build.wait_agent(200, &cancel).await.unwrap();
    assert!(!result.timed_out);
    assert!(result
        .message
        .contains("[/root/build/recovery turn_result]"));
    assert!(build.wait_agent(20, &cancel).await.unwrap().timed_out);
    root_input.set_pending(false);
    assert!(!h_a.manager.snapshot(&build_sid).unwrap().resident);
    assert_eq!(h_a.manager.pending_inbox_len(&build_sid), 1);

    let receipt = h_a
        .manager
        .send_agent_message(
            &h_a.root_id,
            "/root/build",
            AgentMessageMode::Note,
            "cold note".into(),
            Some("t1"),
            "cold-note",
            &cancel,
        )
        .await
        .unwrap();
    assert!(receipt.accepted);
    let reboot = h_a.reboot_manager().await;
    let pending = reboot.shared.tree.lock().unwrap().nodes_by_session[&build_sid]
        .inbox
        .pending_envelopes();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].draft.body, "recovery-grandchild-result");
    assert_eq!(pending[1].draft.message_id, receipt.message_id);
    assert_eq!(pending[1].draft.body, "cold note");
    assert!(!reboot.snapshot(&build_sid).unwrap().resident);

    // 6. Reload /root/build via send_agent_message(Queue) -> sees grandchild TurnResult BEFORE new queued message!
    h_a.manager
        .send_agent_message(
            &h_a.root_id,
            "/root/build",
            AgentMessageMode::Queue,
            "new queued followup".to_string(),
            Some("t1"),
            "queue-build",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h_a.manager,
        &h_a.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;

    let build_probes = h_a.child_probes.lock().unwrap()["default"].clone();
    // Reloaded probe is the last one spawned for "default" (index 5).
    let reloaded_probe = build_probes.last().unwrap();
    let reqs = reloaded_probe.captured_requests();
    assert!(!reqs.is_empty());
    let agent_msgs: Vec<_> = reqs[0]
        .items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(m) => Some(m),
            _ => None,
        })
        .collect();
    let gc_pos = agent_msgs
        .iter()
        .position(|m| {
            m.kind == AgentMessageKind::TurnResult && m.body == "recovery-grandchild-result"
        })
        .expect("grandchild TurnResult must be present in reloaded sampling request");
    let q_pos = agent_msgs
        .iter()
        .position(|m| m.kind == AgentMessageKind::Followup && m.body == "new queued followup")
        .expect("new queued followup must be present in reloaded sampling request");
    assert!(
        gc_pos < q_pos,
        "grandchild TurnResult ({gc_pos}) must appear before queued followup ({q_pos})"
    );

    h_a.manager.on_host_shutdown_flush().await.unwrap();
    h_a.root_handle.shutdown().await.unwrap();

    // Part B: Idle resident /root persists /root/build TurnResult directly to JSONL via DrainAgentInbox(wake_if_idle=false)
    // without starting a /root model turn (surviving clean exit + reopen), AND on_sampling_submitted advances cursor
    // despite higher-notice_seq BackgroundTaskNotice so subsequent wait_agent blocks cleanly for /root/review.
    let review_started = Arc::new(Notify::new());
    let review_release = Arc::new(Notify::new());
    let h_b = TreeHarness::new(
        4,
        WaitBounds {
            min_ms: 50,
            default_ms: 2_000,
            max_ms: 10_000,
        },
        vec![completed_text_response("root-saw-build")],
        vec![(
            "default",
            vec![
                completed_text_response("build-ok"),
                ScriptedResponse::Gated {
                    started: Arc::clone(&review_started),
                    release: Arc::clone(&review_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("review-ok", vec![]),
                        ]),
                    }],
                },
            ],
        )],
    )
    .await;

    // Seed higher-notice_seq BackgroundTaskNotice in /root's JSONL before /root/build finishes.
    h_b.root_handle
        .push_item(ConversationItem::BackgroundTaskNotice(
            protocol::BackgroundTaskNoticeItem {
                notice_seq: 1,
                delivery_id: "bg-1".to_string(),
                entries: vec![BackgroundTaskNoticeEntry {
                    task_id: "t-bg".to_string(),
                    status: BackgroundTaskNoticeStatus::Completed,
                    exit_code: Some(0),
                    signal: None,
                    duration_ms: Some(10),
                    label: "bg".to_string(),
                    output_note: None,
                    cleanup_unconfirmed: false,
                }],
                remaining_pending: 0,
                summary: "bg done".to_string(),
            },
        ))
        .await
        .unwrap();
    let _ = BackgroundTaskNoticeDraft {
        delivery_id: "bg-1".to_string(),
        entries: vec![],
        remaining_pending: 0,
        summary: String::new(),
    };

    h_b.begin_root_checkpoint(1);
    h_b.manager
        .spawn_agent(
            &h_b.root_id,
            "build",
            "run build".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "b-spawn-build",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h_b.manager,
        &h_b.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;

    // Wait until /root's JSONL receives /root/build's TurnResult without starting a /root model turn.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let items = h_b.root_handle.items().await.unwrap();
        let has_tr = items.iter().any(|item| {
            matches!(
                item,
                ConversationItem::AgentMessage(m)
                    if m.kind == AgentMessageKind::TurnResult && m.body == "build-ok"
            )
        });
        if has_tr {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        h_b.root_probe.captured_requests().len(),
        0,
        "idle /root must persist TurnResult without starting a /root model turn"
    );

    // Now submit a real prompt on /root -> sampler sees persisted TurnResult and calls on_sampling_submitted!
    let submitted = h_b
        .root_handle
        .submit_prompt("continue with build result".to_string())
        .unwrap();
    submitted.accepted.await.unwrap().unwrap();
    let outcome = submitted.completion.await.unwrap();
    assert!(matches!(
        outcome,
        crate::session::TurnOutcome::Completed { .. }
    ));

    let root_reqs = h_b.root_probe.captured_requests();
    assert_eq!(root_reqs.len(), 1);
    assert!(root_reqs[0].items.iter().any(|item| {
        matches!(
            item,
            ConversationItem::AgentMessage(m)
                if m.kind == AgentMessageKind::TurnResult && m.body == "build-ok"
        )
    }));

    // Subsequent wait_agent MUST NOT return stale /root/build activity; it parks until /root/review finishes!
    let parked = Arc::new(Notify::new());
    h_b.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked)),
        ..Default::default()
    });
    h_b.begin_root_checkpoint(2);
    h_b.manager
        .spawn_agent(
            &h_b.root_id,
            "review",
            "review code".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t2"),
            "b-spawn-review",
            &cancel,
        )
        .await
        .unwrap();
    review_started.notified().await;

    let wait_mgr = h_b.manager.clone();
    let wait_root = h_b.root_id.clone();
    let wait_cancel = cancel.clone();
    let mut wait_task = tokio::spawn(async move {
        wait_mgr
            .wait_agent(&wait_root, Some(5_000), &wait_cancel)
            .await
    });
    wait_for_parked(&parked, &mut wait_task, "block for review").await;
    assert!(
        !wait_task.is_finished(),
        "wait_agent must block for /root/review instead of returning stale /root/build"
    );

    review_release.notify_waiters();
    let wait_res = wait_task.await.unwrap().unwrap();
    assert!(!wait_res.timed_out);
    assert!(
        wait_res.message.contains("/root/review"),
        "expected /root/review in wait summary, got: {}",
        wait_res.message
    );
    assert!(
        !wait_res.message.contains("/root/build"),
        "stale /root/build leaked into wait summary: {}",
        wait_res.message
    );

    // Survives clean exit + reopen!
    let root_jsonl_path = h_b.root_handle.session_path();
    h_b.manager.on_host_shutdown_flush().await.unwrap();
    h_b.root_handle.shutdown().await.unwrap();
    h_b.root_handle.shutdown_history().await.unwrap();

    let reopened_chat = ChatStateHandle::load(root_jsonl_path.clone(), "sys".into())
        .await
        .unwrap();
    let reopened_items = reopened_chat.items().await.unwrap();
    assert!(reopened_items.iter().any(|item| {
        matches!(
            item,
            ConversationItem::AgentMessage(m)
                if m.kind == AgentMessageKind::TurnResult && m.body == "build-ok"
        )
    }));
    let reopened_boot = SubagentBoot::load(root_jsonl_path, h_b.resolver.as_ref())
        .await
        .unwrap();
    assert_eq!(reopened_boot.records.len(), 2);
    assert!(reopened_boot
        .records
        .iter()
        .all(|r| r.status == AgentStatus::Completed && r.resumable && !r.snapshot.resident));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_agent_subscribes_before_check_honors_parent_input_without_consuming_cursor_and_enforces_root_note_only(
) {
    let h = TreeHarness::new(
        4,
        WaitBounds {
            min_ms: 50,
            default_ms: 2_000,
            max_ms: 10_000,
        },
        vec![],
        vec![],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    // Spawn /root/build so a child caller also exists.
    h.manager
        .spawn_agent(
            &h.root_id,
            "build",
            "run build".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "w-spawn-build",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();
    // Drain /root's activity from build completion first.
    let _ = h
        .manager
        .wait_agent(&h.root_id, Some(50), &cancel)
        .await
        .unwrap();

    // 1. send_agent_message("/root", "steer" | "queue") -> InvalidArguments.
    for bad_mode in [AgentMessageMode::Steer, AgentMessageMode::Queue] {
        let res = h
            .manager
            .send_agent_message(
                &build_sid,
                "/root",
                bad_mode,
                "cannot wake root".to_string(),
                Some("wake-1"),
                &format!("bad-{bad_mode:?}"),
                &cancel,
            )
            .await;
        assert!(
            matches!(res, Err(SubagentError::InvalidArguments(_))),
            "expected InvalidArguments for {bad_mode:?} -> /root, got {res:?}"
        );
    }

    // 2. Subscribe-before-check: send_agent_message("/root", "note") inside after_subscribe_before_recheck
    //    must wake wait_agent without lost wakeup and without consuming message body.
    let sub_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager.set_wait_hooks(WaitTestHooks {
        after_subscribe_before_recheck: Some(sub_gate.clone()),
        ..Default::default()
    });
    let wait_mgr = h.manager.clone();
    let wait_root = h.root_id.clone();
    let wait_cancel = cancel.clone();
    let wait_task = tokio::spawn(async move {
        wait_mgr
            .wait_agent(&wait_root, Some(2_000), &wait_cancel)
            .await
    });
    sub_gate.entered.notified().await;

    let note_res = h
        .manager
        .send_agent_message(
            &build_sid,
            "/root",
            AgentMessageMode::Note,
            "SECRET_NOTE_BODY_DO_NOT_CONSUME".to_string(),
            Some("wake-1"),
            "note-root-1",
            &cancel,
        )
        .await
        .expect("note to /root should succeed");
    assert!(note_res.accepted);
    assert_eq!(
        h.manager.snapshot(&h.root_id).unwrap().status,
        AgentStatus::Completed,
        "/root must remain idle after Note"
    );
    sub_gate.release.notify_waiters();

    let wait_note = wait_task.await.unwrap().unwrap();
    assert!(!wait_note.timed_out);
    assert!(wait_note.message.contains("/root/build"));
    assert!(
        !wait_note
            .message
            .contains("SECRET_NOTE_BODY_DO_NOT_CONSUME"),
        "wait_agent must summarize activity without consuming/echoing message body"
    );
    // Body is still intact in /root's JSONL!
    let root_items = h.root_handle.items().await.unwrap();
    assert!(root_items.iter().any(|item| {
        matches!(
            item,
            ConversationItem::AgentMessage(m)
                if m.message_id == note_res.message_id
                    && m.body == "SECRET_NOTE_BODY_DO_NOT_CONSUME"
        )
    }));
    h.manager.set_wait_hooks(WaitTestHooks::default());

    // 3. Setting parent_input pending on /root wakes wait_agent with timed_out: false
    //    and "Wait interrupted by new input." WITHOUT advancing NodeActivityLog cursor,
    //    so subsequent wait_agent still observes queued mail activity!
    let gate3 = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager.set_wait_hooks(WaitTestHooks {
        after_subscribe_before_recheck: Some(gate3.clone()),
        ..Default::default()
    });
    let wait_mgr2 = h.manager.clone();
    let wait_root2 = h.root_id.clone();
    let wait_cancel2 = cancel.clone();
    let wait_task2 = tokio::spawn(async move {
        wait_mgr2
            .wait_agent(&wait_root2, Some(2_000), &wait_cancel2)
            .await
    });
    gate3.entered.notified().await;

    // Enqueue a note AND set parent_input pending before wait_agent rechecks.
    let note_res2 = h
        .manager
        .send_agent_message(
            &build_sid,
            "/root",
            AgentMessageMode::Note,
            "queued while user typed".to_string(),
            Some("wake-1"),
            "note-root-2",
            &cancel,
        )
        .await
        .unwrap();
    assert!(note_res2.accepted);
    h.root_handle.session_ref().parent_input().set_pending(true);
    gate3.release.notify_waiters();
    h.manager.set_wait_hooks(WaitTestHooks::default());

    let interrupted = wait_task2.await.unwrap().unwrap();
    assert!(!interrupted.timed_out);
    assert!(
        interrupted
            .message
            .contains("Wait interrupted by new input."),
        "unexpected interrupted message: {}",
        interrupted.message
    );

    // While parent_input is pending on /root, a CHILD calling wait_agent MUST NOT return early!
    let child_parked = Arc::new(Notify::new());
    h.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&child_parked)),
        ..Default::default()
    });
    let child_wait_mgr = h.manager.clone();
    let child_sid = build_sid.clone();
    let child_cancel = cancel.clone();
    let mut child_wait = tokio::spawn(async move {
        child_wait_mgr
            .wait_agent(&child_sid, Some(10), &child_cancel)
            .await
    });
    let child_res = tokio::select! {
        biased;
        _ = child_parked.notified() => child_wait.await.unwrap().unwrap(),
        res = &mut child_wait => res.unwrap().unwrap(),
    };
    assert!(
        child_res.timed_out,
        "child wait_agent must NOT be interrupted by /root's ParentInputWatch: {child_res:?}"
    );
    assert!(
        child_res.message.contains("50 ms"),
        "clamped minimum timeout should be reported: {}",
        child_res.message
    );

    // Once parent_input clears, a subsequent wait_agent on /root STILL observes note_res2!
    h.root_handle
        .session_ref()
        .parent_input()
        .set_pending(false);
    h.manager.set_wait_hooks(WaitTestHooks::default());
    let after_clear = h
        .manager
        .wait_agent(&h.root_id, Some(200), &cancel)
        .await
        .unwrap();
    assert!(!after_clear.timed_out);
    assert!(
        after_clear.message.contains("/root/build"),
        "subsequent wait_agent must still observe unconsumed activity cursor: {}",
        after_clear.message
    );

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

async fn parked_review_wait(
    before_claim: Option<SpawnTestGate>,
) -> (TreeHarness, String, Arc<Notify>) {
    let finish_check = Arc::new(Notify::new());
    let review = vec![
        calls_response(vec![make_tool_call(
            "spawn-check",
            "spawn_agent",
            serde_json::json!({"task_name": "check", "message": "check file", "fork_turns": "none"}),
        )]),
        calls_response(vec![make_tool_call(
            "wait",
            "wait_agent",
            serde_json::json!({}),
        )]),
        completed_text_response("review done"),
    ];
    let check = ScriptedResponse::AtRequestStart {
        started: Arc::new(Notify::new()),
        release: finish_check.clone(),
        response: Box::new(completed_text_response("check done")),
    };
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![review, vec![check]])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let parked = Arc::new(Notify::new());
    h.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(parked.clone()),
        before_claim,
        ..Default::default()
    });
    h.manager
        .spawn_agent(
            &h.root_id,
            "review",
            "review changes".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "spawn-review",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    // The review first spawns its own child. Only the second sample asks to
    // wait, and notify_one retains the park signal if it arrives early.
    let review = h.child_probes.lock().unwrap()["default"][0].clone();
    tokio::time::timeout(Duration::from_secs(10), review.wait_for_submits(2))
        .await
        .unwrap_or_else(|_| {
            panic!(
                "review did not reach its wait request after {} submissions",
                review.submits.load(Ordering::SeqCst)
            )
        });
    tokio::time::timeout(Duration::from_secs(5), parked.notified())
        .await
        .expect("review must park in wait_agent");
    let sid = h
        .manager
        .resolve_target(&h.root_id, "/root/review")
        .unwrap();
    (h, sid, finish_check)
}

async fn steer_waiting_review(h: &TreeHarness, sid: &str) -> protocol::RequestPayload {
    let turn_id = h.manager.snapshot(sid).unwrap().active_turn_id.unwrap();
    let steer = "look at this file first";
    let outcome = crate::subagents::root_control(&h.manager)
        .submit_subagent_user_message(&h.root_id, sid, steer.into(), vec![], Some(&turn_id))
        .await
        .unwrap();
    assert_eq!(
        outcome,
        tools::SubagentUserSubmitOutcome::SteeredTurn { turn_id }
    );
    wait_for_published_result(&h.manager, sid, "review done").await;

    let requests = h.child_probes.lock().unwrap()["default"][0].captured_requests();
    let next = &requests[2]; // spawn, wait, then the first sample after wait
    let result = next
        .items
        .iter()
        .find_map(|item| match item {
            ConversationItem::ToolResult(r) if r.tool_call_id == "wait" => Some(r),
            _ => None,
        })
        .expect("wait result in the next model request");
    assert_eq!(result.ok, Some(true), "{}", result.content);
    let wait: tools::AgentWaitResult = serde_json::from_str(&result.content).unwrap();
    assert!(!wait.timed_out);
    assert_eq!(wait.message, "Wait interrupted by new input.");
    assert!(next.items.iter().any(|item| matches!(
        item, ConversationItem::User(user) if user.interjection && user.content == steer
    )));
    next.clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_wait_agent_human_steer_reaches_the_next_sample() {
    let (h, sid, _finish_check) = parked_review_wait(None).await;
    // Neither the grandchild nor the default 30s timeout can wake this wait.
    tokio::time::timeout(Duration::from_secs(5), steer_waiting_review(&h, &sid))
        .await
        .expect("human steer must wake the parked child wait");
    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_wait_agent_human_steer_preserves_grandchild_result_at_photo_finish() {
    let claim = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    let (h, sid, finish_check) = parked_review_wait(Some(claim.clone())).await;
    finish_check.notify_one();
    tokio::time::timeout(Duration::from_secs(5), claim.entered.notified())
        .await
        .expect("grandchild completion must wake review before the final activity check");

    let input = h.child_handles.lock().unwrap()[&sid].parent_input();
    let pending = input.notify().notified();
    let drain = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager.set_drain_gate_for(&sid, Some(drain.clone()));
    let check_cursor = async {
        pending.await;
        claim.release.notify_one();
        // Inspect the wait cursor before sampling can independently mark the result seen.
        drain.entered.notified().await;
        let events = h.manager.shared.tree.lock().unwrap().nodes_by_session[&sid]
            .activity_log
            .peek_unobserved();
        assert!(events
            .iter()
            .any(|ev| ev.kind == AgentMessageKind::TurnResult
                && ev.sender_path == "/root/review/check"));
        h.manager.set_drain_gate(None);
        drain.release.notify_one();
    };
    let (next, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(steer_waiting_review(&h, &sid), check_cursor)
    })
    .await
    .expect("steer must interrupt before the grandchild result is consumed");
    assert!(next.items.iter().any(|item| matches!(
        item, ConversationItem::AgentMessage(m)
            if m.kind == AgentMessageKind::TurnResult && m.body == "check done"
    )));
    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_note_sampled_before_activity_push_avoids_phantom_wait_and_bounds_sampled_set() {
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds {
            min_ms: 20,
            default_ms: 100,
            max_ms: 1_000,
        },
        vec![],
        vec![(
            "default",
            vec![vec![
                completed_text_response("build-init"),
                completed_text_response("build-wake"),
                completed_text_response("build-sample-early"),
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    h.manager
        .spawn_agent(
            &h.root_id,
            "build",
            "initial work".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "n-spawn-1",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();

    // 1. Historical / already-recorded AgentMessage IDs must NOT accumulate in sampled_before_push.
    h.manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Note,
            "settled historical note".to_string(),
            Some("t1"),
            "n-hist-1",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(h.manager.sampled_before_push_len(&build_sid), 0);

    h.manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Steer,
            "wake sampling historical ids".to_string(),
            Some("t1"),
            "n-wake-1",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    assert_eq!(
        h.manager.sampled_before_push_len(&build_sid),
        0,
        "on_sampling_submitted must not insert historical/already-recorded message IDs"
    );
    // Verify Step 1's wake sampling already marked settled historical items as seen (no unobserved cursor).
    let pre_wait = h
        .manager
        .wait_agent(&build_sid, Some(20), &cancel)
        .await
        .unwrap();
    assert!(
        pre_wait.timed_out,
        "Steer turn already marked settled historical note and followup seen: {pre_wait:?}"
    );

    // 2. Pause send_note_inner after DrainAgentInbox(false) is sent and before accept/activity_log.push.
    let gate = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    h.manager.set_test_gate(Some(gate.clone()));

    let m_note = h.manager.clone();
    let r_note = h.root_id.clone();
    let c_note = cancel.clone();
    let note_task = tokio::spawn(async move {
        m_note
            .send_agent_message(
                &r_note,
                "/root/build",
                AgentMessageMode::Note,
                "early-sampled-note-body".to_string(),
                Some("t1"),
                "n-race-1",
                &c_note,
            )
            .await
    });

    gate.entered.notified().await;
    h.manager.set_test_gate(None);
    assert_eq!(h.manager.in_flight_delivery_count(&build_sid), 1);

    // Wait until DrainAgentInbox(false) flushes the note from NodeInbox into ChatStateHandle JSONL.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h.manager.pending_inbox_len(&build_sid) > 0 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Trigger sampling on /root/build while send_note_inner is still paused BEFORE activity_log.push.
    // Admit a real child turn so the work submission is associated with
    // the active runtime and can mark the in-flight message as observed.
    h.manager
        .submit_user_message(
            &h.root_id,
            &build_sid,
            "sample early note".into(),
            vec![],
            None,
        )
        .await
        .unwrap();
    wait_for_published_result(&h.manager, &build_sid, "build-sample-early").await;

    // Only the 1 in-flight unrecorded note ID should have entered sampled_before_push.
    assert_eq!(
        h.manager.sampled_before_push_len(&build_sid),
        1,
        "only the unrecorded in-flight note ID should be tracked in sampled_before_push"
    );

    // Release send_note_inner -> pushes activity_log, removes sampled_before_push entry, and advances cursor.
    gate.release.notify_waiters();
    let note_res = note_task.await.unwrap().unwrap();
    assert!(note_res.accepted);
    assert_eq!(h.manager.sampled_before_push_len(&build_sid), 0);
    assert_eq!(h.manager.in_flight_delivery_count(&build_sid), 0);

    // No phantom wait_agent wakeup on /root/build!
    let wait_after = h
        .manager
        .wait_agent(&build_sid, Some(40), &cancel)
        .await
        .unwrap();
    assert!(
        wait_after.timed_out,
        "wait_agent must NOT emit a phantom wakeup for an already-sampled idle note: {wait_after:?}"
    );

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_send_guard_recovers_dropped_send_futures_before_and_after_accept() {
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![
                vec![
                    completed_text_response("build-init"),
                    completed_text_response("build-retried-steer"),
                    completed_text_response("build-after-accept-queue"),
                ],
                vec![completed_text_response("helper-init")],
                vec![completed_text_response("third-evicts")],
            ],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    for (name, cid) in [("build", "d-spawn-build"), ("helper", "d-spawn-helper")] {
        h.manager
            .spawn_agent(
                &h.root_id,
                name,
                format!("init {name}"),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                cid,
                &cancel,
            )
            .await
            .unwrap();
        wait_for_status(
            &h.manager,
            &h.root_id,
            &format!("/root/{name}"),
            AgentStatus::Completed,
        )
        .await;
    }
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();
    assert_eq!(h.manager.resident_subagent_count(), 2);

    // 1. Pre-accept drop of WakeIdle (Steer) mid-DrainAgentInbox while actor is blocked on drain_gate.
    let drain_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager
        .set_drain_gate_for(&build_sid, Some(drain_gate.clone()));

    let m_blk = h.manager.clone();
    let r_blk = h.root_id.clone();
    let c_blk = cancel.clone();
    let blocker_note = tokio::spawn(async move {
        m_blk
            .send_agent_message(
                &r_blk,
                "/root/build",
                AgentMessageMode::Note,
                "blocker idle note".to_string(),
                Some("t1"),
                "d-blocker-note",
                &c_blk,
            )
            .await
    });
    drain_gate.entered.notified().await;

    let m_wake_pre = h.manager.clone();
    let r_wake_pre = h.root_id.clone();
    let c_wake_pre = cancel.clone();
    let steer_pre_drop = tokio::spawn(async move {
        m_wake_pre
            .send_agent_message(
                &r_wake_pre,
                "/root/build",
                AgentMessageMode::Steer,
                "steer-pre-accept-drop".to_string(),
                Some("t1"),
                "d-wake-pre",
                &c_wake_pre,
            )
            .await
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h.manager.in_flight_delivery_count(&build_sid) < 2 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Abort/drop the Steer Future before the actor reads DrainAgentInbox(true).
    let steer_op = h.pending_op("d-wake-pre").unwrap();
    steer_pre_drop.abort();
    let _ = steer_pre_drop.await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h.manager.in_flight_delivery_count(&build_sid) > 1
        || h.manager.pending_inbox_len(&build_sid) > 1
        || h.manager.snapshot(&build_sid).unwrap().status == AgentStatus::Running
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "PendingSendGuard did not roll back pre-accept Steer in time"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    drain_gate.release.notify_waiters();
    h.manager.set_drain_gate(None);
    blocker_note.await.unwrap().unwrap();
    assert_eq!(h.manager.in_flight_delivery_count(&build_sid), 0);
    let snap = h.manager.snapshot(&build_sid).unwrap();
    assert_eq!(
        snap.status,
        AgentStatus::Completed,
        "unexpected snap: {snap:?}"
    );

    // Retrying with the same call_id succeeds freshly (ops_table rolled back cleanly).
    assert_eq!(wait_for_op(steer_op).await, Err(SubagentError::Cancelled));
    h.manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Steer,
            "steer-pre-accept-drop".to_string(),
            Some("t1"),
            "d-wake-pre",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;

    // 2. Post-accept / before-commit drop of WakeIdle (Queue) at AfterAcceptBeforeCommit.
    let gate_post_wake = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    h.manager.set_test_gate(Some(gate_post_wake.clone()));

    let m_wake_post = h.manager.clone();
    let r_wake_post = h.root_id.clone();
    let c_wake_post = cancel.clone();
    let queue_post_drop = tokio::spawn(async move {
        m_wake_post
            .send_agent_message(
                &r_wake_post,
                "/root/build",
                AgentMessageMode::Queue,
                "queue-post-accept-drop".to_string(),
                Some("t1"),
                "d-wake-post",
                &c_wake_post,
            )
            .await
    });
    gate_post_wake.entered.notified().await;
    queue_post_drop.abort();
    let _ = queue_post_drop.await;
    gate_post_wake.release.notify_waiters();
    h.manager.set_test_gate(None);

    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h.manager.in_flight_delivery_count(&build_sid) != 0 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Retry must return cached receipt without starting another turn.
    let reqs_before_retry = h.child_probes.lock().unwrap()["default"].len();
    let cached_wake = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Queue,
            "queue-post-accept-drop".to_string(),
            Some("t1"),
            "d-wake-post",
            &cancel,
        )
        .await
        .unwrap();
    assert!(cached_wake.accepted);
    assert_eq!(
        h.child_probes.lock().unwrap()["default"].len(),
        reqs_before_retry
    );

    // 3. Idle Note dropped before accept (BeforeInitialSubmit) AND after accept (AfterAcceptBeforeCommit).
    let gate_pre_note = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    h.manager.set_test_gate(Some(gate_pre_note.clone()));
    let m_np = h.manager.clone();
    let r_np = h.root_id.clone();
    let c_np = cancel.clone();
    let note_pre_drop = tokio::spawn(async move {
        m_np.send_agent_message(
            &r_np,
            "/root/build",
            AgentMessageMode::Note,
            "note-pre-drop-body".to_string(),
            Some("t1"),
            "d-note-pre",
            &c_np,
        )
        .await
    });
    gate_pre_note.entered.notified().await;
    let rollback = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager.set_rollback_taint_gate(Some(rollback.clone()));
    note_pre_drop.abort();
    let _ = note_pre_drop.await;
    gate_pre_note.release.notify_waiters();
    h.manager.set_test_gate(None);

    // Reproduce the interval where the inbox is empty but an overlapping
    // send would still join the cancelled attempt.
    tokio::time::timeout(Duration::from_secs(3), rollback.entered.notified())
        .await
        .expect("idle note reached taint rollback");
    assert_eq!(h.manager.in_flight_delivery_count(&build_sid), 0);
    assert_eq!(h.manager.pending_inbox_len(&build_sid), 0);
    let note_op = h.pending_op("d-note-pre").unwrap();
    h.manager.set_rollback_taint_gate(None);
    rollback.release.notify_waiters();
    assert_eq!(wait_for_op(note_op).await, Err(SubagentError::Cancelled));
    let retry = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Note,
            "note-pre-drop-body".to_string(),
            Some("t1"),
            "d-note-pre",
            &cancel,
        )
        .await
        .unwrap();
    assert!(retry.accepted);

    let gate_post_note = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    h.manager.set_test_gate(Some(gate_post_note.clone()));
    let m_na = h.manager.clone();
    let r_na = h.root_id.clone();
    let c_na = cancel.clone();
    let note_post_drop = tokio::spawn(async move {
        m_na.send_agent_message(
            &r_na,
            "/root/build",
            AgentMessageMode::Note,
            "note-post-drop-body".to_string(),
            Some("t1"),
            "d-note-post",
            &c_na,
        )
        .await
    });
    gate_post_note.entered.notified().await;
    note_post_drop.abort();
    let _ = note_post_drop.await;
    gate_post_note.release.notify_waiters();
    h.manager.set_test_gate(None);

    // Retry hits OpAdmission::Waiter or Accepted cache and returns original receipt.
    let cached_note_retry = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Note,
            "note-post-drop-body".to_string(),
            Some("t1"),
            "d-note-post",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(h.manager.in_flight_delivery_count(&build_sid), 0);
    let build_jsonl = h
        .manager
        .store_directory()
        .join(format!("{build_sid}.jsonl"));
    let build_items =
        super::read_transcript_file(h.manager.store_directory(), &build_jsonl).unwrap();
    let post_note_count = build_items
        .iter()
        .filter(|item| {
            matches!(
                item,
                ConversationItem::AgentMessage(m)
                    if m.message_id == cached_note_retry.message_id
                        && m.body == "note-post-drop-body"
            )
        })
        .count();
    assert_eq!(
        post_note_count, 1,
        "post-accept dropped Note must appear exactly once in child transcript"
    );

    // 4. LRU eviction under cap=2 still succeeds cleanly because in_flight_delivery_count == 0.
    h.manager
        .spawn_agent(
            &h.root_id,
            "third",
            "evicts idle lru".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "d-spawn-third",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/third",
        AgentStatus::Completed,
    )
    .await;
    assert_eq!(h.manager.resident_subagent_count(), 2);

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finalize_spawn_commit_holds_fence_across_record_write_and_early_terminal_dispatch() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("fast-child-ok")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    let gate = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    h.manager.set_test_gate(Some(gate.clone()));

    let m_spawn = h.manager.clone();
    let r_spawn = h.root_id.clone();
    let c_spawn = cancel.clone();
    let spawn_task = tokio::spawn(async move {
        m_spawn
            .spawn_agent(
                &r_spawn,
                "fast",
                "quick work".to_string(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                "f-spawn-1",
                &c_spawn,
            )
            .await
    });

    gate.entered.notified().await;
    h.manager.set_test_gate(None);
    let fast_sid = h
        .child_handles
        .lock()
        .unwrap()
        .keys()
        .next()
        .cloned()
        .expect("fast child session created");

    // Wait until the fast child completes its initial turn while finalize_spawn_commit is paused!
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !h.manager.has_pending_early_terminal(&fast_sid) {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Trigger concurrent host shutdown flush -> must block on fence until finalize_spawn_commit finishes!
    let m_shut = h.manager.clone();
    let shutdown_task = tokio::spawn(async move { m_shut.on_host_shutdown_flush().await });
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        !shutdown_task.is_finished(),
        "on_host_shutdown_flush must wait on fence until finalize_spawn_commit disarms"
    );

    gate.release.notify_waiters();
    let spawn_res = spawn_task.await.unwrap().unwrap();
    assert_eq!(spawn_res.task_name, "/root/fast");
    shutdown_task.await.unwrap().unwrap();

    let rec = h.manager.store().read_record(&fast_sid).unwrap();
    assert_eq!(rec.status, AgentStatus::Completed);
    assert!(!rec.snapshot.resident);
    assert!(
        rec.last_turn_id.is_some(),
        "record must reflect early terminal turn completion"
    );
    assert_eq!(
        rec.snapshot.message.as_deref(),
        Some("fast-child-ok"),
        "early_terminal_dispatch must have been spawned and awaited before shutdown flush returned"
    );

    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_note_inner_drop_mid_pending_check_commits_flushed_and_preserves_live_actor() {
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![completed_text_response("build-init-ok")]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    h.manager
        .spawn_agent(
            &h.root_id,
            "build",
            "init".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "f-spawn-note-drop",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();
    assert_eq!(h.created_count.load(Ordering::SeqCst), 1);

    // Sub-issue A: Future aborted while paused mid-`is_inbox_seq_still_pending` after
    // `cancel.cancel()` when `drain_ready` has already flushed the Note to `.jsonl`.
    let drain_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    let check_gate_a = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager
        .set_drain_gate_for(&build_sid, Some(drain_gate.clone()));
    h.manager.set_pending_check_gate(Some(check_gate_a.clone()));

    let cancel_a = CancellationToken::new();
    let m_a = h.manager.clone();
    let r_a = h.root_id.clone();
    let c_a = cancel_a.clone();
    let note_a = tokio::spawn(async move {
        m_a.send_agent_message(
            &r_a,
            "/root/build",
            AgentMessageMode::Note,
            "note-a-already-flushed".to_string(),
            Some("t1"),
            "d-note-drop-a",
            &c_a,
        )
        .await
    });

    drain_gate.entered.notified().await;
    cancel_a.cancel();
    check_gate_a.entered.notified().await;

    // Allow `drain_ready` to flush the Note to JSONL and commit its inbox_seq while Note A is
    // paused inside `is_inbox_seq_still_pending`.
    h.manager.set_drain_gate(None);
    drain_gate.release.notify_waiters();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h.manager.pending_inbox_len(&build_sid) > 0 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Now abort Note A mid-`is_inbox_seq_still_pending`, then release `pending_check_gate`
    // for `PendingSendCleanup::finish_on_drop` (`AcceptRxState::CheckPendingOnly`).
    note_a.abort();
    let _ = note_a.await;
    h.manager.set_pending_check_gate(None);
    check_gate_a.release.notify_waiters();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h.manager.in_flight_delivery_count(&build_sid) > 0 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Retrying the same call_id must return the committed cached Accepted receipt without
    // duplicating the Note in `.jsonl` or killing the child actor.
    let retry_a = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Note,
            "note-a-already-flushed".to_string(),
            Some("t1"),
            "d-note-drop-a",
            &cancel,
        )
        .await
        .unwrap();
    assert!(retry_a.accepted);
    let snap_a = h.manager.snapshot(&build_sid).unwrap();
    assert_eq!(snap_a.status, AgentStatus::Completed);
    assert!(snap_a.resident);

    let build_ref = h.child_handles.lock().unwrap()[&build_sid].clone();
    let (items_tx, items_rx) = tokio::sync::oneshot::channel();
    build_ref
        .command_sender()
        .send(SessionCommand::GetItems {
            respond_to: items_tx,
        })
        .unwrap();
    let items_a = items_rx.await.unwrap().unwrap();
    let all_a_count = items_a
        .iter()
        .filter(|item| matches!(item, ConversationItem::AgentMessage(m) if m.body == "note-a-already-flushed"))
        .count();
    assert_eq!(
        all_a_count, 1,
        "all note-a copies must be 1 (retry_a={retry_a:?}, items_a={items_a:?})"
    );
    let match_a_count = items_a
        .iter()
        .filter(|item| {
            matches!(
                item,
                ConversationItem::AgentMessage(m)
                    if m.message_id == retry_a.message_id && m.body == "note-a-already-flushed"
            )
        })
        .count();
    assert_eq!(match_a_count, 1);

    // Sub-issue B: `Ok(Ok(Ok(Err(msg))))` (`!is_closed`, e.g. transient drain error) where
    // Future drops while awaiting `is_inbox_seq_still_pending` must roll back cleanly WITHOUT
    // calling `purge_dead_child_runtime` or killing the healthy live child actor.
    let check_gate_b = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager
        .set_inject_note_drain_error(Some("transient drain error".to_string()));
    h.manager.set_pending_check_gate(Some(check_gate_b.clone()));

    let m_b = h.manager.clone();
    let r_b = h.root_id.clone();
    let c_b = cancel.clone();
    let note_b = tokio::spawn(async move {
        m_b.send_agent_message(
            &r_b,
            "/root/build",
            AgentMessageMode::Note,
            "note-b-transient-err".to_string(),
            Some("t1"),
            "d-note-drop-b",
            &c_b,
        )
        .await
    });

    check_gate_b.entered.notified().await;
    let note_op = h.pending_op("d-note-drop-b").unwrap();
    note_b.abort();
    let _ = note_b.await;
    h.manager.set_pending_check_gate(None);
    check_gate_b.release.notify_waiters();

    assert_eq!(
        wait_for_op(note_op).await,
        Err(SubagentError::Runtime("transient drain error".into()))
    );
    assert_eq!(h.manager.in_flight_delivery_count(&build_sid), 0);
    assert_eq!(h.manager.pending_inbox_len(&build_sid), 0);

    let snap_b = h.manager.snapshot(&build_sid).unwrap();
    assert_eq!(
        snap_b.status,
        AgentStatus::Completed,
        "non-closed Err(msg) Future drop must NOT purge or mark healthy live child Errored: {snap_b:?}"
    );
    assert!(snap_b.resident);

    // Retry with the same call_id now runs against the exact same healthy child actor (no reload).
    let retry_b = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Note,
            "note-b-transient-err".to_string(),
            Some("t1"),
            "d-note-drop-b",
            &cancel,
        )
        .await
        .unwrap();
    assert!(retry_b.accepted);
    assert_eq!(
        h.created_count.load(Ordering::SeqCst),
        1,
        "child actor must never have been purged/reloaded"
    );

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();

    let build_jsonl = h
        .manager
        .store_directory()
        .join(format!("{build_sid}.jsonl"));
    let loaded_b = ChatStateHandle::load(build_jsonl, "sys".into())
        .await
        .unwrap();
    let items_b = loaded_b.items().await.unwrap();
    drop(loaded_b);
    let count_a_disk = items_b
        .iter()
        .filter(|item| {
            matches!(
                item,
                ConversationItem::AgentMessage(m)
                    if m.message_id == retry_a.message_id && m.body == "note-a-already-flushed"
            )
        })
        .count();
    let count_b_disk = items_b
        .iter()
        .filter(|item| {
            matches!(
                item,
                ConversationItem::AgentMessage(m)
                    if m.message_id == retry_b.message_id && m.body == "note-b-transient-err"
            )
        })
        .count();
    assert_eq!(count_a_disk, 1);
    assert_eq!(count_b_disk, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_idle_accept_send_eliminates_actor_turn_toctou_across_drop_and_cancel() {
    let mut child_resps = vec![completed_text_response("build-init")];
    for idx in 0..24 {
        child_resps.push(completed_text_response(&format!("turn-ok-{idx}")));
    }
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![child_resps])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    h.manager
        .spawn_agent(
            &h.root_id,
            "build",
            "init".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "f-spawn-toctou",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();
    let build_ref = h.child_handles.lock().unwrap()[&build_sid].clone();

    // Part A: Pre-closed `accept` sent directly to `SessionActor::handle_drain_agent_inbox`
    // (`wake_if_idle == true`) must abort cleanly BEFORE `start_turn_input` / `enqueue_prompt`.
    let reqs_before_a = h.child_probes.lock().unwrap()["default"][0]
        .captured_requests()
        .len();
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    drop(closed_rx);
    build_ref
        .command_sender()
        .send(SessionCommand::DrainAgentInbox {
            wake_if_idle: true,
            turn_id: Some("closed-turn-id".to_string()),
            origin_message_id: None,
            execution_permit: None,
            accept: closed_tx,
        })
        .unwrap();
    let (sync_tx, sync_rx) = tokio::sync::oneshot::channel();
    build_ref
        .command_sender()
        .send(SessionCommand::DrainAgentInbox {
            wake_if_idle: false,
            turn_id: None,
            origin_message_id: None,
            execution_permit: None,
            accept: sync_tx,
        })
        .unwrap();
    sync_rx.await.unwrap().unwrap();
    assert_eq!(
        h.child_probes.lock().unwrap()["default"][0]
            .captured_requests()
            .len(),
        reqs_before_a,
        "closed accept_rx must leave zero orphaned turns in SessionActor"
    );
    assert_eq!(
        h.manager.snapshot(&build_sid).unwrap().status,
        AgentStatus::Completed
    );

    // Part B: When `SessionActor::handle_drain_agent_inbox` wins `accept.send(Ok(turn_id))`
    // while coordinator is paused at `BeforeAcceptObserve`, both `cancel` and Future drop must
    // deterministically observe `Accepted` via `try_recv()` before `rx.close()` and commit.
    for (idx, do_abort) in [(0, false), (1, true)] {
        let reqs_before_b = h.child_probes.lock().unwrap()["default"][0]
            .captured_requests()
            .len();
        let gate = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
        h.manager.set_test_gate(Some(gate.clone()));
        let call_id = format!("d-toctou-part-b-{idx}");
        let cancel_b = CancellationToken::new();
        let m_b = h.manager.clone();
        let r_b = h.root_id.clone();
        let cid_b = call_id.clone();
        let cb = cancel_b.clone();
        let handle = tokio::spawn(async move {
            m_b.send_agent_message(
                &r_b,
                "/root/build",
                AgentMessageMode::Steer,
                format!("part-b-msg-{idx}"),
                Some("t1"),
                &cid_b,
                &cb,
            )
            .await
        });

        gate.entered.notified().await;
        // Synchronize with SessionActor FIFO queue until DrainAgentInbox(true) executed.
        let (s_tx, s_rx) = tokio::sync::oneshot::channel();
        build_ref
            .command_sender()
            .send(SessionCommand::DrainAgentInbox {
                wake_if_idle: false,
                turn_id: None,
                origin_message_id: None,
                execution_permit: None,
                accept: s_tx,
            })
            .unwrap();
        s_rx.await.unwrap().unwrap();

        h.manager.set_test_gate(None);
        if do_abort {
            handle.abort();
            let _ = handle.await;
        } else {
            cancel_b.cancel();
            gate.release.notify_waiters();
            let res = handle.await.unwrap();
            assert!(matches!(res, Err(SubagentError::Cancelled)));
        }

        wait_for_status(
            &h.manager,
            &h.root_id,
            "/root/build",
            AgentStatus::Completed,
        )
        .await;
        let retry = h
            .manager
            .send_agent_message(
                &h.root_id,
                "/root/build",
                AgentMessageMode::Steer,
                format!("part-b-msg-{idx}"),
                Some("t1"),
                &call_id,
                &cancel,
            )
            .await
            .unwrap();
        assert!(retry.accepted);
        assert_eq!(
            h.child_probes.lock().unwrap()["default"][0]
                .captured_requests()
                .len(),
            reqs_before_b + 1,
            "accepted race must commit once and never re-execute on retry"
        );
    }

    // Part C: Multi-iteration concurrent race between `WakeIdle` submission and cancel/drop:
    // actor and coordinator must NEVER disagree (neither orphaned turn nor double execution).
    for iter in 0..16 {
        let reqs_before = h.child_probes.lock().unwrap()["default"][0]
            .captured_requests()
            .len();
        let iter_cancel = CancellationToken::new();
        let call_id = format!("d-toctou-race-{iter}");
        let msg = format!("race-msg-{iter}");

        let m_r = h.manager.clone();
        let r_r = h.root_id.clone();
        let cid_r = call_id.clone();
        let msg_r = msg.clone();
        let cr = iter_cancel.clone();
        let send_task = tokio::spawn(async move {
            m_r.send_agent_message(
                &r_r,
                "/root/build",
                AgentMessageMode::Steer,
                msg_r,
                Some("t1"),
                &cid_r,
                &cr,
            )
            .await
        });
        tokio::task::yield_now().await;
        if iter % 2 == 0 {
            send_task.abort();
            let _ = send_task.await;
        } else {
            iter_cancel.cancel();
            let _ = send_task.await;
        }

        // An aborted task may never have started, or its detached cleanup
        // may still be deciding whether the actor accepted the message.
        if let Some(op) = h.pending_op(&call_id) {
            assert!(matches!(
                wait_for_op(op).await,
                Ok(CachedOpResult::Send(_)) | Err(SubagentError::Cancelled)
            ));
        }
        assert_eq!(h.manager.in_flight_delivery_count(&build_sid), 0);
        let (s_tx, s_rx) = tokio::sync::oneshot::channel();
        build_ref
            .command_sender()
            .send(SessionCommand::DrainAgentInbox {
                wake_if_idle: false,
                turn_id: None,
                origin_message_id: None,
                execution_permit: None,
                accept: s_tx,
            })
            .unwrap();
        s_rx.await.unwrap().unwrap();
        wait_for_status(
            &h.manager,
            &h.root_id,
            "/root/build",
            AgentStatus::Completed,
        )
        .await;

        let reqs_mid = h.child_probes.lock().unwrap()["default"][0]
            .captured_requests()
            .len();
        assert!(
            reqs_mid == reqs_before || reqs_mid == reqs_before + 1,
            "unexpected request count {reqs_mid} vs {reqs_before}"
        );

        h.manager
            .send_agent_message(
                &h.root_id,
                "/root/build",
                AgentMessageMode::Steer,
                msg,
                Some("t1"),
                &call_id,
                &cancel,
            )
            .await
            .unwrap();
        wait_for_status(
            &h.manager,
            &h.root_id,
            "/root/build",
            AgentStatus::Completed,
        )
        .await;

        let reqs_final = h.child_probes.lock().unwrap()["default"][0]
            .captured_requests()
            .len();
        assert_eq!(
            reqs_final,
            reqs_before + 1,
            "iter {iter}: actor & coordinator disagreed (mid={reqs_mid}, final={reqs_final}, before={reqs_before})"
        );
    }

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

// Execution can be idle before the terminal router records its result.
async fn wait_for_published_result(
    manager: &AgentTreeManager,
    session_id: &str,
    expected: &str,
) -> tools::AgentSnapshot {
    let settled = manager.turn_settled_notify_for_test();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let notified = settled.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let snapshot = manager
            .snapshot(session_id)
            .expect("resident child snapshot");
        if snapshot.status == AgentStatus::Completed
            && snapshot.message.as_deref() == Some(expected)
        {
            return snapshot;
        }
        tokio::time::timeout_at(deadline, notified)
            .await
            .unwrap_or_else(|_| {
                panic!("expected result {expected:?}, last snapshot: {snapshot:?}")
            });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_accept_wake_idle_rollback_hands_off_concurrent_running_followup() {
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                completed_text_response("init-done"),
                completed_text_response("followup-a-done"),
                completed_text_response("followup-b-done"),
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    h.manager
        .spawn_agent(
            &h.root_id,
            "build",
            "init".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "f-spawn-handoff",
            &cancel,
        )
        .await
        .unwrap();
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();
    let initial = wait_for_published_result(&h.manager, &build_sid, "init-done").await;

    // Part A: Explicit cancel of first `WakeIdle` at `BeforeInitialSubmit` while a concurrent
    // `SendPlan::Running` followup arrived and committed during its reservation window.
    let gate_a = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    h.manager.set_test_gate(Some(gate_a.clone()));
    let cancel_a = CancellationToken::new();
    let m_a = h.manager.clone();
    let r_a = h.root_id.clone();
    let ca = cancel_a.clone();
    let first_wake_a = tokio::spawn(async move {
        m_a.send_agent_message(
            &r_a,
            "/root/build",
            AgentMessageMode::Queue,
            "cancelled-first-a".to_string(),
            Some("t1"),
            "d-handoff-first-a",
            &ca,
        )
        .await
    });

    gate_a.entered.notified().await;
    h.manager.set_test_gate(None);
    assert_eq!(
        h.manager.snapshot(&build_sid).unwrap().status,
        AgentStatus::Running
    );

    let second_a = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Queue,
            "concurrent-followup-a".to_string(),
            Some("t1"),
            "d-handoff-second-a",
            &cancel,
        )
        .await
        .unwrap();
    assert!(second_a.accepted);

    cancel_a.cancel();
    gate_a.release.notify_waiters();
    let first_res = first_wake_a.await.unwrap();
    assert!(matches!(first_res, Err(SubagentError::Cancelled)));

    let snap_a = wait_for_published_result(&h.manager, &build_sid, "followup-a-done").await;
    assert_ne!(snap_a.last_turn_id, initial.last_turn_id);
    assert_eq!(h.manager.pending_inbox_len(&build_sid), 0);
    assert_eq!(h.manager.in_flight_delivery_count(&build_sid), 0);

    // Part B: Future drop (`PendingSendGuard::drop`) at `BeforeAcceptObserve` while actor is
    // parked inside `drain_gate` and concurrent `SendPlan::Running` followup committed.
    let drain_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager
        .set_drain_gate_for(&build_sid, Some(drain_gate.clone()));
    let m_blk = h.manager.clone();
    let r_blk = h.root_id.clone();
    let c_blk = cancel.clone();
    let blocker_note = tokio::spawn(async move {
        m_blk
            .send_agent_message(
                &r_blk,
                "/root/build",
                AgentMessageMode::Note,
                "blocker-note-b".to_string(),
                Some("t1"),
                "d-handoff-blocker-b",
                &c_blk,
            )
            .await
    });
    drain_gate.entered.notified().await;

    let gate_b = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    h.manager.set_test_gate(Some(gate_b.clone()));
    let m_b = h.manager.clone();
    let r_b = h.root_id.clone();
    let c_b = cancel.clone();
    let first_wake_b = tokio::spawn(async move {
        m_b.send_agent_message(
            &r_b,
            "/root/build",
            AgentMessageMode::Steer,
            "dropped-first-b".to_string(),
            Some("t1"),
            "d-handoff-first-b",
            &c_b,
        )
        .await
    });
    gate_b.entered.notified().await;
    h.manager.set_test_gate(None);

    let second_b = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Steer,
            "concurrent-followup-b".to_string(),
            Some("t1"),
            "d-handoff-second-b",
            &cancel,
        )
        .await
        .unwrap();
    assert!(second_b.accepted);

    first_wake_b.abort();
    let _ = first_wake_b.await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while h.manager.in_flight_delivery_count(&build_sid) > 1 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    h.manager.set_drain_gate(None);
    drain_gate.release.notify_waiters();
    blocker_note.await.unwrap().unwrap();

    let snap_b = wait_for_published_result(&h.manager, &build_sid, "followup-b-done").await;
    assert_ne!(snap_b.last_turn_id, snap_a.last_turn_id);
    assert_eq!(h.manager.pending_inbox_len(&build_sid), 0);
    assert_eq!(h.manager.in_flight_delivery_count(&build_sid), 0);

    let reqs = h.child_probes.lock().unwrap()["default"][0].captured_requests();
    let all_bodies: Vec<String> = reqs
        .iter()
        .flat_map(|r| r.items.iter())
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(m) => Some(m.body.clone()),
            _ => None,
        })
        .collect();
    assert!(all_bodies.iter().any(|b| b == "concurrent-followup-a"));
    assert!(all_bodies.iter().any(|b| b == "concurrent-followup-b"));
    assert!(
        !all_bodies.iter().any(|b| b == "cancelled-first-a"),
        "cancelled first WakeIdle must not execute: {all_bodies:?}"
    );
    assert!(
        !all_bodies.iter().any(|b| b == "dropped-first-b"),
        "dropped first WakeIdle must not execute: {all_bodies:?}"
    );

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_accept_wake_idle_drop_mid_rollback_taint_still_spawns_handoff_wake() {
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                completed_text_response("init-ok"),
                completed_text_response("handoff-survived-drop"),
                completed_text_response("retry-after-abort-ok"),
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    h.manager
        .spawn_agent(
            &h.root_id,
            "build",
            "init".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "f-spawn-mid-taint",
            &cancel,
        )
        .await
        .unwrap();
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();
    let initial = wait_for_published_result(&h.manager, &build_sid, "init-ok").await;

    let gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    h.manager.set_test_gate(Some(gate.clone()));

    let cancel_first = CancellationToken::new();
    let m_first = h.manager.clone();
    let r_first = h.root_id.clone();
    let c_first = cancel_first.clone();
    let first_wake = tokio::spawn(async move {
        m_first
            .send_agent_message(
                &r_first,
                "/root/build",
                AgentMessageMode::Queue,
                "dropped-mid-taint-first".to_string(),
                Some("t1"),
                "d-drop-mid-taint-first",
                &c_first,
            )
            .await
    });

    gate.entered.notified().await;
    h.manager.set_test_gate(None);

    let second = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Queue,
            "concurrent-followup-mid-taint".to_string(),
            Some("t1"),
            "d-drop-mid-taint-second",
            &cancel,
        )
        .await
        .unwrap();
    assert!(second.accepted);

    // Suspend `finish_rejected` right before `taint.rollback_pre_accept().await`, then abort
    // `first_wake` while it is paused there: `dispatch_handoff_wake` must ALREADY be spawned.
    let taint_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager.set_rollback_taint_gate(Some(taint_gate.clone()));
    cancel_first.cancel();
    gate.release.notify_waiters();

    taint_gate.entered.notified().await;
    h.manager.set_rollback_taint_gate(None);
    first_wake.abort();
    let _ = first_wake.await;

    let snap = wait_for_published_result(&h.manager, &build_sid, "handoff-survived-drop").await;
    assert_ne!(snap.last_turn_id, initial.last_turn_id);
    assert_eq!(h.manager.pending_inbox_len(&build_sid), 0);
    assert_eq!(h.manager.in_flight_delivery_count(&build_sid), 0);

    let reqs = h.child_probes.lock().unwrap()["default"][0].captured_requests();
    let all_bodies: Vec<String> = reqs
        .iter()
        .flat_map(|r| r.items.iter())
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(m) => Some(m.body.clone()),
            _ => None,
        })
        .collect();
    assert!(all_bodies
        .iter()
        .any(|b| b == "concurrent-followup-mid-taint"));
    assert!(
        !all_bodies.iter().any(|b| b == "dropped-mid-taint-first"),
        "aborted first WakeIdle must not execute: {all_bodies:?}"
    );

    // Releasing `taint_gate` lets the detached `rollback_now` task finish `taint.rollback_pre_accept()`
    // and roll back `d-drop-mid-taint-first`, so retrying it executes cleanly.
    let first_op = h.pending_op("d-drop-mid-taint-first").unwrap();
    taint_gate.release.notify_waiters();
    assert_eq!(wait_for_op(first_op).await, Err(SubagentError::Cancelled));
    let retry = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/build",
            AgentMessageMode::Queue,
            "dropped-mid-taint-first".to_string(),
            Some("t1"),
            "d-drop-mid-taint-first",
            &cancel,
        )
        .await
        .unwrap();
    assert!(retry.accepted);
    let retry = wait_for_published_result(&h.manager, &build_sid, "retry-after-abort-ok").await;
    assert_ne!(retry.last_turn_id, snap.last_turn_id);

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_list_root_prefix_and_terminate_agent_lifecycle() {
    use std::collections::HashSet;

    use protocol::{AgentMessageItem, ToolCall, TurnAbortedItem};
    use tools::{AgentControl, AgentPath, TaskPhase};

    use crate::subagents::{child_control_for, root_control, AgentControlSlot};

    let root_started = Arc::new(Notify::new());
    let root_release = Arc::new(Notify::new());
    let rec_started = Arc::new(Notify::new());
    let rec_release = Arc::new(Notify::new());

    let legacy = Arc::new(Notify::new());
    let release_legacy = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        4,
        WaitBounds::default(),
        vec![ScriptedResponse::Gated {
            started: Arc::clone(&root_started),
            release: Arc::clone(&root_release),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::with_items(vec![
                    ConversationItem::assistant("root-turn-done", vec![]),
                ]),
            }],
        }],
        vec![(
            "default",
            vec![
                // 0: /root/build
                vec![completed_text_response("build-done")],
                // 1: /root/build/recovery (starts background bash, completes, then gated Turn 2)
                vec![
                    ScriptedResponse::Events(vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant(
                                "",
                                vec![ToolCall {
                                    id: "tc-rec-bg".to_string(),
                                    name: "bash".to_string(),
                                    arguments: r#"{"command":"echo recovery-bg-ready && sleep 30","block_until_ms":0}"#.to_string(),
                                }],
                            ),
                        ]),
                    }]),
                    ScriptedResponse::AtRequestStart {
                        started: legacy.clone(),
                        release: release_legacy.clone(),
                        response: Box::new(completed_text_response("recovery-started-bg")),
                    },
                    ScriptedResponse::Gated {
                        started: Arc::clone(&rec_started),
                        release: Arc::clone(&rec_release),
                        events: vec![SamplingEvent::Completed {
                            request_id: String::new(),
                            response: ConversationResponse::with_items(vec![
                                ConversationItem::assistant("should-be-interrupted", vec![]),
                            ]),
                        }],
                    },
                ],
                // 2: /root/builder
                vec![completed_text_response("builder-done")],
                vec![completed_text_response("build-again")],
            ],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    // Check AgentControlSlot bind-once semantics.
    let slot = AgentControlSlot::new();
    assert!(!slot.has_open_agents());
    assert!(slot.list_agents(None).await.is_err());
    let root_ctrl = root_control(&h.manager);
    slot.bind(root_ctrl.clone()).unwrap();
    assert!(slot.bind(root_ctrl.clone()).is_err());

    // Start a live /root turn so list_agents observes /root as Running, then Completed.
    let root_prompt = h
        .root_handle
        .submit_prompt("root work".to_string())
        .unwrap();
    root_started.notified().await;

    // 1. /root/build runs child /root/build/recovery; /root runs sibling /root/builder.
    slot.spawn_agent(
        "build",
        "build task".to_string(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        Some("t1"),
        "c-spawn-build",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();
    let build_ctrl = child_control_for(
        &h.manager,
        build_sid.clone(),
        AgentPath::parse_absolute("/root/build").unwrap(),
    );

    build_ctrl
        .spawn_agent(
            "recovery",
            "recovery task".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("wake-build"),
            "c-spawn-rec",
            &cancel,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), legacy.notified())
        .await
        .unwrap();
    let sid = h
        .manager
        .resolve_target(&h.root_id, "/root/build/recovery")
        .unwrap();
    h.child_handles.lock().unwrap()[&sid]
        .bridge()
        .unwrap()
        .tasks
        .restore_legacy_services_for_test(1);
    release_legacy.notify_one();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build/recovery",
        AgentStatus::Completed,
    )
    .await;
    let rec_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/build/recovery")
        .unwrap();

    slot.spawn_agent(
        "builder",
        "builder task".to_string(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        Some("t1"),
        "c-spawn-builder",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/builder",
        AgentStatus::Completed,
    )
    .await;
    let builder_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/builder")
        .unwrap();

    let listed_running = slot.list_agents(None).await.unwrap();
    let names: Vec<&str> = listed_running
        .agents
        .iter()
        .map(|r| r.agent_name.as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "/root",
            "/root/build",
            "/root/build/recovery",
            "/root/builder"
        ]
    );
    assert_eq!(listed_running.agents[0].agent_status, AgentStatus::Running);

    // Complete /root turn -> list_agents observes /root as Completed.
    root_release.notify_waiters();
    let _ = root_prompt.completion.await.unwrap();
    let listed_completed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let listed = slot.list_agents(None).await.unwrap();
            if listed.agents[0].agent_status == AgentStatus::Completed {
                break listed;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for /root to reach Completed");
    assert_eq!(
        listed_completed.agents[0].agent_status,
        AgentStatus::Completed
    );

    // Calling list_agents(Some("recovery")) from /root/build resolves -> "/root/build/recovery".
    let rel_list = build_ctrl.list_agents(Some("recovery")).await.unwrap();
    assert_eq!(
        rel_list
            .agents
            .iter()
            .map(|r| r.agent_name.as_str())
            .collect::<Vec<_>>(),
        vec!["/root/build/recovery"]
    );

    // list_agents(Some("build")) from /root matches /root/build and /root/build/recovery, NOT /root/builder.
    let build_prefix_list = slot.list_agents(Some("build")).await.unwrap();
    assert_eq!(
        build_prefix_list
            .agents
            .iter()
            .map(|r| r.agent_name.as_str())
            .collect::<Vec<_>>(),
        vec!["/root/build", "/root/build/recovery"]
    );

    // 2. Wake /root/build/recovery into gated Turn 2 for interrupt testing.
    build_ctrl
        .send_agent_message(
            "recovery",
            "run long work".to_string(),
            AgentMessageMode::Queue,
            Some("wake-build"),
            "c-wake-rec",
            &cancel,
        )
        .await
        .unwrap();
    rec_started.notified().await;
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build/recovery",
        AgentStatus::Running,
    )
    .await;

    let rec_ctrl = child_control_for(
        &h.manager,
        rec_sid.clone(),
        AgentPath::parse_absolute("/root/build/recovery").unwrap(),
    );
    assert!(matches!(
        rec_ctrl
            .interrupt_agent(
                "/root/build/recovery",
                Some("wake-rec"),
                "c-int-self",
                &cancel
            )
            .await,
        Err(SubagentError::InvalidArguments(_))
    ));
    assert!(matches!(
        rec_ctrl
            .interrupt_agent("/root", Some("wake-rec"), "c-int-root", &cancel)
            .await,
        Err(SubagentError::InvalidArguments(_))
    ));

    let builder_ctrl = child_control_for(
        &h.manager,
        builder_sid.clone(),
        AgentPath::parse_absolute("/root/builder").unwrap(),
    );

    // Siblings cannot interrupt even an idle agent, and denial leaves no taint.
    assert!(matches!(
        builder_ctrl
            .interrupt_agent("/root/build", Some("wake-builder"), "c-int-noop", &cancel)
            .await,
        Err(SubagentError::InvalidArguments(_))
    ));
    let builder_rec_before = h.manager.store().read_record(&builder_sid).unwrap();
    assert!(
        !builder_rec_before
            .turn_effects
            .iter()
            .any(|e| e.tool_call_id == "c-int-noop"),
        "no-op interrupt must not persist TurnEffectRecord"
    );

    let queued = builder_ctrl
        .send_agent_message(
            "/root/build/recovery",
            "discard while Bash continues".into(),
            AgentMessageMode::Queue,
            Some("wake-builder"),
            "c-queue-rec",
            &cancel,
        )
        .await
        .unwrap();
    let target = "/root/build/recovery";
    for caller in [&root_ctrl, &builder_ctrl] {
        assert!(matches!(
            caller
                .interrupt_agent(target, Some("wrong-parent"), "c-int-indirect", &cancel)
                .await,
            Err(SubagentError::InvalidArguments(_))
        ));
    }
    let denied = build_ctrl
        .interrupt_agent(
            "/root/build/recovery",
            Some("wake-build"),
            "c-int-eff",
            &cancel,
        )
        .await;
    assert!(
        matches!(denied, Err(SubagentError::InvalidArguments(_))),
        "{denied:?}"
    );
    assert!(
        h.manager.shared.tree.lock().unwrap().nodes_by_session[&rec_sid]
            .inbox
            .has_pending_followup()
    );
    assert!(!h
        .manager
        .store()
        .read_record(&build_sid)
        .unwrap()
        .turn_effects
        .iter()
        .any(|e| e.tool_call_id == "c-int-eff" && e.state == TurnEffectState::Accepted));
    // The rejected operation leaves the command and queued follow-up untouched.
    let tasks_after_interrupt = slot.list_tree_tasks().await.unwrap();
    let rec_task = tasks_after_interrupt
        .iter()
        .find(|t| t.owner_agent_path.as_deref() == Some("/root/build/recovery"))
        .expect("recovery background task must appear in list_tree_tasks");
    assert_eq!(rec_task.owner_session_id.as_deref(), Some(rec_sid.as_str()));
    assert!(
        matches!(rec_task.phase, TaskPhase::Starting | TaskPhase::Running),
        "interrupt_agent must preserve background Bash tasks: {rec_task:?}"
    );
    let rec_task_id = rec_task.id.clone();

    for caller in [&builder_ctrl, &build_ctrl] {
        assert!(caller
            .kill_tree_task(Some(&rec_sid), &rec_task_id)
            .await
            .is_err());
        assert!(caller.cancel_agent(target).await.is_err());
        assert!(caller.terminate_agent(target).await.is_err());
        assert!(caller.shutdown_descendants().await.is_err());
    }
    assert_eq!(
        h.manager.snapshot(&rec_sid).unwrap().status,
        AgentStatus::Running
    );

    // Trusted user stop remains available. The rejected model operation did
    // not cache a receipt, so the same call ID can now interrupt the turn.
    assert_eq!(
        slot.kill_tree_task(Some(&rec_sid), &rec_task_id)
            .await
            .unwrap(),
        tools::KillOutcome::Killed
    );
    let int_res = build_ctrl
        .interrupt_agent(
            "/root/build/recovery",
            Some("wake-build"),
            "c-int-eff",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(int_res.dropped_followups, 1);
    let notice = builder_ctrl.wait_agent(1000, &cancel).await.unwrap();
    assert!(
        notice.message.contains(&queued.message_id) && notice.message.contains("cancelled"),
        "{notice:?}"
    );
    assert_eq!(int_res.previous_status, AgentStatus::Running);
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build/recovery",
        AgentStatus::Interrupted,
    )
    .await;
    let build_rec_after = h.manager.store().read_record(&build_sid).unwrap();
    assert!(build_rec_after.turn_effects.iter().any(|e| {
        e.tool_call_id == "c-int-eff"
            && e.kind == TurnEffectKind::InterruptAgent
            && e.state == TurnEffectState::Accepted
    }));

    // Idempotent retry with same call_id returns previous_status = Running without re-interrupting.
    let retry_int = build_ctrl
        .interrupt_agent(
            "/root/build/recovery",
            Some("wake-build"),
            "c-int-eff",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(retry_int, int_res);

    // Interrupting an evicted/unloaded node returns previous_status without loading actor.
    let mut excl = HashSet::new();
    excl.insert(build_sid.clone());
    excl.insert(rec_sid.clone());
    assert!(h.manager.evict_lru_victim(&excl, &cancel).await.unwrap());
    assert!(!h.manager.snapshot(&builder_sid).unwrap().resident);
    let count_before_unloaded_int = h.created_count.load(Ordering::SeqCst);
    let unloaded_int = slot
        .interrupt_agent("/root/builder", Some("t2"), "c-int-unloaded", &cancel)
        .await
        .unwrap();
    assert_eq!(unloaded_int.previous_status, AgentStatus::Completed);
    assert_eq!(unloaded_int.dropped_followups, 0);
    assert!(!h.manager.snapshot(&builder_sid).unwrap().resident);
    assert_eq!(
        h.created_count.load(Ordering::SeqCst),
        count_before_unloaded_int
    );

    // 3. terminate_agent("/root/build") -> post-order shuts down /root/build/recovery then /root/build.
    let cleanup = slot.terminate_agent("/root/build").await.unwrap();
    assert!(cleanup.is_clean(), "cleanup report errors: {cleanup:?}");
    for sid in [&rec_sid, &build_sid] {
        let snap = h.manager.snapshot(sid).unwrap();
        assert_eq!(snap.status, AgentStatus::Shutdown);
        assert!(!snap.resumable);
        assert!(!snap.resident);
        let persisted = h.manager.store().read_record(sid).unwrap();
        assert_eq!(persisted.status, AgentStatus::Shutdown);
        assert!(!persisted.resumable);
    }
    assert!(matches!(
        slot.send_agent_message(
            "/root/build/recovery",
            "late queue".to_string(),
            AgentMessageMode::Queue,
            Some("t3"),
            "c-send-after-term-q",
            &cancel,
        )
        .await,
        Err(SubagentError::NotResumable(_))
    ));
    assert!(matches!(
        slot.send_agent_message(
            "/root/build/recovery",
            "late note".to_string(),
            AgentMessageMode::Note,
            Some("t3"),
            "c-send-after-term-n",
            &cancel,
        )
        .await,
        Err(SubagentError::NotResumable(_))
    ));
    // A successful spawn records a new side effect on the retrying prompt.
    h.begin_root_checkpoint(3);
    let spawned = slot
        .spawn_agent(
            "build",
            "reuse attempt".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t3"),
            "c-respawn-build",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(spawned.task_name, "/root/build-2");
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build-2",
        AgentStatus::Completed,
    )
    .await;
    let new_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/build-2")
        .unwrap();
    assert_ne!(new_sid, build_sid);
    assert_eq!(h.manager.snapshot(&new_sid).unwrap().task_name, "build-2");

    // 4. Schema v4 transcript read containing AgentMessage + TurnAborted & tree task log page.
    let rec_path = h.manager.snapshot(&rec_sid).unwrap().session_path.unwrap();
    let v4_items = vec![
        ConversationItem::AgentMessage(AgentMessageItem {
            notice_seq: 1,
            message_id: "m-v4-1".to_string(),
            sender_session_id: build_sid.clone(),
            sender_path: "/root/build".to_string(),
            recipient_session_id: rec_sid.clone(),
            recipient_path: "/root/build/recovery".to_string(),
            kind: AgentMessageKind::Followup,
            turn_id: Some("turn-1".to_string()),
            status: None,
            body: "schema v4 agent message".to_string(),
            background_tasks: None,
            truncated: false,
        }),
        ConversationItem::TurnAborted(TurnAbortedItem {
            reason: "interrupted".to_string(),
        }),
    ];
    let mut v4_jsonl = format!("{{\"schema_version\":{}}}\n", chat::JSONL_SCHEMA_VERSION);
    for item in &v4_items {
        v4_jsonl.push_str(&serde_json::to_string(item).unwrap());
        v4_jsonl.push('\n');
    }
    std::fs::write(&rec_path, v4_jsonl).unwrap();

    let parsed = slot.read_transcript("/root/build/recovery").unwrap();
    assert_eq!(parsed.len(), 2);
    assert!(
        matches!(&parsed[0], ConversationItem::AgentMessage(m) if m.body == "schema v4 agent message")
    );
    assert!(matches!(&parsed[1], ConversationItem::TurnAborted(a) if a.reason == "interrupted"));

    // Persisted task snapshot & log page still accessible after terminate_agent unloaded recovery.
    let tasks_after_term = slot.list_tree_tasks().await.unwrap();
    let term_task = tasks_after_term
        .iter()
        .find(|t| t.id == rec_task_id)
        .expect("terminated child task metadata persists");
    assert_eq!(
        term_task.owner_agent_path.as_deref(),
        Some("/root/build/recovery")
    );
    assert_eq!(term_task.phase, TaskPhase::Terminal);
    let page = slot
        .read_tree_task_log_page(Some(&rec_sid), &rec_task_id, 0, 4096)
        .await
        .unwrap();
    assert_eq!(page.task_id, rec_task_id);
    assert!(matches!(
        slot.read_tree_task_log_page(Some(&build_sid), &rec_task_id, 0, 4096)
            .await,
        Err(SubagentError::NotFound)
    ));

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn bg_p0_retirement_closes_admission_before_shutdown_poll() {
    let h = TreeHarness::new(
        1,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("done")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    h.manager
        .spawn_agent(
            &h.root_id,
            "victim",
            "work".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t"),
            "start",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/victim",
        AgentStatus::Completed,
    )
    .await;
    let sid = h
        .manager
        .resolve_target(&h.root_id, "/root/victim")
        .unwrap();
    let bridge = h.child_handles.lock().unwrap()[&sid].bridge().unwrap();
    let mut excluded = Default::default();
    let mut eviction = Box::pin(super::try_evict_one_resident(
        &h.manager.shared,
        &mut excluded,
        &cancel,
        &cancel,
        false,
    ));
    // On this current-thread runtime the detached teardown cannot poll until
    // this task yields. Selection and dispatch must already exclude new work.
    std::future::poll_fn(|cx| {
        assert!(std::future::Future::poll(eviction.as_mut(), cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert!(h.manager.shared.tree.lock().unwrap().runtimes_by_session[&sid].stopping);
    assert!(bridge.tasks.reserve_capacity().is_err());
    assert!(eviction.await.unwrap());
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_eviction_completes_victim_teardown_and_rejects_late_mail() {
    use std::collections::HashSet;

    use tools::AgentControl;

    use crate::session::ShutdownTestHold;
    use crate::subagents::root_control;

    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![
                vec![completed_text_response("pinned-done")],
                vec![completed_text_response("build-done")],
                vec![completed_text_response("replacement-done")],
            ],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let root_ctrl = root_control(&h.manager);

    // Fill cap=2: /root/pinned (older LRU) and /root/build (newer LRU).
    root_ctrl
        .spawn_agent(
            "pinned",
            "pinned work".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "c-spawn-pinned",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/pinned",
        AgentStatus::Completed,
    )
    .await;
    let pinned_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/pinned")
        .unwrap();

    root_ctrl
        .spawn_agent(
            "build",
            "build work".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "c-spawn-build",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();
    assert_eq!(h.manager.resident_subagent_count(), 2);

    // Hold /root/build's shutdown hook and pin /root/pinned via residency_gate so multi-candidate
    // eviction skips busy /root/pinned without blocking and picks /root/build.
    let hold_started = Arc::new(Notify::new());
    let hold_release = Arc::new(Notify::new());
    h.manager.set_child_shutdown_test_hold(
        &build_sid,
        Some(ShutdownTestHold {
            started: Arc::clone(&hold_started),
            release: Arc::clone(&hold_release),
            fail_with: None,
        }),
    );
    let bridge = h.child_handles.lock().unwrap()[&build_sid]
        .bridge()
        .unwrap();
    let build_exit_probe = h.child_handles.lock().unwrap()[&build_sid].actor_exit_probe();
    let pinned_guard = h.manager.pin_residency_for_test(&pinned_sid).unwrap();

    let cancel_spawn = CancellationToken::new();
    let ctrl_spawn = Arc::clone(&root_ctrl);
    let cancel_spawn_task = cancel_spawn.clone();
    let spawn_fut = tokio::spawn(async move {
        ctrl_spawn
            .spawn_agent(
                "replacement",
                "replacement task".to_string(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                "c-spawn-repl-1",
                &cancel_spawn_task,
            )
            .await
    });

    // Wait until /root/build is mid-shutdown inside detached tokio::spawn.
    hold_started.notified().await;

    // Cancel /root's spawn call mid-eviction while concurrently dispatching note to /root/build
    // and checking that multi-candidate eviction skips stopping /root/build and busy /root/pinned.
    cancel_spawn.cancel();
    let cancelled_res = spawn_fut.await.unwrap();
    assert!(matches!(cancelled_res, Err(SubagentError::Cancelled)));

    let late_mail_res = root_ctrl
        .send_agent_message(
            "/root/build",
            "late note behind shutdown".to_string(),
            AgentMessageMode::Note,
            Some("t1"),
            "c-late-note",
            &cancel,
        )
        .await;
    assert!(
        matches!(late_mail_res, Err(SubagentError::ShuttingDown)),
        "late mail behind shutdown must be rejected: {late_mail_res:?}"
    );
    assert!(
        !h.manager
            .evict_lru_victim(&HashSet::new(), &cancel)
            .await
            .unwrap(),
        "both candidates must be skipped (pinned busy + build stopping)"
    );

    // The detached retirement must still exclude launches after its caller leaves.
    let late = foreground_probe(&bridge).await;
    assert!(
        !late.ok && !late.prompt_text.contains("admitted"),
        "{late:?}"
    );
    // Release shutdown hook -> detached task finishes teardown cleanly.
    hold_release.notify_waiters();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !build_exit_probe.exited() || h.manager.snapshot(&build_sid).unwrap().resident {
        assert!(
            tokio::time::Instant::now() < deadline,
            "detached eviction teardown did not finish"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(h.manager.pending_inbox_len(&build_sid), 0);
    assert!(h.manager.snapshot(&build_sid).unwrap().resumable);
    assert_eq!(h.manager.resident_subagent_count(), 1);
    assert_eq!(h.manager.reserved_slots(), 0);

    // Release pin and spawn /root/replacement cleanly with no capacity leak.
    drop(pinned_guard);
    root_ctrl
        .spawn_agent(
            "replacement",
            "replacement task".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "c-spawn-repl-2",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/replacement",
        AgentStatus::Completed,
    )
    .await;
    assert_eq!(h.manager.resident_subagent_count(), 2);

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_view_taint_caps_task_routing_and_stop_failure_retention() {
    use std::collections::HashSet;

    use protocol::ToolCall;
    use tools::{AgentControl, KillOutcome, TaskPhase};

    use crate::session::ShutdownTestHold;
    use crate::subagents::root_control;

    let alpha_started = Arc::new(Notify::new());
    let alpha_release = Arc::new(Notify::new());
    let legacy = Arc::new(Notify::new());
    let release_legacy = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        4,
        WaitBounds {
            min_ms: 10,
            default_ms: 50,
            max_ms: 5_000,
        },
        vec![],
        vec![(
            "default",
            vec![
                // 0: /root/build (starts bg task, then Turn 2 runs list_agents via real ToolBridge)
                vec![
                    ScriptedResponse::Events(vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant(
                                "",
                                vec![ToolCall {
                                    id: "tc-build-bg".to_string(),
                                    name: "bash".to_string(),
                                    arguments: r#"{"command":"echo build-bg && sleep 30","block_until_ms":0}"#.to_string(),
                                }],
                            ),
                        ]),
                    }]),
                    ScriptedResponse::AtRequestStart {
                        started: legacy.clone(),
                        release: release_legacy.clone(),
                        response: Box::new(completed_text_response("build-bg-started")),
                    },
                    ScriptedResponse::Events(vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant(
                                "",
                                vec![ToolCall {
                                    id: "tc-child-list".to_string(),
                                    name: "list_agents".to_string(),
                                    arguments: r#"{"path_prefix":"recovery"}"#.to_string(),
                                }],
                            ),
                        ]),
                    }]),
                    completed_text_response("build-listed-recovery"),
                ],
                // 1: /root/build/recovery
                vec![completed_text_response("recovery-ok")],
                // 2: /root/alpha (Turn 1 ok, Turn 2 gated)
                vec![
                    completed_text_response("alpha-ok"),
                    ScriptedResponse::Gated {
                        started: Arc::clone(&alpha_started),
                        release: Arc::clone(&alpha_release),
                        events: vec![SamplingEvent::Completed {
                            request_id: String::new(),
                            response: ConversationResponse::with_items(vec![
                                ConversationItem::assistant("alpha-turn2", vec![]),
                            ]),
                        }],
                    },
                ],
            ],
        )],
    )
    .await;
    let cancel = CancellationToken::new();
    let root_ctrl = root_control(&h.manager);

    // 1. User prompt 1: rejected spawn, list_agents, wait_agent, and no-op interrupt do NOT add CheckpointTaint.
    h.begin_root_checkpoint(1);
    assert!(matches!(
        root_ctrl
            .spawn_agent(
                "bad",
                "nope".to_string(),
                Some("nonexistent_role"),
                Some(ForkTurns::None),
                None,
                None,
                Some("user-1"),
                "c-bad-role",
                &cancel,
            )
            .await,
        Err(SubagentError::InvalidArguments(_))
    ));
    let _ = root_ctrl.list_agents(None).await.unwrap();
    let _ = root_ctrl.wait_agent(10, &cancel).await.unwrap();
    assert!(
        h.root_handle
            .open_checkpoint_taints()
            .unwrap_or_default()
            .is_empty(),
        "read-only & rejected ops must not taint user checkpoint"
    );

    // Spawn /root/build (accepted) -> checkpoint taint added on prompt 1.
    root_ctrl
        .spawn_agent(
            "build",
            "build work".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("user-1"),
            "c-spawn-build",
            &cancel,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), legacy.notified())
        .await
        .unwrap();
    let sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();
    h.child_handles.lock().unwrap()[&sid]
        .bridge()
        .unwrap()
        .tasks
        .restore_legacy_services_for_test(1);
    release_legacy.notify_one();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let build_sid = h.manager.resolve_target(&h.root_id, "/root/build").unwrap();
    assert!(!root_ctrl.has_open_agents());
    assert!(!h
        .root_handle
        .open_checkpoint_taints()
        .unwrap_or_default()
        .is_empty());

    // A completed turn does not imply that the agent has no active commands.
    h.begin_root_checkpoint(2);
    let denied = root_ctrl
        .interrupt_agent("/root/build", Some("user-2"), "c-noop-user2", &cancel)
        .await;
    assert!(matches!(denied, Err(SubagentError::InvalidArguments(_))));
    assert!(
        h.root_handle
            .open_checkpoint_taints()
            .unwrap_or_default()
            .is_empty(),
        "no-op interrupt must not taint user checkpoint"
    );

    // Spawn /root/build/recovery via /root/build control view and exercise real child `list_agents` tool!
    let build_ctrl = h.manager.control_for_session(&build_sid).unwrap();
    build_ctrl
        .spawn_agent(
            "recovery",
            "rec work".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("wake-build-1"),
            "c-rec-spawn",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build/recovery",
        AgentStatus::Completed,
    )
    .await;
    let rec_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/build/recovery")
        .unwrap();

    root_ctrl
        .send_agent_message(
            "/root/build",
            "call list_agents now".to_string(),
            AgentMessageMode::Queue,
            Some("user-1"),
            "c-build-tool",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/build",
        AgentStatus::Completed,
    )
    .await;
    let build_reqs = h.child_probes.lock().unwrap()["default"][0].captured_requests();
    let build_tool_outputs: String = build_reqs
        .iter()
        .flat_map(|r| r.items.iter())
        .filter_map(|i| match i {
            ConversationItem::ToolResult(tr) => Some(tr.content.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        build_tool_outputs.contains("/root/build/recovery"),
        "child tool call list_agents(recovery) via AgentControlSlot must resolve relative prefix: {build_tool_outputs}"
    );

    // 2. Spawn /root/alpha, verify snapshots(), has_open_agents(), and effective interrupt checkpoint taint.
    root_ctrl
        .spawn_agent(
            "alpha",
            "alpha init".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("user-1"),
            "c-spawn-alpha",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/alpha",
        AgentStatus::Completed,
    )
    .await;
    let alpha_sid = h.manager.resolve_target(&h.root_id, "/root/alpha").unwrap();

    h.begin_root_checkpoint(3);
    root_ctrl
        .send_agent_message(
            "/root/alpha",
            "alpha long work".to_string(),
            AgentMessageMode::Queue,
            Some("user-3"),
            "c-alpha-q",
            &cancel,
        )
        .await
        .unwrap();
    alpha_started.notified().await;
    assert!(root_ctrl.has_open_agents());

    h.begin_root_checkpoint(4);
    let eff_int = root_ctrl
        .interrupt_agent("/root/alpha", Some("user-4"), "c-eff-user4", &cancel)
        .await
        .unwrap();
    assert_eq!(eff_int.previous_status, AgentStatus::Running);
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/alpha",
        AgentStatus::Interrupted,
    )
    .await;
    assert!(
        !h.root_handle
            .open_checkpoint_taints()
            .unwrap_or_default()
            .is_empty(),
        "effective interrupt must taint active user checkpoint"
    );
    assert!(!root_ctrl.has_open_agents());

    let snaps = root_ctrl.snapshots().await.unwrap();
    assert_eq!(
        snaps
            .iter()
            .map(|s| s.canonical_path.as_str())
            .collect::<Vec<_>>(),
        vec![
            "/root",
            "/root/alpha",
            "/root/build",
            "/root/build/recovery"
        ]
    );

    // 3. list_agents must NOT bump LRU!
    let lru_before = (
        h.manager.last_used_seq_for_test(&build_sid),
        h.manager.last_used_seq_for_test(&rec_sid),
        h.manager.last_used_seq_for_test(&alpha_sid),
    );
    let _ = root_ctrl.list_agents(None).await.unwrap();
    let lru_after = (
        h.manager.last_used_seq_for_test(&build_sid),
        h.manager.last_used_seq_for_test(&rec_sid),
        h.manager.last_used_seq_for_test(&alpha_sid),
    );
    assert_eq!(lru_before, lru_after);

    // 4. kill_tree_task routes strictly to owner_session_id.
    let tree_tasks = root_ctrl.list_tree_tasks().await.unwrap();
    let build_task = tree_tasks
        .iter()
        .find(|t| t.owner_agent_path.as_deref() == Some("/root/build"))
        .expect("build background task");
    assert!(matches!(
        build_task.phase,
        TaskPhase::Starting | TaskPhase::Running
    ));
    assert_eq!(
        root_ctrl
            .kill_tree_task(Some(&alpha_sid), &build_task.id)
            .await
            .unwrap(),
        KillOutcome::NotFound
    );
    assert_eq!(
        root_ctrl
            .kill_tree_task(Some(&build_sid), &build_task.id)
            .await
            .unwrap(),
        KillOutcome::Killed
    );

    // 5. read_transcript rejects symlinks and schema_version > chat::JSONL_SCHEMA_VERSION.
    let rec_path = h.manager.snapshot(&rec_sid).unwrap().session_path.unwrap();
    std::fs::write(&rec_path, "{\"schema_version\":5}\n").unwrap();
    assert!(root_ctrl.read_transcript("/root/build/recovery").is_err());

    #[cfg(unix)]
    {
        let linked_transcript = h.manager.store_directory().join("sym-transcript.jsonl");
        std::os::unix::fs::symlink(&rec_path, &linked_transcript).unwrap();
        h.manager
            .set_session_path_for_test(&rec_sid, Some(linked_transcript.display().to_string()));
        assert!(root_ctrl.read_transcript("/root/build/recovery").is_err());
        h.manager
            .set_session_path_for_test(&rec_sid, Some(rec_path));
    }

    // 6. stop_failed retention on evict_lru_victim failure!
    let fail_started = Arc::new(Notify::new());
    let fail_release = Arc::new(Notify::new());
    h.manager.set_child_shutdown_test_hold(
        &rec_sid,
        Some(ShutdownTestHold {
            started: Arc::clone(&fail_started),
            release: Arc::clone(&fail_release),
            fail_with: Some("simulated-evict-stop-failure".to_string()),
        }),
    );
    let mut excl = HashSet::new();
    excl.insert(build_sid.clone());
    excl.insert(alpha_sid.clone());
    let evict_task = {
        let mgr = h.manager.clone();
        let excl_clone = excl.clone();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move { mgr.evict_lru_victim(&excl_clone, &cancel_clone).await })
    };
    fail_started.notified().await;
    fail_release.notify_waiters();
    let evict_err = evict_task.await.unwrap();
    assert!(matches!(evict_err, Err(SubagentError::Runtime(_))));
    assert!(h.manager.snapshot(&rec_sid).unwrap().resident);
    // Second evict attempt skips stop_failed node without blocking.
    assert!(!h.manager.evict_lru_victim(&excl, &cancel).await.unwrap());
    // Clear shutdown failure hold before final cleanup so teardown succeeds.
    h.manager.set_child_shutdown_test_hold(&rec_sid, None);

    // 7. list_agents exceeding 64 KiB returns ResultTooLarge.
    for i in 0..800 {
        let sid = format!("fake-sid-{i:03}");
        let path = format!("/root/long_segment_for_list_cap_check_{i:03}");
        let name = format!("long_segment_for_list_cap_check_{i:03}");
        h.manager
            .insert_fake_resident_for_list_test(sid, path, name, 9000 + i as u64);
    }
    assert!(matches!(
        root_ctrl.list_agents(None).await,
        Err(SubagentError::ResultTooLarge(_))
    ));
    for i in 0..800 {
        let sid = format!("fake-sid-{i:03}");
        let path = format!("/root/long_segment_for_list_cap_check_{i:03}");
        h.manager.remove_fake_resident_for_list_test(&sid, &path);
    }

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminate_agent_with_queued_followup_clears_open_agents() {
    use tools::AgentControl;

    use crate::subagents::root_control;

    let worker_started = Arc::new(Notify::new());
    let worker_release = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                ScriptedResponse::Gated {
                    started: Arc::clone(&worker_started),
                    release: Arc::clone(&worker_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("turn-1-never-finishes", vec![]),
                        ]),
                    }],
                },
                completed_text_response("followup-must-not-run"),
            ]],
        )],
    )
    .await;
    let cancel = CancellationToken::new();
    let root_ctrl = root_control(&h.manager);

    h.begin_root_checkpoint(1);
    root_ctrl
        .spawn_agent(
            "worker",
            "initial long turn".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("user-1"),
            "c-term-q-spawn",
            &cancel,
        )
        .await
        .unwrap();
    worker_started.notified().await;
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();

    let queued = root_ctrl
        .send_agent_message(
            "/root/worker",
            "queued followup while running".to_string(),
            AgentMessageMode::Queue,
            Some("user-1"),
            "c-term-q-msg",
            &cancel,
        )
        .await
        .unwrap();
    assert!(queued.accepted);
    root_ctrl
        .send_agent_message(
            "/root/worker",
            "passive note while running".to_string(),
            AgentMessageMode::Note,
            Some("user-1"),
            "c-term-q-note",
            &cancel,
        )
        .await
        .unwrap();
    assert!(h.manager.pending_inbox_len(&worker_sid) >= 2);
    assert!(root_ctrl.has_open_agents());

    let report = root_ctrl.terminate_agent("/root/worker").await.unwrap();
    assert!(report.is_clean(), "terminate errors: {report:?}");

    let snap = h.manager.snapshot(&worker_sid).unwrap();
    assert_eq!(snap.status, AgentStatus::Shutdown);
    assert!(!snap.resident);
    assert_eq!(h.manager.pending_inbox_len(&worker_sid), 0);
    assert!(!root_ctrl.has_open_agents());

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_reload_and_spawn_exclude_caller_and_target_ancestors_from_eviction() {
    use std::collections::HashSet;

    use tools::AgentControl;

    use crate::subagents::root_control;

    let caller_started = Arc::new(Notify::new());
    let caller_release = Arc::new(Notify::new());
    let dormant_reload_started = Arc::new(Notify::new());
    let dormant_reload_release = Arc::new(Notify::new());

    let h = TreeHarness::new_with_actor_batches(
        3,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![
                // 0: /root/parent
                vec![completed_text_response("parent-ok")],
                // 1: /root/parent/dormant
                vec![completed_text_response("dormant-init-ok")],
                // 2: /root/parent/caller (gated so caller remains Running)
                vec![ScriptedResponse::Gated {
                    started: Arc::clone(&caller_started),
                    release: Arc::clone(&caller_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("caller-ok", vec![]),
                        ]),
                    }],
                }],
                // 3: /root/other
                vec![completed_text_response("other-ok")],
                // 4: reload /root/parent/dormant (gated so it stays Running)
                vec![ScriptedResponse::Gated {
                    started: Arc::clone(&dormant_reload_started),
                    release: Arc::clone(&dormant_reload_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("dormant-reloaded-ok", vec![]),
                        ]),
                    }],
                }],
            ],
        )],
    )
    .await;
    let cancel = CancellationToken::new();
    let root_ctrl = root_control(&h.manager);

    h.begin_root_checkpoint(1);
    root_ctrl
        .spawn_agent(
            "parent",
            "parent init".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("user-1"),
            "c-anc-parent",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/parent",
        AgentStatus::Completed,
    )
    .await;
    let parent_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/parent")
        .unwrap();
    let parent_ctrl = h.manager.control_for_session(&parent_sid).unwrap();

    parent_ctrl
        .spawn_agent(
            "dormant",
            "dormant init".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("p-1"),
            "c-anc-dormant",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/parent/dormant",
        AgentStatus::Completed,
    )
    .await;
    let dormant_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/parent/dormant")
        .unwrap();

    // Evict /root/parent/dormant while keeping /root/parent resident.
    let mut keep_parent = HashSet::new();
    keep_parent.insert(parent_sid.clone());
    assert!(h
        .manager
        .evict_lru_victim(&keep_parent, &cancel)
        .await
        .unwrap());
    assert!(!h.manager.snapshot(&dormant_sid).unwrap().resident);

    // Spawn /root/parent/caller (Running) and then /root/other (Completed, newer LRU than /root/parent).
    parent_ctrl
        .spawn_agent(
            "caller",
            "caller run".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("p-2"),
            "c-anc-caller",
            &cancel,
        )
        .await
        .unwrap();
    caller_started.notified().await;
    let caller_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/parent/caller")
        .unwrap();
    let caller_ctrl = h.manager.control_for_session(&caller_sid).unwrap();

    h.begin_root_checkpoint(2);
    root_ctrl
        .spawn_agent(
            "other",
            "other init".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("user-2"),
            "c-anc-other",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/other",
        AgentStatus::Completed,
    )
    .await;
    let other_sid = h.manager.resolve_target(&h.root_id, "/root/other").unwrap();

    assert!(
        h.manager.last_used_seq_for_test(&parent_sid)
            < h.manager.last_used_seq_for_test(&other_sid),
        "parent must have older last_used_seq than other"
    );

    // Child reload of /root/parent/dormant at 3/3 capacity must exclude /root/parent and evict /root/other.
    let wake = caller_ctrl
        .send_agent_message(
            "/root/parent/dormant",
            "wake dormant".to_string(),
            AgentMessageMode::Queue,
            Some("caller-t1"),
            "c-anc-reload",
            &cancel,
        )
        .await
        .unwrap();
    assert!(wake.accepted);
    dormant_reload_started.notified().await;
    assert!(
        h.manager.snapshot(&parent_sid).unwrap().resident,
        "caller/target ancestor /root/parent must NOT be evicted during reload"
    );
    assert!(
        !h.manager.snapshot(&other_sid).unwrap().resident,
        "unrelated /root/other must be evicted instead of /root/parent"
    );
    assert!(h.manager.snapshot(&dormant_sid).unwrap().resident);

    // Now slots are 3/3 full with {/root/parent (Idle ancestor), /root/parent/caller (Running),
    // /root/parent/dormant (Running)}: child spawn must exclude /root/parent and fail with CapacityExceeded.
    assert!(matches!(
        caller_ctrl
            .spawn_agent(
                "leaf",
                "leaf work".to_string(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("caller-t1"),
                "c-anc-spawn-cap",
                &cancel,
            )
            .await,
        Err(SubagentError::CapacityExceeded)
    ));
    assert!(h.manager.snapshot(&parent_sid).unwrap().resident);

    caller_release.notify_waiters();
    dormant_reload_release.notify_waiters();
    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_noop_interrupt_wakes_waiter_without_error_or_taint() {
    use tools::AgentControl;

    use crate::subagents::root_control;

    let worker_started = Arc::new(Notify::new());
    let worker_release = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![ScriptedResponse::Gated {
                started: Arc::clone(&worker_started),
                release: Arc::clone(&worker_release),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                        "worker-finished-before-cancel",
                        vec![],
                    )]),
                }],
            }]],
        )],
    )
    .await;
    let cancel = CancellationToken::new();
    let root_ctrl = root_control(&h.manager);

    h.begin_root_checkpoint(1);
    root_ctrl
        .spawn_agent(
            "worker",
            "run worker".to_string(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("user-1"),
            "c-ov-spawn",
            &cancel,
        )
        .await
        .unwrap();
    worker_started.notified().await;

    let int_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager.set_interrupt_test_gate(Some(int_gate.clone()));
    h.begin_root_checkpoint(2);

    let ctrl1 = root_ctrl.clone();
    let c_ov1 = cancel.clone();
    let int1_task = tokio::spawn(async move {
        ctrl1
            .interrupt_agent("/root/worker", Some("user-2"), "c-ov-int", &c_ov1)
            .await
    });

    int_gate.entered.notified().await;
    h.manager.set_interrupt_test_gate(None);

    let ctrl2 = root_ctrl.clone();
    let c_ov2 = cancel.clone();
    let int2_task = tokio::spawn(async move {
        ctrl2
            .interrupt_agent("/root/worker", Some("user-2"), "c-ov-int", &c_ov2)
            .await
    });
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert!(
        !int2_task.is_finished(),
        "concurrent overlapping interrupt must wait on OpWaiter"
    );

    // Complete the worker normally before the owner resumes to verify `!still_running`.
    worker_release.notify_waiters();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;

    int_gate.release.notify_waiters();
    let res1 = int1_task.await.unwrap().unwrap();
    let res2 = int2_task.await.unwrap().unwrap();
    assert_eq!(res1.previous_status, AgentStatus::Completed);
    assert_eq!(res2.previous_status, AgentStatus::Completed);

    assert!(
        h.root_handle
            .open_checkpoint_taints()
            .unwrap_or_default()
            .is_empty(),
        "no-op overlapping interrupt must record zero caller taint"
    );

    // Transient ops_table entry was removed cleanly (retrying call_id succeeds without mismatch).
    let res3 = root_ctrl
        .interrupt_agent("/root/worker", Some("user-2"), "c-ov-int", &cancel)
        .await
        .unwrap();
    assert_eq!(res3.previous_status, AgentStatus::Completed);

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    h.root_handle.shutdown_history().await.unwrap();
}

fn make_tool_call(id: &str, name: &str, args: serde_json::Value) -> protocol::ToolCall {
    protocol::ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments: args.to_string(),
    }
}

fn calls_response(calls: Vec<protocol::ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::with_items(vec![ConversationItem::assistant("", calls)]),
    }])
}

async fn prompt_outcome(handle: &SessionHandle, prompt_id: &str, text: &str) -> crate::TurnOutcome {
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle.send(SessionCommand::Prompt {
        prompt_id: prompt_id.to_string(),
        text: text.to_string(),
        route: crate::session::FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
        accepted_to: None,
        client_submission: None,
    });
    tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .expect("prompt completion timeout")
        .expect("prompt channel closed")
}

async fn rewind_outcome(handle: &SessionHandle, target: Option<u64>) -> crate::RewindReport {
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle.send(SessionCommand::Rewind {
        target,
        respond_to: tx,
    });
    tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("rewind completion timeout")
        .expect("rewind channel closed")
}

struct HostTreeFixture {
    _dir: tempfile::TempDir,
    root_path: std::path::PathBuf,
    root_chat: ChatStateHandle,
    root_probe: ScriptedProbe,
    root_handle: Arc<SessionHandle>,
    child_probes: Arc<Mutex<HashMap<String, Vec<ScriptedProbe>>>>,
    child_refs: Arc<Mutex<HashMap<String, SessionRef>>>,
    child_refs_by_path: Arc<Mutex<HashMap<String, SessionRef>>>,
    manager: AgentTreeManager,
}

impl HostTreeFixture {
    async fn new(
        root_scripts: Vec<ScriptedResponse>,
        child_batches: Vec<(&str, Vec<Vec<ScriptedResponse>>)>,
        wiring_fn: impl FnOnce(SessionWiring, std::path::PathBuf) -> SessionWiring,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().to_path_buf();
        let root_path = root_dir.join("root-host.jsonl");
        let root_chat = ChatStateHandle::spawn(root_path.clone(), "sys".into())
            .await
            .unwrap();
        let (root_sampler, root_probe) = scripted_handle(root_scripts);

        let script_queues: Arc<Mutex<HashMap<String, VecDeque<Vec<ScriptedResponse>>>>> =
            Arc::new(Mutex::new(
                child_batches
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), VecDeque::from(v)))
                    .collect(),
            ));
        let child_probes: Arc<Mutex<HashMap<String, Vec<ScriptedProbe>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let child_refs: Arc<Mutex<HashMap<String, SessionRef>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let child_refs_by_path: Arc<Mutex<HashMap<String, SessionRef>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let resolver = ScriptedTestResolver::ok();
        let boot = SubagentBoot::load(root_path.clone(), resolver.as_ref())
            .await
            .unwrap();

        let queues_for_factory = Arc::clone(&script_queues);
        let probes_for_factory = Arc::clone(&child_probes);
        let refs_for_observer = Arc::clone(&child_refs);
        let route = test_route("test-model");
        let base_wiring = SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "test-model",
        ))
        .with_active_route(route.clone())
        .with_route_catalog(vec![route], ThinkingLevel::Medium)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_prepared_subagent_boot(boot)
        .with_max_resident_subagents(8)
        .with_wait_bounds(WaitBounds::default())
        .with_role_catalog(RoleCatalog::builtin())
        .with_child_sampler_factory(move |cfg| {
            let mut map = queues_for_factory.lock().unwrap();
            let next_batch = map
                .get_mut(&cfg.role.name)
                .and_then(VecDeque::pop_front)
                .or_else(|| map.get_mut("default").and_then(VecDeque::pop_front))
                .unwrap_or_else(|| vec![completed_text_response("child-ok")]);
            let (sampler, probe) = scripted_handle(next_batch);
            probes_for_factory
                .lock()
                .unwrap()
                .entry(cfg.role.name.clone())
                .or_default()
                .push(probe);
            sampler
        })
        .with_child_observer(move |child| {
            refs_for_observer
                .lock()
                .unwrap()
                .insert(child.session_id(), child.session_ref());
        });
        let wiring = wiring_fn(base_wiring, root_dir.clone());
        let root_handle = Arc::new(AgentHost::new_session_with_handles(
            root_dir,
            root_sampler,
            root_chat.clone(),
            Arc::new(AtomicPermission::allow_all()),
            wiring,
        ));

        let manager = root_handle
            .cleanup_coordinator()
            .manager()
            .expect("AgentHost must attach AgentTreeManager to TreeCleanupCoordinator");

        Self {
            _dir: dir,
            root_path,
            root_chat,
            root_probe,
            root_handle,
            child_probes,
            child_refs,
            child_refs_by_path,
            manager,
        }
    }

    async fn sync_child_paths(&self) {
        let snaps = self.root_handle.agent_snapshots().await.unwrap();
        let refs = self.child_refs.lock().unwrap().clone();
        let mut by_path = self.child_refs_by_path.lock().unwrap();
        for snap in snaps {
            if let Some(r) = refs.get(&snap.session_id) {
                by_path.insert(snap.canonical_path, r.clone());
            }
        }
    }

    fn child_ref(&self, canonical_path: &str) -> SessionRef {
        self.child_refs_by_path
            .lock()
            .unwrap()
            .get(canonical_path)
            .cloned()
            .unwrap_or_else(|| panic!("missing handle for {canonical_path}"))
    }
}

async fn build_three_level_tree_fixture(
    root_scripts: Vec<ScriptedResponse>,
    a_scripts: Vec<ScriptedResponse>,
    b_scripts: Vec<ScriptedResponse>,
    leaf1_scripts: Vec<ScriptedResponse>,
    leaf2_scripts: Vec<ScriptedResponse>,
) -> HostTreeFixture {
    let mut full_root_scripts = vec![
        calls_response(vec![make_tool_call(
            "call-a",
            "spawn_agent",
            serde_json::json!({
                "task_name": "a",
                "message": "spawn /root/a/leaf1",
                "agent_type": "worker"
            }),
        )]),
        completed_text_response("tree-a-spawned"),
        calls_response(vec![make_tool_call(
            "call-b",
            "spawn_agent",
            serde_json::json!({
                "task_name": "b",
                "message": "spawn /root/b/leaf2",
                "agent_type": "worker"
            }),
        )]),
        completed_text_response("tree-b-spawned"),
    ];
    full_root_scripts.extend(root_scripts);

    let f = HostTreeFixture::new(
        full_root_scripts,
        vec![
            ("worker", vec![a_scripts, b_scripts]),
            ("default", vec![leaf1_scripts, leaf2_scripts]),
        ],
        |w, _| w.with_role_catalog(catalog_with_custom_worker()),
    )
    .await;
    let out_a = prompt_outcome(&f.root_handle, "boot-a", "spawn a").await;
    assert!(
        matches!(out_a, crate::TurnOutcome::Completed { .. }),
        "{out_a:?}"
    );
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/a",
        AgentStatus::Completed,
    )
    .await;
    let out_b = prompt_outcome(&f.root_handle, "boot-b", "spawn b").await;
    assert!(
        matches!(out_b, crate::TurnOutcome::Completed { .. }),
        "{out_b:?}"
    );
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/b",
        AgentStatus::Completed,
    )
    .await;
    f.sync_child_paths().await;
    f
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_order_tree_shutdown_stops_grandchildren_before_children_and_reports_partial_failure_for_retry(
) {
    use crate::session::ShutdownTestHold;

    let leaf1_started = Arc::new(Notify::new());
    let leaf1_release = Arc::new(Notify::new());

    // Scenario 1: 3-level tree with running grandchild (/root/a/leaf1), in-flight spawn,
    // parallel sibling verification, post-order verification, root cleanup last, and independent root failure -> retry -> partial unlink failure -> retry.
    let f1 = build_three_level_tree_fixture(
        vec![],
        vec![
            calls_response(vec![make_tool_call(
                "call-leaf1",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "leaf1",
                    "message": "stay running",
                    "agent_type": "default"
                }),
            )]),
            completed_text_response("a-done"),
        ],
        vec![
            calls_response(vec![make_tool_call(
                "call-leaf2",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "leaf2",
                    "message": "leaf2 finish",
                    "agent_type": "default"
                }),
            )]),
            completed_text_response("b-done"),
        ],
        vec![ScriptedResponse::Gated {
            started: Arc::clone(&leaf1_started),
            release: Arc::clone(&leaf1_release),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                    "leaf1-done",
                    vec![],
                )]),
            }],
        }],
        vec![completed_text_response("leaf2-done")],
    )
    .await;

    leaf1_started.notified().await;
    wait_for_status(
        &f1.manager,
        &f1.root_handle.session_id(),
        "/root/b/leaf2",
        AgentStatus::Completed,
    )
    .await;
    f1.sync_child_paths().await;

    let leaf1_ref = f1.child_ref("/root/a/leaf1");
    let a_ref = f1.child_ref("/root/a");
    let leaf2_ref = f1.child_ref("/root/b/leaf2");

    // Start an in-flight spawn /root/c paused in BeforeTaint so delete() must freeze admissions & cancel/settle it.
    f1.root_handle.rewind_state().unwrap().begin_prompt(2);
    let inflight_gate = SpawnTestGate::new(SpawnPause::BeforeTaint);
    f1.manager.set_test_gate(Some(inflight_gate.clone()));
    let ctrl_c = f1.root_handle.agent_control().unwrap();
    let cancel_c = CancellationToken::new();
    let inflight_task = tokio::spawn(async move {
        ctrl_c
            .spawn_agent(
                "c",
                "blocked".to_string(),
                Some("default"),
                Some(ForkTurns::None),
                None,
                None,
                None,
                "s-c",
                &cancel_c,
            )
            .await
    });
    inflight_gate.entered.notified().await;
    f1.manager.set_test_gate(None);

    // Hold leaf1 & leaf2 shutdowns simultaneously -> sibling subtrees must run in parallel!
    // Hold a & root to assert strict post-order: descendant before ancestor, root last.
    let l1_started = Arc::new(Notify::new());
    let l1_rel = Arc::new(Notify::new());
    let l2_started = Arc::new(Notify::new());
    let l2_rel = Arc::new(Notify::new());
    f1.manager.set_child_shutdown_test_hold(
        leaf1_ref.session_id(),
        Some(ShutdownTestHold {
            started: Arc::clone(&l1_started),
            release: Arc::clone(&l1_rel),
            fail_with: None,
        }),
    );
    f1.manager.set_child_shutdown_test_hold(
        leaf2_ref.session_id(),
        Some(ShutdownTestHold {
            started: Arc::clone(&l2_started),
            release: Arc::clone(&l2_rel),
            fail_with: None,
        }),
    );

    let a_started = Arc::new(Notify::new());
    let a_rel = Arc::new(Notify::new());
    f1.manager.set_child_shutdown_test_hold(
        a_ref.session_id(),
        Some(ShutdownTestHold {
            started: Arc::clone(&a_started),
            release: Arc::clone(&a_rel),
            fail_with: None,
        }),
    );

    let root_started = Arc::new(Notify::new());
    let root_rel = Arc::new(Notify::new());
    f1.root_handle
        .set_shutdown_test_hold(Some(ShutdownTestHold {
            started: Arc::clone(&root_started),
            release: Arc::clone(&root_rel),
            fail_with: Some("injected root cleanup failure".to_string()),
        }));

    // Trigger delete() directly without calling any separate tree-shutdown helper first.
    let del_handle = Arc::clone(&f1.root_handle);
    let delete_task = tokio::spawn(async move { del_handle.delete().await });

    // Both siblings enter shutdown concurrently (before either is released), proving JoinSet parallelism.
    tokio::time::timeout(Duration::from_secs(3), l1_started.notified())
        .await
        .expect("leaf1 shutdown started");
    tokio::time::timeout(Duration::from_secs(3), l2_started.notified())
        .await
        .expect("leaf2 shutdown started in parallel sibling subtree");

    // Admissions are frozen immediately; late spawn fails cleanly and in-flight spawn unblocks!
    let frozen_spawn = f1
        .root_handle
        .agent_control()
        .unwrap()
        .spawn_agent(
            "late",
            "late".to_string(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            None,
            "s-late",
            &CancellationToken::new(),
        )
        .await;
    assert!(
        frozen_spawn.is_err(),
        "admissions must freeze first: {frozen_spawn:?}"
    );

    inflight_gate.release.notify_waiters();
    let inflight_res = tokio::time::timeout(Duration::from_secs(2), inflight_task)
        .await
        .expect("in-flight spawn must unblock on delete")
        .unwrap();
    assert!(
        inflight_res.is_err(),
        "in-flight unaccepted spawn must cancel: {inflight_res:?}"
    );

    // While leaf1 is still held, /root/a and /root must NOT start stopping!
    tokio::select! {
        _ = a_started.notified() => panic!("/root/a stopped before /root/a/leaf1 finished"),
        _ = root_started.notified() => panic!("/root stopped before descendants settled"),
        _ = tokio::time::sleep(Duration::from_millis(40)) => {}
    }

    // Release leaf2 and leaf1 -> then /root/a starts stopping ONLY AFTER leaf1 finishes!
    l2_rel.notify_one();
    l1_rel.notify_one();
    tokio::time::timeout(Duration::from_secs(3), a_started.notified())
        .await
        .expect("/root/a must start shutdown only after /root/a/leaf1 stops");

    // While /root/a is held, /root must NOT enter shutdown!
    tokio::select! {
        _ = root_started.notified() => panic!("/root entered shutdown before /root/a finished"),
        _ = tokio::time::sleep(Duration::from_millis(40)) => {}
    }
    a_rel.notify_one();

    // /root enters shutdown ONLY AFTER all descendants settle!
    tokio::time::timeout(Duration::from_secs(3), root_started.notified())
        .await
        .expect("/root must enter shutdown after descendants");

    // Hold root beyond a caller receipt timeout on shutdown_tree_with_report to test joining in-progress cleanup!
    f1.root_handle
        .set_receipt_timeout_for_test(Duration::from_millis(30));
    let concurrent_report_err = f1.root_handle.shutdown_tree_with_report().await;
    assert!(
        concurrent_report_err.is_err(),
        "short receipt deadline must time out while root cleanup is held: {concurrent_report_err:?}"
    );
    f1.root_handle
        .set_receipt_timeout_for_test(Duration::from_secs(5));

    // Retry joins the single in-progress cleanup (must NOT re-trigger leaf/child stops!).
    let join_handle = Arc::clone(&f1.root_handle);
    let retry_join_task =
        tokio::spawn(async move { join_handle.shutdown_tree_with_report().await });

    // Release root failure -> both delete_task and retry_join_task report /root unconfirmed, zero artifacts deleted!
    root_rel.notify_one();
    let del_err = tokio::time::timeout(Duration::from_secs(3), delete_task)
        .await
        .expect("delete task finish")
        .unwrap()
        .expect_err("root failure must reject delete");
    assert!(
        del_err.contains("/root") || del_err.contains("injected root cleanup failure"),
        "unexpected root delete error: {del_err}"
    );
    let joined_report = tokio::time::timeout(Duration::from_secs(3), retry_join_task)
        .await
        .expect("retry join finish")
        .unwrap()
        .expect("shutdown_tree_with_report returns report");
    assert_eq!(
        joined_report.unconfirmed_agent_paths,
        vec!["/root".to_string()]
    );
    assert!(
        f1.root_path.exists(),
        "root JSONL must NOT be deleted after root failure"
    );
    assert!(
        f1.manager.store_directory().exists(),
        "child directory must NOT be deleted after root failure"
    );

    // Clear root fault, inject partial unlink failure on a child artifact first, then retry delete():
    // Only /root cleanup runs (descendants already confirmed and not re-stopped); child unlink failure stops BEFORE root JSONL!
    let hold2_started = Arc::new(Notify::new());
    let hold2_rel = Arc::new(Notify::new());
    hold2_rel.notify_one();
    f1.root_handle
        .set_shutdown_test_hold(Some(ShutdownTestHold {
            started: hold2_started,
            release: hold2_rel,
            fail_with: None,
        }));
    let failed_child_artifact = f1
        .manager
        .store_directory()
        .join(format!("{}.jsonl", leaf1_ref.session_id()));
    chat::persist_fault::fail_remove_for(failed_child_artifact.clone());
    let retry_partial = f1.root_handle.delete().await;
    assert!(
        retry_partial.is_err(),
        "injected child artifact unlink failure must fail delete: {retry_partial:?}"
    );
    assert!(
        failed_child_artifact.exists(),
        "failed child artifact must remain on disk until retry"
    );
    assert!(
        f1.root_path.exists(),
        "root JSONL must remain on disk until child artifacts finish unlinking"
    );
    // Retry same delete() after partial unlink failure (even though ChatActor exited) -> removes child artifacts first and root JSONL last!
    fn assert_store_deleted_except_lock_anchors(dir: &std::path::Path) {
        if !dir.exists() {
            return;
        }
        let mut stack = vec![dir.to_path_buf()];
        while let Some(cur) = stack.pop() {
            for entry in std::fs::read_dir(&cur).unwrap() {
                let entry = entry.unwrap();
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    assert!(
                        p.file_name()
                            .is_some_and(|n| n.to_string_lossy().ends_with(".jsonl.writer.lock")),
                        "unexpected leftover artifact in store directory after delete: {}",
                        p.display()
                    );
                }
            }
        }
    }
    f1.root_handle
        .delete()
        .await
        .expect("final retry delete must succeed");
    assert!(
        !f1.root_path.exists(),
        "root JSONL must be deleted after final retry"
    );
    assert_store_deleted_except_lock_anchors(f1.manager.store_directory());

    // Scenario 2: Independent leaf failure -> all siblings attempted, ancestor & leaf reported, clear & retry -> only failed paths retried.
    let f2 = build_three_level_tree_fixture(
        vec![],
        vec![
            calls_response(vec![make_tool_call(
                "call-leaf1",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "leaf1",
                    "message": "finish",
                    "agent_type": "default"
                }),
            )]),
            completed_text_response("a-done"),
        ],
        vec![
            calls_response(vec![make_tool_call(
                "call-leaf2",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "leaf2",
                    "message": "finish",
                    "agent_type": "default"
                }),
            )]),
            completed_text_response("b-done"),
        ],
        vec![completed_text_response("leaf1-ok")],
        vec![completed_text_response("leaf2-ok")],
    )
    .await;
    wait_for_status(
        &f2.manager,
        &f2.root_handle.session_id(),
        "/root/a/leaf1",
        AgentStatus::Completed,
    )
    .await;
    wait_for_status(
        &f2.manager,
        &f2.root_handle.session_id(),
        "/root/b/leaf2",
        AgentStatus::Completed,
    )
    .await;
    f2.sync_child_paths().await;
    let f2_leaf1 = f2.child_ref("/root/a/leaf1");
    let f2_leaf2 = f2.child_ref("/root/b/leaf2");
    let f2_b = f2.child_ref("/root/b");
    let l2_probe = f2_leaf2.actor_exit_probe();
    let b_probe = f2_b.actor_exit_probe();

    let l1_fail_rel = Arc::new(Notify::new());
    l1_fail_rel.notify_one();
    f2.manager.set_child_shutdown_test_hold(
        f2_leaf1.session_id(),
        Some(ShutdownTestHold {
            started: Arc::new(Notify::new()),
            release: l1_fail_rel,
            fail_with: Some("leaf1 stop boom".to_string()),
        }),
    );
    let report_leaf_fail = f2.root_handle.shutdown_tree_with_report().await.unwrap();
    assert!(
        report_leaf_fail
            .unconfirmed_agent_paths
            .contains(&"/root/a/leaf1".to_string()),
        "must report /root/a/leaf1: {report_leaf_fail:?}"
    );
    assert!(
        report_leaf_fail
            .unconfirmed_agent_paths
            .contains(&"/root/a".to_string()),
        "must keep ancestor /root/a unconfirmed when leaf1 failed: {report_leaf_fail:?}"
    );
    // Sibling subtree /root/b/leaf2 and /root/b MUST still have been attempted & confirmed!
    assert!(
        !report_leaf_fail
            .unconfirmed_agent_paths
            .contains(&"/root/b/leaf2".to_string())
            && !report_leaf_fail
                .unconfirmed_agent_paths
                .contains(&"/root/b".to_string()),
        "sibling subtree /root/b/* must still confirm: {report_leaf_fail:?}"
    );
    assert!(
        l2_probe.exited() && b_probe.exited(),
        "sibling actors must stop cleanly"
    );
    assert!(f2.root_path.exists() && f2.manager.store_directory().exists());

    // Clear leaf1 fault -> retry delete() on same coordinator confirms /root/a/leaf1 & /root/a and removes all files.
    f2.manager
        .set_child_shutdown_test_hold(f2_leaf1.session_id(), None);
    f2.root_handle
        .delete()
        .await
        .expect("retry after leaf fix must succeed");
    assert!(!f2.root_path.exists());
    assert_store_deleted_except_lock_anchors(f2.manager.store_directory());

    // Scenario 3: Both leaf failure AND root failure injected together -> ALL siblings attempted, BOTH leaf(+ancestor) and /root reported unconfirmed, retry clears & deletes all!
    let f3 = build_three_level_tree_fixture(
        vec![],
        vec![
            calls_response(vec![make_tool_call(
                "call-leaf1",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "leaf1",
                    "message": "finish",
                    "agent_type": "default"
                }),
            )]),
            completed_text_response("a-done"),
        ],
        vec![
            calls_response(vec![make_tool_call(
                "call-leaf2",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "leaf2",
                    "message": "finish",
                    "agent_type": "default"
                }),
            )]),
            completed_text_response("b-done"),
        ],
        vec![completed_text_response("leaf1-ok")],
        vec![completed_text_response("leaf2-ok")],
    )
    .await;
    wait_for_status(
        &f3.manager,
        &f3.root_handle.session_id(),
        "/root/a/leaf1",
        AgentStatus::Completed,
    )
    .await;
    wait_for_status(
        &f3.manager,
        &f3.root_handle.session_id(),
        "/root/b/leaf2",
        AgentStatus::Completed,
    )
    .await;
    f3.sync_child_paths().await;
    let f3_leaf1 = f3.child_ref("/root/a/leaf1");
    let f3_b_probe = f3.child_ref("/root/b").actor_exit_probe();

    let rel_l1 = Arc::new(Notify::new());
    rel_l1.notify_one();
    let rel_root = Arc::new(Notify::new());
    rel_root.notify_one();
    f3.manager.set_child_shutdown_test_hold(
        f3_leaf1.session_id(),
        Some(ShutdownTestHold {
            started: Arc::new(Notify::new()),
            release: rel_l1,
            fail_with: Some("leaf1 fail".to_string()),
        }),
    );
    f3.root_handle
        .set_shutdown_test_hold(Some(ShutdownTestHold {
            started: Arc::new(Notify::new()),
            release: rel_root,
            fail_with: Some("root fail".to_string()),
        }));
    let report_both = f3.root_handle.shutdown_tree_with_report().await.unwrap();
    assert!(report_both
        .unconfirmed_agent_paths
        .contains(&"/root/a/leaf1".to_string()));
    assert!(report_both
        .unconfirmed_agent_paths
        .contains(&"/root/a".to_string()));
    assert!(report_both
        .unconfirmed_agent_paths
        .contains(&"/root".to_string()));
    assert!(
        f3_b_probe.exited(),
        "sibling /root/b must still attempt and confirm"
    );
    assert!(f3.root_path.exists() && f3.manager.store_directory().exists());

    f3.manager
        .set_child_shutdown_test_hold(f3_leaf1.session_id(), None);
    f3.root_handle.set_shutdown_test_hold(None);
    f3.root_handle
        .delete()
        .await
        .expect("retry after clearing both faults succeeds");
    assert!(!f3.root_path.exists());
    assert_store_deleted_except_lock_anchors(f3.manager.store_directory());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewind_refusal_keeps_running_subtree_alive_and_completed_idle_resident_does_not_taint_later_turn(
) {
    let leaf_started = Arc::new(Notify::new());
    let leaf_release = Arc::new(Notify::new());
    let a_started = Arc::new(Notify::new());
    let a_release = Arc::new(Notify::new());

    let f = HostTreeFixture::new(
        vec![
            // Prompt 1: denied spawn_agent (unknown role), list_agents, wait_agent (missing/unused) -> NO taint!
            calls_response(vec![
                make_tool_call(
                    "c-denied-spawn",
                    "spawn_agent",
                    serde_json::json!({
                        "task_name": "nope",
                        "message": "should fail",
                        "agent_type": "unknown_role"
                    }),
                ),
                make_tool_call("c-list", "list_agents", serde_json::json!({})),
                make_tool_call(
                    "c-wait",
                    "wait_agent",
                    serde_json::json!({"timeout_ms": 50}),
                ),
            ]),
            completed_text_response("queries-no-taint"),
            // Prompt 2: active spawn_agent(/root/a) which spawns /root/a/leaf -> TAINTS prompt 2!
            calls_response(vec![make_tool_call(
                "c-spawn-a",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "a",
                    "message": "spawn leaf",
                    "agent_type": "worker"
                }),
            )]),
            completed_text_response("spawned-a"),
            // Prompt 3 (after /root/a & /root/a/leaf complete & remain idle resident): edit foo.rs WITHOUT calling subagent tools.
            calls_response(vec![make_tool_call(
                "c-edit-foo",
                "write_file",
                serde_json::json!({"file_path": "foo.rs", "content": "pub fn v2() {}\n"}),
            )]),
            completed_text_response("edited-foo"),
            // Prompt 4: no-op interrupt on idle /root/a + list_agents + wait_agent -> NO taint!
            calls_response(vec![
                make_tool_call(
                    "c-noop-int",
                    "interrupt_agent",
                    serde_json::json!({"target": "/root/a"}),
                ),
                make_tool_call("c-list-2", "list_agents", serde_json::json!({})),
                make_tool_call(
                    "c-wait-2",
                    "wait_agent",
                    serde_json::json!({"timeout_ms": 50}),
                ),
                make_tool_call(
                    "c-edit-bar",
                    "write_file",
                    serde_json::json!({"file_path": "bar.rs", "content": "pub fn bar() {}\n"}),
                ),
            ]),
            completed_text_response("noop-interrupt-clean"),
        ],
        vec![
            (
                "worker",
                vec![vec![
                    calls_response(vec![make_tool_call(
                        "c-spawn-leaf",
                        "spawn_agent",
                        serde_json::json!({
                            "task_name": "leaf",
                            "message": "hold leaf",
                            "agent_type": "default"
                        }),
                    )]),
                    ScriptedResponse::Gated {
                        started: Arc::clone(&leaf_started),
                        release: Arc::clone(&a_release),
                        events: vec![SamplingEvent::Completed {
                            request_id: String::new(),
                            response: ConversationResponse::with_items(vec![
                                ConversationItem::assistant("a-finished", vec![]),
                            ]),
                        }],
                    },
                ]],
            ),
            (
                "default",
                vec![vec![ScriptedResponse::Gated {
                    started: Arc::clone(&a_started),
                    release: Arc::clone(&leaf_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("leaf-finished", vec![]),
                        ]),
                    }],
                }]],
            ),
        ],
        |w, _| {
            w.with_role_catalog(catalog_with_custom_worker())
                .with_wait_bounds(WaitBounds {
                    min_ms: 50,
                    default_ms: 100,
                    max_ms: 5_000,
                })
        },
    )
    .await;

    // 1. Prompt 1: denied spawn_agent + list_agents + wait_agent -> zero CheckpointTaint::Subagent
    let o1 = prompt_outcome(&f.root_handle, "p1", "try invalid spawn & query").await;
    assert!(matches!(o1, crate::TurnOutcome::Completed { .. }), "{o1:?}");
    let points1 = chat::rewind::load_points(&chat::rewind::rewind_points_path(&f.root_path))
        .await
        .unwrap();
    assert_eq!(points1.len(), 1);
    assert!(
        !points1[0]
            .taints
            .iter()
            .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. })),
        "denied spawn/list/wait must NOT taint prompt 1: {:?}",
        points1[0].taints
    );

    // 2. Prompt 2: active spawn_agent -> taints prompt 2, and /rewind 2 refuses pre-flight while subtree stays running.
    let o2 = prompt_outcome(&f.root_handle, "p2", "spawn running subtree").await;
    assert!(matches!(o2, crate::TurnOutcome::Completed { .. }), "{o2:?}");
    a_started.notified().await;
    leaf_started.notified().await;

    let points2 = chat::rewind::load_points(&chat::rewind::rewind_points_path(&f.root_path))
        .await
        .unwrap();
    assert!(
        points2
            .iter()
            .find(|p| p.prompt_index == 2)
            .expect("prompt 2 point")
            .taints
            .iter()
            .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. })),
        "accepted spawn_agent must taint prompt 2"
    );

    let refused = rewind_outcome(&f.root_handle, Some(2)).await;
    assert!(
        refused.message.contains("Rewind refused"),
        "expected rewind refusal on prompt 2, got: {refused:?}"
    );
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/a",
        AgentStatus::Running,
    )
    .await;
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/a/leaf",
        AgentStatus::Running,
    )
    .await;

    // 3. Release subtree -> both /root/a and /root/a/leaf complete and remain resident + idle.
    leaf_release.notify_waiters();
    a_release.notify_waiters();
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/a/leaf",
        AgentStatus::Completed,
    )
    .await;
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/a",
        AgentStatus::Completed,
    )
    .await;
    let snaps = f.root_handle.agent_snapshots().await.unwrap();
    assert!(
        snaps.iter().any(|s| {
            s.canonical_path == "/root/a" && s.resident && s.status == AgentStatus::Completed
        }),
        "/root/a must be idle completed resident: {snaps:?}"
    );

    // Prompt 3 edits foo.rs WITHOUT calling any subagent tool -> MUST NOT inherit Subagent taint!
    let o3 = prompt_outcome(&f.root_handle, "p3", "edit foo.rs").await;
    assert!(matches!(o3, crate::TurnOutcome::Completed { .. }), "{o3:?}");
    let points3 = chat::rewind::load_points(&chat::rewind::rewind_points_path(&f.root_path))
        .await
        .unwrap();
    let p3_point = points3
        .iter()
        .find(|p| p.prompt_index == 3)
        .expect("prompt 3 point");
    assert!(
        !p3_point
            .taints
            .iter()
            .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. })),
        "idle completed resident must NOT taint later turn (active-only has_open_agents): {:?}",
        p3_point.taints
    );

    // /rewind 3 must succeed while keeping /root/a idle resident!
    let rew3 = rewind_outcome(&f.root_handle, Some(3)).await;
    assert_eq!(rew3.message, "rewound", "rewind 3 must succeed: {rew3:?}");

    // 4. Prompt 4: no-op interrupt on idle /root/a + list_agents + wait_agent -> NO taint, rewind 4 succeeds!
    let o4 = prompt_outcome(&f.root_handle, "p4", "noop interrupt and edit bar.rs").await;
    assert!(matches!(o4, crate::TurnOutcome::Completed { .. }), "{o4:?}");
    let points4 = chat::rewind::load_points(&chat::rewind::rewind_points_path(&f.root_path))
        .await
        .unwrap();
    let last_point = points4.last().unwrap();
    assert!(
        !last_point
            .taints
            .iter()
            .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. })),
        "no-op interrupt + queries on idle child must NOT taint: {:?}",
        last_point.taints
    );
    let rew4 = rewind_outcome(&f.root_handle, Some(last_point.prompt_index)).await;
    assert_eq!(
        rew4.message, "rewound",
        "rewind after noop interrupt must succeed: {rew4:?}"
    );

    // 5. Once /root/a and /root/a/leaf have completed (no open agents), /rewind 2 across the tainted
    //    spawn turn also succeeds with an advisory Subagent taint while keeping /root/a resident.
    let rew2 = rewind_outcome(&f.root_handle, Some(2)).await;
    assert_eq!(
        rew2.message, "rewound",
        "rewind across completed subagent checkpoint 2 must succeed: {rew2:?}"
    );
    assert!(
        rew2.taints
            .iter()
            .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. })),
        "rewind across subagent checkpoint must report advisory taint: {:?}",
        rew2.taints
    );
    let snaps_after = f.root_handle.agent_snapshots().await.unwrap();
    assert!(
        snaps_after.iter().any(|s| {
            s.canonical_path == "/root/a" && s.resident && s.status == AgentStatus::Completed
        }),
        "/root/a must remain idle completed resident after rewind: {snaps_after:?}"
    );

    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewind_across_interrupted_subagent_checkpoint_succeeds_with_advisory_taint() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());

    let f = HostTreeFixture::new(
        vec![
            calls_response(vec![make_tool_call(
                "c-spawn",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "reviewer",
                    "message": "review code",
                    "fork_turns": "none"
                }),
            )]),
            completed_text_response("spawned-reviewer"),
            completed_text_response("clean-after-rewind"),
        ],
        vec![(
            "default",
            vec![vec![ScriptedResponse::Gated {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                        "done",
                        vec![],
                    )]),
                }],
            }]],
        )],
        |w, _| w,
    )
    .await;

    let o1 = prompt_outcome(&f.root_handle, "p1", "spawn reviewer").await;
    assert!(matches!(o1, crate::TurnOutcome::Completed { .. }), "{o1:?}");
    started.notified().await;

    let refused = rewind_outcome(&f.root_handle, Some(1)).await;
    assert!(
        refused.message.contains("Rewind refused"),
        "expected refusal while child is running: {refused:?}"
    );
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/reviewer",
        AgentStatus::Running,
    )
    .await;

    let reviewer_sid = f
        .root_handle
        .agent_snapshots()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.canonical_path == "/root/reviewer")
        .expect("reviewer snapshot")
        .session_id;
    let outcome = f
        .manager
        .cancel_agent_turn(&f.root_handle.session_id(), &reviewer_sid, None)
        .await
        .expect("cancel_agent_turn");
    assert_eq!(outcome, tools::HostCancelOutcome::Confirmed);
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/reviewer",
        AgentStatus::Interrupted,
    )
    .await;
    assert!(!f.manager.has_open_agents());

    // Interrupted can be visible before terminal routing queues the result.
    // Rewind an existing receipt so the truncation assertion exercises it.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let items = f.root_handle.items().await.unwrap();
            if items.iter().any(|item| {
                matches!(item, ConversationItem::AgentMessage(m)
                    if m.sender_session_id == reviewer_sid && m.kind == AgentMessageKind::TurnResult)
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("interrupted reviewer result must reach the parent before rewind");

    let rewound = rewind_outcome(&f.root_handle, Some(1)).await;
    assert_eq!(rewound.message, "rewound", "{rewound:?}");
    assert!(
        rewound
            .taints
            .iter()
            .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. })),
        "expected advisory Subagent taint after rewinding across interrupted child: {:?}",
        rewound.taints
    );
    let snaps = f.root_handle.agent_snapshots().await.unwrap();
    assert!(
        snaps.iter().any(|s| {
            s.canonical_path == "/root/reviewer"
                && s.resident
                && s.status == AgentStatus::Interrupted
        }),
        "/root/reviewer must remain interrupted and resident: {snaps:?}"
    );

    let items_after_rewind = f.root_handle.items().await.unwrap();
    assert!(
        !items_after_rewind
            .iter()
            .any(|item| matches!(item, ConversationItem::User(u) if u.prompt_index == Some(1))),
        "prompt 1 must be truncated after rewind: {items_after_rewind:?}"
    );
    assert!(
        !items_after_rewind
            .iter()
            .any(|item| matches!(item, ConversationItem::AgentMessage(_))),
        "interrupted child TurnResult must not leak into rewound transcript: {items_after_rewind:?}"
    );

    let o2 = prompt_outcome(&f.root_handle, "p2", "clean follow-up after rewind").await;
    assert_eq!(
        o2,
        crate::TurnOutcome::Completed {
            final_text: "clean-after-rewind".into()
        }
    );
    let points_after_p2 =
        chat::rewind::load_points(&chat::rewind::rewind_points_path(&f.root_path))
            .await
            .unwrap();
    let last_point = points_after_p2.last().expect("p2 checkpoint");
    assert!(
        !last_point
            .taints
            .iter()
            .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. })),
        "follow-up turn after interrupted child must not inherit Subagent taint: {:?}",
        last_point.taints
    );

    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_wired_restricted_child_and_grandchild_enforce_tool_scope_and_foreground_only_bash() {
    let mut catalog = RoleCatalog::builtin();
    catalog
        .register(agent::AgentRole {
            name: "fg_delegator".to_string(),
            description: "Can delegate and run foreground bash only; no skills".to_string(),
            instructions: "Respect restricted tool scope.".to_string(),
            allowed_tools: Some(vec![
                "read_file".to_string(),
                "bash".to_string(),
                "spawn_agent".to_string(),
            ]),
            default_model: None,
            default_reasoning_effort: None,
            can_delegate: true,
            can_background_bash: false,
            ..Default::default()
        })
        .unwrap();

    let child_fg_calls = vec![
        calls_response(vec![
            // 1. Denied load_skill -> preflight rejects before LoadSkillTool prepared handler.
            make_tool_call(
                "call-skill",
                "load_skill",
                serde_json::json!({"skill": "review"}),
            ),
            // 2. Foreground bash works cleanly.
            make_tool_call(
                "call-fg",
                "bash",
                serde_json::json!({"command": "echo fg-ok"}),
            ),
            // 3. Immediate background (block_until_ms: 0) rejected.
            make_tool_call(
                "call-bg-0",
                "bash",
                serde_json::json!({"command": "sleep 0.1", "block_until_ms": 0}),
            ),
            // 4. Delayed background (block_until_ms: 50) rejected.
            make_tool_call(
                "call-bg-50",
                "bash",
                serde_json::json!({"command": "sleep 0.1", "block_until_ms": 50}),
            ),
        ]),
        // Spawn grandchild with `default` role (which normally has all tools + background bash) -> inherits restriction!
        calls_response(vec![make_tool_call(
            "call-spawn-gc",
            "spawn_agent",
            serde_json::json!({
                "task_name": "gc",
                "message": "exercise grandchild tools",
                "agent_type": "default",
                "fork_turns": "none"
            }),
        )]),
        completed_text_response("restricted-child-done"),
    ];

    let grandchild_calls = vec![
        calls_response(vec![
            make_tool_call(
                "gc-skill",
                "load_skill",
                serde_json::json!({"skill": "review"}),
            ),
            make_tool_call(
                "gc-fg",
                "bash",
                serde_json::json!({"command": "echo gc-fg-ok"}),
            ),
            make_tool_call(
                "gc-bg-0",
                "bash",
                serde_json::json!({"command": "sleep 0.1", "block_until_ms": 0}),
            ),
            make_tool_call(
                "gc-bg-50",
                "bash",
                serde_json::json!({"command": "sleep 0.1", "block_until_ms": 50}),
            ),
        ]),
        completed_text_response("restricted-gc-done"),
    ];

    let f = HostTreeFixture::new(
        vec![
            calls_response(vec![make_tool_call(
                "root-spawn-worker",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "worker",
                    "message": "run restricted checks",
                    "agent_type": "fg_delegator",
                    "fork_turns": "none"
                }),
            )]),
            completed_text_response("root-spawned-worker"),
        ],
        vec![
            ("fg_delegator", vec![child_fg_calls]),
            ("default", vec![grandchild_calls]),
        ],
        |w, root_dir| {
            // Seed a real project skill so root has `<skill_catalog>` and child's absence proves gating.
            let skill_dir = root_dir.join(".tandrio").join("skills").join("review");
            std::fs::create_dir_all(&skill_dir).unwrap();
            std::fs::write(
                skill_dir.join("SKILL.md"),
                "---\nname: review\ndescription: review skill\n---\nSECRET_SKILL_BODY\n",
            )
            .unwrap();
            w.with_role_catalog(catalog)
                .with_tool_scope(tools::ToolScope::All)
                .with_can_background_bash(true)
        },
    )
    .await;

    let spawn_out = prompt_outcome(&f.root_handle, "p-spawn-worker", "spawn worker").await;
    assert!(
        matches!(spawn_out, crate::TurnOutcome::Completed { .. }),
        "{spawn_out:?}"
    );
    let root_reqs = f.root_probe.captured_requests();
    let root_sys = match root_reqs[0].items.first() {
        Some(ConversationItem::System(s)) => s.content.as_str(),
        other => panic!("root missing system item: {other:?}"),
    };
    assert!(
        root_sys.contains("<skill_catalog>\n") && root_sys.contains("</skill_catalog>"),
        "unrestricted root must see <skill_catalog>"
    );

    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/worker/gc",
        AgentStatus::Completed,
    )
    .await;
    f.sync_child_paths().await;
    let worker_ref = f.child_ref("/root/worker");
    let gc_ref = f.child_ref("/root/worker/gc");

    let child_reqs = f.child_probes.lock().unwrap()["fg_delegator"][0].captured_requests();
    let gc_reqs = f.child_probes.lock().unwrap()["default"][0].captured_requests();
    for (label, req) in [("worker", &child_reqs[0]), ("grandchild", &gc_reqs[0])] {
        let tool_names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(
            !tool_names.contains(&"load_skill"),
            "{label} must omit load_skill: {tool_names:?}"
        );
        assert!(
            !tool_names.contains(&"get_task_output"),
            "{label} must omit get_task_output: {tool_names:?}"
        );
        assert!(
            !tool_names.contains(&"kill_task"),
            "{label} must omit kill_task: {tool_names:?}"
        );
        let bash_spec = req
            .tools
            .iter()
            .find(|t| t.name == "bash")
            .expect("bash tool present");
        assert!(
            bash_spec
                .parameters
                .get("properties")
                .and_then(|p| p.get("block_until_ms"))
                .is_none(),
            "{label} bash schema must omit block_until_ms: {}",
            bash_spec.parameters
        );
        let sys = match req.items.first() {
            Some(ConversationItem::System(s)) => s.content.as_str(),
            other => panic!("{label} missing system item: {other:?}"),
        };
        assert_eq!(
            sys.contains("# Agent Capabilities"),
            tool_names.contains(&"spawn_agent"),
            "{label} delegation guidance must match the child tool scope"
        );
        assert!(
            !sys.contains("<skill_catalog>\n") && !sys.contains("</skill_catalog>"),
            "{label} system prompt must omit <skill_catalog>"
        );
        assert!(
            !sys.contains("SECRET_SKILL_BODY"),
            "{label} must not see skill body"
        );
    }

    assert!(
        f.root_handle.list_tree_tasks().await.unwrap().is_empty(),
        "zero background tasks must be registered"
    );
    assert!(worker_ref.running_tasks().is_empty() && gc_ref.running_tasks().is_empty());

    // Check the actual results returned to each model, including both background modes.
    for (req, prefix, expected) in [
        (&child_reqs[1], "call", "fg-ok"),
        (&gc_reqs[1], "gc", "gc-fg-ok"),
    ] {
        let result = |suffix: &str| {
            let id = format!("{prefix}-{suffix}");
            req.items
                .iter()
                .find_map(|item| match item {
                    ConversationItem::ToolResult(r) if r.tool_call_id == id => Some(r),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing tool result for {id}"))
        };
        let foreground = result("fg");
        assert_eq!(foreground.ok, Some(true), "{}", foreground.content);
        assert!(foreground.content.contains(expected));
        for suffix in ["bg-0", "bg-50"] {
            let rejected = result(suffix);
            assert_eq!(
                rejected.ok,
                Some(false),
                "{prefix}-{suffix}: {}",
                rejected.content
            );
        }
        assert_eq!(result("skill").ok, Some(false));
        assert!(
            !req.items
                .iter()
                .any(|item| format!("{item:?}").contains("SECRET_SKILL_BODY")),
            "denied load_skill must never reach handler or return skill body"
        );
    }

    f.root_handle.shutdown().await.unwrap();
}

async fn root_list_row(h: &TreeHarness) -> tools::AgentListRow {
    // Prompt replies precede the synchronous turn-ended hooks in the actor.
    h.root_handle.items().await.unwrap();
    let list = h
        .manager
        .list_agents(&h.root_id, Some("/root"))
        .await
        .unwrap();
    assert_eq!(list.agents.len(), 1);
    list.agents.into_iter().next().unwrap()
}

fn root_text_delta(text: impl Into<String>) -> SamplingEvent {
    SamplingEvent::TextDelta {
        request_id: String::new(),
        text: text.into(),
    }
}

fn root_sample_error() -> SamplingEvent {
    SamplingEvent::Error {
        request_id: String::new(),
        error: sampler::SamplingError::Transport {
            message: "stream interrupted".into(),
        },
    }
}

#[tokio::test]
async fn terminal_mail_survives_crash_before_routing_and_failed_budget_fallback() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("pre-route result")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager.set_terminal_route_gate(Some(gate.clone()));
    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "work".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t"),
            "spawn",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;
    assert_eq!(h.manager.pending_inbox_len(&h.root_id), 0);
    let reboot = h.reboot_manager().await;
    assert_eq!(reboot.pending_inbox_len(&h.root_id), 1);

    // Remove the envelope from memory without committing either the original
    // result or the fallback. Neither operation may acknowledge the journal.
    let dir = tempfile::tempdir().unwrap();
    let budget = protocol::ContentBudget::new(256, 32 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        dir.path().join("full.jsonl"),
        "sys".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    reboot
        .shared
        .live_handles
        .lock()
        .unwrap()
        .get_mut(&h.root_id)
        .unwrap()
        .session_ref
        .set_chat_for_test(Some(chat));
    let usage = budget.snapshot();
    let reserved = budget
        .try_reserve(0, usage.max_bytes - usage.bytes)
        .unwrap();
    let drainer = reboot.drainer_for_session(&h.root_id);
    assert_eq!(drainer.drain_ready(false, false, "").await.unwrap(), 0);
    assert_eq!(reboot.pending_inbox_len(&h.root_id), 0);
    drop(reserved);
    let retry = h.reboot_manager().await;
    assert_eq!(retry.pending_inbox_len(&h.root_id), 1);
    assert_eq!(
        retry
            .drainer_for_session(&h.root_id)
            .drain_ready(false, false, "")
            .await
            .unwrap(),
        1
    );
    assert!(h
        .root_handle
        .items()
        .await
        .unwrap()
        .iter()
        .any(|row| matches!(row,
        ConversationItem::AgentMessage(m) if m.body == "pre-route result")));
    assert!(h.manager.shared.store.pending_mail().unwrap().is_empty());
    h.manager.set_terminal_route_gate(None);
    gate.release.notify_waiters();
    h.close().await;
}

#[tokio::test]
async fn failed_eviction_reports_stopped_and_uncertain_tasks_separately() {
    let h = TreeHarness::new(
        1,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("done")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "work".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t"),
            "spawn",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;
    let sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let tasks = h.manager.shared.live_handles.lock().unwrap()[&sid]
        .handle
        .as_ref()
        .unwrap()
        .tasks()
        .unwrap();
    let start = || {
        tasks.insert_test_task(
            "cmd",
            Arc::new(Mutex::new(String::new())),
            tools::TaskStatus::Running,
        )
    };
    let stopped = start();
    let uncertain = start();
    let natural = start();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.manager.set_child_shutdown_test_hold(
        &sid,
        Some(crate::session::ShutdownTestHold {
            started: started.clone(),
            release: release.clone(),
            fail_with: Some("partial failure".into()),
        }),
    );
    let mgr = h.manager.clone();
    let evict = tokio::spawn(async move {
        mgr.evict_lru_victim(&Default::default(), &CancellationToken::new())
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    tasks.commit_terminal(
        &stopped,
        tools::TerminationReason::SessionClosed,
        false,
        false,
        None,
    );
    tasks.commit_terminal(
        &natural,
        tools::TerminationReason::Exited(0),
        false,
        false,
        None,
    );
    release.notify_one();
    assert!(evict.await.unwrap().is_err());
    assert!(h.manager.snapshot(&sid).unwrap().resident);
    h.manager.set_child_shutdown_test_hold(&sid, None);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            for row in h.root_handle.items().await.unwrap().iter() {
                if let ConversationItem::AgentMessage(m) = row {
                    if m.kind == AgentMessageKind::Message && m.sender_path == "/root/worker" {
                        assert!(m.body.contains("could not finish unloading"));
                        assert!(m.body.contains(&format!("stopped: {stopped}.")));
                        assert!(m.body.contains(&format!("unconfirmed for {uncertain}.")));
                        assert!(!m.body.contains(&natural));
                        return;
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tasks.commit_terminal(
        &uncertain,
        tools::TerminationReason::SessionClosed,
        false,
        false,
        None,
    );
    h.close().await;
}

#[tokio::test]
async fn reboot_redelivers_unsaved_result_and_deduplicates_committed_history() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("durable-result")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let gate = SpawnTestGate::new(SpawnPause::BeforeTaint);
    h.manager.set_drain_gate_for(&h.root_id, Some(gate.clone()));
    let cancel = CancellationToken::new();
    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "work".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t"),
            "spawn",
            &cancel,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    // Snapshot two crash points: before history append, and after append but
    // before the persisted mailbox entry was removed.
    let reboot = h.reboot_manager().await;
    let retry = h.reboot_manager().await;
    assert_eq!(reboot.pending_inbox_len(&h.root_id), 1);
    let control = reboot.control_for_session(&h.root_id).unwrap();
    let summary = control.wait_agent(100, &cancel).await.unwrap();
    assert!(
        summary.message.contains("/root/worker turn_result"),
        "{summary:?}"
    );
    for manager in [&reboot, &retry] {
        let drainer = manager.drainer_for_session(&h.root_id);
        drainer.drain_ready(false, false, "").await.unwrap();
        assert_eq!(manager.pending_inbox_len(&h.root_id), 0);
    }
    h.manager.set_drain_gate(None);
    gate.release.notify_one();
    assert_eq!(h.reboot_manager().await.pending_inbox_len(&h.root_id), 0);
    let history = h.root_handle.items().await.unwrap();
    assert_eq!(
        history
            .iter()
            .filter(
                |item| matches!(item, ConversationItem::AgentMessage(m) if m.body=="durable-result")
            )
            .count(),
        1
    );
    h.manager.shutdown_descendants().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn root_list_agents_cancelled_sample_replaces_earlier_commit() {
    check_cancelled_root_sample("partial ".into(), "answer").await;
}

#[tokio::test]
async fn root_list_agents_cancelled_sample_keeps_tail_beyond_history_cap() {
    check_cancelled_root_sample("界".repeat(100_000), "REAL_END").await;
}

async fn check_cancelled_root_sample(first_chunk: String, last_chunk: &str) {
    let expected = tools::cap_list_agent_message_tail(&format!("{first_chunk}{last_chunk}"));
    let first = ConversationResponse {
        stop_reason: Some(protocol::StopReason::PauseTurn),
        ..ConversationResponse::assistant("previous sample", vec![])
    };
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![
            ScriptedResponse::Events(vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: first,
            }]),
            ScriptedResponse::PrefixGated {
                prefix: vec![
                    root_text_delta(first_chunk),
                    root_text_delta(last_chunk),
                    SamplingEvent::ReasoningDelta {
                        request_id: String::new(),
                        text: "after text".into(),
                    },
                ],
                started: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
                suffix: vec![],
            },
        ],
        vec![],
    )
    .await;
    let mut events = h.root_handle.subscribe().unwrap();
    let cancel_after_text = async {
        while let Some(event) = events.recv().await {
            if matches!(event, crate::SessionEvent::ReasoningDelta { .. }) {
                let (tx, rx) = tokio::sync::oneshot::channel();
                h.root_handle.send(SessionCommand::Cancel {
                    drop_queue: true,
                    quiet_drop: true,
                    respond_to: tx,
                });
                rx.await.unwrap();
                return;
            }
        }
        panic!("root event stream closed before the sample text arrived");
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            prompt_outcome(&h.root_handle, "cancel", "first"),
            cancel_after_text
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome, crate::TurnOutcome::Cancelled);
    let row = root_list_row(&h).await;
    assert_eq!(row.agent_status, AgentStatus::Interrupted);
    assert_eq!(row.last_turn_id.as_deref(), Some("cancel"));
    assert_eq!(row.truncated, Some(expected.1));
    assert!(row.last_message.as_deref() == Some(expected.0.as_str()));
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn root_list_agents_errored_sample_keeps_utf8_tail_and_resets_next_turn() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![
            ScriptedResponse::Events(vec![
                root_text_delta("discarded"),
                root_text_delta("界".repeat(12000)),
                root_text_delta("END"),
                root_sample_error(),
            ]),
            ScriptedResponse::Events(vec![root_sample_error()]),
        ],
        vec![],
    )
    .await;
    assert!(matches!(
        prompt_outcome(&h.root_handle, "error", "first").await,
        crate::TurnOutcome::Error { .. }
    ));
    let row = root_list_row(&h).await;
    assert_eq!(row.agent_status, AgentStatus::Errored);
    assert_eq!(row.last_turn_id.as_deref(), Some("error"));
    let prefix = tools::LIST_AGENTS_TRUNCATION_PREFIX;
    let kept = (tools::LIST_AGENTS_MAX_MESSAGE_BYTES - prefix.len() - 3) / "界".len();
    assert_eq!(
        row.last_message,
        Some(format!("{prefix}{}END", "界".repeat(kept)))
    );
    assert_eq!(row.truncated, Some(true));
    assert!(matches!(
        prompt_outcome(&h.root_handle, "silent", "second").await,
        crate::TurnOutcome::Error { .. }
    ));
    let row = root_list_row(&h).await;
    assert_eq!(row.last_turn_id.as_deref(), Some("silent"));
    assert_eq!((row.last_message, row.truncated), (None, None));
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn root_list_agents_successful_sample_prefers_last_durable_item() {
    let response = ConversationResponse::with_items(vec![
        ConversationItem::assistant("commentary", vec![]),
        ConversationItem::assistant("final", vec![]),
    ]);
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![ScriptedResponse::Events(vec![
            root_text_delta("streamed preview"),
            SamplingEvent::Completed {
                request_id: String::new(),
                response,
            },
        ])],
        vec![],
    )
    .await;
    assert!(matches!(
        prompt_outcome(&h.root_handle, "done", "finish").await,
        crate::TurnOutcome::Completed { .. }
    ));
    let row = root_list_row(&h).await;
    assert_eq!(row.last_turn_id.as_deref(), Some("done"));
    assert_eq!(row.last_message.as_deref(), Some("final"));
    assert_eq!(row.truncated, Some(false));
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_wired_child_wake_records_agent_turn_effects_without_user_prompt_index_and_tracks_live_root_status(
) {
    let root_turn_started = Arc::new(Notify::new());
    let root_turn_release = Arc::new(Notify::new());
    let cancel_sample_started = Arc::new(Notify::new());
    let peer_running_started = Arc::new(Notify::new());
    let peer_running_release = Arc::new(Notify::new());

    let f = HostTreeFixture::new(
        vec![
            ScriptedResponse::Gated {
                started: Arc::clone(&root_turn_started),
                release: Arc::clone(&root_turn_release),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                        "root-turn-1",
                        vec![],
                    )]),
                }],
            },
            ScriptedResponse::Events(vec![SamplingEvent::Error {
                request_id: String::new(),
                error: sampler::SamplingError::Transport {
                    message: "boom".into(),
                },
            }]),
            ScriptedResponse::Gated {
                started: Arc::clone(&cancel_sample_started),
                release: Arc::new(Notify::new()),
                events: vec![],
            },
        ],
        vec![
            (
                "worker",
                vec![vec![
                    completed_text_response("lead-init-done"),
                    calls_response(vec![
                        // Rejected spawn_agent (unknown role) -> NO mark
                        make_tool_call(
                            "w-bad-spawn",
                            "spawn_agent",
                            serde_json::json!({
                                "task_name": "bad",
                                "message": "nope",
                                "agent_type": "no_such_role"
                            }),
                        ),
                        // Accepted spawn_agent (/root/lead/sub) -> 1 mark
                        make_tool_call(
                            "w-good-spawn",
                            "spawn_agent",
                            serde_json::json!({
                                "task_name": "sub",
                                "message": "do sub work",
                                "agent_type": "default"
                            }),
                        ),
                        // Accepted send_agent_message to /root/peer_idle (note) -> 1 mark
                        make_tool_call(
                            "w-send-note",
                            "send_agent_message",
                            serde_json::json!({
                                "target": "/root/peer_idle",
                                "message": "fyi note",
                                "mode": "note"
                            }),
                        ),
                        // Effective interrupt on /root/lead/peer_running -> 1 mark
                        make_tool_call(
                            "w-int-running",
                            "interrupt_agent",
                            serde_json::json!({"target": "/root/lead/peer_running"}),
                        ),
                        // Rejected sibling interrupt on /root/peer_idle -> NO mark
                        make_tool_call(
                            "w-int-noop",
                            "interrupt_agent",
                            serde_json::json!({"target": "/root/peer_idle"}),
                        ),
                    ]),
                    completed_text_response("lead-wake-done"),
                ]],
            ),
            (
                "default",
                vec![
                    vec![completed_text_response("peer-idle-done")],
                    vec![ScriptedResponse::Gated {
                        started: Arc::clone(&peer_running_started),
                        release: Arc::clone(&peer_running_release),
                        events: vec![SamplingEvent::Completed {
                            request_id: String::new(),
                            response: ConversationResponse::with_items(vec![
                                ConversationItem::assistant("peer-running-done", vec![]),
                            ]),
                        }],
                    }],
                    vec![completed_text_response("lead-sub-done")],
                ],
            ),
        ],
        |w, _| w.with_role_catalog(catalog_with_custom_worker()),
    )
    .await;

    // 1. Live /root status begins Completed, flips to Running mid-turn, back to Completed, Errored on error, and Interrupted on cancel!
    let init_snaps = f.root_handle.agent_snapshots().await.unwrap();
    let init_root = init_snaps
        .iter()
        .find(|s| s.canonical_path == "/root")
        .expect("/root snapshot");
    assert_eq!(init_root.status, AgentStatus::Completed);

    let r1_task = tokio::spawn({
        let h = Arc::clone(&f.root_handle);
        async move { prompt_outcome(&h, "r-p1", "first root prompt").await }
    });
    root_turn_started.notified().await;
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root",
        AgentStatus::Running,
    )
    .await;
    root_turn_release.notify_waiters();
    let r1_out = r1_task.await.unwrap();
    assert!(matches!(r1_out, crate::TurnOutcome::Completed { .. }));
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root",
        AgentStatus::Completed,
    )
    .await;

    let r2_out = prompt_outcome(&f.root_handle, "r-p2", "error root prompt").await;
    assert!(
        matches!(r2_out, crate::TurnOutcome::Error { .. }),
        "{r2_out:?}"
    );
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root",
        AgentStatus::Errored,
    )
    .await;

    let r3_task = tokio::spawn({
        let h = Arc::clone(&f.root_handle);
        async move { prompt_outcome(&h, "r-p3", "cancel root prompt").await }
    });
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root",
        AgentStatus::Running,
    )
    .await;
    // Running is published before the worker persists the user prompt.
    // Cancel during sampling so all three explicit prompts are in history.
    tokio::time::timeout(Duration::from_secs(5), cancel_sample_started.notified())
        .await
        .expect("third root prompt did not reach the sampler");
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
    f.root_handle.send(SessionCommand::Cancel {
        drop_queue: true,
        quiet_drop: true,
        respond_to: cancel_tx,
    });
    let _ = cancel_rx.await;
    let r3_out = r3_task.await.unwrap();
    assert!(
        matches!(r3_out, crate::TurnOutcome::Cancelled),
        "{r3_out:?}"
    );
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root",
        AgentStatus::Interrupted,
    )
    .await;

    // 2. Spawn /root/lead (worker), /root/peer_idle (default), and /root/lead/peer_running (default, gated).
    f.root_handle.rewind_state().unwrap().begin_prompt(4);
    let ctrl = f.root_handle.agent_control().unwrap();
    let cancel = CancellationToken::new();
    ctrl.spawn_agent(
        "lead",
        "init lead".to_string(),
        Some("worker"),
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-lead",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/lead",
        AgentStatus::Completed,
    )
    .await;

    ctrl.spawn_agent(
        "peer_idle",
        "init peer idle".to_string(),
        Some("default"),
        Some(ForkTurns::None),
        None,
        None,
        None,
        "s-pi",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/peer_idle",
        AgentStatus::Completed,
    )
    .await;

    // Keep the accepted interrupt under its actual direct parent. A
    // sibling can receive a note, but may not control the other turn.
    let lead_sid = f
        .manager
        .resolve_target(&f.root_handle.session_id(), "/root/lead")
        .unwrap();
    let lead_ctrl = f.manager.control_for_session(&lead_sid).unwrap();
    lead_ctrl
        .spawn_agent(
            "peer_running",
            "init peer running".to_string(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            None,
            "s-pr",
            &cancel,
        )
        .await
        .unwrap();
    peer_running_started.notified().await;

    // Wake /root/lead with queue -> executes mixed spawn/send/interrupt!
    ctrl.send_agent_message(
        "/root/lead",
        "run child wake turn".to_string(),
        AgentMessageMode::Queue,
        None,
        "wake-lead",
        &cancel,
    )
    .await
    .unwrap();

    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/lead/sub",
        AgentStatus::Completed,
    )
    .await;
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/lead",
        AgentStatus::Completed,
    )
    .await;

    // Verify zero new user prompt_index created by child wake on root!
    let root_items = f.root_chat.items().await.unwrap();
    let user_prompt_count = root_items
        .iter()
        .filter(|i| matches!(i, ConversationItem::User(u) if u.prompt_index.is_some()))
        .count();
    assert_eq!(
        user_prompt_count, 3,
        "only the 3 explicit user prompts may exist on /root"
    );

    // Inspect /root/lead persisted AgentRecord turn_effects:
    // Exactly 3 accepted operations under the wake turn_id (SpawnAgent, SendAgentMessage, InterruptAgent),
    // zero for rejected spawn_agent and zero for sibling interrupt!
    let store = SubagentStore::open(&f.root_path).unwrap();
    let lead_record = store.read_record(&lead_sid).expect("lead record exists");
    // The setup launch used the lead's control outside the wake turn.
    let setup: Vec<_> = lead_record
        .turn_effects
        .iter()
        .filter(|e| e.state == TurnEffectState::Accepted && e.turn_id.is_empty())
        .collect();
    assert_eq!(setup.len(), 1);
    assert_eq!(setup[0].tool_call_id, "s-pr");
    assert_eq!(setup[0].kind, TurnEffectKind::SpawnAgent);
    let accepted: Vec<_> = lead_record
        .turn_effects
        .iter()
        .filter(|e| e.state == TurnEffectState::Accepted && !e.turn_id.is_empty())
        .collect();
    assert_eq!(
        accepted.len(),
        3,
        "expected 3 accepted turn effects, got {accepted:?}"
    );
    assert!(accepted
        .iter()
        .any(|e| e.kind == TurnEffectKind::SpawnAgent));
    assert!(accepted
        .iter()
        .any(|e| e.kind == TurnEffectKind::SendAgentMessage));
    assert!(accepted
        .iter()
        .any(|e| e.kind == TurnEffectKind::InterruptAgent));
    let turn_ids: std::collections::BTreeSet<_> =
        accepted.iter().map(|e| e.turn_id.clone()).collect();
    assert_eq!(
        turn_ids.len(),
        1,
        "all wake effects must share child wake turn_id: {accepted:?}"
    );

    peer_running_release.notify_waiters();
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_wired_new_session_with_max_turns_propagates_limits_shutdown_subagents_and_terminate_agent(
) {
    let dir = tempfile::tempdir().unwrap();
    let root_dir = dir.path().to_path_buf();
    let root_path = root_dir.join("async-root.jsonl");
    let seed_chat = ChatStateHandle::spawn(root_path.clone(), "sys".into())
        .await
        .unwrap();
    drop(seed_chat);

    let resolver = ScriptedTestResolver::ok();
    let route = test_route("test-model");
    let sampler_cfg = crate::sampler_config_from_route(&route, 75).unwrap();
    let (root_sampler, _root_probe) = scripted_handle(vec![
        calls_response(vec![
            make_tool_call(
                "a-spawn-worker",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "worker",
                    "message": "run capped log bash",
                    "agent_type": "worker"
                }),
            ),
            make_tool_call(
                "a-spawn-victim",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "victim",
                    "message": "victim init",
                    "agent_type": "default"
                }),
            ),
        ]),
        completed_text_response("both-spawned"),
        completed_text_response("root-still-live-after-shutdown-subagents"),
    ]);

    let child_refs: Arc<Mutex<HashMap<String, SessionRef>>> = Arc::new(Mutex::new(HashMap::new()));
    let refs_obs = Arc::clone(&child_refs);
    let launched = Arc::new(Notify::new());
    let review = Arc::new(Notify::new());
    let child_batches: Arc<
        Mutex<std::collections::HashMap<String, VecDeque<Vec<ScriptedResponse>>>>,
    > = Arc::new(Mutex::new(std::collections::HashMap::from([
        (
            "worker".to_string(),
            VecDeque::from(vec![vec![
                calls_response(vec![make_tool_call(
                    "c-bg-bash",
                    "bash",
                    serde_json::json!({
                        // The worker must observe the exit before completing.
                        "command": "printf '%01024d' 0",
                        "block_until_ms": 0,
                    }),
                )]),
                ScriptedResponse::AtRequestStart {
                    started: launched.clone(),
                    release: review.clone(),
                    response: Box::new(completed_text_response("worker-bg-launched")),
                },
                completed_text_response("worker-bg-reviewed"),
            ]]),
        ),
        (
            "default".to_string(),
            VecDeque::from(vec![vec![completed_text_response("victim-ok")]]),
        ),
    ])));
    let queues = Arc::clone(&child_batches);
    let custom_bounds = WaitBounds {
        min_ms: 50,
        default_ms: 150,
        max_ms: 2_000,
    };
    let wiring = SessionWiring::new(sampler_cfg.provider_scope.clone())
        .with_active_route(route.clone())
        .with_route_slots(route.clone(), Arc::new(Mutex::new(route.clone())))
        .with_route_catalog(vec![route], ThinkingLevel::Medium)
        .with_sampler_override(root_sampler)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_max_resident_subagents(3)
        .with_role_catalog(catalog_with_custom_worker())
        .with_wait_bounds(custom_bounds)
        .with_task_log_limits(Some(256), Some(512))
        .with_child_sampler_factory(move |cfg| {
            let batch = queues
                .lock()
                .unwrap()
                .get_mut(&cfg.role.name)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| vec![completed_text_response("fallback")]);
            let (s, _p) = scripted_handle(batch);
            s
        })
        .with_child_observer(move |h| {
            refs_obs
                .lock()
                .unwrap()
                .insert(h.session_id(), h.session_ref());
        });

    let root_handle = AgentHost::new_session_with_max_turns(
        root_dir,
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        Some(root_path.clone()),
        Some(12),
        wiring,
    )
    .await
    .expect("async AgentHost::new_session_with_max_turns");

    let root_snap = root_handle.snapshot_for_subagent().await.unwrap();
    assert_eq!(root_snap.reload_spec.wait_bounds, custom_bounds);
    assert_eq!(root_snap.reload_spec.max_resident_subagents, 3);

    let out1 = prompt_outcome(&root_handle, "p-spawn", "spawn children").await;
    assert!(
        matches!(out1, crate::TurnOutcome::Completed { .. }),
        "{out1:?}"
    );

    let manager = root_handle
        .cleanup_coordinator()
        .manager()
        .expect("SubagentBoot auto-loaded and bound");
    tokio::time::timeout(Duration::from_secs(5), launched.notified())
        .await
        .unwrap();
    let worker_sid = manager
        .resolve_target(&root_handle.session_id(), "/root/worker")
        .unwrap();
    // Wait for child's background bash task to finish so log size cap (256 bytes) is observable.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let task_snap = loop {
        let tasks = root_handle.list_tree_tasks().await.unwrap();
        if let Some(t) = tasks
            .iter()
            .find(|t| t.owner_session_id.as_deref() == Some(worker_sid.as_str()))
        {
            if t.phase == tools::TaskPhase::Terminal {
                break t.clone();
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for worker bash task"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    assert!(!task_snap.detached);
    review.notify_one();
    wait_for_status(
        &manager,
        &root_handle.session_id(),
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;
    wait_for_status(
        &manager,
        &root_handle.session_id(),
        "/root/victim",
        AgentStatus::Completed,
    )
    .await;

    let worker_ref = child_refs.lock().unwrap()[&worker_sid].clone();
    let child_snap = worker_ref.snapshot_for_fork().await.unwrap().child_config;
    assert_eq!(child_snap.max_turns, 100);
    assert_eq!(child_snap.reload_spec.max_turns, 100);

    let page = root_handle
        .read_tree_task_log_page(Some(&worker_sid), &task_snap.id, 0, 1024)
        .await
        .unwrap();
    assert!(
        page.total_log_bytes <= 256 && !page.content.is_empty(),
        "child task log limit 256 from SessionWiring must cap 1024B output: {page:?}"
    );

    // Explicit terminate_agent marks /root/victim Shutdown and unloads runtime.
    let term_report = root_handle.terminate_agent("/root/victim").await.unwrap();
    assert!(term_report.is_clean(), "{term_report:?}");
    let snaps = root_handle.agent_snapshots().await.unwrap();
    let victim_snap = snaps
        .iter()
        .find(|s| s.canonical_path == "/root/victim")
        .expect("victim snapshot");
    assert_eq!(victim_snap.status, AgentStatus::Shutdown);
    assert!(!victim_snap.resident);

    // shutdown_subagents() stops remaining descendants while keeping /root live!
    root_handle
        .shutdown_subagents()
        .await
        .expect("shutdown_subagents clean");
    let after_desc_snaps = root_handle.agent_snapshots().await.unwrap();
    assert!(
        after_desc_snaps
            .iter()
            .filter(|s| s.canonical_path != "/root")
            .all(|s| !s.resident),
        "all descendants must be non-resident after shutdown_subagents: {after_desc_snaps:?}"
    );
    let out2 = prompt_outcome(&root_handle, "p-after", "ping live root").await;
    assert_eq!(
        out2,
        crate::TurnOutcome::Completed {
            final_text: "root-still-live-after-shutdown-subagents".into()
        }
    );

    // Follow-up shutdown_tree_with_report stops /root cleanly after DescendantsOnly kept it open.
    let tree_report = root_handle.shutdown_tree_with_report().await.unwrap();
    assert!(tree_report.is_clean(), "{tree_report:?}");
    assert!(root_handle.actor_exit_probe().exited());
}

#[tokio::test]
async fn shutdown_subagents_partial_failure_and_clean_abort_keep_root_and_unstopped_ancestors_usable(
) {
    let leaf_calls = vec![
        calls_response(vec![make_tool_call(
            "call-leaf",
            "spawn_agent",
            serde_json::json!({
                "task_name": "leaf",
                "message": "work under a",
                "fork_turns": "none"
            }),
        )]),
        completed_text_response("a-spawned-leaf"),
        completed_text_response("a-followup-ok"),
    ];
    let root_scripts = vec![
        calls_response(vec![make_tool_call(
            "r-spawn-a",
            "spawn_agent",
            serde_json::json!({
                "task_name": "a",
                "message": "spawn leaf",
                "fork_turns": "none"
            }),
        )]),
        calls_response(vec![make_tool_call(
            "r-spawn-b",
            "spawn_agent",
            serde_json::json!({
                "task_name": "b",
                "message": "quick child",
                "fork_turns": "none"
            }),
        )]),
        completed_text_response("root-tree-ready"),
        calls_response(vec![
            make_tool_call(
                "r-msg-a",
                "send_agent_message",
                serde_json::json!({
                    "target": "/root/a",
                    "mode": "queue",
                    "message": "still alive after leaf failure"
                }),
            ),
            make_tool_call(
                "r-spawn-fresh",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "fresh",
                    "message": "new child after failed shutdown_subagents",
                    "fork_turns": "none"
                }),
            ),
        ]),
        completed_text_response("root-used-a-and-fresh"),
        calls_response(vec![make_tool_call(
            "r-spawn-after-clean",
            "spawn_agent",
            serde_json::json!({
                "task_name": "after_clean",
                "message": "spawned after clean shutdown_subagents",
                "fork_turns": "none"
            }),
        )]),
        completed_text_response("root-spawned-after-clean"),
    ];
    let f = HostTreeFixture::new(
        root_scripts,
        vec![(
            "default",
            vec![
                leaf_calls,
                vec![completed_text_response("b-ok")],
                vec![completed_text_response("leaf-ok")],
                vec![completed_text_response("fresh-ok")],
                vec![completed_text_response("after-clean-ok")],
            ],
        )],
        |w, _| w.with_role_catalog(catalog_with_custom_worker()),
    )
    .await;

    let out1 = prompt_outcome(&f.root_handle, "p1", "build tree").await;
    assert_eq!(
        out1,
        crate::TurnOutcome::Completed {
            final_text: "root-tree-ready".into()
        }
    );

    // Wait until /root/a/leaf and /root/b exist and settle idle before testing shutdown_subagents.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snaps = f.root_handle.agent_snapshots().await.unwrap();
        let leaf_done = snaps
            .iter()
            .any(|s| s.canonical_path == "/root/a/leaf" && s.status == AgentStatus::Completed);
        let b_done = snaps
            .iter()
            .any(|s| s.canonical_path == "/root/b" && s.status == AgentStatus::Completed);
        if leaf_done && b_done {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for tree settle: {snaps:?}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    f.sync_child_paths().await;

    let a_ref = f.child_ref("/root/a");
    let leaf_ref = f.child_ref("/root/a/leaf");
    let b_ref = f.child_ref("/root/b");

    // Fail /root/a/leaf shutdown during DescendantsOnly (shutdown_subagents).
    let leaf_started = Arc::new(tokio::sync::Notify::new());
    let leaf_release = Arc::new(tokio::sync::Notify::new());
    f.manager.set_child_shutdown_test_hold(
        leaf_ref.session_id(),
        Some(crate::session::ShutdownTestHold {
            started: Arc::clone(&leaf_started),
            release: Arc::clone(&leaf_release),
            fail_with: Some("leaf cleanup failed".into()),
        }),
    );
    let rel_task = tokio::spawn({
        let s = Arc::clone(&leaf_started);
        let r = Arc::clone(&leaf_release);
        async move {
            s.notified().await;
            r.notify_one();
        }
    });

    let partial_err = f
        .root_handle
        .shutdown_subagents()
        .await
        .expect_err("partial failure in shutdown_subagents must return Err");
    rel_task.await.unwrap();
    assert!(
        matches!(
            partial_err,
            SubagentError::Runtime(ref msg) if msg.contains("leaf cleanup failed")
        ),
        "{partial_err:?}"
    );

    // /root/b stopped cleanly; /root/a was NOT prematurely marked stopping=true or exited!
    assert!(b_ref.actor_exit_probe().exited());
    assert!(!a_ref.actor_exit_probe().exited());
    assert!(!f.root_handle.actor_exit_probe().exited());

    // /root remains usable AND unstopped ancestor /root/a accepts queued followup & /root can spawn /root/fresh!
    let out2 = prompt_outcome(&f.root_handle, "p2", "use /root/a and spawn /root/fresh").await;
    assert_eq!(
        out2,
        crate::TurnOutcome::Completed {
            final_text: "root-used-a-and-fresh".into()
        }
    );
    let wait_a_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snaps = f.root_handle.agent_snapshots().await.unwrap();
        let a_snap = snaps
            .iter()
            .find(|s| s.canonical_path == "/root/a")
            .unwrap();
        let fresh_snap = snaps.iter().find(|s| s.canonical_path == "/root/fresh");
        if a_snap.status == AgentStatus::Completed
            && fresh_snap.is_some_and(|s| s.status == AgentStatus::Completed)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < wait_a_deadline,
            "timed out waiting for /root/a and /root/fresh to finish: {snaps:?}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    f.sync_child_paths().await;
    let fresh_ref = f.child_ref("/root/fresh");

    // Clear leaf failure and run clean shutdown_subagents() -> stops /root/a/leaf, /root/a, /root/fresh while keeping /root live.
    f.manager
        .set_child_shutdown_test_hold(leaf_ref.session_id(), None);
    f.root_handle
        .shutdown_subagents()
        .await
        .expect("retry shutdown_subagents after clearing hold must succeed");
    assert!(leaf_ref.actor_exit_probe().exited());
    assert!(a_ref.actor_exit_probe().exited());
    assert!(fresh_ref.actor_exit_probe().exited());
    assert!(!f.root_handle.actor_exit_probe().exited());

    // After clean shutdown_subagents(), /root can STILL spawn new agents AND later delete() stops them!
    let out3 = prompt_outcome(&f.root_handle, "p3", "spawn after_clean").await;
    assert_eq!(
        out3,
        crate::TurnOutcome::Completed {
            final_text: "root-spawned-after-clean".into()
        }
    );
    let wait_after = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snaps = f.root_handle.agent_snapshots().await.unwrap();
        if snaps
            .iter()
            .any(|s| s.canonical_path == "/root/after_clean" && s.status == AgentStatus::Completed)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < wait_after);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    f.sync_child_paths().await;
    let after_clean_ref = f.child_ref("/root/after_clean");
    assert!(!after_clean_ref.actor_exit_probe().exited());

    f.root_handle
        .delete()
        .await
        .expect("delete must stop post-clean child and /root");
    assert!(after_clean_ref.actor_exit_probe().exited());
    assert!(f.root_handle.actor_exit_probe().exited());
}

#[tokio::test]
async fn tree_cleanup_coordinator_panic_dirty_join_deadline_and_child_error_attribution() {
    // 1. Worker panic resets inflight via RAII Drop guard so subsequent calls succeed.
    let dir1 = tempfile::tempdir().unwrap();
    let path1 = dir1.path().join("panic.jsonl");
    let (s1, _p1) = scripted_handle(vec![completed_text_response("ok")]);
    let chat1 = ChatStateHandle::spawn(path1, "sys".into()).await.unwrap();
    let h1 = Arc::new(AgentHost::new_session_with_handles(
        dir1.path().to_path_buf(),
        s1,
        chat1,
        Arc::new(AtomicPermission::allow_all()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "test-model",
        ))
        .with_subagents(false),
    ));
    h1.cleanup_coordinator().force_cleanup_panic_for_test();
    let panic_err = h1
        .shutdown_tree_with_report()
        .await
        .expect_err("panicking cleanup worker must fail waiter");
    assert!(panic_err.contains("closed"), "{panic_err}");
    let recovered = h1
        .shutdown_tree_with_report()
        .await
        .expect("after worker panic, inflight guard must clear so retry succeeds");
    assert!(recovered.is_clean());

    // 2. Standalone / non-manager child handle error must NOT attribute "/root".
    let dir2 = tempfile::tempdir().unwrap();
    let path2 = dir2.path().join("child.jsonl");
    let (s2, _p2) = scripted_handle(vec![completed_text_response("ok")]);
    let chat2 = ChatStateHandle::spawn(path2, "sys".into()).await.unwrap();
    let h2 = Arc::new(AgentHost::new_session_with_handles(
        dir2.path().to_path_buf(),
        s2,
        chat2,
        Arc::new(AtomicPermission::allow_all()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "test-model",
        ))
        .with_subagents(false),
    ));
    let h2_started = Arc::new(tokio::sync::Notify::new());
    let h2_release = Arc::new(tokio::sync::Notify::new());
    h2.set_shutdown_test_hold(Some(crate::session::ShutdownTestHold {
        started: Arc::clone(&h2_started),
        release: Arc::clone(&h2_release),
        fail_with: Some("child-boom".into()),
    }));
    let rel2 = tokio::spawn({
        let st = Arc::clone(&h2_started);
        let rl = Arc::clone(&h2_release);
        async move {
            st.notified().await;
            rl.notify_one();
        }
    });
    let h2_report = h2.shutdown_tree_with_report().await.unwrap();
    rel2.await.unwrap();
    assert!(
        h2_report.unconfirmed_agent_paths.is_empty(),
        "non-manager handle must not mislabel /root: {h2_report:?}"
    );
    assert!(
        !h2_report.errors.iter().any(|(p, _)| p == "/root"),
        "non-manager error must not attribute /root: {h2_report:?}"
    );
    assert!(h2_report.errors.iter().any(|(_, m)| m == "child-boom"));
    h2.set_shutdown_test_hold(None);
    assert!(h2.shutdown_tree_with_report().await.unwrap().is_clean());

    // 3. delete() joining an in-flight dirty FullTree fails fast WITHOUT a second cleanup pass.
    let dir3 = tempfile::tempdir().unwrap();
    let path3 = dir3.path().join("dirty-join.jsonl");
    let (s3, _p3) = scripted_handle(vec![completed_text_response("ok")]);
    let chat3 = ChatStateHandle::spawn(path3, "sys".into()).await.unwrap();
    let h3 = Arc::new(AgentHost::new_session_with_handles(
        dir3.path().to_path_buf(),
        s3,
        chat3,
        Arc::new(AtomicPermission::allow_all()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "test-model",
        ))
        .with_subagents(false),
    ));
    let s3_started = Arc::new(tokio::sync::Notify::new());
    let s3_release = Arc::new(tokio::sync::Notify::new());
    h3.set_shutdown_test_hold(Some(crate::session::ShutdownTestHold {
        started: Arc::clone(&s3_started),
        release: Arc::clone(&s3_release),
        fail_with: Some("dirty-fulltree".into()),
    }));
    let h3_full = tokio::spawn({
        let h = Arc::clone(&h3);
        async move { h.shutdown_tree_with_report().await }
    });
    s3_started.notified().await;
    let h3_del = tokio::spawn({
        let h = Arc::clone(&h3);
        async move { h.delete().await }
    });
    tokio::task::yield_now().await;
    // Swap hold to clean BEFORE releasing FullTree; if delete() erroneously ran a second pass it would succeed!
    h3.set_shutdown_test_hold(None);
    s3_release.notify_one();
    let full_res = h3_full.await.unwrap().unwrap();
    assert!(!full_res.is_clean());
    let del_err = h3_del
        .await
        .unwrap()
        .expect_err("delete() joining dirty FullTree must fail without running a second pass");
    assert!(del_err.contains("dirty-fulltree"), "{del_err}");
    assert!(!h3.actor_exit_probe().exited());
    h3.delete()
        .await
        .expect("explicit retry delete after clear must succeed");
    assert!(h3.actor_exit_probe().exited());

    // 4. Single timeout deadline is shared when delete() joins an active DescendantsOnly run.
    let f4 = HostTreeFixture::new(
        vec![
            calls_response(vec![make_tool_call(
                "s4",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "worker",
                    "message": "go",
                    "fork_turns": "none"
                }),
            )]),
            completed_text_response("spawned"),
        ],
        vec![("default", vec![vec![completed_text_response("c-ok")]])],
        |w, _| w.with_role_catalog(catalog_with_custom_worker()),
    )
    .await;
    assert_eq!(
        prompt_outcome(&f4.root_handle, "p1", "go").await,
        crate::TurnOutcome::Completed {
            final_text: "spawned".into()
        }
    );
    let d4 = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snaps = f4.root_handle.agent_snapshots().await.unwrap();
        if snaps
            .iter()
            .any(|s| s.canonical_path == "/root/worker" && s.status == AgentStatus::Completed)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < d4);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    f4.sync_child_paths().await;
    let w4_ref = f4.child_ref("/root/worker");

    let w4_started = Arc::new(tokio::sync::Notify::new());
    let w4_release = Arc::new(tokio::sync::Notify::new());
    f4.manager.set_child_shutdown_test_hold(
        w4_ref.session_id(),
        Some(crate::session::ShutdownTestHold {
            started: Arc::clone(&w4_started),
            release: Arc::clone(&w4_release),
            fail_with: None,
        }),
    );
    let r4_started = Arc::new(tokio::sync::Notify::new());
    let r4_release = Arc::new(tokio::sync::Notify::new());
    f4.root_handle
        .set_shutdown_test_hold(Some(crate::session::ShutdownTestHold {
            started: Arc::clone(&r4_started),
            release: Arc::clone(&r4_release),
            fail_with: None,
        }));
    f4.root_handle
        .set_receipt_timeout_for_test(Duration::from_millis(280));

    let sub_task = tokio::spawn({
        let h = Arc::clone(&f4.root_handle);
        async move { h.shutdown_subagents().await }
    });
    w4_started.notified().await;

    let t0 = tokio::time::Instant::now();
    let del_task = tokio::spawn({
        let h = Arc::clone(&f4.root_handle);
        async move { h.delete().await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    w4_release.notify_one();
    let del_timeout_err = del_task
        .await
        .unwrap()
        .expect_err("must hit shared 280ms budget");
    let elapsed = t0.elapsed();
    assert!(del_timeout_err.contains("timed out"), "{del_timeout_err}");
    assert!(
        elapsed < Duration::from_millis(450),
        "timeout budget must NOT reset across join loop (elapsed={elapsed:?})"
    );
    let _ = sub_task.await;
    f4.root_handle
        .set_receipt_timeout_for_test(Duration::from_secs(5));
    f4.root_handle.set_shutdown_test_hold(None);
    r4_release.notify_waiters();
    f4.root_handle.delete().await.unwrap();
}

#[tokio::test]
async fn rewind_actively_cancels_paused_uncommitted_spawn_and_reopens_admission() {
    let root_scripts = vec![
        completed_text_response("turn-1-ok"),
        calls_response(vec![make_tool_call(
            "post-rw",
            "spawn_agent",
            serde_json::json!({
                "task_name": "post_rewind",
                "message": "hello after rewind",
                "fork_turns": "none"
            }),
        )]),
        completed_text_response("post-rewind-spawned"),
    ];
    let f = HostTreeFixture::new(
        root_scripts,
        vec![(
            "default",
            vec![vec![completed_text_response("child-after")]],
        )],
        |w, _| w.with_role_catalog(catalog_with_custom_worker()),
    )
    .await;

    assert_eq!(
        prompt_outcome(&f.root_handle, "p1", "seed checkpoint 1").await,
        crate::TurnOutcome::Completed {
            final_text: "turn-1-ok".into()
        }
    );

    let gate = SpawnTestGate::new(SpawnPause::BeforeTaint);
    f.manager.set_test_gate(Some(gate.clone()));
    let root_sid = f.root_handle.session_id();
    let mgr = f.manager.clone();
    let spawn_cancel = CancellationToken::new();
    let sc = spawn_cancel.clone();
    let paused_spawn = tokio::spawn(async move {
        mgr.spawn_agent(
            &root_sid,
            "paused_child",
            "should be actively cancelled by rewind".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "rewind-paused-call",
            &sc,
        )
        .await
    });

    gate.entered.notified().await;
    assert!(
        f.manager.has_open_agents(),
        "paused uncommitted spawn holds reservation and open_agents before cancel"
    );

    let t0 = tokio::time::Instant::now();
    let rw = rewind_outcome(&f.root_handle, Some(1)).await;
    let elapsed = t0.elapsed();
    assert_eq!(rw.message, "rewound", "rewind must succeed cleanly: {rw:?}");
    assert!(
        elapsed < Duration::from_secs(2),
        "rewind must actively cancel uncommitted spawn instead of 5s passive poll (elapsed={elapsed:?})"
    );

    let spawn_res = paused_spawn.await.unwrap();
    assert_eq!(spawn_res, Err(SubagentError::ShuttingDown));
    f.manager.set_test_gate(None);
    assert!(!f.manager.has_open_agents());

    // Admission must be reopened to AdmissionMode::Open so subsequent spawns succeed.
    assert_eq!(
        prompt_outcome(&f.root_handle, "p2", "spawn post_rewind").await,
        crate::TurnOutcome::Completed {
            final_text: "post-rewind-spawned".into()
        }
    );
    let d = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snaps = f.root_handle.agent_snapshots().await.unwrap();
        if snaps
            .iter()
            .any(|s| s.canonical_path == "/root/post_rewind" && s.status == AgentStatus::Completed)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < d);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    f.root_handle.delete().await.unwrap();
}

#[tokio::test]
async fn early_aborted_rewind_does_not_orphan_paused_spawn_for_later_shutdown_subagents_or_rewind()
{
    let f = HostTreeFixture::new(
        vec![
            completed_text_response("turn-1-ok"),
            calls_response(vec![make_tool_call(
                "after-early-rw",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "fresh_child",
                    "message": "alive after early rewind + shutdown_subagents",
                    "fork_turns": "none"
                }),
            )]),
            completed_text_response("after-ok"),
        ],
        vec![("default", vec![vec![completed_text_response("child-ok")]])],
        |w, _| w.with_role_catalog(catalog_with_custom_worker()),
    )
    .await;

    assert_eq!(
        prompt_outcome(&f.root_handle, "p1", "seed checkpoint 1").await,
        crate::TurnOutcome::Completed {
            final_text: "turn-1-ok".into()
        }
    );

    // 1. Park an uncommitted spawn holding (Token, T1) at BeforeTaint.
    let gate = SpawnTestGate::new(SpawnPause::BeforeTaint);
    f.manager.set_test_gate(Some(gate.clone()));
    let root_sid = f.root_handle.session_id();
    let mgr = f.manager.clone();
    let spawn_cancel = CancellationToken::new();
    let sc = spawn_cancel.clone();
    let paused_spawn = tokio::spawn(async move {
        mgr.spawn_agent(
            &root_sid,
            "orphaned_candidate",
            "must still cancel on later barrier".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "early-abort-orphan-call",
            &sc,
        )
        .await
    });
    gate.entered.notified().await;

    // 2. Start a /rewind that enters (hooks.close)() barrier, pauses at recheck_hold, then
    // fails at load_points BEFORE calling (hooks.cancel_uncommitted)(), dropping ReopenAdmission.
    let recheck_started = Arc::new(tokio::sync::Notify::new());
    let recheck_release = Arc::new(tokio::sync::Notify::new());
    f.root_handle
        .set_rewind_recheck_hold(Some(crate::session::RewindRecheckHold {
            started: Arc::clone(&recheck_started),
            release: Arc::clone(&recheck_release),
        }));
    let (rw1_tx, rw1_rx) = tokio::sync::oneshot::channel();
    f.root_handle.send(SessionCommand::Rewind {
        target: Some(1),
        respond_to: rw1_tx,
    });
    recheck_started.notified().await;

    let points_path = f.root_handle.rewind_state().unwrap().points_path();
    let original_points_bytes = tokio::fs::read(&points_path).await.unwrap();
    tokio::fs::write(&points_path, b"{corrupt\n").await.unwrap();
    recheck_release.notify_one();

    let rw1 = rw1_rx.await.unwrap();
    assert!(
        rw1.message.contains("rewind history is unavailable"),
        "expected early rewind abort before cancel_uncommitted: {rw1:?}"
    );
    tokio::fs::write(&points_path, &original_points_bytes)
        .await
        .unwrap();
    f.root_handle.set_rewind_recheck_hold(None);
    f.manager.set_test_gate(None);

    // Spawn must still be suspended on T1 (not cancelled by early-aborted rewind).
    tokio::task::yield_now().await;
    assert!(!paused_spawn.is_finished());

    // 3. Subsequent shutdown_subagents() MUST wake & cancel T1 promptly instead of hanging.
    tokio::time::timeout(Duration::from_secs(2), f.root_handle.shutdown_subagents())
        .await
        .expect("shutdown_subagents must not hang on orphaned T1")
        .expect("shutdown_subagents clean after cancelling orphaned spawn");
    assert_eq!(
        paused_spawn.await.unwrap(),
        Err(SubagentError::ShuttingDown)
    );

    // 4. Also verify a second parked spawn + successful /rewind works without deadlock.
    let gate2 = SpawnTestGate::new(SpawnPause::BeforeTaint);
    f.manager.set_test_gate(Some(gate2.clone()));
    let root_sid2 = f.root_handle.session_id();
    let mgr2 = f.manager.clone();
    let sc2 = CancellationToken::new();
    let paused_spawn2 = tokio::spawn({
        let c = sc2.clone();
        async move {
            mgr2.spawn_agent(
                &root_sid2,
                "second_candidate",
                "must cancel on second rewind".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                None,
                "second-rw-call",
                &c,
            )
            .await
        }
    });
    gate2.entered.notified().await;
    // Measure prompt spawn cancellation separately from the durable rewind.
    let check_spawn_cancelled = async {
        let outcome = tokio::time::timeout(Duration::from_secs(2), paused_spawn2)
            .await
            .expect("rewind must promptly cancel the paused spawn")
            .unwrap();
        assert_eq!(outcome, Err(SubagentError::ShuttingDown));
    };
    let (rw2, ()) = tokio::join!(
        rewind_outcome(&f.root_handle, Some(1)),
        check_spawn_cancelled,
    );
    assert_eq!(rw2.message, "rewound", "{rw2:?}");
    f.manager.set_test_gate(None);
    assert!(!f.manager.has_open_agents());

    // /root stays open & usable afterward.
    assert_eq!(
        prompt_outcome(&f.root_handle, "p2", "spawn after recovery").await,
        crate::TurnOutcome::Completed {
            final_text: "after-ok".into()
        }
    );
    let d = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snaps = f.root_handle.agent_snapshots().await.unwrap();
        if snaps
            .iter()
            .any(|s| s.canonical_path == "/root/fresh_child" && s.status == AgentStatus::Completed)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < d);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    f.root_handle.delete().await.unwrap();
}

#[tokio::test]
async fn queue_keeps_active_task_line_until_claimed_and_steer_commits_and_emits() {
    let seg1_started = Arc::new(Notify::new());
    let seg1_release = Arc::new(Notify::new());
    let seg2_started = Arc::new(Notify::new());
    let seg2_release = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        4,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                ScriptedResponse::Gated {
                    started: Arc::clone(&seg1_started),
                    release: Arc::clone(&seg1_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("seg1-done", vec![]),
                        ]),
                    }],
                },
                ScriptedResponse::Gated {
                    started: Arc::clone(&seg2_started),
                    release: Arc::clone(&seg2_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("seg2-done", vec![]),
                        ]),
                    }],
                },
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);

    let spawned = h
        .manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "initial-task-line".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-task-line",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let child_sid = h
        .manager
        .resolve_target(&h.root_id, &spawned.task_name)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), seg1_started.notified())
        .await
        .unwrap();

    let mut events = h.root_handle.subscribe().unwrap();
    while events.try_recv().is_ok() {}

    let queued = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/worker",
            AgentMessageMode::Queue,
            "queued-task-line".into(),
            None,
            "call-queue-task-line",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(queued.accepted);

    assert_eq!(
        h.manager.snapshot(&child_sid).unwrap().task_line.as_deref(),
        Some("initial-task-line")
    );
    assert_eq!(
        h.manager
            .store()
            .read_record(&child_sid)
            .unwrap()
            .snapshot
            .task_line
            .as_deref(),
        Some("initial-task-line")
    );
    while let Ok(ev) = events.try_recv() {
        if let crate::SessionEvent::SubagentUpdated { snapshot } = ev {
            assert_ne!(snapshot.task_line.as_deref(), Some("queued-task-line"));
        }
    }

    seg1_release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), seg2_started.notified())
        .await
        .unwrap();
    assert_eq!(
        h.manager.snapshot(&child_sid).unwrap().task_line.as_deref(),
        Some("queued-task-line")
    );
    assert_eq!(
        h.manager
            .store()
            .read_record(&child_sid)
            .unwrap()
            .snapshot
            .task_line
            .as_deref(),
        Some("queued-task-line")
    );
    async fn wait_task_line_event(
        events: &mut crate::session::SessionEventReceiver,
        sid: &str,
        expected: &str,
    ) -> bool {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match events.recv().await {
                    Some(crate::SessionEvent::SubagentUpdated { snapshot })
                        if snapshot.session_id == sid
                            && snapshot.task_line.as_deref() == Some(expected) =>
                    {
                        return true;
                    }
                    Some(_) => continue,
                    None => return false,
                }
            }
        })
        .await
        .expect("timed out waiting for SubagentUpdated")
    }

    let saw_queued_update = wait_task_line_event(&mut events, &child_sid, "queued-task-line").await;
    assert!(saw_queued_update);

    while events.try_recv().is_ok() {}
    let commit_gate = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    h.manager.set_test_gate(Some(commit_gate.clone()));
    let mgr = h.manager.clone();
    let root_id = h.root_id.clone();
    let steer_task = tokio::spawn(async move {
        mgr.send_agent_message(
            &root_id,
            "/root/worker",
            AgentMessageMode::Steer,
            "steered-task-line".into(),
            None,
            "call-steer-task-line",
            &CancellationToken::new(),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), commit_gate.entered.notified())
        .await
        .unwrap();
    assert_eq!(
        h.manager.snapshot(&child_sid).unwrap().task_line.as_deref(),
        Some("queued-task-line"),
        "steer must not mutate task_line before commit"
    );
    commit_gate.release.notify_waiters();
    h.manager.set_test_gate(None);
    assert!(steer_task.await.unwrap().unwrap().accepted);

    assert_eq!(
        h.manager.snapshot(&child_sid).unwrap().task_line.as_deref(),
        Some("steered-task-line")
    );
    assert_eq!(
        h.manager
            .store()
            .read_record(&child_sid)
            .unwrap()
            .snapshot
            .task_line
            .as_deref(),
        Some("steered-task-line")
    );
    let saw_steered_update =
        wait_task_line_event(&mut events, &child_sid, "steered-task-line").await;
    assert!(saw_steered_update);

    seg2_release.notify_one();
    h.close().await;
}

#[tokio::test]
async fn wake_idle_pre_accept_rollback_restores_prev_task_line() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("first-done")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "initial-task-line".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-wake-rb",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let child_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if h.manager.snapshot(&child_sid).unwrap().status == AgentStatus::Completed {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::task::yield_now().await;
    }

    let gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    h.manager.set_test_gate(Some(gate.clone()));
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let mgr = h.manager.clone();
    let root_id = h.root_id.clone();
    let wake_task = tokio::spawn(async move {
        mgr.send_agent_message(
            &root_id,
            "/root/worker",
            AgentMessageMode::Steer,
            "cancelled-wake-line".into(),
            None,
            "call-wake-rb",
            &task_cancel,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .unwrap();
    cancel.cancel();
    gate.release.notify_waiters();
    h.manager.set_test_gate(None);
    assert_eq!(wake_task.await.unwrap(), Err(SubagentError::Cancelled));

    let snap = h.manager.snapshot(&child_sid).unwrap();
    assert_eq!(snap.status, AgentStatus::Completed);
    assert_eq!(snap.task_line.as_deref(), Some("initial-task-line"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purge_dead_child_runtime_preserves_shutdown_and_wakes_interrupt_waiter() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![
            ("default", vec![completed_text_response("worker-1-done")]),
            ("default", vec![completed_text_response("worker-2-done")]),
        ],
    )
    .await;
    h.begin_root_checkpoint(1);

    // Part 1: Shutdown node must stay Shutdown & !resumable in memory and on disk across purge.
    h.manager
        .spawn_agent(
            &h.root_id,
            "shut_worker",
            "go".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-shut-purge",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let shut_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/shut_worker")
        .unwrap();
    let shut_gen = h.manager.runtime_gen_for_test(&shut_sid).unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/shut_worker",
        AgentStatus::Completed,
    )
    .await;

    let report = h
        .manager
        .terminate_agent("/root/shut_worker")
        .await
        .unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(
        h.manager.snapshot(&shut_sid).unwrap().status,
        AgentStatus::Shutdown
    );
    assert!(!h.manager.snapshot(&shut_sid).unwrap().resumable);

    let settled = h.manager.turn_settled_notify_for_test();
    let notified = settled.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    h.manager
        .purge_dead_child_runtime_for_test(&shut_sid, shut_gen);

    tokio::time::timeout(Duration::from_millis(500), notified)
        .await
        .expect("purge_dead_child_runtime must notify turn_settled");
    let snap = h.manager.snapshot(&shut_sid).unwrap();
    assert_eq!(snap.status, AgentStatus::Shutdown);
    assert!(!snap.resumable);
    assert!(!snap.resident);
    let rec = h.manager.store().read_record(&shut_sid).unwrap();
    assert_eq!(rec.status, AgentStatus::Shutdown);
    assert!(!rec.resumable);
    assert!(!rec.snapshot.resident);

    // Part 2: Waiting interrupt_agent caller wakes immediately when purge_dead_child_runtime runs.
    h.manager
        .spawn_agent(
            &h.root_id,
            "hang_worker",
            "go".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-hang-purge",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let hang_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/hang_worker")
        .unwrap();
    let hang_gen = h.manager.runtime_gen_for_test(&hang_sid).unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/hang_worker",
        AgentStatus::Completed,
    )
    .await;

    let wake_gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    h.manager.set_test_gate(Some(wake_gate.clone()));
    let mgr_send = h.manager.clone();
    let root_send = h.root_id.clone();
    let wake_cancel = CancellationToken::new();
    let wake_cancel_bg = wake_cancel.clone();
    let wake_task = tokio::spawn(async move {
        mgr_send
            .send_agent_message(
                &root_send,
                "/root/hang_worker",
                AgentMessageMode::Queue,
                "paused before submit".into(),
                None,
                "call-wake-hang-purge",
                &wake_cancel_bg,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), wake_gate.entered.notified())
        .await
        .unwrap();
    h.manager.set_test_gate(None);

    let mgr_int = h.manager.clone();
    let root_int = h.root_id.clone();
    let int_task = tokio::spawn(async move {
        mgr_int
            .interrupt_agent(
                &root_int,
                "/root/hang_worker",
                None,
                "call-int-hang-purge",
                &CancellationToken::new(),
            )
            .await
    });
    // Wait until interrupt_agent has entered turn_settled.notified() wait.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !int_task.is_finished(),
        "interrupt_agent should be waiting on turn_settled"
    );

    let removed_handle = h.manager.remove_live_handle_for_test(&hang_sid);
    h.manager
        .purge_dead_child_runtime_for_test(&hang_sid, hang_gen);

    let int_res = tokio::time::timeout(Duration::from_millis(500), int_task)
        .await
        .expect("interrupt_agent must wake when purge_dead_child_runtime notifies turn_settled")
        .unwrap();
    assert!(
        int_res.is_ok(),
        "expected clean interrupt wake, got {int_res:?}"
    );

    wake_cancel.cancel();
    wake_gate.release.notify_waiters();
    let _ = wake_task.await.unwrap();
    if let Some(handle) = removed_handle {
        let _ = handle.shutdown().await;
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ensure_resident_and_pinned_rejects_concurrent_terminate_without_resurrecting_shutdown() {
    let h = TreeHarness::new_with_actor_batches(
        1,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![
                vec![completed_text_response("a-done")],
                vec![completed_text_response("b-done")],
                vec![completed_text_response("a-reloaded-unused")],
            ],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);

    h.manager
        .spawn_agent(
            &h.root_id,
            "a",
            "first".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-a",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let a_sid = h.manager.resolve_target(&h.root_id, "/root/a").unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/a", AgentStatus::Completed).await;

    // Spawning /root/b with max_resident=1 evicts /root/a.
    h.manager
        .spawn_agent(
            &h.root_id,
            "b",
            "evictor".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-b",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/b", AgentStatus::Completed).await;
    assert!(!h.manager.snapshot(&a_sid).unwrap().resident);
    assert!(h.manager.snapshot(&a_sid).unwrap().resumable);

    // Pause reload of /root/a at AfterActorCreated (right after live_handles insert, before commit).
    let reload_gate = SpawnTestGate::new(SpawnPause::AfterActorCreated);
    h.manager.set_test_gate(Some(reload_gate.clone()));

    let mgr_reload = h.manager.clone();
    let a_sid_bg = a_sid.clone();
    let reload_task = tokio::spawn(async move {
        mgr_reload
            .ensure_resident_and_pinned_for_test(&a_sid_bg, &CancellationToken::new())
            .await
    });

    tokio::time::timeout(Duration::from_secs(2), reload_gate.entered.notified())
        .await
        .unwrap();
    h.manager.set_test_gate(None);

    // Concurrently terminate /root/a while reload is in flight.
    let mgr_term = h.manager.clone();
    let term_task = tokio::spawn(async move { mgr_term.terminate_agent("/root/a").await });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if h.manager.snapshot(&a_sid).unwrap().status == AgentStatus::Shutdown {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::task::yield_now().await;
    }

    // Release reload -> must fail cleanly, roll back actor + live_handles + slot_guard, and NOT resurrect Shutdown!
    reload_gate.release.notify_waiters();
    let reload_res = tokio::time::timeout(Duration::from_secs(2), reload_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            reload_res,
            Err(SubagentError::NotResumable(_)) | Err(SubagentError::ShuttingDown)
        ),
        "reload raced with terminate_agent must fail, got {reload_res:?}"
    );
    let term_res = tokio::time::timeout(Duration::from_secs(2), term_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(term_res.is_clean(), "{term_res:?}");

    let snap = h.manager.snapshot(&a_sid).unwrap();
    assert_eq!(snap.status, AgentStatus::Shutdown);
    assert!(!snap.resident);
    assert!(!snap.resumable);

    let rec = h.manager.store().read_record(&a_sid).unwrap();
    assert_eq!(rec.status, AgentStatus::Shutdown);
    assert!(!rec.resumable);
    assert!(!rec.snapshot.resident);

    assert!(!h.manager.has_live_handle_for_test(&a_sid));
    assert_eq!(h.manager.resident_subagent_count(), 0);
    assert_eq!(h.manager.reserved_slots(), 0);
    let reloaded_ref = h
        .child_handles
        .lock()
        .unwrap()
        .get(&a_sid)
        .cloned()
        .unwrap();
    let exit_probe = reloaded_ref.actor_exit_probe();
    let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !exit_probe.exited() {
        assert!(
            tokio::time::Instant::now() < exit_deadline,
            "rolled-back reloaded child actor must exit cleanly"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminate_agent_skips_uncommitted_spawn_placeholder_without_persisting_shutdown_record() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![
            ("default", vec![completed_text_response("parent-done")]),
            ("default", vec![completed_text_response("child-unused")]),
        ],
    )
    .await;
    h.begin_root_checkpoint(1);

    h.manager
        .spawn_agent(
            &h.root_id,
            "parent",
            "go".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-parent",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let parent_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/parent")
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/parent",
        AgentStatus::Completed,
    )
    .await;

    // Pause child spawn right after inserting uncommitted node into nodes_by_session (ReservedPlaceholder).
    let spawn_gate = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    h.manager.set_test_gate(Some(spawn_gate.clone()));
    let mgr_child = h.manager.clone();
    let parent_bg = parent_sid.clone();
    let child_task = tokio::spawn(async move {
        mgr_child
            .spawn_agent(
                &parent_bg,
                "uncommitted",
                "should not commit".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                None,
                "call-spawn-uncommitted",
                &CancellationToken::new(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), spawn_gate.entered.notified())
        .await
        .unwrap();
    h.manager.set_test_gate(None);

    // Terminate /root/parent while /root/parent/uncommitted is still an uncommitted placeholder.
    let report = h.manager.terminate_agent("/root/parent").await.unwrap();
    assert!(report.is_clean(), "{report:?}");

    // The uncommitted child's PendingInit record on disk must NOT have been overwritten to Shutdown!
    let agent_meta_sids = || -> Vec<String> {
        h.manager
            .store()
            .list_meta_paths()
            .unwrap()
            .into_iter()
            .filter_map(|p| {
                let fname = p.file_name()?.to_str()?;
                if fname.ends_with(".jsonl.meta.json") {
                    None
                } else {
                    fname.strip_suffix(".meta.json").map(str::to_string)
                }
            })
            .collect()
    };
    let meta_sids = agent_meta_sids();
    assert_eq!(
        meta_sids.len(),
        2,
        "unexpected agent meta files: {meta_sids:?}"
    );
    for sid in meta_sids {
        let rec = h.manager.store().read_record(&sid).unwrap();
        if sid == parent_sid {
            assert_eq!(rec.status, AgentStatus::Shutdown);
        } else {
            assert_eq!(
                rec.status,
                AgentStatus::PendingInit,
                "terminate_agent must skip uncommitted placeholder node"
            );
        }
    }

    // Release spawn -> sees parent is Shutdown, rolls back cleanly with zero orphaned records on disk.
    spawn_gate.release.notify_waiters();
    let child_res = tokio::time::timeout(Duration::from_secs(2), child_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        child_res.is_err(),
        "child spawn of terminated parent must fail: {child_res:?}"
    );

    let remaining = agent_meta_sids();
    assert_eq!(
        remaining.len(),
        1,
        "no orphaned Shutdown record may remain: {remaining:?}"
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_unstarted_turn_and_missing_target_ref_handoff_notify_and_emit_status() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("first-done")])],
    )
    .await;
    h.begin_root_checkpoint(1);

    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "initial".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-handoff-rb",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;

    // Case 1: rollback_or_handoff_idle_send -> rollback_unstarted_turn notifies turn_settled.
    let gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    h.manager.set_test_gate(Some(gate.clone()));
    let cancel1 = CancellationToken::new();
    let cancel1_bg = cancel1.clone();
    let mgr1 = h.manager.clone();
    let root1 = h.root_id.clone();
    let wake1 = tokio::spawn(async move {
        mgr1.send_agent_message(
            &root1,
            "/root/worker",
            AgentMessageMode::Queue,
            "wake-1".into(),
            None,
            "call-wake-1-rb",
            &cancel1_bg,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .unwrap();
    h.manager.set_test_gate(None);

    let settled = h.manager.turn_settled_notify_for_test();
    let notified1 = settled.notified();
    tokio::pin!(notified1);
    notified1.as_mut().enable();

    cancel1.cancel();
    gate.release.notify_waiters();
    assert_eq!(wake1.await.unwrap(), Err(SubagentError::Cancelled));
    tokio::time::timeout(Duration::from_millis(500), notified1)
        .await
        .expect("rollback_unstarted_turn must notify turn_settled");
    assert_eq!(
        h.manager.snapshot(&worker_sid).unwrap().status,
        AgentStatus::Completed
    );

    // Case 2: dispatch_handoff_wake with missing target_ref restores status, notifies turn_settled,
    // and emits SubagentUpdated so observers don't stay stuck on Running.
    let gate2 = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    h.manager.set_test_gate(Some(gate2.clone()));
    let cancel2 = CancellationToken::new();
    let cancel2_bg = cancel2.clone();
    let mgr2 = h.manager.clone();
    let root2 = h.root_id.clone();
    let wake2 = tokio::spawn(async move {
        mgr2.send_agent_message(
            &root2,
            "/root/worker",
            AgentMessageMode::Queue,
            "wake-2".into(),
            None,
            "call-wake-2-handoff",
            &cancel2_bg,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), gate2.entered.notified())
        .await
        .unwrap();
    h.manager.set_test_gate(None);

    // Enqueue a second message while worker is Running so wake2's rollback hands off to dispatch_handoff_wake.
    let queued = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/worker",
            AgentMessageMode::Queue,
            "queued-handoff".into(),
            None,
            "call-wake-3-queued",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(queued.accepted);

    let mut events = h.root_handle.subscribe().unwrap();
    let notified2 = settled.notified();
    tokio::pin!(notified2);
    notified2.as_mut().enable();

    let removed_handle = h.manager.remove_live_handle_for_test(&worker_sid);
    cancel2.cancel();
    gate2.release.notify_waiters();
    assert_eq!(wake2.await.unwrap(), Err(SubagentError::Cancelled));

    tokio::time::timeout(Duration::from_millis(500), notified2)
        .await
        .expect("dispatch_handoff_wake missing target_ref rollback must notify turn_settled");
    let saw_restored_event = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Some(crate::SessionEvent::SubagentUpdated { snapshot })
                    if snapshot.session_id == worker_sid
                        && snapshot.status == AgentStatus::Completed =>
                {
                    return true;
                }
                Some(_) => continue,
                None => return false,
            }
        }
    })
    .await
    .expect("timed out waiting for SubagentUpdated after dispatch_handoff_wake rollback");
    assert!(saw_restored_event);
    assert_eq!(
        h.manager.snapshot(&worker_sid).unwrap().status,
        AgentStatus::Completed
    );
    if let Some(handle) = removed_handle {
        let _ = handle.shutdown().await;
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persist_shutdown_node_write_failure_adds_path_to_unconfirmed_agent_paths() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("done")])],
    )
    .await;
    h.begin_root_checkpoint(1);

    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "go".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-persist-err",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;
    // Wait for background route_turn_terminal_shared record write to settle before corrupting .meta.json.
    let store = SubagentStore::open(h.root_handle.session_path()).unwrap();
    let settle_dl = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if store.read_record(&worker_sid).unwrap().status == AgentStatus::Completed {
            break;
        }
        assert!(tokio::time::Instant::now() < settle_dl);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Corrupt the persisted record on disk so write_record fails during persist_shutdown_node.
    let meta_path = h
        .manager
        .store_directory()
        .join(format!("{worker_sid}.meta.json"));
    std::fs::write(&meta_path, b"not-valid-json").unwrap();

    let report = h.manager.terminate_agent("/root/worker").await.unwrap();
    assert!(
        report.errors.iter().any(|(path, _)| path == "/root/worker"),
        "expected write failure error for /root/worker: {report:?}"
    );
    assert!(
        report
            .unconfirmed_agent_paths
            .contains(&"/root/worker".to_string()),
        "write_record failure in persist_shutdown_node must add path to unconfirmed_agent_paths: {report:?}"
    );

    // Clean up corrupt file before teardown.
    let _ = std::fs::remove_file(&meta_path);
    h.close().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_tree_tasks_rejects_symlinked_session_path_escaping_store() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("done")])],
    )
    .await;
    h.begin_root_checkpoint(1);

    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "go".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-spawn-sym-tasks",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;

    // Terminate /root/worker so it is unloaded and list_tree_tasks hits the disk fallback.
    let term = h.manager.terminate_agent("/root/worker").await.unwrap();
    assert!(term.is_clean(), "{term:?}");

    // Create an outside directory with a fake persisted task and symlink a directory inside store to it.
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_tx = outside_dir.path().join("escape.jsonl");
    std::fs::write(&outside_tx, "{\"schema_version\":4}\n").unwrap();
    let outside_tasks_dir = tools::task_dir_for(&outside_tx);
    std::fs::create_dir_all(&outside_tasks_dir).unwrap();
    let fake_meta = tools::task_logs::PersistedTasksMeta {
        tasks: vec![tools::TaskRecordSnapshot {
            provenance: None,
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: "evil-task".to_string(),
            tool_call_id: None,
            owner_session_id: None,
            owner_agent_path: None,
            command: "echo pwn".to_string(),
            description: None,
            cwd: None,
            started_at_ms: 1,
            finished_at_ms: Some(2),
            phase: tools::TaskPhase::Terminal,
            termination: Some(tools::TerminationReason::Exited(0)),
            cleanup_unconfirmed: false,
            output_drain_incomplete: false,
            log_availability: tools::LogAvailability::Available,
            output_bytes: 0,
            tail_preview: String::new(),
            delivery: None,
            needs_model_delivery: false,
            origin_branch_active: true,
        }],
    };
    std::fs::write(
        tools::tasks_meta_path_for(&outside_tx),
        serde_json::to_vec(&fake_meta).unwrap(),
    )
    .unwrap();

    let sym_dir = h.manager.store_directory().join("symdir");
    std::os::unix::fs::symlink(outside_dir.path(), &sym_dir).unwrap();
    let escaped_session_path = sym_dir.join("escape.jsonl");
    h.manager.set_session_path_for_test(
        &worker_sid,
        Some(escaped_session_path.display().to_string()),
    );

    let res = h.manager.list_tree_tasks().await;
    assert!(
        matches!(res, Err(SubagentError::Persistence(_))),
        "list_tree_tasks must reject symlinked session_path escaping store, got {res:?}"
    );

    let _ = std::fs::remove_file(&sym_dir);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_non_wake_drain_never_consumes_uncommitted_wake_followup() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![
                completed_text_response("turn-1-done"),
                completed_text_response("unexpected-turn-2"),
            ],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);

    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "init".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-c3-spawn",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;

    // 1. Pause DrainAgentInbox { wake_if_idle: false } inside drain_gate for an idle Note.
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let drain_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager
        .set_drain_gate_for(&worker_sid, Some(drain_gate.clone()));
    let mgr_note = h.manager.clone();
    let root_note = h.root_id.clone();
    let note_task = tokio::spawn(async move {
        mgr_note
            .send_agent_message(
                &root_note,
                "/root/worker",
                AgentMessageMode::Note,
                "idle-note-1".into(),
                None,
                "call-c3-note",
                &CancellationToken::new(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), drain_gate.entered.notified())
        .await
        .unwrap();

    // 2. Enqueue a WakeIdle Followup and pause it at BeforeInitialSubmit (uncommitted!).
    let wake_gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    h.manager.set_test_gate(Some(wake_gate.clone()));
    let mgr_wake = h.manager.clone();
    let root_wake = h.root_id.clone();
    let wake_cancel = CancellationToken::new();
    let wc = wake_cancel.clone();
    let wake_task = tokio::spawn(async move {
        mgr_wake
            .send_agent_message(
                &root_wake,
                "/root/worker",
                AgentMessageMode::Queue,
                "cancelled-uncommitted-followup".into(),
                None,
                "call-c3-wake",
                &wc,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), wake_gate.entered.notified())
        .await
        .unwrap();

    // 3. Let the idle non-wake drain complete while uncommitted Followup sits in node.inbox.
    h.manager.set_drain_gate(None);
    drain_gate.release.notify_waiters();
    let note_res = tokio::time::timeout(Duration::from_secs(2), note_task)
        .await
        .unwrap()
        .unwrap();
    assert!(note_res.is_ok(), "idle note must succeed: {note_res:?}");

    // 4. Cancel the uncommitted WakeIdle Followup so it rolls back.
    wake_cancel.cancel();
    h.manager.set_test_gate(None);
    wake_gate.release.notify_waiters();
    let wake_res = wake_task.await.unwrap();
    assert_eq!(wake_res, Err(SubagentError::Cancelled));

    h.manager.terminate_agent("/root/worker").await.unwrap();
    let transcript = h.manager.read_transcript("/root/worker").unwrap();
    let agent_msgs: Vec<_> = transcript
        .iter()
        .filter_map(|item| match item {
            ConversationItem::AgentMessage(m) => Some((m.kind, m.body.clone())),
            _ => None,
        })
        .collect();
    assert!(
        agent_msgs.iter().any(|(_, b)| b == "idle-note-1"),
        "idle note must be persisted: {agent_msgs:?}"
    );
    assert!(
        !agent_msgs
            .iter()
            .any(|(_, b)| b == "cancelled-uncommitted-followup"),
        "idle non-wake drain must NEVER ghost-persist uncommitted Followup: {agent_msgs:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manager_node_persist_seq_increments_monotonically_across_snapshots() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("done")])],
    )
    .await;
    h.begin_root_checkpoint(1);

    h.manager
        .spawn_agent(
            &h.root_id,
            "seq_worker",
            "go".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-i4-spawn",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let sid = h
        .manager
        .resolve_target(&h.root_id, "/root/seq_worker")
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/seq_worker",
        AgentStatus::Completed,
    )
    .await;
    // Wait for background terminal record persistence to land on disk.
    let store = SubagentStore::open(h.root_handle.session_path()).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let rec_completed = loop {
        let rec = store.read_record(&sid).unwrap();
        if rec.status == AgentStatus::Completed {
            break rec;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(
        rec_completed.persist_seq >= 2,
        "expected monotonic persist_seq >= 2 on completed child, got {}",
        rec_completed.persist_seq
    );

    h.manager.terminate_agent("/root/seq_worker").await.unwrap();
    let rec_shutdown = store.read_record(&sid).unwrap();
    assert_eq!(rec_shutdown.status, AgentStatus::Shutdown);
    assert!(
        rec_shutdown.persist_seq > rec_completed.persist_seq,
        "shutdown persist_seq ({}) must exceed completed ({})",
        rec_shutdown.persist_seq,
        rec_completed.persist_seq
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finalize_spawn_commit_error_rolls_back_without_self_deadlock() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("done")])],
    )
    .await;
    h.begin_root_checkpoint(1);

    let gate = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    h.manager.set_test_gate(Some(gate.clone()));
    let mgr = h.manager.clone();
    let root_id = h.root_id.clone();
    let spawn_task = tokio::spawn(async move {
        mgr.spawn_agent(
            &root_id,
            "broken_commit",
            "go".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-i2-spawn",
            &CancellationToken::new(),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .unwrap();

    // Remove the ReservedPlaceholder while parked at AfterAcceptBeforeCommit to force a commit error.
    h.manager
        .remove_fake_resident_for_list_test("nonexistent", "/root/broken_commit");
    h.manager.set_test_gate(None);
    gate.release.notify_waiters();

    let res = tokio::time::timeout(Duration::from_secs(2), spawn_task)
        .await
        .expect("finalize_spawn_commit must not self-deadlock on shared.tree.lock()")
        .expect("spawn_task must not panic/abort");
    assert!(res.is_err(), "expected commit failure: {res:?}");

    // Full rollback must have cleaned up nodes, handles, reserved slots, and disk records!
    assert!(h
        .manager
        .resolve_target(&h.root_id, "/root/broken_commit")
        .is_err());
    assert!(!h.manager.has_open_agents());
    assert_eq!(h.manager.reserved_slots(), 0);
    let snaps = h.manager.snapshots().await.unwrap();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].canonical_path, "/root");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_turn_ended_routes_streamed_partial_text_before_notifying_fallback_task() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![ScriptedResponse::PrefixGated {
                prefix: vec![SamplingEvent::TextDelta {
                    request_id: String::new(),
                    text: "streamed-partial-before-cancel".into(),
                }],
                started: Arc::clone(&started),
                release: Arc::clone(&release),
                suffix: vec![],
            }],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);

    h.manager
        .spawn_agent(
            &h.root_id,
            "streamer",
            "stream something".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-i6-spawn",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let sid = h
        .manager
        .resolve_target(&h.root_id, "/root/streamer")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    // Give child event loop a moment to process TextDelta before interrupting.
    tokio::time::sleep(Duration::from_millis(30)).await;

    let event_done = h.manager.child_event_done_for_test(&sid).unwrap();
    let notified = event_done.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();

    // Pause /root's idle inbox drain so route_turn_terminal_shared pauses mid-execution.
    // event_done.notify_waiters() MUST NOT fire until AFTER route_turn_terminal_shared completes!
    let drain_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager
        .set_drain_gate_for(&h.root_id, Some(drain_gate.clone()));

    let mgr_int = h.manager.clone();
    let root_int = h.root_id.clone();
    let int_task = tokio::spawn(async move {
        mgr_int
            .interrupt_agent(
                &root_int,
                "/root/streamer",
                None,
                "call-i6-int",
                &CancellationToken::new(),
            )
            .await
    });

    tokio::time::timeout(Duration::from_secs(2), drain_gate.entered.notified())
        .await
        .expect("route_turn_terminal_shared should enter parent idle drain");
    assert!(
        tokio::time::timeout(Duration::from_millis(40), &mut notified)
            .await
            .is_err(),
        "event_done MUST NOT wake fallback terminal_tasks before route_turn_terminal_shared finishes!"
    );
    h.manager.set_drain_gate(None);
    drain_gate.release.notify_waiters();

    tokio::time::timeout(Duration::from_secs(2), notified)
        .await
        .expect("TurnEnded must notify event_done after routing completes");
    int_task.await.unwrap().unwrap();
    let snap = h.manager.snapshot(&sid).unwrap();
    assert_eq!(
        snap.message.as_deref(),
        Some("streamed-partial-before-cancel"),
        "partial text must be routed BEFORE event_done.notify_waiters() wakes fallback task: {snap:?}"
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compaction_advances_activity_cursor_and_sampling_tracks_only_in_flight_ids() {
    let f = HostTreeFixture::new(
        vec![
            calls_response(vec![make_tool_call(
                "call-i7-spawn",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "worker",
                    "message": "produce result",
                    "fork_turns": "none"
                }),
            )]),
            completed_text_response("turn-1-ok"),
            completed_text_response(&format!(
                "valid summary {}",
                sampler::scripted::summary_body(686)
            )),
        ],
        vec![(
            "default",
            vec![vec![completed_text_response("worker-result-1")]],
        )],
        |w, _| w.with_role_catalog(catalog_with_custom_worker()),
    )
    .await;
    let root_sid = f.root_handle.session_id();

    assert_eq!(
        prompt_outcome(&f.root_handle, "p1", "seed turn 1").await,
        crate::TurnOutcome::Completed {
            final_text: "turn-1-ok".into()
        }
    );
    let worker_sid = f.manager.resolve_target(&root_sid, "/root/worker").unwrap();
    wait_for_status(
        &f.manager,
        &root_sid,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;

    // Wait until worker's TurnResult is flushed to root_chat.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let items = f.root_chat.items().await.unwrap();
        if items
            .iter()
            .any(|it| matches!(it, ConversationItem::AgentMessage(_)))
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Open a temporary checkpoint for Part A's direct send_agent_message call.
    f.root_handle.rewind_state().unwrap().begin_prompt(99);
    // Part A: While worker has an in-flight idle Note, historical/inherited message IDs
    // must NOT pollute `sampled_before_push`!
    let gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    f.manager.set_test_gate(Some(gate.clone()));
    let mgr_note = f.manager.clone();
    let root_note = root_sid.clone();
    let note_cancel = CancellationToken::new();
    let nc = note_cancel.clone();
    let note_task = tokio::spawn(async move {
        mgr_note
            .send_agent_message(
                &root_note,
                "/root/worker",
                AgentMessageMode::Note,
                "in-flight-note".into(),
                None,
                "call-i7-note",
                &nc,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .unwrap();
    assert_eq!(f.manager.in_flight_delivery_count(&worker_sid), 1);
    f.manager.simulate_sampling_submitted_for_test(
        &worker_sid,
        &[
            "inherited-fork-msg-1".to_string(),
            "historical-msg-2".to_string(),
        ],
    );
    assert_eq!(
        f.manager.sampled_before_push_len(&worker_sid),
        0,
        "non-in-flight historical/inherited message IDs must not enter sampled_before_push"
    );
    note_cancel.cancel();
    f.manager.set_test_gate(None);
    gate.release.notify_waiters();
    let _ = note_task.await.unwrap();

    // Part B: Append a newer user/assistant pair so the TurnResult AgentMessage sits before
    // last_turn_anchor_index and gets summarized away by /compact without a prior sampling turn.
    f.root_chat.push_user_message("p2".into()).await.unwrap();
    f.root_chat
        .push_assistant(protocol::AssistantItem {
            content: "a2".into(),
            tool_calls: vec![],
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
        })
        .await
        .unwrap();

    let (ctx_tx, ctx_rx) = tokio::sync::oneshot::channel();
    f.root_handle.send(SessionCommand::Compact {
        focus: None,
        respond_to: ctx_tx,
    });
    let compact_res = tokio::time::timeout(Duration::from_secs(5), ctx_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(compact_res, Ok(true));

    // Now if /compact advanced activity_log.cursor for summarized AgentMessages,
    // wait_agent parks with zero unobserved activity and times out with "no new agent activity"!
    let parked = Arc::new(Notify::new());
    let fire_timeout = Arc::new(Notify::new());
    f.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked)),
        timeout_fire: Some(Arc::clone(&fire_timeout)),
        ..Default::default()
    });
    let mgr_wait = f.manager.clone();
    let root_wait = root_sid.clone();
    let wait_task = tokio::spawn(async move {
        mgr_wait
            .wait_agent(&root_wait, Some(10_000), &CancellationToken::new())
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), parked.notified())
        .await
        .expect("wait_agent should park because compacted activity was already marked seen");
    fire_timeout.notify_one();
    let wait_res = wait_task.await.unwrap().unwrap();
    assert!(
        wait_res.timed_out && wait_res.message.contains("no new agent activity"),
        "compacted AgentMessage must advance activity_log cursor, got: {wait_res:?}"
    );
    f.manager.set_wait_hooks(WaitTestHooks::default());
    f.root_handle.delete().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stranded_followup_wakes_on_barrier_exit_and_dead_handoff_purges_runtime() {
    let turn1_started = Arc::new(Notify::new());
    let turn1_release = Arc::new(Notify::new());
    let f = HostTreeFixture::new(
        vec![
            calls_response(vec![make_tool_call(
                "call-c2-spawn",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "worker",
                    "message": "run turn 1",
                    "fork_turns": "none"
                }),
            )]),
            completed_text_response("root-t1"),
            calls_response(vec![make_tool_call(
                "call-c2-queue",
                "send_agent_message",
                serde_json::json!({
                    "target": "/root/worker",
                    "mode": "queue",
                    "message": "run turn 2 after barrier"
                }),
            )]),
            completed_text_response("root-t2"),
        ],
        vec![(
            "default",
            vec![
                vec![
                    ScriptedResponse::Gated {
                        started: Arc::clone(&turn1_started),
                        release: Arc::clone(&turn1_release),
                        events: vec![SamplingEvent::Completed {
                            request_id: String::new(),
                            response: ConversationResponse::with_items(vec![
                                ConversationItem::assistant("child-turn-1", vec![]),
                            ]),
                        }],
                    },
                    completed_text_response("child-turn-2-after-barrier"),
                ],
                vec![completed_text_response("dead-actor-reloaded-ok")],
            ],
        )],
        |w, _| w.with_role_catalog(catalog_with_custom_worker()),
    )
    .await;
    let root_sid = f.root_handle.session_id();

    // 1. Prompt 1 spawns /root/worker; wait until turn 1 has drained its initial inbox and
    // parked inside sampling, THEN enqueue a Queue Followup so it stays held in worker.inbox!
    assert_eq!(
        prompt_outcome(&f.root_handle, "p1", "checkpoint 1").await,
        crate::TurnOutcome::Completed {
            final_text: "root-t1".into()
        }
    );
    tokio::time::timeout(Duration::from_secs(2), turn1_started.notified())
        .await
        .unwrap();
    assert_eq!(
        prompt_outcome(&f.root_handle, "p2", "queue while turn 1 sampling").await,
        crate::TurnOutcome::Completed {
            final_text: "root-t2".into()
        }
    );

    // 2. Enter TreeBarrierScope via the real RewindAdmission.close() hook, finish worker's
    // turn 1 while in AdmissionMode::Barrier, then call RewindAdmission.restore()!
    let adm = f
        .root_handle
        .rewind_state()
        .unwrap()
        .admission()
        .expect("rewind admission wired");
    (adm.close)();

    // 3. While inside AdmissionMode::Barrier, finish worker's turn 1!
    // finish_turn_and_claim_next sees Barrier and leaves the queued Followup in worker.inbox!
    turn1_release.notify_waiters();
    wait_for_status(
        &f.manager,
        &root_sid,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;

    // 4. Exit TreeBarrierScope via RewindAdmission.restore().
    (adm.restore)();

    // 5. TreeBarrierScope::drop MUST wake the stranded Followup and complete turn 2!
    let worker_sid = f.manager.resolve_target(&root_sid, "/root/worker").unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let snap = f.manager.snapshot(&worker_sid).unwrap();
        if snap.message.as_deref() == Some("child-turn-2-after-barrier") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "stranded Followup was never woken after TreeBarrierScope exited: {snap:?}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // 6. Part B of [C-2]: If a child actor has already shut down when dispatch_handoff_wake
    // receives Err("session shut down") on accept_rx, it MUST purge the dead runtime so the
    // node becomes non-resident + resumable!
    f.root_handle.rewind_state().unwrap().begin_prompt(99);
    let wake_gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    f.manager.set_test_gate(Some(wake_gate.clone()));
    let mgr_w1 = f.manager.clone();
    let root_w1 = root_sid.clone();
    let cancel_w1 = CancellationToken::new();
    let cw1 = cancel_w1.clone();
    let w1_task = tokio::spawn(async move {
        mgr_w1
            .send_agent_message(
                &root_w1,
                "/root/worker",
                AgentMessageMode::Queue,
                "cancelled-first-wake".into(),
                None,
                "call-c2-w1",
                &cw1,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), wake_gate.entered.notified())
        .await
        .unwrap();
    f.manager.set_test_gate(None);
    // Enqueue a second accepted Followup while w1 holds active_turn_id!
    f.manager
        .send_agent_message(
            &root_sid,
            "/root/worker",
            AgentMessageMode::Queue,
            "second-handoff-followup".into(),
            None,
            "call-c2-w2",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    // Shut down the underlying child SessionActor behind the scenes so DrainAgentInbox returns
    // Err("session shut down") when w1 rolls back and hands off to w2!
    let child_ref = f
        .child_refs
        .lock()
        .unwrap()
        .get(&worker_sid)
        .unwrap()
        .clone();
    child_ref
        .command_sender()
        .send(SessionCommand::Shutdown {})
        .unwrap();
    let (sd_tx, sd_rx) = tokio::sync::oneshot::channel();
    let _ = child_ref
        .command_sender()
        .send(SessionCommand::ConfirmShutdown { respond_to: sd_tx });
    let _ = sd_rx.await;

    cancel_w1.cancel();
    wake_gate.release.notify_waiters();
    let _ = w1_task.await.unwrap();

    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let snap = f.manager.snapshot(&worker_sid).unwrap();
        if !snap.resident {
            assert!(
                snap.resumable,
                "purged dead runtime must stay resumable: {snap:?}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline2,
            "dispatch_handoff_wake on shut-down child actor must purge dead runtime: {snap:?}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    f.root_handle.delete().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_agent_releases_residency_pin_before_settle_and_rewind_error_reopens_barrier() {
    let f = HostTreeFixture::new(
        vec![
            calls_response(vec![make_tool_call(
                "call-c1-spawn",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "stuck_mutator",
                    "message": "init",
                    "fork_turns": "none"
                }),
            )]),
            completed_text_response("root-t1"),
        ],
        vec![(
            "default",
            vec![
                vec![completed_text_response("w1-done")],
                vec![completed_text_response("w2-after-rewind-err")],
            ],
        )],
        |w, _| w.with_role_catalog(catalog_with_custom_worker()),
    )
    .await;
    let root_sid = f.root_handle.session_id();
    assert_eq!(
        prompt_outcome(&f.root_handle, "p1", "checkpoint 1").await,
        crate::TurnOutcome::Completed {
            final_text: "root-t1".into()
        }
    );

    // Part A: Simulate a child stuck in a mutating tool (active_turn_id stays Some across Cancel,
    // only clearing when terminate_agent runs shutdown_with_report behind residency_gate.write_owned).
    let sid = f
        .manager
        .resolve_target(&root_sid, "/root/stuck_mutator")
        .unwrap();
    wait_for_status(
        &f.manager,
        &root_sid,
        "/root/stuck_mutator",
        AgentStatus::Completed,
    )
    .await;

    f.root_handle.rewind_state().unwrap().begin_prompt(99);
    f.manager
        .set_active_turn_id_for_test(&sid, Some("mutating-turn-1".into()));
    let mgr_int = f.manager.clone();
    let root_int = root_sid.clone();
    let int_task = tokio::spawn(async move {
        mgr_int
            .interrupt_agent(
                &root_int,
                "/root/stuck_mutator",
                None,
                "call-c1-int",
                &CancellationToken::new(),
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(!int_task.is_finished());

    // terminate_agent MUST NOT deadlock on residency_gate.write_owned()!
    let term = tokio::time::timeout(
        Duration::from_millis(800),
        f.manager.terminate_agent("/root/stuck_mutator"),
    )
    .await
    .expect("terminate_agent deadlocked with interrupt_agent holding residency pin!")
    .unwrap();
    assert!(term.is_clean(), "{term:?}");
    let _ = tokio::time::timeout(Duration::from_millis(800), int_task)
        .await
        .expect("interrupt_agent must wake when terminate_agent unloads runtime")
        .unwrap();

    // Part B: If hooks.cancel_uncommitted returns Err during run_rewind, ReopenAdmission MUST
    // still call restore() rather than leaking the admission barrier!
    let close_count = Arc::new(AtomicUsize::new(0));
    let restore_count = Arc::new(AtomicUsize::new(0));
    let cc = Arc::clone(&close_count);
    let rc = Arc::clone(&restore_count);
    let custom_dir = tempfile::tempdir().unwrap();
    let custom_path = custom_dir.path().join("rw.jsonl");
    let custom_chat = ChatStateHandle::spawn(custom_path.clone(), "sys".into())
        .await
        .unwrap();
    let (custom_sampler, _) = scripted_handle(vec![completed_text_response("ok")]);
    let custom_handle = AgentHost::new_session_with_handles(
        custom_dir.path().to_path_buf(),
        custom_sampler,
        custom_chat,
        Arc::new(AtomicPermission::allow_all()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "test-model",
        )),
    );
    assert_eq!(
        prompt_outcome(&custom_handle, "rw-p1", "hello").await,
        crate::TurnOutcome::Completed {
            final_text: "ok".into()
        }
    );
    custom_handle.rewind_state().unwrap().set_admission(Some(
        crate::session::rewind_state::RewindAdmission {
            close: Arc::new(move || {
                cc.fetch_add(1, Ordering::SeqCst);
            }),
            restore: Arc::new(move || {
                rc.fetch_add(1, Ordering::SeqCst);
            }),
            cancel_uncommitted: Arc::new(|| {
                Box::pin(async { Err("in-flight subagent attempt did not finish".into()) })
            }),
        },
    ));
    let rw_err = rewind_outcome(&custom_handle, Some(1)).await;
    assert!(rw_err
        .message
        .contains("in-flight subagent attempt did not finish"));
    assert_eq!(close_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        restore_count.load(Ordering::SeqCst),
        1,
        "run_rewind must NOT leak TreeBarrierScope when cancel_uncommitted returns Err"
    );

    custom_handle.shutdown().await.unwrap();
    f.root_handle.delete().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_init_staged_tombstone_stays_unresumable_across_host_shutdown_flush_and_reboot() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("ok")])],
    )
    .await;
    h.begin_root_checkpoint(1);

    // Spawn one real child just to capture a valid PersistedChildConfig template.
    h.manager
        .spawn_agent(
            &h.root_id,
            "template_child",
            "seed".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-i3-seed",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let template_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/template_child")
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/template_child",
        AgentStatus::Completed,
    )
    .await;
    let store = SubagentStore::open(h.root_handle.session_path()).unwrap();
    let template_rec = store.read_record(&template_sid).unwrap();
    h.manager.on_host_shutdown_flush().await.unwrap();

    // Seed a crashed PendingInit record WITH a staged .jsonl file on disk.
    let crash_sid = "0193a2b4-1234-7000-8000-000000000499";
    let staged_tx = store.directory().join(format!("{crash_sid}.jsonl"));
    std::fs::write(&staged_tx, "{\"schema_version\":4}\n").unwrap();
    let mut crash_rec = template_rec.clone();
    crash_rec.session_id = crash_sid.to_string();
    crash_rec.canonical_path = "/root/crashed_pending".to_string();
    crash_rec.task_name = "crashed_pending".to_string();
    crash_rec.status = AgentStatus::PendingInit;
    crash_rec.resumable = false;
    crash_rec.reload_failure = None;
    crash_rec.persist_seq = 1;
    crash_rec.uninitialized_tombstone = false;
    crash_rec.snapshot.session_id = crash_sid.to_string();
    crash_rec.snapshot.canonical_path = "/root/crashed_pending".to_string();
    crash_rec.snapshot.task_name = "crashed_pending".to_string();
    crash_rec.snapshot.status = AgentStatus::PendingInit;
    crash_rec.snapshot.resident = false;
    crash_rec.snapshot.resumable = false;
    crash_rec.snapshot.session_path = Some(staged_tx.display().to_string());
    crash_rec.snapshot.reload_failure = None;
    store.write_record(&crash_rec).unwrap();

    // Boot 1 -> AgentTreeManager -> on_host_shutdown_flush -> Boot 2!
    let boot1 = SubagentBoot::load(h.root_handle.session_path(), h.resolver.as_ref())
        .await
        .unwrap();
    let boot1_rec = boot1
        .records
        .iter()
        .find(|r| r.session_id == crash_sid)
        .unwrap();
    assert!(boot1_rec.uninitialized_tombstone);
    assert!(!boot1_rec.resumable);

    let mgr1 = AgentTreeManager::new(
        &h.root_handle,
        h.factory.clone(),
        boot1,
        Arc::clone(&h.resolver) as Arc<dyn ChildConfigResolver>,
        AgentTreeManagerConfig::default(),
    );
    mgr1.on_host_shutdown_flush().await.unwrap();

    let disk_after_flush = store.read_record(crash_sid).unwrap();
    assert!(
        disk_after_flush.uninitialized_tombstone && !disk_after_flush.resumable,
        "on_host_shutdown_flush must NOT promote uninitialized PendingInit tombstone to resumable=true: {disk_after_flush:?}"
    );

    let boot2 = SubagentBoot::load(h.root_handle.session_path(), h.resolver.as_ref())
        .await
        .unwrap();
    let boot2_rec = boot2
        .records
        .iter()
        .find(|r| r.session_id == crash_sid)
        .unwrap();
    assert_eq!(boot2_rec.status, AgentStatus::Interrupted);
    assert!(boot2_rec.uninitialized_tombstone);
    assert!(!boot2_rec.resumable);
    assert!(!boot2_rec.snapshot.resumable);

    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_handoff_wake_aborts_promptly_on_barrier_cancel_without_5s_stall() {
    let f = HostTreeFixture::new(
        vec![
            calls_response(vec![make_tool_call(
                "call-c2b-spawn",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "worker",
                    "message": "turn 1",
                    "fork_turns": "none"
                }),
            )]),
            completed_text_response("root-done"),
        ],
        vec![(
            "default",
            vec![vec![
                completed_text_response("worker-t1"),
                completed_text_response("worker-t2-after-barrier"),
            ]],
        )],
        |w, _| w.with_role_catalog(catalog_with_custom_worker()),
    )
    .await;
    let root_sid = f.root_handle.session_id();
    assert_eq!(
        prompt_outcome(&f.root_handle, "p1", "spawn worker").await,
        crate::TurnOutcome::Completed {
            final_text: "root-done".into()
        }
    );
    let worker_sid = f.manager.resolve_target(&root_sid, "/root/worker").unwrap();
    wait_for_status(
        &f.manager,
        &root_sid,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;

    f.root_handle.rewind_state().unwrap().begin_prompt(99);

    // 1. Park WakeIdle #1 at BeforeInitialSubmit so it holds active_turn_id, then enqueue an
    // accepted Running Followup #2 behind it.
    let wake_gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    f.manager.set_test_gate(Some(wake_gate.clone()));
    let mgr_w1 = f.manager.clone();
    let root_w1 = root_sid.clone();
    let cancel_w1 = CancellationToken::new();
    let cw1 = cancel_w1.clone();
    let w1_task = tokio::spawn(async move {
        mgr_w1
            .send_agent_message(
                &root_w1,
                "/root/worker",
                AgentMessageMode::Queue,
                "cancelled-wake-1".into(),
                None,
                "call-c2b-w1",
                &cw1,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), wake_gate.entered.notified())
        .await
        .unwrap();
    f.manager.set_test_gate(None);

    f.manager
        .send_agent_message(
            &root_sid,
            "/root/worker",
            AgentMessageMode::Queue,
            "handoff-followup-2".into(),
            None,
            "call-c2b-w2",
            &CancellationToken::new(),
        )
        .await
        .unwrap();

    // 2. Park the child SessionActor inside drain_gate (via an idle non-wake drain queued on
    // its command channel) so a subsequent DrainAgentInbox { wake_if_idle: true } sits unread
    // in command_rx and leaves accept_rx unanswered!
    // First enqueue a Note so drain_ready actually reaches drain_gate (drain_gate is before inbox read!).
    let drain_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    f.manager
        .set_drain_gate_for(&worker_sid, Some(drain_gate.clone()));
    let child_ref = f
        .child_refs
        .lock()
        .unwrap()
        .get(&worker_sid)
        .unwrap()
        .clone();
    let (noop_tx, _noop_rx) = tokio::sync::oneshot::channel();
    child_ref
        .command_sender()
        .send(SessionCommand::DrainAgentInbox {
            wake_if_idle: false,
            turn_id: None,
            origin_message_id: None,
            execution_permit: None,
            accept: noop_tx,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), drain_gate.entered.notified())
        .await
        .unwrap();

    // 3. Cancel WakeIdle #1 -> spawns dispatch_handoff_wake for Followup #2, which parks on accept_rx!
    cancel_w1.cancel();
    wake_gate.release.notify_waiters();
    let _ = w1_task.await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    // 4. Enter rewind admission barrier and call cancel_uncommitted(): MUST abort
    // dispatch_handoff_wake immediately (< 500ms), NOT stall for 5s ACCEPT_RECEIPT_TIMEOUT!
    let adm = f
        .root_handle
        .rewind_state()
        .unwrap()
        .admission()
        .expect("rewind admission");
    (adm.close)();
    let cancel_res = tokio::time::timeout(Duration::from_millis(500), (adm.cancel_uncommitted)())
        .await
        .expect(
            "dispatch_handoff_wake stalled fence.wait() instead of aborting on barrier_cancel!",
        );
    assert!(cancel_res.is_ok(), "{cancel_res:?}");

    // 5. Release drain_gate and restore barrier -> TreeBarrierScope::drop wakes Followup #2!
    f.manager.set_drain_gate(None);
    drain_gate.release.notify_waiters();
    (adm.restore)();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let snap = f.manager.snapshot(&worker_sid).unwrap();
        if snap.message.as_deref() == Some("worker-t2-after-barrier") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected Followup #2 to wake after barrier exit: {snap:?}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    f.root_handle.delete().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_messages_compacted_marks_in_flight_idle_note_sampled_before_activity_push() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("done")])],
    )
    .await;
    h.begin_root_checkpoint(1);

    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "init".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            None,
            "call-i7b-spawn",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;
    // Consume initial TurnResult activity on root; check worker's own activity_log via idle Note.
    let gate = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    h.manager.set_test_gate(Some(gate.clone()));
    let mgr_note = h.manager.clone();
    let root_note = h.root_id.clone();
    let note_task = tokio::spawn(async move {
        mgr_note
            .send_agent_message(
                &root_note,
                "/root/worker",
                AgentMessageMode::Note,
                "compacted-before-activity-push".into(),
                None,
                "call-i7b-note",
                &CancellationToken::new(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .unwrap();

    // Wait until DrainAgentInbox { wake_if_idle: false } has persisted the Note to worker's .jsonl
    // while send_agent_message is still paused BEFORE record_accepted_send_activity!
    let worker_tx_path = std::path::PathBuf::from(
        h.manager
            .snapshot(&worker_sid)
            .unwrap()
            .session_path
            .unwrap(),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let note_msg_id = loop {
        let raw = std::fs::read_to_string(&worker_tx_path).unwrap_or_default();
        let mut found = None;
        for line in raw.lines() {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
                if val.get("body").and_then(|v| v.as_str())
                    == Some("compacted-before-activity-push")
                {
                    found = val
                        .get("message_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                }
            }
        }
        if let Some(id) = found {
            break id;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(h.manager.in_flight_delivery_count(&worker_sid), 1);

    // Simulate compaction summarizing `note_msg_id` BEFORE record_accepted_send_activity runs!
    h.manager
        .simulate_messages_compacted_for_test(&worker_sid, std::slice::from_ref(&note_msg_id));

    // Now let send_agent_message finish (calling record_accepted_send_activity).
    h.manager.set_test_gate(None);
    gate.release.notify_waiters();
    let send_res = note_task.await.unwrap().unwrap();
    assert_eq!(send_res.message_id, note_msg_id);
    assert_eq!(h.manager.sampled_before_push_len(&worker_sid), 0);

    // Worker's activity_log MUST have marked `note_msg_id` seen via sampled_before_push, so
    // wait_agent on `worker_sid` parks instead of returning a phantom unobserved note!
    let parked = Arc::new(Notify::new());
    let fire_timeout = Arc::new(Notify::new());
    h.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked)),
        timeout_fire: Some(Arc::clone(&fire_timeout)),
        ..Default::default()
    });
    let mgr_wait = h.manager.clone();
    let wsid = worker_sid.clone();
    let wait_task = tokio::spawn(async move {
        mgr_wait
            .wait_agent(&wsid, Some(10_000), &CancellationToken::new())
            .await
    });
    tokio::time::timeout(Duration::from_millis(500), parked.notified())
        .await
        .expect("on_messages_compacted failed to record sampled_before_push; wait_agent returned phantom unobserved note!");
    fire_timeout.notify_one();
    let wait_res = wait_task.await.unwrap().unwrap();
    assert!(wait_res.timed_out);
    h.manager.set_wait_hooks(WaitTestHooks::default());

    h.close().await;
}

#[test]
fn mirrored_child_event_forwards_task_started_and_task_completed() {
    let started = crate::SessionEvent::TaskStarted {
        origin: tools::TaskOrigin::Background,
        detached: false,
        session_id: "sid-child-1".into(),
        task_id: "task-child-1".into(),
        tool_call_id: None,
        command: "sleep 10".into(),
        description: None,
        cwd: None,
        started_at_ms: 1,
        correlation: None,
    };
    let completed = crate::SessionEvent::TaskCompleted {
        session_id: "sid-child-1".into(),
        task_id: "task-child-1".into(),
        tool_call_id: None,
        label: "sleep 10".into(),
        duration_ms: 100,
        termination: tools::TerminationReason::Exited(0),
        output_drain_incomplete: false,
        cleanup_unconfirmed: false,
        log_availability: tools::LogAvailability::Available,
        summary: "ok".into(),
        correlation: None,
    };
    assert!(
        super::mirrored_child_event(&started),
        "TaskStarted must be mirrored to parent event stream for /tasks refresh"
    );
    assert!(
        super::mirrored_child_event(&completed),
        "TaskCompleted must be mirrored to parent event stream for /tasks refresh"
    );
}

#[test]
fn mirrored_child_event_forwards_stream_started() {
    assert!(
        super::mirrored_child_event(&crate::SessionEvent::StreamStarted),
        "StreamStarted must be mirrored to parent event stream for child PauseTurn UI status"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_agent_caller_shutting_down_cleans_up_live_handles_and_pending_initial_turns() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("lead-ok")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    h.manager
        .spawn_agent(
            &h.root_id,
            "lead",
            "lead turn".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-lead",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/lead", AgentStatus::Completed).await;
    let lead_sid = h.manager.resolve_target(&h.root_id, "/root/lead").unwrap();

    let return_gate = SpawnTestGate::new(SpawnPause::BeforeFactoryReturn);
    h.factory.set_return_gate(Some(return_gate.clone()));
    let mgr = h.manager.clone();
    let lead_for_task = lead_sid.clone();
    let c_spawn = cancel.clone();
    let spawn_task = tokio::spawn(async move {
        mgr.spawn_agent(
            &lead_for_task,
            "grand",
            "grand work".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("lead-t1"),
            "c-grand",
            &c_spawn,
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), return_gate.entered.notified())
        .await
        .unwrap();
    h.factory.set_return_gate(None);

    // Simulate caller (/root/lead) transitioning to Shutdown right before spawn_agent's post-create check.
    h.manager.mark_node_shutdown_for_test(&lead_sid);
    return_gate.release.notify_waiters();

    let err = spawn_task.await.unwrap().unwrap_err();
    assert_eq!(err, SubagentError::ShuttingDown);

    // Clean rollback must leave neither live_handles nor pending_initial_turns for the aborted grandchild.
    assert!(
        h.manager.pending_initial_turns_empty_for_test(),
        "caller_shutting_down must clean pending_initial_turns"
    );
    let live_sids = h.manager.live_handle_sids_for_test();
    assert!(
        live_sids
            .iter()
            .all(|sid| sid == &h.root_id || sid == &lead_sid),
        "caller_shutting_down leaked child actor in live_handles: {live_sids:?}"
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_agent_early_turn_error_settles_to_errored_without_wedge() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![ScriptedResponse::Events(vec![SamplingEvent::Error {
                request_id: String::new(),
                error: sampler::SamplingError::Transport {
                    message: "early boom".into(),
                },
            }])],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    let commit_gate = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    h.manager.set_test_gate(Some(commit_gate.clone()));
    let mgr = h.manager.clone();
    let r_id = h.root_id.clone();
    let c_spawn = cancel.clone();
    let spawn_task = tokio::spawn(async move {
        mgr.spawn_agent(
            &r_id,
            "early_err",
            "fail fast".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-early-err",
            &c_spawn,
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), commit_gate.entered.notified())
        .await
        .unwrap();
    h.manager.set_test_gate(None);

    // Wait until the worker hits early terminal AND queue another message into its inbox while still uncommitted.
    let child_sid = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(sid) = h.manager.first_early_terminal_sid_for_test() {
                return sid;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("worker did not reach early terminal");
    h.manager.enqueue_followup_raw_for_test(
        &child_sid,
        protocol::AgentMessageDraft {
            message_id: "queued-during-early".into(),
            sender_session_id: h.root_id.clone(),
            sender_path: "/root".into(),
            recipient_session_id: child_sid.clone(),
            recipient_path: "/root/early_err".into(),
            kind: AgentMessageKind::Followup,
            turn_id: None,
            status: None,
            body: "follow up".into(),
            background_tasks: None,
            truncated: false,
        },
    );
    commit_gate.release.notify_waiters();

    let spawned = spawn_task.await.unwrap().unwrap();
    assert_eq!(spawned.task_name, "/root/early_err");

    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/early_err",
        AgentStatus::Errored,
    )
    .await;
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_agent_drop_after_accept_commits_accepted_child_and_retry_is_idempotent() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("worker-ok")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    let observe_gate = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    h.manager.set_test_gate(Some(observe_gate.clone()));

    {
        let mgr = h.manager.clone();
        let r_id = h.root_id.clone();
        let c_spawn = cancel.clone();
        let mut spawn_fut = Box::pin(async move {
            mgr.spawn_agent(
                &r_id,
                "accepted_drop",
                "work".into(),
                Some("default"),
                Some(ForkTurns::None),
                None,
                None,
                Some("u1"),
                "c-drop-accept",
                &c_spawn,
            )
            .await
        });
        tokio::select! {
            _ = &mut spawn_fut => panic!("spawn_agent should wait on BeforeAcceptObserve gate"),
            _ = observe_gate.entered.notified() => {}
        }
        h.manager.set_test_gate(None);

        // Wait for the child SessionActor to process DrainAgentInbox and start sampling (meaning accept_tx was sent!).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let has_probe = {
                let probes = h.child_probes.lock().unwrap();
                probes
                    .get("default")
                    .is_some_and(|v| !v.is_empty() && !v[0].captured_requests().is_empty())
            };
            if has_probe {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Drop `spawn_fut` while paused at BeforeAcceptObserve BEFORE releasing the gate.
        drop(spawn_fut);
    }
    // Release the gate in case anything waits; wait briefly for detached drop commit task.
    observe_gate.release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Retrying with the exact same caller_call_id must return the committed child without creating a duplicate.
    let retry = h
        .manager
        .spawn_agent(
            &h.root_id,
            "accepted_drop",
            "work".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-drop-accept",
            &cancel,
        )
        .await
        .expect("retry after post-accept Future drop must recover committed spawn receipt");
    assert_eq!(retry.task_name, "/root/accepted_drop");
    assert_eq!(
        h.factory.create_count(),
        1,
        "must NOT spawn a duplicate child after post-accept drop"
    );
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/accepted_drop",
        AgentStatus::Completed,
    )
    .await;
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_agent_drop_after_cancel_sent_commits_cached_result() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![ScriptedResponse::HangUntilCancel])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "hang".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-int",
            &cancel,
        )
        .await
        .unwrap();
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let worker_ref = h.child_handles.lock().unwrap()[&worker_sid].clone();

    let submits = h.child_probes.lock().unwrap()["default"][0].submits.clone();
    tokio::time::timeout(Duration::from_secs(2), async {
        while submits.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker did not reach the sampler");

    h.manager
        .send_agent_message(
            &h.root_id,
            "/root/worker",
            AgentMessageMode::Queue,
            "must not run".into(),
            Some("u1"),
            "queue-retry",
            &cancel,
        )
        .await
        .unwrap();

    // Hold the actor until the interrupt caller drops its future.
    let hold_started = Arc::new(Notify::new());
    let hold_release = Arc::new(Notify::new());
    h.manager.set_child_taint_test_hold(
        &worker_sid,
        Some(crate::session::SubagentTaintTestHold {
            started: Arc::clone(&hold_started),
            release: Arc::clone(&hold_release),
        }),
    );
    let (taint_tx, _taint_rx) = tokio::sync::oneshot::channel();
    worker_ref
        .command_sender()
        .send(SessionCommand::MarkSubagentTaint {
            reason: "hold".into(),
            rollback: false,
            target_checkpoint: None,
            preserve: None,
            max_epoch: None,
            epoch_out: None,
            respond_to: taint_tx,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), hold_started.notified())
        .await
        .unwrap();

    {
        let mgr = h.manager.clone();
        let r_id = h.root_id.clone();
        let c_int = cancel.clone();
        let mut int_fut = Box::pin(async move {
            mgr.interrupt_agent(
                &r_id,
                "/root/worker",
                Some("u2"),
                "c-post-cancel-drop",
                &c_int,
            )
            .await
        });
        // Dispatch posts InterruptAgent and retires the queued follow-up under
        // one tree lock. The held actor cannot drain that follow-up itself.
        let pending = || {
            h.manager.shared.tree.lock().unwrap().nodes_by_session[&worker_sid]
                .inbox
                .has_pending_followup()
        };
        assert!(pending());
        let dispatched = async {
            while pending() {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            _ = &mut int_fut => panic!("interrupt returned before the held actor acknowledged it"),
            result = tokio::time::timeout(Duration::from_secs(2), dispatched) => {
                result.expect("interrupt did not retire the follow-up");
            }
        }
        drop(int_fut);
    }

    // InterruptAgent is queued but the actor has not consumed it. Dropping
    // the requester must not open admission in this interval.
    let bridge = worker_ref.bridge().unwrap();
    let late = foreground_probe(&bridge).await;
    assert!(
        !late.ok && !late.prompt_text.contains("admitted"),
        "{late:?}"
    );

    h.manager.set_child_taint_test_hold(&worker_sid, None);
    hold_release.notify_waiters();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Interrupted,
    )
    .await;

    let retry = h
        .manager
        .interrupt_agent(
            &h.root_id,
            "/root/worker",
            Some("u2"),
            "c-post-cancel-drop",
            &cancel,
        )
        .await
        .unwrap();
    let fresh = foreground_probe(&bridge).await;
    assert!(
        fresh.ok && fresh.prompt_text.contains("admitted"),
        "{fresh:?}"
    );
    assert_eq!(retry.dropped_followups, 1);
    assert_eq!(
        retry.previous_status,
        AgentStatus::Running,
        "retry after drop post-Cancel must observe cached previous_status=Running"
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_turn_ended_isolates_partial_text_and_turn_specific_event_done() {
    let turn2_started = Arc::new(Notify::new());
    let turn2_release = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                ScriptedResponse::Events(vec![
                    SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: "turn1-only".into(),
                    },
                    SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("turn1-only", vec![]),
                        ]),
                    },
                ]),
                ScriptedResponse::PrefixGated {
                    prefix: vec![SamplingEvent::TextDelta {
                        request_id: String::new(),
                        text: "turn2-partial".into(),
                    }],
                    started: Arc::clone(&turn2_started),
                    release: Arc::clone(&turn2_release),
                    suffix: vec![],
                },
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    // Pause Turn 1's route_turn_terminal_shared BEFORE Turn 1's TurnEnded clears partial_text!
    let route_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager.set_terminal_route_gate(Some(route_gate.clone()));

    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "turn 1".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-t1",
            &cancel,
        )
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(2), route_gate.entered.notified())
        .await
        .unwrap();
    h.manager.set_terminal_route_gate(None);
    // Turn 1 finished turn execution and settled node to Completed; TurnEnded handler is STILL blocked before partial_text.clear()!
    let mut events = h.root_handle.subscribe().unwrap();
    // Start Turn 2 which emits TextDelta("turn2-partial").
    h.manager
        .send_agent_message(
            &h.root_id,
            "/root/worker",
            AgentMessageMode::Queue,
            "turn 2".into(),
            Some("u1"),
            "c-t2-msg",
            &cancel,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), turn2_started.notified())
        .await
        .unwrap();

    // Release Turn 1's route_turn_terminal_shared AFTER Turn 2 already emitted TextDelta("turn2-partial"),
    // then cancel Turn 2. Turn 2's interrupted result MUST still preserve "turn2-partial"!
    route_gate.release.notify_waiters();
    // The sampler gate only confirms that it queued the delta. Wait for
    // the child event task to capture it before interrupting the turn.
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(ev) = events.recv().await {
            if let crate::SessionEvent::SubagentTranscript { event, .. } = ev {
                if matches!(*event, crate::SessionEvent::TextDelta { ref text } if text == "turn2-partial") {
                    return;
                }
            }
        }
        panic!("child transcript closed before the second turn's delta");
    }).await.expect("turn 2 partial text must reach the child event task");
    h.manager
        .interrupt_agent(&h.root_id, "/root/worker", Some("u2"), "c-t2-int", &cancel)
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Interrupted,
    )
    .await;

    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let msg_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let last_turn_message = loop {
        if let Some(msg) = h.manager.last_turn_message_for_test(&worker_sid) {
            break Some(msg);
        }
        if tokio::time::Instant::now() >= msg_deadline {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(
        last_turn_message.as_deref(),
        Some("turn2-partial"),
        "Turn 1 late TurnEnded must not wipe Turn 2 partial_text: {last_turn_message:?}"
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undelivered_result_reason_persists_across_boot_load() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("done")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "work".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-undeliv",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Completed,
    )
    .await;

    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    h.manager
        .set_undelivered_reason_and_persist_for_test(&worker_sid, Some("parent queue full".into()));
    let (rec_reason, restored_reason) = h.manager.reload_boot_and_node_for_test(&worker_sid).await;
    assert_eq!(rec_reason.as_deref(), Some("parent queue full"));
    assert_eq!(restored_reason.as_deref(), Some("parent queue full"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_terminal_during_commit_initial_turn_never_loses_completion() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("early-ok")])],
    )
    .await;
    let mut events = h.root_handle.subscribe().unwrap();
    h.begin_root_checkpoint(1);
    let gate = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    h.manager.set_test_gate(Some(gate.clone()));

    let mgr = h.manager.clone();
    let root_id = h.root_id.clone();
    let cancel = CancellationToken::new();
    let spawn_task = tokio::spawn(async move {
        mgr.spawn_agent(
            &root_id,
            "early",
            "finish fast".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-early",
            &cancel,
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .unwrap();
    // Wait until the fast worker turn completes while parked at AfterAcceptBeforeCommit.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if h.manager.first_early_terminal_sid_for_test().is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for early_terminal"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    h.manager.set_test_gate(None);
    gate.release.notify_waiters();

    spawn_task.await.unwrap().unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/early",
        AgentStatus::Completed,
    )
    .await;
    assert!(h.manager.pending_initial_turns_empty_for_test());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await.expect("root events");
            if let crate::SessionEvent::AgentMessageReceived {
                sender_path,
                body,
                is_result,
                ..
            } = event
            {
                assert!(is_result);
                assert_eq!(sender_path, "/root/early");
                assert!(body.contains("early-ok"), "{body}");
                break;
            }
        }
    })
    .await
    .expect("committed result notification");
    let sid = h.manager.resolve_target(&h.root_id, "/root/early").unwrap();
    let elapsed = h.manager.snapshot(&sid).unwrap().segment_elapsed_ms;
    assert!(elapsed.is_some());
    assert_eq!(
        h.manager
            .store()
            .read_record(&sid)
            .unwrap()
            .snapshot
            .segment_elapsed_ms,
        elapsed
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncommitted_pending_init_caller_cannot_spawn_grandchild() {
    let h = TreeHarness::new(
        4,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("ok")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let gate = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    h.manager.set_test_gate(Some(gate.clone()));

    let mgr = h.manager.clone();
    let root_id = h.root_id.clone();
    let cancel = CancellationToken::new();
    let cancel_child = cancel.clone();
    let spawn_task = tokio::spawn(async move {
        mgr.spawn_agent(
            &root_id,
            "parent",
            "work".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-parent",
            &cancel_child,
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .unwrap();
    let parent_sid = {
        let state = h.manager.shared.tree.lock().unwrap();
        state
            .nodes_by_session
            .iter()
            .find(|(_, node)| node.canonical_path == "/root/parent")
            .map(|(sid, node)| {
                assert_eq!(node.status, AgentStatus::PendingInit);
                sid.clone()
            })
            .expect("provisional /root/parent node must exist")
    };

    assert!(
        TreeState::reserve_path(&h.manager.shared.tree, &parent_sid, "gc_res").is_err(),
        "PendingInit caller must not reserve child path"
    );
    let gc_err = h
        .manager
        .spawn_agent(
            &parent_sid,
            "gc",
            "orphan".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u-p"),
            "c-gc",
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(gc_err, SubagentError::Runtime(_)), "{gc_err:?}");
    {
        let state = h.manager.shared.tree.lock().unwrap();
        assert!(!state.path_to_session.contains_key("/root/parent/gc"));
        assert!(!state.path_to_session.contains_key("/root/parent/gc_res"));
    }

    cancel.cancel();
    h.manager.set_test_gate(None);
    gate.release.notify_waiters();
    let _ = spawn_task.await.unwrap();
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_note_inner_does_not_leak_in_flight_delivery_count_when_live_handle_missing() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("done")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    h.manager
        .spawn_agent(
            &h.root_id,
            "w",
            "work".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-w",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w", AgentStatus::Completed).await;
    let w_sid = h.manager.resolve_target(&h.root_id, "/root/w").unwrap();

    // Remove live handle while runtime still appears resident to trigger missing target_ref race.
    let removed = h.manager.shared.live_handles.lock().unwrap().remove(&w_sid);
    let err = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/w",
            AgentMessageMode::Note,
            "note".into(),
            Some("u1"),
            "c-note-race",
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, SubagentError::Runtime(_)), "{err:?}");
    assert_eq!(h.manager.in_flight_delivery_count(&w_sid), 0);

    if let Some(live) = removed {
        h.manager
            .shared
            .live_handles
            .lock()
            .unwrap()
            .insert(w_sid, live);
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_spawn_and_reload_rollback_now_complete_when_caller_dropped() {
    let h = TreeHarness::new(2, WaitBounds::default(), vec![], vec![]).await;
    h.begin_root_checkpoint(1);

    let path_guard =
        TreeState::reserve_path(&h.manager.shared.tree, &h.root_id, "dropcheck").unwrap();
    let slot_guard = h
        .manager
        .shared
        .tree
        .lock()
        .unwrap()
        .try_reserve_residency_slot()
        .unwrap();
    let exec_permit = Arc::new(
        h.manager
            .shared
            .tree
            .lock()
            .unwrap()
            .acquire_execution_permit()
            .unwrap(),
    );
    let key = IdempotencyKey::new(&h.root_id, "c-drop-spawn");
    let fp = OpFingerprint::spawn(
        &h.root_id,
        "dropcheck",
        "m",
        None,
        Some(ForkTurns::None),
        None,
        None,
    );
    let op_guard = match TreeState::begin_op(&h.manager.shared.tree, key, fp).unwrap() {
        OpAdmission::Owner(guard) => guard,
        other => panic!("unexpected op admission: {other:?}"),
    };
    let origin = super::CallerTurnOrigin::UserTurn {
        session_id: h.root_id.clone(),
        turn_id: "u1".into(),
        tool_call_id: "c-drop-spawn".into(),
    };
    let taint_guard = h
        .manager
        .shared
        .taint_coordinator
        .begin_effect(&origin, TurnEffectKind::SpawnAgent)
        .await
        .unwrap();
    let fence_token = h.manager.shared.fence.admit_start().unwrap();
    let dir_s = tempfile::tempdir().unwrap();
    let (samp_s, _) = scripted_handle(vec![completed_text_response("ok")]);
    let chat_s = ChatStateHandle::spawn(dir_s.path().join("spawn-hold.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle_s = AgentHost::new_session_with_handles(
        dir_s.path().to_path_buf(),
        samp_s,
        chat_s,
        Arc::new(AtomicPermission::allow_all()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "test-model",
        ))
        .with_subagents(false),
    );
    let spawn_shut_started = Arc::new(Notify::new());
    let spawn_shut_release = Arc::new(Notify::new());
    handle_s.set_shutdown_test_hold(Some(crate::session::ShutdownTestHold {
        started: Arc::clone(&spawn_shut_started),
        release: Arc::clone(&spawn_shut_release),
        fail_with: None,
    }));
    let spawn_guard = super::PendingSpawnGuard::new(
        fence_token,
        &h.manager.shared,
        op_guard,
        path_guard,
        slot_guard,
        exec_permit,
        taint_guard,
        Arc::new(Mutex::new(Some(handle_s))),
        Arc::new(Mutex::new(None)),
    );
    {
        let mut fut = Box::pin(spawn_guard.rollback_now(SubagentError::Cancelled));
        tokio::select! {
            _ = &mut fut => panic!("spawn rollback_now must suspend while ShutdownTestHold is active"),
            _ = spawn_shut_started.notified() => {}
        }
        assert!(
            futures_util_or_now(&mut fut).await.is_none(),
            "spawn rollback_now must still be suspended before dropping caller future"
        );
    }
    spawn_shut_release.notify_waiters();

    let dir_r = tempfile::tempdir().unwrap();
    let (samp_r, _) = scripted_handle(vec![completed_text_response("ok")]);
    let chat_r = ChatStateHandle::spawn(dir_r.path().join("reload-hold.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle_r = AgentHost::new_session_with_handles(
        dir_r.path().to_path_buf(),
        samp_r,
        chat_r,
        Arc::new(AtomicPermission::allow_all()),
        SessionWiring::new(ProviderScope::new(
            ApiBackend::ChatCompletions,
            "test",
            "test-model",
        ))
        .with_subagents(false),
    );
    let reload_shut_started = Arc::new(Notify::new());
    let reload_shut_release = Arc::new(Notify::new());
    handle_r.set_shutdown_test_hold(Some(crate::session::ShutdownTestHold {
        started: Arc::clone(&reload_shut_started),
        release: Arc::clone(&reload_shut_release),
        fail_with: None,
    }));
    let reload_lock = Arc::new(tokio::sync::Mutex::new(()));
    let held_reload_lock = Arc::clone(&reload_lock).lock_owned().await;
    let reload_slot = h
        .manager
        .shared
        .tree
        .lock()
        .unwrap()
        .try_reserve_residency_slot()
        .unwrap();
    let mut reload_guard = super::PendingReloadGuard::new(
        h.manager.shared.fence.admit_start().unwrap(),
        &h.manager.shared,
        Some(held_reload_lock),
        reload_slot,
        "missing".into(),
        99,
    );
    reload_guard.owned_handle = Some(handle_r);
    {
        let mut fut = Box::pin(reload_guard.rollback_now());
        tokio::select! {
            _ = &mut fut => panic!("reload rollback_now must suspend while ShutdownTestHold is active"),
            _ = reload_shut_started.notified() => {}
        }
        assert!(
            futures_util_or_now(&mut fut).await.is_none(),
            "reload rollback_now must still be suspended before dropping caller future"
        );
    }
    // [I-3]: reload_lock must remain held while detached PendingReloadCleanup is shutting down.
    assert!(
        reload_lock.try_lock().is_err(),
        "reload_lock must stay locked until detached reload shutdown completes"
    );
    reload_shut_release.notify_waiters();
    let _relock = tokio::time::timeout(Duration::from_secs(2), reload_lock.lock())
        .await
        .expect("reload_lock must be released once detached shutdown completes");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let (has_path, slot1_free, slot2_free) = {
            let state = h.manager.shared.tree.lock().unwrap();
            let s1 = state.try_reserve_residency_slot();
            let s2 = state.try_reserve_residency_slot();
            let free = s1.is_some() && s2.is_some();
            drop(s1);
            drop(s2);
            (
                state.path_to_session.contains_key("/root/dropcheck"),
                free,
                free,
            )
        };
        if !has_path && slot1_free && slot2_free {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "dropped rollback_now did not finish"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.close().await;
}

async fn futures_util_or_now<F: std::future::Future + Unpin>(fut: &mut F) -> Option<F::Output> {
    tokio::select! {
        biased;
        out = fut => Some(out),
        _ = tokio::task::yield_now() => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_non_permanent_shutdown_descendants_do_not_deadlock() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("ok")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    h.manager
        .spawn_agent(
            &h.root_id,
            "w1",
            "work".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-w1",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w1", AgentStatus::Completed).await;

    let (r1, r2) = tokio::time::timeout(
        Duration::from_secs(5),
        futures::join_all_helper_pair(
            h.manager.shutdown_descendants(),
            h.manager.shutdown_descendants(),
        ),
    )
    .await
    .expect("concurrent non-permanent shutdown_descendants must not deadlock");
    r1.unwrap();
    r2.unwrap();
}

mod futures {
    pub async fn join_all_helper_pair<F1, F2, R1, R2>(f1: F1, f2: F2) -> (R1, R2)
    where
        F1: std::future::Future<Output = R1>,
        F2: std::future::Future<Output = R2>,
    {
        tokio::join!(f1, f2)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_task_query_serializes_with_reload_lock() {
    let h = TreeHarness::new(
        1,
        WaitBounds::default(),
        vec![],
        vec![
            ("default", vec![completed_text_response("w1")]),
            ("default", vec![completed_text_response("w2")]),
        ],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    h.manager
        .spawn_agent(
            &h.root_id,
            "w1",
            "work".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-w1",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w1", AgentStatus::Completed).await;
    let w1_sid = h.manager.resolve_target(&h.root_id, "/root/w1").unwrap();

    // Evict w1 by spawning w2 under cap=1.
    h.manager
        .spawn_agent(
            &h.root_id,
            "w2",
            "work2".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-w2",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w2", AgentStatus::Completed).await;

    let reload_lock = {
        let state = h.manager.shared.tree.lock().unwrap();
        Arc::clone(&state.nodes_by_session.get(&w1_sid).unwrap().reload_lock)
    };
    let guard = reload_lock.lock().await;
    let mgr = h.manager.clone();
    let sid_clone = w1_sid.clone();
    let mut query_fut =
        Box::pin(async move { mgr.kill_tree_task(Some(&sid_clone), "missing-task").await });
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut query_fut)
            .await
            .is_err(),
        "offline kill_tree_task fallback must wait for reload_lock"
    );
    drop(guard);
    let outcome = query_fut.await.unwrap();
    assert_eq!(outcome, tools::KillOutcome::NotFound);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn purge_dead_child_runtime_ignores_stale_gen_and_stopping_runtime() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![
                completed_text_response("ok"),
                completed_text_response("ok2"),
            ],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    h.manager
        .spawn_agent(
            &h.root_id,
            "w",
            "work".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-purge-guard",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w", AgentStatus::Completed).await;
    let w_sid = h.manager.resolve_target(&h.root_id, "/root/w").unwrap();
    let actual_gen = {
        let state = h.manager.shared.tree.lock().unwrap();
        state.runtimes_by_session.get(&w_sid).unwrap().runtime_gen
    };

    // Stale expected_gen must NOT corrupt node.status to Errored or unload active runtime.
    super::purge_dead_child_runtime(&h.manager.shared, &w_sid, actual_gen + 999);
    let snap_after_stale = h.manager.snapshot(&w_sid).unwrap();
    assert_eq!(snap_after_stale.status, AgentStatus::Completed);
    assert!(snap_after_stale.resident);

    // Stopping runtime must NOT be unloaded early or have live_handle removed by purge.
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state
            .runtimes_by_session
            .get_mut(&w_sid)
            .unwrap()
            .mark_stopping();
    }
    super::purge_dead_child_runtime(&h.manager.shared, &w_sid, actual_gen);
    {
        let state = h.manager.shared.tree.lock().unwrap();
        assert!(
            state.runtimes_by_session.contains_key(&w_sid),
            "stopping runtime must not be unloaded by purge_dead_child_runtime"
        );
        assert_eq!(
            state.nodes_by_session.get(&w_sid).unwrap().status,
            AgentStatus::Completed
        );
    }
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.runtimes_by_session.get_mut(&w_sid).unwrap().stopping = false;
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_unstarted_turn_ignores_stale_generation_and_preserves_running_status() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("ok")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    h.manager
        .spawn_agent(
            &h.root_id,
            "w",
            "work".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-rb-gen",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w", AgentStatus::Completed).await;
    let w_sid = h.manager.resolve_target(&h.root_id, "/root/w").unwrap();

    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        let cur_gen = state.runtimes_by_session.get(&w_sid).unwrap().runtime_gen;
        let exec_permit = state.acquire_execution_permit().unwrap();
        state
            .record_turn_started(
                &w_sid,
                cur_gen,
                "active-turn-new",
                Some(h.root_id.clone()),
                Some(&exec_permit),
                None,
            )
            .unwrap();
        state.nodes_by_session.get_mut(&w_sid).unwrap().task_line = Some("new-task".into());
        drop(exec_permit);

        // Delayed rollback from old generation/turn must NOT clear Running status or task_line.
        state.rollback_unstarted_turn(
            &w_sid,
            cur_gen.saturating_sub(1),
            "old-turn",
            AgentStatus::Completed,
            Some("old-task".into()),
        );
        let node = state.nodes_by_session.get(&w_sid).unwrap();
        assert_eq!(node.status, AgentStatus::Running);
        assert_eq!(node.task_line.as_deref(), Some("new-task"));
        assert!(state.has_open_agents());

        // Matching rollback restores cleanly.
        state.rollback_unstarted_turn(
            &w_sid,
            cur_gen,
            "active-turn-new",
            AgentStatus::Completed,
            Some("old-task".into()),
        );
        let node = state.nodes_by_session.get(&w_sid).unwrap();
        assert_eq!(node.status, AgentStatus::Completed);
        assert_eq!(node.task_line.as_deref(), Some("old-task"));
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncommitted_and_shutdown_callers_rejected_in_send_and_interrupt() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("ok")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    h.manager
        .spawn_agent(
            &h.root_id,
            "w",
            "work".into(),
            Some("default"),
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-seed-target",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w", AgentStatus::Completed).await;

    // Uncommitted PendingInit caller (paused mid-spawn BeforeAcceptObserve) is rejected.
    let spawn_gate = SpawnTestGate::new(SpawnPause::BeforeAcceptObserve);
    h.manager.set_test_gate(Some(spawn_gate.clone()));
    let mgr_spawn = h.manager.clone();
    let root_spawn = h.root_id.clone();
    let c_spawn = CancellationToken::new();
    let pending_spawn = tokio::spawn(async move {
        mgr_spawn
            .spawn_agent(
                &root_spawn,
                "pending",
                "work".into(),
                Some("default"),
                Some(ForkTurns::None),
                None,
                None,
                Some("u1"),
                "c-spawn-pending-caller",
                &c_spawn,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), spawn_gate.entered.notified())
        .await
        .unwrap();
    let pending_sid = {
        let state = h.manager.shared.tree.lock().unwrap();
        state
            .nodes_by_session
            .iter()
            .find(|(_, node)| node.canonical_path == "/root/pending")
            .map(|(sid, _)| sid.clone())
            .expect("pending node")
    };
    let send_err = h
        .manager
        .send_agent_message(
            &pending_sid,
            "/root",
            AgentMessageMode::Note,
            "hi".into(),
            None,
            "c-uncomm-send",
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(send_err, SubagentError::Runtime(ref m) if m.contains("not committed")),
        "expected uncommitted caller rejection on send_agent_message: {send_err:?}"
    );
    let int_err = h
        .manager
        .interrupt_agent(&pending_sid, "/root/w", None, "c-uncomm-int", &cancel)
        .await
        .unwrap_err();
    assert!(
        matches!(int_err, SubagentError::Runtime(ref m) if m.contains("not committed")),
        "expected uncommitted caller rejection on interrupt_agent: {int_err:?}"
    );
    h.manager.set_test_gate(None);
    spawn_gate.release.notify_waiters();
    pending_spawn.await.unwrap().unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/pending",
        AgentStatus::Completed,
    )
    .await;

    // Shutdown caller is also rejected.
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&pending_sid).unwrap().status = AgentStatus::Shutdown;
    }
    let send_shut = h
        .manager
        .send_agent_message(
            &pending_sid,
            "/root",
            AgentMessageMode::Note,
            "hi".into(),
            None,
            "c-shut-send",
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(send_shut, SubagentError::ShuttingDown),
        "{send_shut:?}"
    );
    let int_shut = h
        .manager
        .interrupt_agent(&pending_sid, "/root/w", None, "c-shut-int", &cancel)
        .await
        .unwrap_err();
    assert!(
        matches!(int_shut, SubagentError::ShuttingDown),
        "{int_shut:?}"
    );

    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_note_cancel_when_concurrent_drain_already_flushed_commits_taint() {
    check_idle_note_cancel_after_delivery(false).await;
}

#[tokio::test]
async fn tool_note_cancel_after_concurrent_delivery_keeps_accepted_receipt() {
    check_idle_note_cancel_after_delivery(true).await;
}

async fn check_idle_note_cancel_after_delivery(tool: bool) {
    let cancel2 = CancellationToken::new();
    let build2_path = "/root/build2";
    let h2 = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![vec![completed_text_response("b2-done")]])],
    )
    .await;
    h2.begin_root_checkpoint(8);
    h2.manager
        .spawn_agent(
            &h2.root_id,
            "build2",
            "init".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u8"),
            "c-spawn-b2",
            &cancel2,
        )
        .await
        .unwrap();
    wait_for_status(
        &h2.manager,
        &h2.root_id,
        build2_path,
        AgentStatus::Completed,
    )
    .await;
    let b2_sid = h2.manager.resolve_target(&h2.root_id, build2_path).unwrap();

    // Open prompt 9 and keep root taint clean before sending Note from /root to /root/build2.
    h2.begin_root_checkpoint(9);
    let gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    if tool {
        h2.manager.set_drain_gate_for(&b2_sid, Some(gate.clone()));
    } else {
        h2.manager.set_test_gate(Some(gate.clone()));
    }
    let c_note = CancellationToken::new();
    let mgr_c = if tool {
        h2.manager.clone().for_tool_calls()
    } else {
        h2.manager.clone()
    };
    let root_c = h2.root_id.clone();
    let cc = c_note.clone();
    let note_task = tokio::spawn(async move {
        mgr_c
            .send_agent_message(
                &root_c,
                "/root/build2",
                AgentMessageMode::Note,
                "concurrent-flushed-note".into(),
                Some("u9"),
                "c-note-c1",
                &cc,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
        .await
        .unwrap();

    if tool {
        // The actor owns the drain lock, but has not sent its receipt yet.
        // Cancel and wait for the actual pending-only resolution path.
        let checking = SpawnTestGate::new(SpawnPause::BeforeListMerge);
        h2.manager.set_pending_check_gate(Some(checking.clone()));
        c_note.cancel();
        tokio::time::timeout(Duration::from_secs(3), checking.entered.notified())
            .await
            .unwrap();
        h2.manager.set_drain_gate(None);
        gate.release.notify_one();
        h2.manager.set_pending_check_gate(None);
        checking.release.notify_one();
    } else {
        // Before Note's DrainAgentInbox runs, trigger a concurrent direct drain on /root/build2 so
        // the Note envelope is already flushed and persisted to .jsonl!
        let b2_ref = h2.child_handles.lock().unwrap()[&b2_sid].clone();
        let (acc_tx, acc_rx) = tokio::sync::oneshot::channel();
        b2_ref
            .command_sender()
            .send(SessionCommand::DrainAgentInbox {
                wake_if_idle: false,
                turn_id: None,
                origin_message_id: None,
                execution_permit: None,
                accept: acc_tx,
            })
            .unwrap();
        acc_rx.await.unwrap().unwrap();
        assert_eq!(h2.manager.pending_inbox_len(&b2_sid), 0);

        // Cancel Note at BeforeInitialSubmit -> try_cancel_uncommitted_idle_note sees it was already
        // delivered, commits acceptance + taint, and does NOT clear prompt 9 taint!
        c_note.cancel();
        h2.manager.set_test_gate(None);
        gate.release.notify_waiters();
    }
    let res = note_task.await.unwrap();
    if tool {
        assert!(res.unwrap().accepted);
    } else {
        assert!(res.is_err());
    }
    assert!(
        h2.root_handle
            .rewind_state()
            .unwrap()
            .range_has_subagent(&[], 9),
        "already-flushed Note canceled at BeforeInitialSubmit must preserve prompt 9 Subagent taint"
    );
    assert_eq!(h2.manager.in_flight_delivery_count(&b2_sid), 0);
    h2.manager.shutdown_descendants().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_note_cancel_after_purge_and_reload_still_serializes_with_new_gen_drain() {
    let cancel = CancellationToken::new();
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![
            ("default", vec![vec![completed_text_response("gen1-done")]]),
            ("default", vec![vec![completed_text_response("gen2-done")]]),
        ],
    )
    .await;
    h.begin_root_checkpoint(1);
    h.manager
        .spawn_agent(
            &h.root_id,
            "w",
            "init".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-c3",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w", AgentStatus::Completed).await;
    let w_sid = h.manager.resolve_target(&h.root_id, "/root/w").unwrap();
    let gen1 = {
        let state = h.manager.shared.tree.lock().unwrap();
        state.runtimes_by_session.get(&w_sid).unwrap().runtime_gen
    };

    // Pause idle Note at BeforeInitialSubmit (pinning gen1 and queuing inbox_seq in node.inbox).
    h.begin_root_checkpoint(2);
    let submit_gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    h.manager.set_test_gate(Some(submit_gate.clone()));
    let note_cancel = CancellationToken::new();
    let mgr_note = h.manager.clone();
    let root_note = h.root_id.clone();
    let nc = note_cancel.clone();
    let note_task = tokio::spawn(async move {
        mgr_note
            .send_agent_message(
                &root_note,
                "/root/w",
                AgentMessageMode::Note,
                "note-across-purge-reload".into(),
                Some("u2"),
                "c-note-c3",
                &nc,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), submit_gate.entered.notified())
        .await
        .unwrap();

    // Purge gen1 as crashed while Note holds gen1's BeforeInitialSubmit gate, then reload gen2
    // via a Queue message whose DrainAgentInbox parks while holding node-level drain_lock.
    super::purge_dead_child_runtime(&h.manager.shared, &w_sid, gen1);
    let drain_gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    h.manager
        .set_drain_gate_for(&w_sid, Some(drain_gate.clone()));
    h.manager.set_test_gate(None);
    let mgr_reload = h.manager.clone();
    let root_reload = h.root_id.clone();
    let cancel_reload = CancellationToken::new();
    let reload_task = tokio::spawn(async move {
        mgr_reload
            .send_agent_message(
                &root_reload,
                "/root/w",
                AgentMessageMode::Queue,
                "reload-gen2".into(),
                Some("u2"),
                "c-reload-c3",
                &cancel_reload,
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), drain_gate.entered.notified())
        .await
        .unwrap();

    // Cancel gen1 Note and release BeforeInitialSubmit: cancel must block on node-level drain_lock
    // held by gen2 rather than racing into node.inbox unlocked!
    note_cancel.cancel();
    submit_gate.release.notify_waiters();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !note_task.is_finished(),
        "try_cancel_uncommitted_idle_note must wait on node-level drain_lock held by reloaded gen2"
    );

    h.manager.set_drain_gate(None);
    drain_gate.release.notify_waiters();
    reload_task.await.unwrap().unwrap();
    let _ = note_task.await.unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w", AgentStatus::Completed).await;
    assert_eq!(h.manager.pending_inbox_len(&w_sid), 0);
    assert!(
        h.root_handle
            .rewind_state()
            .unwrap()
            .range_has_subagent(&[], 2),
        "delivered Note drained by gen2 must preserve prompt 2 Subagent taint"
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_agent_and_list_agents_reject_uncommitted_and_shutdown_callers() {
    let h = TreeHarness::new(2, WaitBounds::default(), vec![], vec![]).await;
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        let mut pending = TreeNode::new_child(
            h.root_id.clone(),
            "pending-caller".into(),
            h.root_id.clone(),
            "/root/pending".into(),
            "pending".into(),
            "worker".into(),
            ForkTurns::None,
        );
        pending.status = AgentStatus::PendingInit;
        state
            .nodes_by_session
            .insert("pending-caller".into(), pending);

        let mut shut = TreeNode::new_child(
            h.root_id.clone(),
            "shutdown-caller".into(),
            h.root_id.clone(),
            "/root/shut".into(),
            "shut".into(),
            "worker".into(),
            ForkTurns::None,
        );
        shut.status = AgentStatus::Shutdown;
        state
            .nodes_by_session
            .insert("shutdown-caller".into(), shut);

        let mut tomb = TreeNode::new_child(
            h.root_id.clone(),
            "tomb-caller".into(),
            h.root_id.clone(),
            "/root/tomb".into(),
            "tomb".into(),
            "worker".into(),
            ForkTurns::None,
        );
        tomb.status = AgentStatus::Interrupted;
        tomb.resumable = false;
        tomb.uninitialized_tombstone = true;
        state.nodes_by_session.insert("tomb-caller".into(), tomb);
        state.path_to_session.insert(
            "/root/tomb".into(),
            PathEntry::Committed("tomb-caller".into()),
        );
    }

    let cancel = CancellationToken::new();
    let pending_list = h.manager.list_agents("pending-caller", None).await;
    assert!(matches!(pending_list, Err(SubagentError::Runtime(_))));
    let shut_list = h.manager.list_agents("shutdown-caller", None).await;
    assert_eq!(shut_list, Err(SubagentError::ShuttingDown));
    let tomb_list = h.manager.list_agents("tomb-caller", None).await;
    assert!(matches!(tomb_list, Err(SubagentError::Runtime(_))));

    let pending_wait = h.manager.wait_agent("pending-caller", None, &cancel).await;
    assert!(matches!(pending_wait, Err(SubagentError::Runtime(_))));
    let shut_wait = h.manager.wait_agent("shutdown-caller", None, &cancel).await;
    assert_eq!(shut_wait, Err(SubagentError::ShuttingDown));
    let tomb_wait = h.manager.wait_agent("tomb-caller", None, &cancel).await;
    assert!(matches!(tomb_wait, Err(SubagentError::Runtime(_))));
    let tomb_reserve = TreeState::reserve_path(&h.manager.shared.tree, "tomb-caller", "leaf");
    assert!(matches!(tomb_reserve, Err(SubagentError::Runtime(_))));

    // mark_reload_failed must skip already-Shutdown nodes.
    super::mark_reload_failed(
        &h.manager.shared,
        "shutdown-caller",
        super::ReloadConfigError::ConfigChanged,
    );
    assert!(
        h.manager
            .shared
            .tree
            .lock()
            .unwrap()
            .nodes_by_session
            .get("shutdown-caller")
            .unwrap()
            .reload_failure
            .is_none(),
        "mark_reload_failed must not taint Shutdown node"
    );

    // list_agents must return ShuttingDown after permanent host shutdown flush.
    h.manager.on_host_shutdown_flush().await.unwrap();
    let closed_list = h.manager.list_agents(&h.root_id, None).await;
    assert_eq!(closed_list, Err(SubagentError::ShuttingDown));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drain_ready_continues_after_a_turn_result_exceeds_content_budget() {
    let h = TreeHarness::new(2, WaitBounds::default(), vec![], vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let budget = protocol::ContentBudget::new(256, 32 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        dir.path().join("limited-inbox.jsonl"),
        "sys".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let root_gen = {
        let mut handles = h.manager.shared.live_handles.lock().unwrap();
        let live = handles.get_mut(&h.root_id).unwrap();
        live.session_ref.set_chat_for_test(Some(chat.clone()));
        live.runtime_gen
    };
    let output = serde_json::json!({"explanation":"Verified behavior. ".repeat(2_500)}).to_string();
    assert!(output.len() > 32 * 1024 && output.len() < 64 * 1024);
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        let root = state.nodes_by_session.get_mut(&h.root_id).unwrap();
        for (id, kind, body) in [
            ("large-result", AgentMessageKind::TurnResult, output),
            (
                "next-note",
                AgentMessageKind::Message,
                "The tests are ready.".into(),
            ),
        ] {
            let is_result = kind == AgentMessageKind::TurnResult;
            root.inbox.enqueue(
                protocol::AgentMessageDraft {
                    message_id: id.into(),
                    sender_session_id: "child-1".into(),
                    sender_path: "/root/reviewer".into(),
                    recipient_session_id: h.root_id.clone(),
                    recipient_path: "/root".into(),
                    kind,
                    turn_id: is_result.then(|| "review-turn".to_owned()),
                    status: is_result.then_some(protocol::AgentTurnStatus::Completed),
                    body,
                    background_tasks: None,
                    truncated: false,
                },
                DeliveryTiming::Note,
            );
        }
    }
    let drainer =
        super::NodeInboxDrainer::for_session(&h.manager.shared, h.root_id.clone(), root_gen);
    assert_eq!(drainer.drain_ready(false, false, "").await.unwrap(), 2);
    let history = chat.items().await.unwrap();
    assert!(history.iter().any(|item| matches!(
        item, ConversationItem::AgentMessage(msg) if msg.message_id == "large-result"
            && msg.status == Some(protocol::AgentTurnStatus::Errored) && msg.truncated
            && msg.body.contains("content budget")
    )));
    assert!(history.iter().any(|item| matches!(
        item, ConversationItem::AgentMessage(msg) if msg.message_id == "next-note"
    )));
    assert_eq!(drainer.drain_ready(false, false, "").await.unwrap(), 0);
    drop(history);

    let usage = budget.snapshot();
    let reserved = budget
        .try_reserve(0, usage.max_bytes - usage.bytes)
        .unwrap();
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state
            .nodes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .inbox
            .enqueue(
                protocol::AgentMessageDraft {
                    message_id: "unfunded-result".into(),
                    sender_session_id: "child-1".into(),
                    sender_path: "/root/reviewer".into(),
                    recipient_session_id: h.root_id.clone(),
                    recipient_path: "/root".into(),
                    kind: AgentMessageKind::TurnResult,
                    turn_id: Some("later-review".into()),
                    status: Some(protocol::AgentTurnStatus::Completed),
                    body: "Review finished.".into(),
                    background_tasks: None,
                    truncated: false,
                },
                DeliveryTiming::Note,
            );
    }
    assert_eq!(drainer.drain_ready(false, false, "").await.unwrap(), 0);
    drop(reserved);
    let wait = tokio::time::timeout(
        Duration::from_secs(2),
        h.manager
            .wait_agent(&h.root_id, None, &CancellationToken::new()),
    )
    .await
    .expect("budget failure should wake the waiter")
    .unwrap();
    assert!(!wait.timed_out && wait.message.contains("content budget"));
    assert_eq!(drainer.drain_ready(false, false, "").await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drain_ready_abort_mid_batch_keeps_first_envelope_committed() {
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::AsyncWrite;

    struct BlockOnSecondWrite {
        remaining_ok: Arc<std::sync::atomic::AtomicUsize>,
        blocked: Arc<tokio::sync::Notify>,
    }

    impl AsyncWrite for BlockOnSecondWrite {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let prev = self
                .remaining_ok
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1));
            if prev.is_ok() {
                Poll::Ready(Ok(buf.len()))
            } else {
                self.blocked.notify_one();
                Poll::Pending
            }
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    let h = TreeHarness::new(2, WaitBounds::default(), vec![], vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let chat_path = dir.path().join("abort-mid-batch.jsonl");
    let remaining_ok = Arc::new(std::sync::atomic::AtomicUsize::new(100));
    let blocked = Arc::new(tokio::sync::Notify::new());
    let chat = chat::ChatStateHandle::spawn_with_writer(
        chat_path,
        BlockOnSecondWrite {
            remaining_ok: Arc::clone(&remaining_ok),
            blocked: Arc::clone(&blocked),
        },
        "sys".into(),
    )
    .await
    .unwrap();
    // Allow exactly 1 envelope write after header/system initialization, then block on 2nd.
    remaining_ok.store(1, Ordering::SeqCst);

    let root_gen = {
        let mut handles = h.manager.shared.live_handles.lock().unwrap();
        let root_live = handles.get_mut(&h.root_id).unwrap();
        root_live.session_ref.set_chat_for_test(Some(chat));
        root_live.runtime_gen
    };

    let (seq1, seq2) = {
        let mut state = h.manager.shared.tree.lock().unwrap();
        let node = state.nodes_by_session.get_mut(&h.root_id).unwrap();
        let mk_draft = |id: &str| protocol::AgentMessageDraft {
            message_id: id.into(),
            sender_session_id: "child-1".into(),
            sender_path: "/root/child-1".into(),
            recipient_session_id: h.root_id.clone(),
            recipient_path: "/root".into(),
            kind: protocol::AgentMessageKind::Message,
            turn_id: None,
            status: None,
            body: format!("body-{id}"),
            background_tasks: None,
            truncated: false,
        };
        let s1 = node.inbox.enqueue(mk_draft("msg-1"), DeliveryTiming::Note);
        let s2 = node.inbox.enqueue(mk_draft("msg-2"), DeliveryTiming::Note);
        (s1, s2)
    };

    let drainer =
        super::NodeInboxDrainer::for_session(&h.manager.shared, h.root_id.clone(), root_gen);
    let drain_task = tokio::spawn(async move { drainer.drain_ready(false, false, "").await });

    tokio::time::timeout(Duration::from_secs(2), blocked.notified())
        .await
        .expect("second envelope write must block");
    drain_task.abort();
    let _ = drain_task.await;

    let state = h.manager.shared.tree.lock().unwrap();
    let node = state.nodes_by_session.get(&h.root_id).unwrap();
    let pending: Vec<u64> = node
        .inbox
        .pending_envelopes()
        .iter()
        .map(|e| e.seq)
        .collect();
    assert!(
        !pending.contains(&seq1),
        "first committed envelope must not remain in node.inbox after mid-batch abort: {pending:?}"
    );
    assert!(
        pending.contains(&seq2),
        "second aborted envelope must remain pending in node.inbox: {pending:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_gen1_drain_ready_waiting_on_drain_lock_rejects_after_purge_and_reload() {
    let cancel = CancellationToken::new();
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![
            ("default", vec![vec![completed_text_response("gen1-done")]]),
            ("default", vec![vec![completed_text_response("gen2-done")]]),
        ],
    )
    .await;
    h.begin_root_checkpoint(1);
    h.manager
        .spawn_agent(
            &h.root_id,
            "w",
            "init".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-i7",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w", AgentStatus::Completed).await;
    let w_sid = h.manager.resolve_target(&h.root_id, "/root/w").unwrap();
    let (gen1, drain_lock) = {
        let state = h.manager.shared.tree.lock().unwrap();
        let rt_gen = state.runtimes_by_session.get(&w_sid).unwrap().runtime_gen;
        let lock = Arc::clone(&state.nodes_by_session.get(&w_sid).unwrap().drain_lock);
        (rt_gen, lock)
    };

    // Hold TreeNode::drain_lock while gen1 worker starts drain_ready (passes pre-lock check, then blocks on drain_lock).
    let held = drain_lock.lock().await;
    let drainer_gen1 = super::NodeInboxDrainer::for_session(&h.manager.shared, w_sid.clone(), gen1);
    let drain_task = tokio::spawn(async move { drainer_gen1.drain_ready(false, false, "").await });
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Purge gen1 runtime and trigger gen2 reload + enqueue via send_agent_message(Queue) while gen1 is parked on drain_lock.
    super::purge_dead_child_runtime(&h.manager.shared, &w_sid, gen1);
    let mgr_gen2 = h.manager.clone();
    let root_gen2 = h.root_id.clone();
    let cancel_gen2 = cancel.clone();
    let reload_task = tokio::spawn(async move {
        mgr_gen2
            .send_agent_message(
                &root_gen2,
                "/root/w",
                AgentMessageMode::Queue,
                "for-gen2".into(),
                Some("u2"),
                "c-send-gen2-i7",
                &cancel_gen2,
            )
            .await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ready = {
            let state = h.manager.shared.tree.lock().unwrap();
            let gen2_ok = state
                .runtimes_by_session
                .get(&w_sid)
                .is_some_and(|rt| rt.runtime_gen > gen1);
            let has_msg = state
                .nodes_by_session
                .get(&w_sid)
                .is_some_and(|n| !n.inbox.pending_envelopes().is_empty());
            gen2_ok && has_msg
        };
        if ready {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for gen2 reload + enqueue while drain_lock is held"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(held);

    let err = drain_task.await.unwrap().expect_err(
        "stale gen1 drainer waking after purge+reload must reject instead of stealing gen2 inbox",
    );
    assert!(
        err.contains("stale session runtime"),
        "unexpected error for stale gen1 drain_ready: {err}"
    );
    reload_task.await.unwrap().unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w", AgentStatus::Completed).await;
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_agent_dropped_after_cancel_keeps_fence_until_provisional_effect_finalizes() {
    let cancel = CancellationToken::new();
    let child_started = Arc::new(Notify::new());
    let child_release = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                completed_text_response("child-init"),
                ScriptedResponse::Gated {
                    started: Arc::clone(&child_started),
                    release: Arc::clone(&child_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: protocol::ConversationResponse::assistant("late", Vec::new()),
                    }],
                },
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    h.manager
        .spawn_agent(
            &h.root_id,
            "w",
            "init".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-i8",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/w", AgentStatus::Completed).await;

    h.begin_root_checkpoint(2);
    h.manager
        .send_agent_message(
            &h.root_id,
            "/root/w",
            AgentMessageMode::Queue,
            "stay running".into(),
            Some("u2"),
            "c-send-i8",
            &cancel,
        )
        .await
        .unwrap();
    child_started.notified().await;

    // Issue interrupt and drop its future once Cancel has been dispatched; PostCancelInterruptGuard::drop must track the fence.
    let mgr = h.manager.clone();
    let root_id = h.root_id.clone();
    let intr_cancel = cancel.clone();
    let mut intr_fut =
        Box::pin(mgr.interrupt_agent(&root_id, "/root/w", Some("u2"), "c-intr-i8", &intr_cancel));
    let _ = tokio::time::timeout(Duration::from_millis(5), &mut intr_fut).await;
    drop(intr_fut);
    child_release.notify_waiters();

    h.manager.on_host_shutdown_flush().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explorer_without_eager_exposes_three_tools_without_bridge() {
    let mut roles = RoleCatalog::builtin();
    let mut explorer = roles.get("explorer").unwrap().clone();
    explorer.allowed_tools = Some(
        ["read_file", "list_dir", "grep"]
            .map(str::to_owned)
            .to_vec(),
    );
    explorer.fork_turns = Some(ForkTurns::None);
    roles.upsert_md_override(explorer, "test explorer").unwrap();
    let f = HostTreeFixture::new(
        vec![
            calls_response(vec![make_tool_call(
                "spawn-ex-1",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "ex",
                    "message": "explore repo",
                    "agent_type": "explorer"
                }),
            )]),
            completed_text_response("root-done"),
        ],
        vec![("explorer", vec![vec![completed_text_response("ex-ok")]])],
        |w, _| {
            w.with_role_catalog(roles)
                .with_tools_config(tools::ToolsConfig::default())
        },
    )
    .await;

    let out = prompt_outcome(&f.root_handle, "p1", "go").await;
    assert!(
        matches!(out, crate::TurnOutcome::Completed { .. }),
        "{out:?}"
    );
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/ex",
        AgentStatus::Completed,
    )
    .await;

    let reqs = {
        let probes = f.child_probes.lock().unwrap();
        probes["explorer"][0].captured_requests()
    };
    let tools: std::collections::BTreeSet<String> =
        reqs[0].tools.iter().map(|t| t.name.clone()).collect();
    assert_eq!(
        tools,
        std::collections::BTreeSet::from([
            "read_file".to_string(),
            "list_dir".to_string(),
            "grep".to_string(),
        ]),
        "explorer without eager must expose only read_file/list_dir/grep: {tools:?}"
    );
    let sys = match reqs[0].items.first() {
        Some(ConversationItem::System(s)) => s.content.as_str(),
        other => panic!("missing system: {other:?}"),
    };
    assert!(!sys.contains("tool_search\":"), "{sys}");
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explorer_with_parent_eager_retains_bridge_and_calls_all_three_tools() {
    let mut seeded_needle = None;
    let f = HostTreeFixture::new(
        vec![
            calls_response(vec![make_tool_call(
                "root-search",
                "tool_search",
                serde_json::json!({"query": "select:spawn_agent"}),
            )]),
            calls_response(vec![make_tool_call(
                "spawn-ex-eager",
                "tool_call",
                serde_json::json!({
                    "name": "spawn_agent",
                    "arguments": {
                        "task_name": "ex",
                        "message": "use all three tools",
                        "agent_type": "explorer"
                    }
                }),
            )]),
            completed_text_response("root-done"),
        ],
        vec![(
            "explorer",
            vec![vec![
                calls_response(vec![
                    make_tool_call(
                        "ex-read",
                        "read_file",
                        serde_json::json!({"file_path": "needle.txt"}),
                    ),
                    make_tool_call(
                        "ex-search",
                        "tool_search",
                        serde_json::json!({"query": "select:grep,list_dir"}),
                    ),
                ]),
                calls_response(vec![
                    make_tool_call(
                        "ex-grep",
                        "tool_call",
                        serde_json::json!({"name": "grep", "arguments": {"pattern": "NEEDLE_TOKEN"}}),
                    ),
                    make_tool_call(
                        "ex-ls",
                        "tool_call",
                        serde_json::json!({"name": "list_dir", "arguments": {"file_path": "."}}),
                    ),
                ]),
                completed_text_response("explored-all-three"),
            ]],
        )],
        |w, root_dir| {
            std::fs::write(root_dir.join("needle.txt"), "NEEDLE_TOKEN\n").unwrap();
            seeded_needle = Some(root_dir);
            w.with_tools_config(
                tools::ToolsConfig::default()
                    .with_mode(tools::ToolsLoadMode::Auto)
                    .with_eager(["read_file"]),
            )
        },
    )
    .await;

    let out = prompt_outcome(&f.root_handle, "p1", "go").await;
    assert!(
        matches!(out, crate::TurnOutcome::Completed { .. }),
        "{out:?}"
    );
    wait_for_status(
        &f.manager,
        &f.root_handle.session_id(),
        "/root/ex",
        AgentStatus::Completed,
    )
    .await;
    f.sync_child_paths().await;

    let child_snap = f
        .child_ref("/root/ex")
        .snapshot_for_fork()
        .await
        .unwrap()
        .child_config;
    for expected in ["read_file", "list_dir", "grep", "tool_search", "tool_call"] {
        assert!(
            child_snap.effective_tool_scope.allows(expected),
            "effective_tool_scope missing {expected}: {:?}",
            child_snap.effective_tool_scope
        );
        assert!(
            child_snap.reload_spec.effective_tool_scope.allows(expected),
            "reload_spec missing {expected}: {:?}",
            child_snap.reload_spec.effective_tool_scope
        );
    }

    let reqs = {
        let probes = f.child_probes.lock().unwrap();
        probes["explorer"][0].captured_requests()
    };
    let tools: std::collections::BTreeSet<String> =
        reqs[0].tools.iter().map(|t| t.name.clone()).collect();
    assert!(tools.contains("read_file"));
    assert!(tools.contains("tool_search"));
    assert!(tools.contains("tool_call"));
    let last_blob = format!("{:?}", reqs.last().unwrap().items);
    assert!(
        last_blob.contains("NEEDLE_TOKEN"),
        "expected read/grep results: {last_blob}"
    );
    f.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn custom_role_explicitly_disallowing_tool_call_never_re_adds_bridge_under_eager() {
    let dir = tempfile::tempdir().unwrap();
    let root_dir = dir.path().to_path_buf();
    let route = test_route("test-model");
    let sampler_cfg = crate::sampler_config_from_route(&route, 85).unwrap();
    let mut catalog = RoleCatalog::builtin();
    catalog
        .register(agent::AgentRole {
            name: "no_bridge".into(),
            description: "Explicitly forbids tool_call".into(),
            instructions: "Only direct tools.".into(),
            allowed_tools: Some(vec!["read_file".into(), "grep".into()]),
            disallowed_tools: std::collections::BTreeSet::from(["tool_call".to_string()]),
            can_delegate: false,
            can_background_bash: false,
            ..Default::default()
        })
        .unwrap();

    let resolver = ScriptedTestResolver::ok();
    let child_probes: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let probes_1 = Arc::clone(&child_probes);
    let child_batches = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![completed_text_response("init-done")],
        vec![completed_text_response("resumed-done")],
    ])));
    let batches_1 = Arc::clone(&child_batches);
    let child_refs: Arc<Mutex<HashMap<String, SessionRef>>> = Arc::new(Mutex::new(HashMap::new()));
    let refs_obs = Arc::clone(&child_refs);

    let (root_sampler1, _) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "root-search-1",
            "tool_search",
            serde_json::json!({"query": "select:spawn_agent"}),
        )]),
        calls_response(vec![make_tool_call(
            "sp1",
            "tool_call",
            serde_json::json!({
                "name": "spawn_agent",
                "arguments": {
                    "task_name": "nb",
                    "message": "init",
                    "agent_type": "no_bridge",
                    "fork_turns": "none"
                }
            }),
        )]),
        completed_text_response("spawned"),
    ]);
    let wiring1 = SessionWiring::new(sampler_cfg.provider_scope.clone())
        .with_active_route(route.clone())
        .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: dir.path().join("sessions"),
        })
        .with_sampler_override(root_sampler1)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_role_catalog(catalog.clone())
        .with_tools_config(
            tools::ToolsConfig::default()
                .with_mode(tools::ToolsLoadMode::Auto)
                .with_eager(["read_file"]),
        )
        .with_child_sampler_factory(move |_| {
            let batch = batches_1.lock().unwrap().pop_front().unwrap();
            let (s, p) = scripted_handle(batch);
            probes_1.lock().unwrap().push(p);
            s
        })
        .with_child_observer(move |h| {
            refs_obs
                .lock()
                .unwrap()
                .insert(h.session_id(), h.session_ref());
        });

    let h1 = AgentHost::new_session_with_max_turns(
        root_dir.clone(),
        sampler_cfg.clone(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring1,
    )
    .await
    .unwrap();
    let root_path = h1.session_path();
    let mgr1 = h1.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h1, "p1", "spawn").await,
        crate::TurnOutcome::Completed { .. }
    ));
    wait_for_status(&mgr1, &h1.session_id(), "/root/nb", AgentStatus::Completed).await;
    let sid = mgr1.resolve_target(&h1.session_id(), "/root/nb").unwrap();
    let child_ref = {
        let refs = child_refs.lock().unwrap();
        refs[&sid].clone()
    };
    let snap = child_ref.snapshot_for_fork().await.unwrap().child_config;
    assert!(!snap.effective_tool_scope.allows("tool_call"));
    assert!(!snap.reload_spec.effective_tool_scope.allows("tool_call"));
    h1.shutdown().await.unwrap();
    h1.shutdown_history().await.unwrap();

    // Cold resume -> send_agent_message triggers reload & second turn.
    let probes_2 = Arc::clone(&child_probes);
    let batches_2 = Arc::clone(&child_batches);
    let (root_sampler2, _) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "root-search-2",
            "tool_search",
            serde_json::json!({"query": "select:send_agent_message"}),
        )]),
        calls_response(vec![make_tool_call(
            "msg-resumed",
            "tool_call",
            serde_json::json!({
                "name": "send_agent_message",
                "arguments": {
                    "target": "/root/nb",
                    "mode": "queue",
                    "message": "ping resumed"
                }
            }),
        )]),
        completed_text_response("sent"),
    ]);
    let wiring2 = SessionWiring::new(sampler_cfg.provider_scope.clone())
        .with_active_route(route.clone())
        .with_route_catalog(vec![route], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: dir.path().join("sessions"),
        })
        .with_sampler_override(root_sampler2)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_role_catalog(catalog)
        .with_tools_config(
            tools::ToolsConfig::default()
                .with_mode(tools::ToolsLoadMode::Auto)
                .with_eager(["read_file"]),
        )
        .with_child_sampler_factory(move |_| {
            let batch = batches_2.lock().unwrap().pop_front().unwrap();
            let (s, p) = scripted_handle(batch);
            probes_2.lock().unwrap().push(p);
            s
        });
    let h2 = AgentHost::new_session_with_max_turns(
        root_dir,
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        Some(root_path),
        None,
        wiring2,
    )
    .await
    .unwrap();
    let mgr2 = h2.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h2, "p2", "ping").await,
        crate::TurnOutcome::Completed { .. }
    ));
    wait_for_status(&mgr2, &h2.session_id(), "/root/nb", AgentStatus::Completed).await;

    {
        let probes = child_probes.lock().unwrap();
        assert_eq!(probes.len(), 2);
        for (idx, probe) in probes.iter().enumerate() {
            let reqs = probe.captured_requests();
            let tools: std::collections::BTreeSet<String> =
                reqs[0].tools.iter().map(|t| t.name.clone()).collect();
            assert!(
                !tools.contains("tool_call"),
                "probe {idx} must never re-add disallowed tool_call: {tools:?}"
            );
        }
    }
    h2.shutdown().await.unwrap();
    h2.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_delegating_unlisted_role_hides_coordination_tools_on_spawn_and_resume() {
    let dir = tempfile::tempdir().unwrap();
    let root_dir = dir.path().to_path_buf();
    let route = test_route("test-model");
    let sampler_cfg = crate::sampler_config_from_route(&route, 85).unwrap();
    let mut catalog = RoleCatalog::builtin();
    catalog
        .register(agent::AgentRole {
            name: "unlisted_non_delegate".into(),
            description: "All non-coordination tools allowed, can_delegate = false".into(),
            instructions: "Work independently.".into(),
            allowed_tools: None,
            can_delegate: false,
            can_background_bash: true,
            ..Default::default()
        })
        .unwrap();

    let resolver = ScriptedTestResolver::ok();
    let child_probes: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let probes_1 = Arc::clone(&child_probes);
    let child_batches = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![completed_text_response("first")],
        vec![completed_text_response("second")],
    ])));
    let batches_1 = Arc::clone(&child_batches);
    let (root_sampler1, _) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "sp",
            "spawn_agent",
            serde_json::json!({
                "task_name": "leaf",
                "message": "init",
                "agent_type": "unlisted_non_delegate",
                "fork_turns": "none"
            }),
        )]),
        completed_text_response("ok"),
    ]);
    let wiring1 = SessionWiring::new(sampler_cfg.provider_scope.clone())
        .with_active_route(route.clone())
        .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: dir.path().join("sessions"),
        })
        .with_sampler_override(root_sampler1)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_role_catalog(catalog.clone())
        .with_child_sampler_factory(move |_| {
            let (s, p) = scripted_handle(batches_1.lock().unwrap().pop_front().unwrap());
            probes_1.lock().unwrap().push(p);
            s
        });
    let h1 = AgentHost::new_session_with_max_turns(
        root_dir.clone(),
        sampler_cfg.clone(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring1,
    )
    .await
    .unwrap();
    let root_path = h1.session_path();
    let mgr1 = h1.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h1, "p1", "go").await,
        crate::TurnOutcome::Completed { .. }
    ));
    wait_for_status(
        &mgr1,
        &h1.session_id(),
        "/root/leaf",
        AgentStatus::Completed,
    )
    .await;
    h1.shutdown().await.unwrap();
    h1.shutdown_history().await.unwrap();
    h1.shutdown_history().await.unwrap();

    let probes_2 = Arc::clone(&child_probes);
    let batches_2 = Arc::clone(&child_batches);
    let (root_sampler2, _) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "msg",
            "send_agent_message",
            serde_json::json!({
                "target": "/root/leaf",
                "mode": "queue",
                "message": "after resume"
            }),
        )]),
        completed_text_response("ok2"),
    ]);
    let wiring2 = SessionWiring::new(sampler_cfg.provider_scope.clone())
        .with_active_route(route.clone())
        .with_route_catalog(vec![route], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: dir.path().join("sessions"),
        })
        .with_sampler_override(root_sampler2)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_role_catalog(catalog)
        .with_child_sampler_factory(move |_| {
            let (s, p) = scripted_handle(batches_2.lock().unwrap().pop_front().unwrap());
            probes_2.lock().unwrap().push(p);
            s
        });
    let h2 = AgentHost::new_session_with_max_turns(
        root_dir,
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        Some(root_path),
        None,
        wiring2,
    )
    .await
    .unwrap();
    let mgr2 = h2.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h2, "p2", "go2").await,
        crate::TurnOutcome::Completed { .. }
    ));
    wait_for_status(
        &mgr2,
        &h2.session_id(),
        "/root/leaf",
        AgentStatus::Completed,
    )
    .await;

    {
        let probes = child_probes.lock().unwrap();
        assert_eq!(probes.len(), 2);
        for (idx, probe) in probes.iter().enumerate() {
            let reqs = probe.captured_requests();
            let tools: std::collections::BTreeSet<String> =
                reqs[0].tools.iter().map(|t| t.name.clone()).collect();
            for coord in tools::AGENT_COORDINATION_TOOLS {
                assert!(
                    !tools.contains(*coord),
                    "probe {idx} must hide coordination tool {coord}: {tools:?}"
                );
            }
            assert!(tools.contains("read_file"));
        }
    }
    h2.shutdown().await.unwrap();
    h2.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_delegating_allowlist_role_listing_spawn_agent_strips_it_on_spawn_and_resume() {
    let dir = tempfile::tempdir().unwrap();
    let root_dir = dir.path().to_path_buf();
    let route = test_route("test-model");
    let sampler_cfg = crate::sampler_config_from_route(&route, 85).unwrap();
    let mut catalog = RoleCatalog::builtin();
    catalog
        .register(agent::AgentRole {
            name: "explicit_spawn_denied".into(),
            description: "Lists spawn_agent but sets can_delegate = false".into(),
            instructions: "Read only.".into(),
            allowed_tools: Some(vec!["read_file".into(), "spawn_agent".into()]),
            can_delegate: false,
            can_background_bash: false,
            ..Default::default()
        })
        .unwrap();

    let resolver = ScriptedTestResolver::ok();
    let child_probes: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let probes_1 = Arc::clone(&child_probes);
    let child_batches = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![completed_text_response("first")],
        vec![completed_text_response("second")],
    ])));
    let batches_1 = Arc::clone(&child_batches);
    let child_refs: Arc<Mutex<HashMap<String, SessionRef>>> = Arc::new(Mutex::new(HashMap::new()));
    let refs_obs = Arc::clone(&child_refs);
    let (root_sampler1, _) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "sp",
            "spawn_agent",
            serde_json::json!({
                "task_name": "leaf",
                "message": "init",
                "agent_type": "explicit_spawn_denied",
                "fork_turns": "none"
            }),
        )]),
        completed_text_response("ok"),
    ]);
    let wiring1 = SessionWiring::new(sampler_cfg.provider_scope.clone())
        .with_active_route(route.clone())
        .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: dir.path().join("sessions"),
        })
        .with_sampler_override(root_sampler1)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_role_catalog(catalog.clone())
        .with_child_sampler_factory(move |_| {
            let (s, p) = scripted_handle(batches_1.lock().unwrap().pop_front().unwrap());
            probes_1.lock().unwrap().push(p);
            s
        })
        .with_child_observer(move |h| {
            refs_obs
                .lock()
                .unwrap()
                .insert(h.session_id(), h.session_ref());
        });
    let h1 = AgentHost::new_session_with_max_turns(
        root_dir.clone(),
        sampler_cfg.clone(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring1,
    )
    .await
    .unwrap();
    let root_path = h1.session_path();
    let mgr1 = h1.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h1, "p1", "go").await,
        crate::TurnOutcome::Completed { .. }
    ));
    wait_for_status(
        &mgr1,
        &h1.session_id(),
        "/root/leaf",
        AgentStatus::Completed,
    )
    .await;
    let sid = mgr1.resolve_target(&h1.session_id(), "/root/leaf").unwrap();
    let child_ref = {
        let refs = child_refs.lock().unwrap();
        refs[&sid].clone()
    };
    let snap = child_ref.snapshot_for_fork().await.unwrap().child_config;
    assert!(!snap.effective_tool_scope.allows("spawn_agent"));
    h1.shutdown().await.unwrap();
    h1.shutdown_history().await.unwrap();
    h1.shutdown_history().await.unwrap();

    let probes_2 = Arc::clone(&child_probes);
    let batches_2 = Arc::clone(&child_batches);
    let (root_sampler2, _) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "msg",
            "send_agent_message",
            serde_json::json!({
                "target": "/root/leaf",
                "mode": "queue",
                "message": "after resume"
            }),
        )]),
        completed_text_response("ok2"),
    ]);
    let wiring2 = SessionWiring::new(sampler_cfg.provider_scope.clone())
        .with_active_route(route.clone())
        .with_route_catalog(vec![route], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: dir.path().join("sessions"),
        })
        .with_sampler_override(root_sampler2)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_role_catalog(catalog)
        .with_child_sampler_factory(move |_| {
            let (s, p) = scripted_handle(batches_2.lock().unwrap().pop_front().unwrap());
            probes_2.lock().unwrap().push(p);
            s
        });
    let h2 = AgentHost::new_session_with_max_turns(
        root_dir,
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        Some(root_path),
        None,
        wiring2,
    )
    .await
    .unwrap();
    let mgr2 = h2.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h2, "p2", "go2").await,
        crate::TurnOutcome::Completed { .. }
    ));
    wait_for_status(
        &mgr2,
        &h2.session_id(),
        "/root/leaf",
        AgentStatus::Completed,
    )
    .await;

    {
        let probes = child_probes.lock().unwrap();
        assert_eq!(probes.len(), 2);
        for (idx, probe) in probes.iter().enumerate() {
            let reqs = probe.captured_requests();
            let tools: std::collections::BTreeSet<String> =
                reqs[0].tools.iter().map(|t| t.name.clone()).collect();
            assert!(
                !tools.contains("spawn_agent"),
                "probe {idx} must strip spawn_agent when can_delegate=false: {tools:?}"
            );
            assert!(tools.contains("read_file"));
        }
    }
    h2.shutdown().await.unwrap();
    h2.shutdown_history().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_reload_and_headless_resume_preserve_interaction_mode_and_strip_ask_user() {
    // Part A: eviction reload under ACP preserves InteractionMode::Acp and strips ask_user.
    let dir_a = tempfile::tempdir().unwrap();
    let root_dir_a = dir_a.path().to_path_buf();
    let route_a = test_route("test-model");
    let sampler_a = crate::sampler_config_from_route(&route_a, 85).unwrap();
    let resolver_a = ScriptedTestResolver::ok();
    let probes_a: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let probes_a_cb = Arc::clone(&probes_a);
    let batches_a = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![completed_text_response("a1")],
        vec![completed_text_response("b1")],
        vec![completed_text_response("a2-reloaded")],
    ])));
    let (root_sampler_a, _) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "sp-a",
            "spawn_agent",
            serde_json::json!({"task_name": "a", "message": "init a", "fork_turns": "none"}),
        )]),
        completed_text_response("spawned-a"),
        calls_response(vec![make_tool_call(
            "sp-b",
            "spawn_agent",
            serde_json::json!({"task_name": "b", "message": "init b", "fork_turns": "none"}),
        )]),
        completed_text_response("spawned-b"),
        calls_response(vec![make_tool_call(
            "wake-a",
            "send_agent_message",
            serde_json::json!({"target": "/root/a", "mode": "queue", "message": "wake a"}),
        )]),
        completed_text_response("done-a"),
    ]);
    let refs_a: Arc<Mutex<HashMap<String, SessionRef>>> = Arc::new(Mutex::new(HashMap::new()));
    let refs_a_obs = Arc::clone(&refs_a);
    let wiring_a = SessionWiring::new(sampler_a.provider_scope.clone())
        .with_active_route(route_a.clone())
        .with_route_catalog(vec![route_a], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: dir_a.path().join("sessions"),
        })
        .with_interaction_mode(agent::InteractionMode::Acp)
        .with_max_resident_subagents(1)
        .with_sampler_override(root_sampler_a)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver_a) as Arc<dyn ChildConfigResolver>)
        .with_child_observer(move |h| {
            refs_a_obs
                .lock()
                .unwrap()
                .insert(h.session_id(), h.session_ref());
        })
        .with_child_sampler_factory(move |_| {
            let (s, p) = scripted_handle(batches_a.lock().unwrap().pop_front().unwrap());
            probes_a_cb.lock().unwrap().push(p);
            s
        });
    let h_acp = AgentHost::new_session_with_max_turns(
        root_dir_a,
        sampler_a,
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring_a,
    )
    .await
    .unwrap();
    let mgr_a = h_acp.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h_acp, "pa1", "a").await,
        crate::TurnOutcome::Completed { .. }
    ));
    wait_for_status(
        &mgr_a,
        &h_acp.session_id(),
        "/root/a",
        AgentStatus::Completed,
    )
    .await;
    assert!(matches!(
        prompt_outcome(&h_acp, "pb1", "b").await,
        crate::TurnOutcome::Completed { .. }
    ));
    wait_for_status(
        &mgr_a,
        &h_acp.session_id(),
        "/root/b",
        AgentStatus::Completed,
    )
    .await;
    assert!(matches!(
        prompt_outcome(&h_acp, "pa2", "reload a").await,
        crate::TurnOutcome::Completed { .. }
    ));
    wait_for_status(
        &mgr_a,
        &h_acp.session_id(),
        "/root/a",
        AgentStatus::Completed,
    )
    .await;
    {
        let locked = probes_a.lock().unwrap();
        assert_eq!(locked.len(), 3, "a, b, and evicted+reloaded a");
        let reloaded_reqs = locked[2].captured_requests();
        let tools: std::collections::BTreeSet<String> = reloaded_reqs[0]
            .tools
            .iter()
            .map(|t| t.name.clone())
            .collect();
        assert!(
            !tools.contains("ask_user"),
            "reloaded ACP child must not expose ask_user: {tools:?}"
        );
        let sys = match reloaded_reqs[0].items.first() {
            Some(ConversationItem::System(s)) => s.content.as_str(),
            other => panic!("missing system: {other:?}"),
        };
        assert!(!sys.contains("non-interactive headless mode"), "{sys}");
        assert!(
            sys.contains(
                "You are a Tandrio subagent working on a delegated task for a parent agent."
            ),
            "{sys}"
        );
    }
    let a_sid = mgr_a
        .resolve_target(&h_acp.session_id(), "/root/a")
        .unwrap();
    let a_ref = refs_a.lock().unwrap()[&a_sid].clone();
    let a_snap = a_ref.snapshot_for_fork().await.unwrap().child_config;
    assert_eq!(
        a_snap.prompt_profile.interaction_mode,
        agent::InteractionMode::Acp
    );
    assert!(!a_snap.effective_tool_scope.allows("ask_user"));
    h_acp.shutdown().await.unwrap();

    // Part B: Interactive session resumed as Headless forces InteractionMode::Headless on child reload & strips ask_user.
    let dir_b = tempfile::tempdir().unwrap();
    let root_dir_b = dir_b.path().to_path_buf();
    let route_b = test_route("test-model");
    let sampler_b = crate::sampler_config_from_route(&route_b, 85).unwrap();
    let resolver_b = ScriptedTestResolver::ok();
    let probes_b: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let probes_b1 = Arc::clone(&probes_b);
    let batches_b = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![completed_text_response("c-init")],
        vec![completed_text_response("c-headless")],
    ])));
    let batches_b1 = Arc::clone(&batches_b);
    let (root_sampler_b1, _) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "sp-c",
            "spawn_agent",
            serde_json::json!({"task_name": "child", "message": "init", "fork_turns": "none"}),
        )]),
        completed_text_response("spawned-interactive"),
    ]);
    let wiring_b1 = SessionWiring::new(sampler_b.provider_scope.clone())
        .with_active_route(route_b.clone())
        .with_route_catalog(vec![route_b.clone()], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: dir_b.path().join("sessions"),
        })
        .with_sampler_override(root_sampler_b1)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver_b) as Arc<dyn ChildConfigResolver>)
        .with_child_sampler_factory(move |_| {
            let (s, p) = scripted_handle(batches_b1.lock().unwrap().pop_front().unwrap());
            probes_b1.lock().unwrap().push(p);
            s
        });
    let h_int = AgentHost::new_session_with_max_turns(
        root_dir_b.clone(),
        sampler_b.clone(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring_b1,
    )
    .await
    .unwrap();
    let root_path_b = h_int.session_path();
    let mgr_b1 = h_int.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h_int, "pb-init", "go").await,
        crate::TurnOutcome::Completed { .. }
    ));
    wait_for_status(
        &mgr_b1,
        &h_int.session_id(),
        "/root/child",
        AgentStatus::Completed,
    )
    .await;
    h_int.shutdown().await.unwrap();
    h_int.shutdown_history().await.unwrap();

    // Resume in Headless mode.
    let probes_b2 = Arc::clone(&probes_b);
    let batches_b2 = Arc::clone(&batches_b);
    let (root_sampler_b2, _) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "wake-c",
            "send_agent_message",
            serde_json::json!({"target": "/root/child", "mode": "queue", "message": "run headless"}),
        )]),
        completed_text_response("done-headless"),
    ]);
    let refs_b: Arc<Mutex<HashMap<String, SessionRef>>> = Arc::new(Mutex::new(HashMap::new()));
    let refs_b_obs = Arc::clone(&refs_b);
    let wiring_b2 = SessionWiring::new(sampler_b.provider_scope.clone())
        .with_active_route(route_b.clone())
        .with_route_catalog(vec![route_b], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: dir_b.path().join("sessions"),
        })
        .with_interaction_mode(agent::InteractionMode::Headless)
        .with_sampler_override(root_sampler_b2)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver_b) as Arc<dyn ChildConfigResolver>)
        .with_child_observer(move |h| {
            refs_b_obs
                .lock()
                .unwrap()
                .insert(h.session_id(), h.session_ref());
        })
        .with_child_sampler_factory(move |_| {
            let (s, p) = scripted_handle(batches_b2.lock().unwrap().pop_front().unwrap());
            probes_b2.lock().unwrap().push(p);
            s
        });
    let h_headless = AgentHost::new_session_with_max_turns(
        root_dir_b,
        sampler_b,
        Arc::new(AtomicPermission::allow_all()),
        Some(root_path_b),
        None,
        wiring_b2,
    )
    .await
    .unwrap();
    let mgr_b2 = h_headless.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h_headless, "pb-res", "wake").await,
        crate::TurnOutcome::Completed { .. }
    ));
    wait_for_status(
        &mgr_b2,
        &h_headless.session_id(),
        "/root/child",
        AgentStatus::Completed,
    )
    .await;
    {
        let locked = probes_b.lock().unwrap();
        assert_eq!(locked.len(), 2);
        let reqs = locked[1].captured_requests();
        let tools: std::collections::BTreeSet<String> =
            reqs[0].tools.iter().map(|t| t.name.clone()).collect();
        assert!(
            !tools.contains("ask_user"),
            "headless resumed child must strip ask_user: {tools:?}"
        );
        let sys = match reqs[0].items.first() {
            Some(ConversationItem::System(s)) => s.content.as_str(),
            other => panic!("missing system: {other:?}"),
        };
        assert!(
            sys.contains("Never ask the user directly."),
            "subagent prompt must forbid asking user: {sys}"
        );
    }
    let c_sid = mgr_b2
        .resolve_target(&h_headless.session_id(), "/root/child")
        .unwrap();
    let c_ref = refs_b.lock().unwrap()[&c_sid].clone();
    let c_snap = c_ref.snapshot_for_fork().await.unwrap().child_config;
    assert_eq!(
        c_snap.prompt_profile.interaction_mode,
        agent::InteractionMode::Headless
    );
    assert!(!c_snap.effective_tool_scope.allows("ask_user"));
    h_headless.shutdown().await.unwrap();
}

#[test]
fn chat_completions_system_prompt_stays_byte_identical_after_tool_image_across_modes() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = Arc::new(tools::ToolBridge::mvp());
    let primary_caps = agent::AgentCapabilities {
        self_path: "/root".into(),
        role_name: "default".into(),
        role_instructions: String::new(),
        can_background_bash: true,
        max_resident_subagents: 2,
        wait_bounds: tools::WaitBounds::default(),
        available_roles: Vec::new(),
        available_models: Vec::new(),
        registered_tools: bridge.callable_tool_names(),
        deferred_tools: bridge.hidden_deferred_names(),
        ..Default::default()
    };
    let subagent_caps = agent::AgentCapabilities {
        self_path: "/root/worker".into(),
        ..primary_caps.clone()
    };

    let default_profile = PromptProfile::default();
    let test_date = chrono::Local::now().date_naive();
    let shell_cap = bridge.commands().shell_capability();
    let primary_prompt = agent::PromptCompiler::new(
        &default_profile,
        agent::PromptEnvironment {
            cwd: dir.path(),
            date: test_date,
            shell: &shell_cap,
            os: std::env::consts::OS,
            git_branch: None,
            is_git_repo: false,
        },
    )
    .with_tool_surface(crate::host::prompt_tool_surface(&bridge, false))
    .with_capabilities(primary_caps)
    .compile()
    .system_prompt;

    let subagent_prompt = agent::PromptCompiler::new(
        &default_profile,
        agent::PromptEnvironment {
            cwd: dir.path(),
            date: test_date,
            shell: &shell_cap,
            os: std::env::consts::OS,
            git_branch: None,
            is_git_repo: false,
        },
    )
    .with_tool_surface(crate::host::prompt_tool_surface(&bridge, false))
    .with_capabilities(subagent_caps.clone())
    .compile()
    .system_prompt;

    let full_profile = PromptProfile {
        base: agent::SystemPromptBase::Custom("Custom full prompt without image notice.".into()),
        ..PromptProfile::default()
    };
    let full_prompt = agent::PromptCompiler::new(
        &full_profile,
        agent::PromptEnvironment {
            cwd: dir.path(),
            date: test_date,
            shell: &shell_cap,
            os: std::env::consts::OS,
            git_branch: None,
            is_git_repo: false,
        },
    )
    .with_tool_surface(crate::host::prompt_tool_surface(&bridge, false))
    .with_capabilities(subagent_caps)
    .compile()
    .system_prompt;

    let scope = ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5");
    for (label, sys_prompt) in [
        ("primary", primary_prompt),
        ("subagent", subagent_prompt),
        ("full", full_prompt),
    ] {
        let base_req = protocol::ConversationRequest::new(
            scope.clone(),
            vec![
                ConversationItem::system(sys_prompt),
                ConversationItem::user("hi"),
            ],
            Vec::new(),
        );
        let mut with_image_req = base_req.clone();
        with_image_req.items.push(ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ));
        with_image_req
            .items
            .push(ConversationItem::ToolResult(protocol::ToolResultItem {
                tool_call_id: "c1".into(),
                content: "ok".into(),
                images: vec![protocol::ImageRef::Url {
                    url: "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".into(),
                }],
                ok: Some(true),
                display: None,
                outcome: Some(protocol::InvocationOutcome::Succeeded),
                control: None,
            }));
        let wire_before = protocol::encode_chat_completions(&base_req).unwrap();
        let wire_after = protocol::encode_chat_completions(&with_image_req).unwrap();
        assert_eq!(
            wire_before["messages"][0]["content"], wire_after["messages"][0]["content"],
            "{label} system[0] mutated on Chat Completions wire after tool image"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn markdown_custom_role_discovers_spawns_propagates_grandchild_max_turns_and_resumes() {
    use std::collections::VecDeque;

    let dir = tempfile::tempdir().unwrap();
    let root_dir = dir.path().join("workspace");
    let roles_dir = root_dir.join(".tandrio").join("agents");
    std::fs::create_dir_all(&roles_dir).unwrap();

    // Custom delegating role capped at max_turns = 3 with prompt_mode = full and model = inherit.
    std::fs::write(
        roles_dir.join("grand_tester.md"),
        "---\n\
        name: grand_tester\n\
        description: Full-prompt delegating tester\n\
        tools: [read_file, mcp__ext__ping, spawn_agent, wait_agent]\n\
        disallowed_tools: [bash]\n\
        model: inherit\n\
        fork_turns: none\n\
        can_delegate: true\n\
        max_turns: 3\n\
        prompt_mode: full\n\
        color: celestial-teal\n\
        ---\n\
        Custom markdown role prompt.\n",
    )
    .unwrap();
    // Invalid .md omitting required `name` must warn-and-skip without blocking startup.
    std::fs::write(
        roles_dir.join("explorer.md"),
        "---\ndescription: Attempted override\n---\nBad override",
    )
    .unwrap();

    let route = test_route("gpt-5");
    let sampler_cfg = crate::sampler_config_from_route(&route, 85).unwrap();
    let scope = sampler_cfg.provider_scope.clone();
    let resolver = ScriptedTestResolver::ok();
    let child_refs: Arc<Mutex<HashMap<String, SessionRef>>> = Arc::new(Mutex::new(HashMap::new()));
    let probes_1: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let batches_1: Arc<Mutex<VecDeque<Vec<sampler::ScriptedResponse>>>> =
        Arc::new(Mutex::new(VecDeque::from([
            // Child 1: spawns grandchild then waits for it.
            vec![
                calls_response(vec![make_tool_call(
                    "g1",
                    "spawn_agent",
                    serde_json::json!({"task_name": "gc", "message": "check"}),
                )]),
                calls_response(vec![make_tool_call(
                    "w1",
                    "wait_agent",
                    serde_json::json!({}),
                )]),
                completed_text_response("child done"),
            ],
            // Grandchild 1: simple completion.
            vec![completed_text_response("grandchild done")],
        ])));

    let (root_sampler1, root_probe1) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "sp1",
            "spawn_agent",
            serde_json::json!({
                "task_name": "lead",
                "message": "delegate",
                "agent_type": "grand_tester"
            }),
        )]),
        calls_response(vec![make_tool_call(
            "rw1",
            "wait_agent",
            serde_json::json!({}),
        )]),
        completed_text_response("root done"),
    ]);

    let refs_obs = Arc::clone(&child_refs);
    let probes_obs = Arc::clone(&probes_1);
    let batches_obs = Arc::clone(&batches_1);
    let wiring1 = SessionWiring::new(scope.clone())
        .with_active_route(route.clone())
        .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: dir.path().join("sessions"),
        })
        .with_sampler_override(root_sampler1)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_child_sampler_factory(move |_| {
            let batch = batches_obs.lock().unwrap().pop_front().unwrap();
            let (s, p) = scripted_handle(batch);
            probes_obs.lock().unwrap().push(p);
            s
        })
        .with_child_observer(move |h| {
            refs_obs
                .lock()
                .unwrap()
                .insert(h.session_id(), h.session_ref());
        });

    let h1 = AgentHost::new_session_with_max_turns(
        root_dir.clone(),
        sampler_cfg.clone(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        Some(50),
        wiring1,
    )
    .await
    .unwrap();
    let mut ev1 = h1.subscribe().unwrap();
    let root_path = h1.session_path();
    let mgr1 = h1.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h1, "p1", "go").await,
        crate::TurnOutcome::Completed { .. }
    ));
    let mut notices = Vec::new();
    while let Ok(ev) = ev1.try_recv() {
        if let crate::SessionEvent::Notice { text } = ev {
            notices.push(text);
        }
    }
    assert!(
        notices.iter().any(|n| n.contains("built-in")),
        "built-in override in .md must emit a notice: {notices:?}"
    );
    let root_reqs = root_probe1.captured_requests();
    let root_sys = match root_reqs[0].items.first() {
        Some(ConversationItem::System(s)) => s.content.as_str(),
        other => panic!("missing root system: {other:?}"),
    };
    assert!(
        root_sys.contains("grand_tester"),
        "discovered .md role must appear in system prompt: {root_sys}"
    );

    let lead_sid = mgr1.resolve_target(&h1.session_id(), "/root/lead").unwrap();
    let lead_ref = {
        let refs = child_refs.lock().unwrap();
        refs[&lead_sid].clone()
    };
    let lead_snap = lead_ref.snapshot_for_fork().await.unwrap().child_config;
    assert_eq!(lead_snap.max_turns, 3);
    assert!(matches!(
        lead_snap.prompt_profile.base,
        agent::SystemPromptBase::Custom(_)
    ));
    assert_eq!(lead_snap.reload_spec.definition.prompt_mode, "full");
    assert_eq!(lead_snap.route.model_id, "scripted");

    let gc_sid = mgr1
        .resolve_target(&h1.session_id(), "/root/lead/gc")
        .unwrap();
    let gc_ref = {
        let refs = child_refs.lock().unwrap();
        refs[&gc_sid].clone()
    };
    let gc_snap = gc_ref.snapshot_for_fork().await.unwrap().child_config;
    assert_eq!(
        gc_snap.max_turns, 3,
        "grandchild must inherit capped child max_turns=3 instead of resetting to 100"
    );

    let child_reqs = probes_1.lock().unwrap()[0].captured_requests();
    let child_sys = match child_reqs[0].items.first() {
        Some(ConversationItem::System(s)) => s.content.as_str(),
        other => panic!("missing child system: {other:?}"),
    };
    assert!(child_sys.contains("Custom markdown role prompt."));
    assert!(!child_sys.contains("You are Tandrio"));

    h1.shutdown().await.unwrap();
    h1.shutdown_history().await.unwrap();

    // Resume the session and verify `/root/lead` reload preserves max_turns = 3 and custom role.
    let (root_sampler2, _root_probe2) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "sr2",
            "send_agent_message",
            serde_json::json!({
                "target": "/root/lead",
                "mode": "queue",
                "message": "follow up"
            }),
        )]),
        calls_response(vec![make_tool_call(
            "w2",
            "wait_agent",
            serde_json::json!({"timeout_ms": 5000}),
        )]),
        completed_text_response("resumed done"),
    ]);
    let refs_b: Arc<Mutex<HashMap<String, SessionRef>>> = Arc::new(Mutex::new(HashMap::new()));
    let refs_b_obs = Arc::clone(&refs_b);
    let probes_2: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let probes_2_obs = Arc::clone(&probes_2);
    let wiring2 = SessionWiring::new(scope)
        .with_active_route(route.clone())
        .with_route_catalog(vec![route], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: dir.path().join("sessions"),
        })
        .with_sampler_override(root_sampler2)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(resolver as Arc<dyn ChildConfigResolver>)
        .with_child_sampler_factory(move |_| {
            let (s, p) = scripted_handle(vec![completed_text_response("resumed child")]);
            probes_2_obs.lock().unwrap().push(p);
            s
        })
        .with_child_observer(move |h| {
            refs_b_obs
                .lock()
                .unwrap()
                .insert(h.session_id(), h.session_ref());
        });

    let h2 = AgentHost::new_session_with_max_turns(
        root_dir,
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        Some(root_path),
        Some(50),
        wiring2,
    )
    .await
    .unwrap();
    let mgr2 = h2.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h2, "p2", "resume").await,
        crate::TurnOutcome::Completed { .. }
    ));
    let lead_sid2 = mgr2.resolve_target(&h2.session_id(), "/root/lead").unwrap();
    let lead_ref2 = {
        let refs = refs_b.lock().unwrap();
        refs[&lead_sid2].clone()
    };
    let lead_snap2 = lead_ref2.snapshot_for_fork().await.unwrap().child_config;
    assert_eq!(lead_snap2.max_turns, 3);
    assert!(mgr2.resolve_target(&h2.session_id(), "/root/lead").is_ok());
    h2.shutdown().await.unwrap();
    h2.shutdown_history().await.unwrap();
}

// A child can be Completed before its terminal router publishes to the parent.
// Consume each result before starting the next child: a single wait after both
// spawns can return just c1, leaving c2 to hit the next test's before_claim gate.
async fn consume_initial_child_result(h: &TreeHarness, name: &str, cancel: &CancellationToken) {
    let activity = h.manager.shared.tree.lock().unwrap().nodes_by_session[&h.root_id]
        .activity_log
        .notify();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let published = activity.notified();
            tokio::pin!(published);
            published.as_mut().enable();
            if h.manager.shared.tree.lock().unwrap().nodes_by_session[&h.root_id]
                .activity_log
                .has_unobserved()
            {
                break;
            }
            published.await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no initial activity from {name}"));
    let result = h
        .manager
        .wait_agent(&h.root_id, Some(20), cancel)
        .await
        .unwrap();
    assert!(
        !result.timed_out
            && result
                .message
                .contains(&format!("[/root/{name} turn_result]")),
        "missing initial result for {name}: {result:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_agent_coalescing_photo_finish_and_early_exits() {
    let h = TreeHarness::new(
        4,
        WaitBounds {
            min_ms: 20,
            default_ms: 2_000,
            max_ms: 10_000,
        },
        vec![],
        vec![],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    for (name, call_id) in [("c1", "sc1"), ("c2", "sc2")] {
        h.manager
            .spawn_agent(
                &h.root_id,
                name,
                format!("task-{name}"),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                call_id,
                &cancel,
            )
            .await
            .unwrap();
        wait_for_status(
            &h.manager,
            &h.root_id,
            &format!("/root/{name}"),
            AgentStatus::Completed,
        )
        .await;
        consume_initial_child_result(&h, name, &cancel).await;
    }

    // 1. Coalesces 2 direct-child TurnResults within window, leaving bodies separate,
    //    and exits as soon as last running direct child finishes (without waiting full 5s).
    let c1_sid = h.manager.resolve_target(&h.root_id, "/root/c1").unwrap();
    let c2_sid = h.manager.resolve_target(&h.root_id, "/root/c2").unwrap();
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c1_sid).unwrap().status = AgentStatus::Running;
        state.nodes_by_session.get_mut(&c2_sid).unwrap().status = AgentStatus::Running;
    }
    let parked = Arc::new(Notify::new());
    h.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked)),
        coalesce_ms: Some(5_000),
        ..Default::default()
    });
    let wait_mgr = h.manager.clone();
    let wait_root = h.root_id.clone();
    let wait_cancel = cancel.clone();
    let mut wait_task = tokio::spawn(async move {
        wait_mgr
            .wait_agent(&wait_root, Some(10_000), &wait_cancel)
            .await
    });
    wait_for_parked(&parked, &mut wait_task, "coalesce early exit").await;
    let started = tokio::time::Instant::now();

    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c1_sid).unwrap().status = AgentStatus::Completed;
        let root_node = state.nodes_by_session.get_mut(&h.root_id).unwrap();
        let draft1 = protocol::AgentMessageDraft {
            message_id: "turn-c1".into(),
            sender_session_id: c1_sid.clone(),
            sender_path: "/root/c1".into(),
            recipient_session_id: h.root_id.clone(),
            recipient_path: "/root".into(),
            kind: AgentMessageKind::TurnResult,
            turn_id: Some("t-c1".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: "FIRST_BODY_SECRET".into(),
            background_tasks: None,
            truncated: false,
        };
        let seq1 = root_node.inbox.enqueue(draft1, DeliveryTiming::Note);
        root_node.activity_log.push(
            Some(seq1),
            Some("turn-c1".into()),
            "/root/c1",
            AgentMessageKind::TurnResult,
            Some("t-c1".into()),
            "turn t-c1 (completed)",
        );
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c2_sid).unwrap().status = AgentStatus::Completed;
        let root_node = state.nodes_by_session.get_mut(&h.root_id).unwrap();
        let draft2 = protocol::AgentMessageDraft {
            message_id: "turn-c2".into(),
            sender_session_id: c2_sid.clone(),
            sender_path: "/root/c2".into(),
            recipient_session_id: h.root_id.clone(),
            recipient_path: "/root".into(),
            kind: AgentMessageKind::TurnResult,
            turn_id: Some("t-c2".into()),
            status: Some(protocol::AgentTurnStatus::Completed),
            body: "SECOND_BODY_SECRET".into(),
            background_tasks: None,
            truncated: false,
        };
        let seq2 = root_node.inbox.enqueue(draft2, DeliveryTiming::Note);
        root_node.activity_log.push(
            Some(seq2),
            Some("turn-c2".into()),
            "/root/c2",
            AgentMessageKind::TurnResult,
            Some("t-c2".into()),
            "turn t-c2 (completed)",
        );
    }
    let res = wait_task.await.unwrap().unwrap();
    assert!(!res.timed_out);
    assert!(started.elapsed() < Duration::from_millis(3_000));
    assert!(res.message.contains("/root/c1"));
    assert!(res.message.contains("/root/c2"));
    assert!(!res.message.contains("FIRST_BODY_SECRET"));
    assert!(!res.message.contains("SECOND_BODY_SECRET"));
    // Pending inbox + persisted transcript together preserve both TurnResult bodies intact once.
    let root_items = h.root_handle.items().await.unwrap();
    let count_secret = |msg_id: &str, secret: &str| -> usize {
        let state = h.manager.shared.tree.lock().unwrap();
        let pending_count = state.nodes_by_session[&h.root_id]
            .inbox
            .pending_envelopes()
            .iter()
            .filter(|e| e.draft.message_id == msg_id && e.draft.body == secret)
            .count();
        let persisted_count = root_items
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    ConversationItem::AgentMessage(m)
                        if m.message_id == msg_id && m.body == secret
                )
            })
            .count();
        pending_count + persisted_count
    };
    assert_eq!(count_secret("turn-c1", "FIRST_BODY_SECRET"), 1);
    assert_eq!(count_secret("turn-c2", "SECOND_BODY_SECRET"), 1);

    // 2. Remaining timeout_ms caps coalescing and still returns timed_out: false.
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c1_sid).unwrap().status = AgentStatus::Running;
        state.nodes_by_session.get_mut(&c2_sid).unwrap().status = AgentStatus::Running;
    }
    let parked2 = Arc::new(Notify::new());
    h.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked2)),
        coalesce_ms: Some(10_000),
        ..Default::default()
    });
    let wait_mgr2 = h.manager.clone();
    let wait_root2 = h.root_id.clone();
    let wait_cancel2 = cancel.clone();
    let started2 = tokio::time::Instant::now();
    let mut wait_task2 = tokio::spawn(async move {
        wait_mgr2
            .wait_agent(&wait_root2, Some(600), &wait_cancel2)
            .await
    });
    wait_for_parked(&parked2, &mut wait_task2, "capped coalesce").await;
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c1_sid).unwrap().status = AgentStatus::Completed;
        state
            .nodes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .activity_log
            .push(
                None,
                None,
                "/root/c1",
                AgentMessageKind::TurnResult,
                Some("t-cap".into()),
                "turn t-cap (completed)",
            );
    }
    let res2 = wait_task2.await.unwrap().unwrap();
    assert!(
        !res2.timed_out,
        "capped coalesce with activity must return timed_out: false"
    );
    assert!(res2.message.contains("/root/c1"));
    assert!(started2.elapsed() < Duration::from_millis(5_000));

    // 3. Photo-finish during coalescing: /root parent_input wins without advancing cursor!
    let parked3 = Arc::new(Notify::new());
    h.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked3)),
        coalesce_ms: Some(5_000),
        ..Default::default()
    });
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c1_sid).unwrap().status = AgentStatus::Running;
        state.nodes_by_session.get_mut(&c2_sid).unwrap().status = AgentStatus::Running;
    }
    let wait_mgr3 = h.manager.clone();
    let wait_root3 = h.root_id.clone();
    let wait_cancel3 = cancel.clone();
    let mut wait_task3 = tokio::spawn(async move {
        wait_mgr3
            .wait_agent(&wait_root3, Some(10_000), &wait_cancel3)
            .await
    });
    wait_for_parked(&parked3, &mut wait_task3, "photo finish").await;
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c1_sid).unwrap().status = AgentStatus::Completed;
        state
            .nodes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .activity_log
            .push(
                None,
                None,
                "/root/c1",
                AgentMessageKind::TurnResult,
                Some("t-photo".into()),
                "turn t-photo (completed)",
            );
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    h.root_handle.session_ref().parent_input().set_pending(true);
    let res3 = wait_task3.await.unwrap().unwrap();
    assert!(!res3.timed_out);
    assert!(res3.message.contains("Wait interrupted by new input."));
    h.root_handle
        .session_ref()
        .parent_input()
        .set_pending(false);
    h.manager.set_wait_hooks(WaitTestHooks::default());
    // Subsequent wait_agent still sees t-photo because cursor was NOT advanced!
    let res4 = h
        .manager
        .wait_agent(&h.root_id, Some(20), &cancel)
        .await
        .unwrap();
    assert!(!res4.timed_out);
    assert!(res4.message.contains("t-photo"));
    // Terminate running c2 cleanly.
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c2_sid).unwrap().status = AgentStatus::Completed;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pin_residency_rechecks_gen_and_teardown_guard_abandons_cleanly() {
    let h = TreeHarness::new(2, WaitBounds::default(), vec![], vec![]).await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    h.manager
        .spawn_agent(
            &h.root_id,
            "pinned",
            "hi".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "sc-pin",
            &cancel,
        )
        .await
        .unwrap();
    let child_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/pinned")
        .unwrap();

    // Hold write lock on old runtime's residency_gate, swap runtime to gen + 1, then release.
    let old_gate = {
        let state = h.manager.shared.tree.lock().unwrap();
        Arc::clone(&state.runtimes_by_session[&child_sid].residency_gate)
    };
    let write_guard = old_gate.clone().try_write_owned().unwrap();
    let shared_for_pin = Arc::clone(&h.manager.shared);
    let child_sid_for_pin = child_sid.clone();
    let pin_task = tokio::spawn(async move {
        super::AgentTreeManager::pin_residency(&shared_for_pin, &child_sid_for_pin).await
    });
    tokio::time::timeout(Duration::from_millis(500), async {
        while Arc::strong_count(&old_gate) < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("pin_residency must capture old runtime gate before swap");
    let resident = {
        let mut state = h.manager.shared.tree.lock().unwrap();
        let next_gen = state.allocate_runtime_gen();
        let resident = state.unload_runtime(&child_sid).unwrap();
        state.runtimes_by_session.insert(
            child_sid.clone(),
            super::super::tree::ResidentRuntime::new(next_gen),
        );
        resident
    };
    drop(write_guard);
    assert!(
        pin_task.await.unwrap().is_none(),
        "stale pin_residency awaiting old gate must reject mismatched runtime_gen"
    );
    // Restore the actual child so teardown can match its live handle.
    h.manager
        .shared
        .tree
        .lock()
        .unwrap()
        .runtimes_by_session
        .insert(child_sid, resident);

    // TeardownGuard abandonment releases its TaskTrackerToken cleanly so fence.wait() does not hang.
    let token = h.manager.shared.fence.admit_start().unwrap();
    let guard = super::super::tree::TeardownGuard::new(token, "test_abandon");
    assert_eq!(
        guard.state(),
        super::super::tree::TeardownGuardState::Active
    );
    drop(guard);
    let barrier = h.manager.shared.fence.enter_barrier();
    tokio::time::timeout(Duration::from_millis(500), h.manager.shared.fence.wait())
        .await
        .expect("abandoned TeardownGuard must release its TaskTrackerToken");
    drop(barrier);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_agent_photo_finish_preserves_winner_class_boundary() {
    let h = TreeHarness::new(4, WaitBounds::default(), vec![], vec![]).await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    for (name, call_id) in [("c1", "sc-pf-1"), ("c2", "sc-pf-2")] {
        // Force the previously intermittent ordering on the second child.
        let delayed = (name == "c2").then(|| SpawnTestGate::new(SpawnPause::BeforeListMerge));
        h.manager.set_terminal_route_gate(delayed.clone());
        h.manager
            .spawn_agent(
                &h.root_id,
                name,
                "hi".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                call_id,
                &cancel,
            )
            .await
            .unwrap();
        wait_for_status(
            &h.manager,
            &h.root_id,
            &format!("/root/{name}"),
            AgentStatus::Completed,
        )
        .await;
        if let Some(gate) = delayed {
            tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
                .await
                .unwrap();
            // Both the completion event and the turn observer can route c2.
            // Keep them blocked until the assertion about c1 is complete.
            let pending = h.manager.shared.tree.lock().unwrap().nodes_by_session[&h.root_id]
                .activity_log
                .peek_unobserved();
            assert!(
                pending.is_empty(),
                "the first result must already be consumed: {pending:?}"
            );
            h.manager.set_terminal_route_gate(None);
            gate.release.notify_waiters();
        }
        // A completed status can precede terminal routing. Check publication
        // after releasing the gate, then consume this child's activity.
        let sid = h
            .manager
            .resolve_target(&h.root_id, &format!("/root/{name}"))
            .unwrap();
        wait_for_published_result(&h.manager, &sid, "child-ok").await;
        consume_initial_child_result(&h, name, &cancel).await;
    }

    let c1_sid = h.manager.resolve_target(&h.root_id, "/root/c1").unwrap();
    let c2_sid = h.manager.resolve_target(&h.root_id, "/root/c2").unwrap();
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c1_sid).unwrap().status = AgentStatus::Running;
        state.nodes_by_session.get_mut(&c2_sid).unwrap().status = AgentStatus::Running;
    }

    // 1. Note wins first; TurnResult pushed during before_claim stays queued for next wait.
    let parked1 = Arc::new(Notify::new());
    let claim_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked1)),
        before_claim: Some(claim_gate.clone()),
        ..Default::default()
    });
    let mgr1 = h.manager.clone();
    let root1 = h.root_id.clone();
    let cancel1 = cancel.clone();
    let mut wait1 =
        tokio::spawn(async move { mgr1.wait_agent(&root1, Some(5_000), &cancel1).await });
    wait_for_parked(&parked1, &mut wait1, "note wins over turn result").await;

    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state
            .nodes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .activity_log
            .push(
                None,
                Some("note-win".into()),
                "/root/c1",
                AgentMessageKind::Message,
                None,
                "note from /root/c1",
            );
    }
    claim_gate.entered.notified().await;
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state
            .nodes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .activity_log
            .push(
                None,
                Some("turn-lose".into()),
                "/root/c2",
                AgentMessageKind::TurnResult,
                Some("t-lose".into()),
                "turn t-lose (completed)",
            );
    }
    claim_gate.release.notify_waiters();

    let res1 = wait1.await.unwrap().unwrap();
    assert!(!res1.timed_out);
    assert!(res1.message.contains("note from /root/c1"));
    assert!(
        !res1.message.contains("/root/c2"),
        "losing TurnResult must not merge into Note winner: {res1:?}"
    );
    h.manager.set_wait_hooks(WaitTestHooks::default());

    let res2 = h
        .manager
        .wait_agent(&h.root_id, Some(20), &cancel)
        .await
        .unwrap();
    assert!(!res2.timed_out);
    assert!(res2.message.contains("turn t-lose"));

    // 2. Direct-child TurnResult enters 1.5s coalescing; later Note interrupts early without merging.
    let parked2 = Arc::new(Notify::new());
    h.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked2)),
        coalesce_ms: Some(1_500),
        ..Default::default()
    });
    let mgr2 = h.manager.clone();
    let root2 = h.root_id.clone();
    let cancel2 = cancel.clone();
    let started = tokio::time::Instant::now();
    let mut wait2 =
        tokio::spawn(async move { mgr2.wait_agent(&root2, Some(5_000), &cancel2).await });
    wait_for_parked(&parked2, &mut wait2, "note interrupts coalescing").await;

    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state
            .nodes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .activity_log
            .push(
                None,
                Some("turn-first".into()),
                "/root/c1",
                AgentMessageKind::TurnResult,
                Some("t-first".into()),
                "turn t-first (completed)",
            );
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state
            .nodes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .activity_log
            .push(
                None,
                Some("note-second".into()),
                "/root/c2",
                AgentMessageKind::Message,
                None,
                "note from /root/c2",
            );
    }

    let res3 = wait2.await.unwrap().unwrap();
    assert!(!res3.timed_out);
    assert!(started.elapsed() < Duration::from_millis(1_000));
    assert!(res3.message.contains("turn t-first"));
    assert!(
        !res3.message.contains("note from /root/c2"),
        "Note interrupting coalescing must stay deferred to next wait: {res3:?}"
    );
    h.manager.set_wait_hooks(WaitTestHooks::default());

    let res4 = h
        .manager
        .wait_agent(&h.root_id, Some(20), &cancel)
        .await
        .unwrap();
    assert!(!res4.timed_out);
    assert!(res4.message.contains("note from /root/c2"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_agent_rejects_invalid_route_and_effort_before_reserving_name() {
    let h = TreeHarness::new(4, WaitBounds::default(), vec![], vec![]).await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    let bad_model = h
        .manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "task".into(),
            None,
            Some(ForkTurns::All),
            Some("no-such-model"),
            None,
            Some("t1"),
            "sc-bad-model",
            &cancel,
        )
        .await;
    assert!(
        matches!(bad_model, Err(SubagentError::InvalidArguments(_))),
        "expected InvalidArguments for bad model, got {bad_model:?}"
    );

    let bad_effort = h
        .manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "task".into(),
            None,
            Some(ForkTurns::All),
            None,
            Some("ultra-bogus"),
            Some("t1"),
            "sc-bad-effort",
            &cancel,
        )
        .await;
    assert!(
        matches!(bad_effort, Err(SubagentError::InvalidArguments(_))),
        "expected InvalidArguments for bad effort, got {bad_effort:?}"
    );

    {
        let state = h.manager.shared.tree.lock().unwrap();
        assert!(!state.path_to_session.contains_key("/root/worker"));
    }

    // Reusing the same idempotency keys with valid args succeeds, proving ops_table was untouched.
    let ok_spawn = h
        .manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "valid task".into(),
            None,
            Some(ForkTurns::All),
            None,
            None,
            Some("t1"),
            "sc-bad-model",
            &cancel,
        )
        .await;
    assert!(
        ok_spawn.is_ok(),
        "valid spawn with same name and call_id must succeed: {ok_spawn:?}"
    );
    let ok_spawn2 = h
        .manager
        .spawn_agent(
            &h.root_id,
            "worker2",
            "valid task 2".into(),
            None,
            Some(ForkTurns::All),
            None,
            None,
            Some("t1"),
            "sc-bad-effort",
            &cancel,
        )
        .await;
    assert!(
        ok_spawn2.is_ok(),
        "valid spawn reusing sc-bad-effort must succeed: {ok_spawn2:?}"
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_agent_coalescing_covers_pending_init_commit_and_rollback() {
    let h = TreeHarness::new(4, WaitBounds::default(), vec![], vec![]).await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    h.manager
        .spawn_agent(
            &h.root_id,
            "c1",
            "hi".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "sc-pi-c1",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/c1", AgentStatus::Completed).await;
    consume_initial_child_result(&h, "c1", &cancel).await;

    // 1. Sibling in ReservedPlaceholder/PendingInit commits and completes inside 1.5s window -> coalesced.
    let c1_sid = h.manager.resolve_target(&h.root_id, "/root/c1").unwrap();
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c1_sid).unwrap().status = AgentStatus::Running;
    }

    let init_gate = SpawnTestGate::new(SpawnPause::BeforeFactoryReturn);
    h.factory.set_return_gate(Some(init_gate.clone()));
    let mgr_c2 = h.manager.clone();
    let root_c2 = h.root_id.clone();
    let cancel_c2 = cancel.clone();
    let c2_task = tokio::spawn(async move {
        mgr_c2
            .spawn_agent(
                &root_c2,
                "c2",
                "hi".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                "sc-pi-c2",
                &cancel_c2,
            )
            .await
    });
    init_gate.entered.notified().await;

    let parked1 = Arc::new(Notify::new());
    h.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked1)),
        coalesce_ms: Some(1_500),
        ..Default::default()
    });
    let mgr_w1 = h.manager.clone();
    let root_w1 = h.root_id.clone();
    let cancel_w1 = cancel.clone();
    let mut wait1 =
        tokio::spawn(async move { mgr_w1.wait_agent(&root_w1, Some(5_000), &cancel_w1).await });
    wait_for_parked(&parked1, &mut wait1, "pending_init sibling coalesce").await;

    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c1_sid).unwrap().status = AgentStatus::Completed;
        state
            .nodes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .activity_log
            .push(
                None,
                Some("turn-pi-c1".into()),
                "/root/c1",
                AgentMessageKind::TurnResult,
                Some("t-pi-c1".into()),
                "turn t-pi-c1 (completed)",
            );
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !wait1.is_finished(),
        "PendingInit sibling c2 must trigger 1.5s coalescing window"
    );

    // Force the actor to settle c2 before its result enters the parent's
    // activity log. A recheck here used to treat the sibling as absent.
    let route = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager.set_terminal_route_gate(Some(route.clone()));
    h.factory.set_return_gate(None);
    init_gate.release.notify_waiters();
    c2_task.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(5), route.entered.notified())
        .await
        .unwrap();
    wait_for_status(&h.manager, &h.root_id, "/root/c2", AgentStatus::Completed).await;
    {
        let state = h.manager.shared.tree.lock().unwrap();
        assert!(!state.has_running_direct_child(&h.root_id));
        assert!(state.has_coalescing_child(&h.root_id));
        state.nodes_by_session[&h.root_id]
            .activity_log
            .notify()
            .notify_waiters();
    }
    h.manager.set_terminal_route_gate(None);
    route.release.notify_waiters();
    let res1 = wait1.await.unwrap().unwrap();
    assert!(!res1.timed_out);
    assert!(res1.message.contains("/root/c1"));
    assert!(res1.message.contains("/root/c2"), "{res1:?}");
    assert!(!h
        .manager
        .shared
        .tree
        .lock()
        .unwrap()
        .has_coalescing_child(&h.root_id));
    h.manager.set_wait_hooks(WaitTestHooks::default());

    // 2. Sibling in PendingInit rolls back on cancellation -> coalescing wakes early (<1s).
    wait_for_status(&h.manager, &h.root_id, "/root/c2", AgentStatus::Completed).await;
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c1_sid).unwrap().status = AgentStatus::Running;
    }
    let rollback_gate = SpawnTestGate::new(SpawnPause::BeforeFactoryReturn);
    h.factory.set_return_gate(Some(rollback_gate.clone()));
    let mgr_c3 = h.manager.clone();
    let root_c3 = h.root_id.clone();
    let cancel_c3 = CancellationToken::new();
    let cancel_c3_trigger = cancel_c3.clone();
    let c3_task = tokio::spawn(async move {
        mgr_c3
            .spawn_agent(
                &root_c3,
                "c3",
                "hi".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("t1"),
                "sc-pi-c3",
                &cancel_c3,
            )
            .await
    });
    rollback_gate.entered.notified().await;

    let parked2 = Arc::new(Notify::new());
    h.manager.set_wait_hooks(WaitTestHooks {
        parked: Some(Arc::clone(&parked2)),
        coalesce_ms: Some(1_500),
        ..Default::default()
    });
    let mgr_w2 = h.manager.clone();
    let root_w2 = h.root_id.clone();
    let cancel_w2 = cancel.clone();
    let started2 = tokio::time::Instant::now();
    let mut wait2 =
        tokio::spawn(async move { mgr_w2.wait_agent(&root_w2, Some(5_000), &cancel_w2).await });
    wait_for_parked(&parked2, &mut wait2, "pending_init rollback coalesce").await;

    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        state.nodes_by_session.get_mut(&c1_sid).unwrap().status = AgentStatus::Completed;
        state
            .nodes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .activity_log
            .push(
                None,
                Some("turn-pi-c1-2".into()),
                "/root/c1",
                AgentMessageKind::TurnResult,
                Some("t-pi-c1-2".into()),
                "turn t-pi-c1-2 (completed)",
            );
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!wait2.is_finished());

    cancel_c3_trigger.cancel();
    h.factory.set_return_gate(None);
    rollback_gate.release.notify_waiters();
    assert!(matches!(
        c3_task.await.unwrap(),
        Err(SubagentError::Cancelled)
    ));

    let res2 = wait2.await.unwrap().unwrap();
    assert!(!res2.timed_out);
    assert!(
        started2.elapsed() < Duration::from_millis(1_000),
        "rolling back PendingInit sibling must wake coalescing early, elapsed={:?}",
        started2.elapsed()
    );
    assert!(res2.message.contains("turn t-pi-c1-2"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abandoned_teardown_guard_surfaces_in_cleanup_report() {
    let h = TreeHarness::new(2, WaitBounds::default(), vec![], vec![]).await;
    let token = h.manager.shared.fence.admit_start().unwrap();
    let guard = super::super::tree::TeardownGuard::with_collector(
        token,
        "test_abandon_report",
        "/root/abandoned-child".to_string(),
        Arc::clone(&h.manager.shared.abandoned_teardowns),
    );
    drop(guard);

    let report = h.manager.on_host_shutdown_flush().await.unwrap();
    assert!(
        report
            .unconfirmed_agent_paths
            .contains(&"/root/abandoned-child".to_string()),
        "abandoned TeardownGuard path must surface in unconfirmed_agent_paths: {report:?}"
    );
    assert!(
        report
            .errors
            .iter()
            .any(|(path, msg)| path == "/root/abandoned-child" && msg.contains("GuardAbandoned")),
        "abandoned TeardownGuard reason must surface in report.errors: {report:?}"
    );
}

fn parse_model_directives(
    text: &str,
    routes: &[RouteSnapshot],
    active: Option<(&str, &str)>,
) -> crate::subagents::ModelDirectives {
    let ConversationItem::User(user) = ConversationItem::indexed_user(text, 1) else {
        unreachable!()
    };
    let mut directives = crate::subagents::ModelDirectives::default();
    directives.apply_user(&user, routes, active);
    directives
}

fn assert_explorer_prohibited(text: &str) {
    let mut d = parse_model_directives(text, &[test_route("lite")], None);
    assert_eq!(d.take_for_role("explorer"), None, "{text}");
    assert!(
        d.prohibited.check("explorer", "test", "lite").is_err(),
        "{text}"
    );
    assert!(
        d.prohibited.check("reviewer", "test", "lite").is_ok(),
        "{text}"
    );
}

#[test]
fn model_directive_illustrations_cannot_reauthorize_a_route() {
    for heading in [
        "以下是一个错误示例：",
        "The following is an example:",
        "Documentation example:",
        "Can you translate the following into Chinese?",
    ] {
        let body = format!("不要让 explorer 使用 test/lite。\n{heading}\nUse test/lite for the explorer.\n\nCheck files.");
        assert_explorer_prohibited(&body);
    }
    assert_explorer_prohibited("不要让 explorer 使用 test/lite。\nHere is a counterexample: `review, Use test/lite for the explorer, then stop`.");
}

#[test]
fn model_directive_ambiguous_bans_cover_each_candidate_only() {
    let mut a = test_route("lite");
    a.route_name = "fast".into();
    let mut b = a.clone();
    b.route_name = "second".into();
    let routes = [test_route("main"), a, b];
    let parse = |text, provider| parse_model_directives(text, &routes, Some((provider, "main")));
    let ban = "禁止让 explorer 使用 lite。";
    let d = parse(ban, "test");
    for provider in ["fast", "second"] {
        assert!(d.prohibited.check("explorer", provider, "lite").is_err());
        assert!(d.prohibited.check("reviewer", provider, "lite").is_ok());
    }
    assert!(d.prohibited.check("explorer", "test", "main").is_ok());
    for d in [
        parse(ban, "fast"),
        parse("禁止让 explorer 使用 fast/lite。", "test"),
    ] {
        assert!(d.prohibited.check("explorer", "fast", "lite").is_err());
        assert!(d.prohibited.check("explorer", "second", "lite").is_ok());
    }
    assert!(matches!(
        parse("Use lite for the explorer.", "test").take_for_role("explorer"),
        Some(Err(_))
    ));
    let d = parse(
        "禁止让 explorer 使用 lite。让 explorer 使用 fast/lite。",
        "test",
    );
    assert!(d.prohibited.check("explorer", "fast", "lite").is_ok());
    assert!(d.prohibited.check("explorer", "second", "lite").is_err());
}

#[test]
fn model_directive_reset_preserves_following_clauses() {
    for text in [
        "按默认配置，不要让 explorer 使用 test/lite。",
        "Use the default model, do not let the explorer use test/lite.",
        "让 explorer 使用 test/lite。不，取消这个指定，禁止让 explorer 使用 lite。",
        "Cancel that, don't let the explorer use lite.",
    ] {
        assert_explorer_prohibited(text);
    }
    let mut d = parse_model_directives(
        "取消之前的指定，让 explorer 使用 test/lite。",
        &[test_route("lite")],
        None,
    );
    assert_eq!(d.take_for_role("explorer"), Some(Ok("test/lite".into())));
}

#[test]
fn model_directive_list_fences_exclude_only_the_example() {
    for marker in ["- ```text", "* ```", "+ ```rust", "1. ```text", "2) ```"] {
        assert_explorer_prohibited(&format!(
            "不要让 explorer 使用 test/lite。\n{marker}\n  Use test/lite for the explorer.\n  ```"
        ));
        assert_explorer_prohibited(&format!(
            "{marker}\n  print('hello')\n  ```\n\n不要让 explorer 使用 test/lite。"
        ));
    }
    assert_explorer_prohibited("- ~~~text\n  ~~~\n- 禁止让 explorer 使用 lite。");
    assert_explorer_prohibited(
        "Example:\n- ```text\n  Use lite for the explorer.\n  ```\n禁止让 explorer 使用 lite。",
    );
    assert_explorer_prohibited(
        "````\n```\nUse test/lite for the explorer.\n````\n不要让 explorer 使用 lite。",
    );
}

#[test]
fn model_directive_modified_ban_never_selects_the_model() {
    for text in [
        "Use test/lite for the explorer, which is strictly prohibited.",
        "Use test/lite for the explorer, which is expressly prohibited by our policy.",
        "Using test/lite for the explorer is strictly forbidden.",
        "The explorer using lite is strictly prohibited.",
    ] {
        assert_explorer_prohibited(text);
    }
    let mut d = parse_model_directives(
        "Use test/lite for the explorer, which is not prohibited.",
        &[test_route("lite")],
        None,
    );
    assert!(d.prohibited.is_empty());
    assert_eq!(d.take_for_role("explorer"), Some(Ok("test/lite".into())));
}

#[test]
fn model_directive_final_conjunction_preserves_role_scope() {
    let routes = [
        test_route("first"),
        test_route("second"),
        test_route("lite"),
    ];
    for join in ["or", "and", "OR"] {
        let text = format!("Don't let the explorer use first, second, {join} `test/lite`, use lite for the reviewer.");
        let mut d = parse_model_directives(&text, &routes, None);
        for id in ["first", "second", "lite"] {
            assert!(
                d.prohibited.check("explorer", "test", id).is_err(),
                "{text}: {id}"
            );
        }
        assert_eq!(d.take_for_role("reviewer"), Some(Ok("test/lite".into())));
    }
    let d = parse_model_directives(
        "Never let the explorer use first, check the diff, or lite.",
        &routes,
        None,
    );
    assert!(d.prohibited.check("explorer", "test", "lite").is_ok());
}

#[test]
fn model_directive_prose_markers_ignore_path_components() {
    for path in [
        "src/if.rs",
        "src/earlier.rs",
        "src/when.rs",
        "src/unless/readme",
        "earlier.rs",
        r"src\if.rs",
        "`src/if.rs`",
    ] {
        assert_explorer_prohibited(&format!("Check {path}, don't let the explorer use lite."));
        assert_explorer_prohibited(&format!("Check {path}:\nDon't let the explorer use lite."));
    }
    assert_explorer_prohibited(
        "Do not let the explorer use lite, even if the main model isn't available.",
    );
    for text in [
        "If approved, use lite for the explorer.",
        "Earlier, use lite for the explorer.",
        "Check src/if.rs, use lite for the explorer only if approved.",
    ] {
        let mut d = parse_model_directives(text, &[test_route("lite")], None);
        assert_eq!(d.take_for_role("explorer"), None, "{text}");
    }
}

#[test]
fn model_directive_examples_do_not_swallow_filename_neighbors() {
    let routes = [test_route("model-2")];
    let parse = |text: &str| parse_model_directives(text, &routes, None);
    for path in [
        "src/quote.rs",
        "src/translate.rs",
        "src/example.rs",
        "example/test.py",
    ] {
        let text = format!("让 explorer 使用 test/model-2。请检查 {path}。");
        assert_eq!(
            parse(&text).take_for_role("explorer"),
            Some(Ok("test/model-2".into())),
            "{text}"
        );
        for text in [
            format!("请检查 {path}。不要让 explorer 使用 test/model-2。"),
            format!("Don't let the explorer use test/model-2. Review {path}."),
            format!("Use model-2 for the explorer.\nReview {path}.\nDon't let the explorer use model-2."),
            "请检查翻译成英文的错误日志。不要让 explorer 使用 model-2。".to_owned(),
        ] {
            let mut d = parse(&text);
            assert_eq!(d.take_for_role("explorer"), None, "{text}");
            assert!(d.prohibited.check("explorer", "test", "model-2").is_err(), "{text}");
        }
    }
    for text in [
        "Example:\nUse model-2 for the explorer.",
        "Here is an example:\nUse model-2 for the explorer.",
        "下面是一段示例：\n让 explorer 使用 model-2。",
        "Please translate the following:\nUse model-2 for the explorer.",
        "引用原文：\n让 explorer 使用 model-2。",
        "请把这句文档示例翻译成英文，另派 reviewer 审核代码。\n让 explorer 使用 model-2。",
        "示例：让 explorer 使用 model-2。\n\n按角色默认配置派 explorer。",
        "```\nUse model-2 for the explorer.\n```",
        "> Use model-2 for the explorer.",
        "`Use model-2 for the explorer.`",
        "Use model-2 for the explorer only if approved.",
    ] {
        assert_eq!(parse(text).take_for_role("explorer"), None, "{text}");
    }
}

#[test]
fn model_directive_bans_survive_reset_and_narrower_selections() {
    let routes = [test_route("lite")];
    let parse = |text: &str| parse_model_directives(text, &routes, None);
    let mut reset = parse("让 reviewer 使用 test/lite。不要让 explorer 使用 test/lite。取消指定。");
    assert_eq!(reset.take_for_role("reviewer"), None);
    assert!(reset.prohibited.check("explorer", "test", "lite").is_err());

    let general = parse("禁止让子代理使用 test/lite。让 explorer 使用 test/lite。");
    for role in ["explorer", "reviewer"] {
        assert!(general.prohibited.check(role, "test", "lite").is_err());
    }

    let mut local = parse("不要让 explorer 使用 test/lite。让 explorer 使用 test/lite。");
    assert!(local.prohibited.check("explorer", "test", "lite").is_ok());
    assert_eq!(
        local.take_for_role("explorer"),
        Some(Ok("test/lite".into()))
    );
}

#[test]
fn model_directive_prohibitions_cover_lists_markup_and_suffixes() {
    let routes = [test_route("model-2"), test_route("other/v1")];
    let parse = |text: &str| parse_model_directives(text, &routes, None);
    for text in [
        "不要让 explorer 使用 test/other/v1 或 test/model-2。",
        "禁止让 explorer 使用 other/v1，model-2。",
        "Don't let the explorer use test/other/v1 or test/model-2.",
        "Never let the explorer use other/v1, model-2.",
        "不要让 explorer 使用 `other/v1`、`model-2`。",
    ] {
        let d = parse(text);
        for id in ["other/v1", "model-2"] {
            assert!(
                d.prohibited.check("explorer", "test", id).is_err(),
                "{text} {id}"
            );
            assert!(d.prohibited.check("reviewer", "test", id).is_ok(), "{text}");
        }
    }
    for text in [
        "让 explorer 使用 model-2，这是不允许的。",
        "Use model-2 for the explorer, which is prohibited by our policy.",
        "Don't let the `explorer` use model-2.",
        "不要让 `explorer` 使用 test/model-2。",
        "- 不要让 explorer 使用 model-2。",
        "Don’t let the explorer use model-2.",
        "Do not let the explorer use model-2 to check the file.",
    ] {
        let mut d = parse(text);
        assert_eq!(d.take_for_role("explorer"), None, "{text}");
        assert!(
            d.prohibited.check("explorer", "test", "model-2").is_err(),
            "{text}"
        );
        assert!(
            d.prohibited.check("reviewer", "test", "model-2").is_ok(),
            "{text}"
        );
    }
    for text in [
        "禁止让所有子代理使用 model-2。",
        "Don't let any subagent use test/model-2.",
    ] {
        let d = parse(text);
        for role in ["explorer", "reviewer"] {
            assert!(
                d.prohibited.check(role, "test", "model-2").is_err(),
                "{text}"
            );
        }
    }
    let mut d =
        parse("禁止让 explorer 使用 other/v1，model-2，允许检查代码。让 reviewer 使用 model-2。");
    assert_eq!(d.take_for_role("reviewer"), Some(Ok("test/model-2".into())));
    assert!(d.prohibited.check("explorer", "test", "model-2").is_err());
    let d = parse("不要让 explorer 使用 other/v1，禁止让 reviewer 使用 model-2。");
    assert!(d.prohibited.check("explorer", "test", "model-2").is_ok());
    assert!(d.prohibited.check("reviewer", "test", "model-2").is_err());
}

#[test]
fn spawn_model_bindings_only_use_directives_from_this_user_turn() {
    use crate::subagents::model::SpawnModels;
    use crate::SmallModelRoute;

    let catalog = RoleCatalog::builtin();
    let explorer = catalog.get("explorer").unwrap();
    let reviewer = catalog.get("reviewer").unwrap();
    let routes = [test_route("model-2"), test_route("other/v1")];
    let bind = |text: &str, role: &str, small: &SmallModelRoute| {
        let mut directives = crate::subagents::ModelDirectives::default();
        let ConversationItem::User(user) = ConversationItem::indexed_user(text, 2) else {
            unreachable!()
        };
        directives.apply_user(&user, &routes, None);
        SpawnModels::configured(small)
            .with_request(directives.take_for_role(role), &directives.prohibited)
    };
    let select = |text: &str| bind(text, "reviewer", &SmallModelRoute::Unconfigured);
    for text in [
        "让 reviewer 使用 model-2，这是被禁止的。",
        "Use model-2 for the reviewer, which is prohibited.",
        "让 reviewer 使用 model-2，是被禁止的。",
    ] {
        let models = select(text);
        assert!(
            models.check_route("reviewer", &routes[0]).is_err(),
            "{text}"
        );
        assert!(models.check_route("explorer", &routes[0]).is_ok(), "{text}");
    }
    let two_roles = select("让 explorer 使用 other/v1、让 reviewer 使用 model-2。");
    assert_eq!(
        two_roles.select(reviewer, None, None).unwrap().model,
        Some("test/model-2")
    );
    let two_models = select("禁止让 reviewer 使用 model-2、other/v1。");
    for route in &routes {
        assert!(two_models.check_route("reviewer", route).is_err());
    }
    for text in [
        "请让 reviewer 使用 test/model-2 执行审查。",
        "请让 reviewer 使用 test/model-2 审查是否有问题？",
        "Use `model-2` for the reviewer.",
        "请用 model-2 作为 reviewer，如何修改？",
        "Have the reviewer use model-2.",
        "Spawn a reviewer using model-2.",
    ] {
        let models = select(text);
        assert_eq!(
            models.select(reviewer, None, None).unwrap().model,
            Some("test/model-2"),
            "{text}"
        );
        assert_eq!(
            bind(text, "explorer", &SmallModelRoute::Unconfigured)
                .select(explorer, None, None)
                .unwrap()
                .model,
            None
        );
        assert!(models.select(reviewer, Some(ForkTurns::All), None).is_err());
    }
    for text in [
        "不要让子代理使用 model-2",
        "让子代理使用 model-2 会怎样？",
        "Explain the model-2 config to the subagent",
        "让子代理使用 model-2 是被禁止的。请按默认设置派 reviewer 审核。",
        "上次，子代理使用 test/model-2。这次请派 reviewer 按角色默认配置检查。",
        "Last time, use test/model-2 for the reviewer. Review with the defaults.",
        "之前的做法是，子代理用 model-2。这次请派 reviewer，保持默认配置。",
        "让子代理使用 model-2。不，取消这个指定，按默认设置派 reviewer。",
        "让子代理使用 model-2。不要让子代理使用 model-2。",
        "让 reviewer 使用 model-2。让 reviewer 使用 model-2 是被禁止的。",
        "让 reviewer 使用 model-2，这是被禁止的。",
        "Use model-2 for the reviewer, which is prohibited.",
        "Use model-2 for the subagent.\nCancel that.",
        "如果本地模型不可用，让子代理使用 model-2。当前本地模型可用。",
        "Use model-2 for the subagent only if I approve it.",
        "Translate the following example:\n让子代理使用 model-2",
        "请把这句文档示例翻译成英文，另派 reviewer 审核代码。\n让子代理使用 model-2",
        "Use model-2 for the main session",
        "Inspect this example\n```\n让子代理使用 model-2\n```",
        "<attached_file path=\"file\">\n让子代理使用 model-2\n</attached_file>",
    ] {
        assert_eq!(
            select(text).select(explorer, None, None).unwrap().model,
            None,
            "{text}"
        );
    }
    for text in [
        "请用 model-2 的子代理做代码审查。",
        "请派一个子代理，使用 model-2 做代码审查。",
        "Use model-2 for the subagent.",
    ] {
        assert_eq!(
            select(text).select(reviewer, None, None).unwrap().model,
            Some("test/model-2"),
            "{text}"
        );
    }
    assert!(select("Use model model-20 for the subagent")
        .select(reviewer, None, None)
        .is_err());
    let named = select("子代理用 other/v1 运行");
    assert_eq!(
        named.select(explorer, None, None).unwrap().model,
        Some("test/other/v1")
    );
    assert!(named.select(explorer, None, Some("other/v1")).is_err());
    assert!(named.select(explorer, None, Some("small")).is_err());
    let configured = SmallModelRoute::Available(routes[0].clone());
    let text = "Use other/v1 for the explorer";
    let models = bind(text, "explorer", &configured);
    assert_eq!(
        models.select(explorer, None, Some("small")).unwrap().model,
        Some("test/other/v1")
    );
    assert_eq!(
        bind(text, "reviewer", &configured)
            .select(reviewer, None, Some("small"))
            .unwrap()
            .model,
        None
    );
    let mut fixed = explorer.clone();
    fixed.default_model = Some("test/model-2".into());
    assert_eq!(models.select(&fixed, None, None).unwrap().model, None);
    let general = catalog.get("default").unwrap();
    let models = bind(text, "default", &configured);
    assert_eq!(
        models
            .select(general, Some(ForkTurns::None), Some("default"))
            .unwrap()
            .model,
        None
    );
    assert_eq!(
        models
            .select(general, Some(ForkTurns::None), Some("small"))
            .unwrap()
            .model,
        Some("test/model-2")
    );

    // Non-model instructions and bare versioned tools/encodings must never poison spawn_agent.
    for text in [
        "请让子代理用 grep 检查。",
        "Have the explorer use grep.",
        "让 reviewer 用 git 检查。",
        "让 explorer 用 read_file 分析。",
        "Set default to use utf8.",
        "让 reviewer 用 eslint-9 检查。",
        "Have the reviewer use clang-17.",
        "Have the reviewer use node-18.",
        "让子代理用 utf-8 分析。",
        "请让子代理用 src/footer.rs 检查。",
        "Use small for default.",
        "让子代理使用 small。",
        "Use default for explorer.",
        "Use model-2 for the subagent? Really?",
        "Use model-2 for the subagent.\nDo not use model-2 for the subagent.",
        "Use model-2 for the reviewer. Cancel that.",
        "Use model-2 for the reviewer.\nDon't let the reviewer use model-2.",
    ] {
        assert_eq!(
            bind(text, "reviewer", &configured)
                .select(reviewer, None, None)
                .unwrap()
                .model,
            None,
            "{text}"
        );
        assert_eq!(
            bind(text, "explorer", &configured)
                .select(explorer, None, None)
                .unwrap()
                .model,
            Some("test/model-2"),
            "{text}"
        );
    }

    // Genuine missing models (explicit keyword or known provider prefix) still fail loudly.
    for text in [
        "Use model model-20 for the subagent",
        "Use test/model-20 for the subagent",
        "请让 reviewer 使用 test/nonexistent 执行审查。",
        "请让 reviewer 使用 ollama/qwen3:8b",
        "Use model nonexistent for the reviewer.",
        "请让 reviewer 使用模型 nonexistent",
    ] {
        assert!(select(text).select(reviewer, None, None).is_err(), "{text}");
    }

    // English multi-sentence directives, non-target negations, and ordinary prose with 翻译/例如.
    for text in [
        "Spawn a reviewer to check src/lib.rs. Use model-2 for the reviewer.",
        "Use model-2 for the reviewer. Do not edit files.",
        "Use model-2 for the reviewer. Do not use bash.",
        "让 reviewer 使用 test/model-2，不要修改代码。",
        "让 reviewer 使用 test/model-2。不要让 explorer 用 bash。",
        "让 reviewer 使用 test/model-2。不要让 reviewer 用 bash。",
        "Use test/model-2 for the reviewer, do not edit files.",
        "Use test/model-2 for the reviewer. Do not use bash for the reviewer.",
        "Use test/model-2 for the reviewer. Do not use other/v1 for the reviewer.",
        "让 reviewer 使用 test/model-2。让 explorer 使用 other/v1。不要让 explorer 使用 other/v1。",
        "帮我修一下翻译模块的 bug。\n请让 reviewer 使用 test/model-2 审查。",
        "请让 reviewer 使用 test/model-2 审查。例如之前的做法太慢了。",
    ] {
        assert_eq!(
            select(text).select(reviewer, None, None).unwrap().model,
            Some("test/model-2"),
            "{text}"
        );
    }
}

#[test]
fn model_cancellation_only_removes_the_named_role_and_route_across_steers() {
    let routes = [test_route("model-2"), test_route("other/v1")];
    let mut directives = crate::subagents::ModelDirectives::default();
    let apply = |d: &mut crate::subagents::ModelDirectives, text: &str| {
        let ConversationItem::User(user) = ConversationItem::indexed_user(text, 2) else {
            unreachable!()
        };
        d.apply_user(&user, &routes, None);
    };
    apply(
        &mut directives,
        "让 reviewer 使用 model-2。让 explorer 使用 other/v1。",
    );
    apply(
        &mut directives,
        "不要让 reviewer 使用 other/v1。不要让 explorer 使用 other/v1。",
    );
    assert_eq!(directives.take_for_role("explorer"), None);
    assert_eq!(
        directives.take_for_role("reviewer"),
        Some(Ok("test/model-2".into()))
    );
    apply(
        &mut directives,
        "Cancel that. Use model-2 for the subagent.",
    );
    apply(&mut directives, "Don't let the reviewer use model-2.");
    assert_eq!(directives.take_for_role("reviewer"), None);
    assert_eq!(
        directives.take_for_role("explorer"),
        Some(Ok("test/model-2".into()))
    );

    // The same default model may be legitimate for one role and prohibited for another.
    let models = crate::subagents::model::SpawnModels::default();
    let captured = models.with_request(None, &directives.prohibited);
    assert!(captured.check_route("reviewer", &routes[0]).is_err());
    assert!(captured.check_route("explorer", &routes[0]).is_ok());
    apply(&mut directives, "Use test/model-2 for the reviewer.");
    let later = models.with_request(directives.take_for_role("reviewer"), &directives.prohibited);
    assert!(later.check_route("reviewer", &routes[0]).is_ok());
    assert!(later.check_route("reviewer", &routes[1]).is_err());
    assert!(captured.check_route("reviewer", &routes[0]).is_err());

    let mut next_turn = crate::subagents::ModelDirectives::default();
    apply(&mut next_turn, "禁止让子代理使用 test/model-2。");
    let all = models.with_request(None, &next_turn.prohibited);
    assert!(all.check_route("explorer", &routes[0]).is_err());
    assert!(all.check_route("reviewer", &routes[0]).is_err());
    assert!(all.check_route("reviewer", &routes[1]).is_ok());
}

#[test]
fn child_session_factory_tracks_disabled_providers_and_route_catalog_for_grades() {
    let dir = tempfile::tempdir().unwrap();
    let main = test_route("main");
    let mut small = test_route("small-fast");
    small.route_name = "alt".into();
    let routes = vec![main.clone(), small.clone()];

    let disabled = Arc::new(std::sync::Mutex::new(
        std::collections::BTreeSet::<String>::new(),
    ));
    let disabled_reader = Arc::clone(&disabled);
    let factory = ChildSessionFactory::new(
        Arc::new(AtomicPermission::allow_all()),
        dir.path().to_path_buf(),
    )
    .with_small_model(crate::SmallModelRoute::Available(small.clone()))
    .with_disabled_providers(Arc::new(move |visit| {
        let guard = disabled_reader.lock().unwrap();
        visit(&guard);
    }));

    assert!(factory.allows_subagent_grade_for(&routes));
    assert!(factory.spawn_models_for_routes(&routes).has_grades());

    disabled.lock().unwrap().insert("alt".into());
    assert!(!factory.allows_subagent_grade_for(&routes));
    assert!(!factory.spawn_models_for_routes(&routes).has_grades());

    disabled.lock().unwrap().clear();
    assert!(factory.allows_subagent_grade_for(&routes));

    // Removing the small model from the active catalog disables the grade; restoring re-enables it.
    let without_small = vec![main];
    assert!(!factory.allows_subagent_grade_for(&without_small));
    assert!(!factory.spawn_models_for_routes(&without_small).has_grades());
    assert!(factory.allows_subagent_grade_for(&routes));
}

#[test]
fn fork_surface_slot_pins_active_batch_past_128_and_trims_after_drop() {
    use super::super::config::ForkRequestSurface;
    use crate::session::{ActiveSurfaceBatchGuard, CapturedRequestContext, ForkSurfaceSlot};

    let slot = Arc::new(Mutex::new(ForkSurfaceSlot::default()));
    let role_catalog = Arc::new(RoleCatalog::builtin());
    let make_ctx = |label: &str| CapturedRequestContext {
        cache_policy: Default::default(),
        spawn_models: Default::default(),
        parent_history_len: 0,
        surface: Arc::new(ForkRequestSurface {
            origins: None,
            effective_system_prompt: format!("sys-{label}"),
            system_spans: Vec::new(),
            tool_specs: Vec::new(),
            inherited_environment_context: None,
            effective_route: crate::PersistedRouteSettings {
                provider_id: "p".into(),
                model_id: "m".into(),
                api_backend: protocol::ApiBackend::ChatCompletions,
                auth_scheme: protocol::AuthScheme::None,
                base_url: "https://test.invalid/v1".into(),
                context_window: 64_000,
                max_completion_tokens: 1024,
                context_window_overridden: false,
                max_completion_tokens_overridden: false,
                parallel_tool_calls: None,
                accepts_images: false,
                reasoning: false,
                thinking_level: Some(ThinkingLevel::Medium),
                thinking_map: std::collections::BTreeMap::new(),
                model_discovery: false,
                prompt_cache_overrides: None,
                include_stream_options: false,
            },
            effective_thinking_level: Some(ThinkingLevel::Medium),
        }),
        role_catalog: Arc::clone(&role_catalog),
    };

    let batch_guard = ActiveSurfaceBatchGuard::enter(&slot);
    let batch_id = batch_guard.batch_id();
    {
        let mut s = slot.lock().unwrap();
        for i in 0..135usize {
            s.record_in_batch(
                batch_id,
                Some("turn-1".into()),
                format!("call-{i}"),
                make_ctx(&i.to_string()),
            );
        }
        // Every entry from 0..135 must still be readable while batch_guard is active.
        assert_eq!(
            s.get(Some("turn-1"), "call-0")
                .expect("first call in 135-call batch must stay pinned")
                .surface
                .effective_system_prompt,
            "sys-0"
        );
        assert_eq!(
            s.get(Some("turn-1"), "call-134")
                .expect("last call in batch")
                .surface
                .effective_system_prompt,
            "sys-134"
        );
    }

    // Dropping the active batch guard unpins and trims oldest entries back down to 128.
    drop(batch_guard);
    {
        let s = slot.lock().unwrap();
        assert!(s.get(Some("turn-1"), "call-0").is_none());
        assert!(s.get(Some("turn-1"), "call-6").is_none());
        assert!(s.get(Some("turn-1"), "call-7").is_some());
        assert!(s.get(Some("turn-1"), "call-134").is_some());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spawn_agent_retry_after_role_reload_returns_cached_receipt() {
    let h = TreeHarness::new(4, WaitBounds::default(), vec![], vec![]).await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    // Register a custom role defaulting to `ForkTurns::None` before the first spawn.
    {
        let mut catalog = h.manager.shared.role_catalog.write().unwrap();
        let mut custom = catalog.get("explorer").unwrap().clone();
        custom.name = "custom_probe".to_string();
        custom.fork_turns = Some(ForkTurns::None);
        catalog.upsert_custom(custom).unwrap();
    }

    // First spawn omits `fork_turns` while `custom_probe` defaults to `ForkTurns::None`.
    let first = h
        .manager
        .spawn_agent(
            &h.root_id,
            "ex_retry",
            "scan files".into(),
            Some("custom_probe"),
            None,
            None,
            None,
            Some("t1"),
            "sc-retry-reload",
            &cancel,
        )
        .await
        .unwrap();

    // Reload role catalog so `custom_probe` default flips from `none` to `all`.
    {
        let mut catalog = h.manager.shared.role_catalog.write().unwrap();
        let mut updated = catalog.get("custom_probe").unwrap().clone();
        updated.fork_turns = Some(ForkTurns::All);
        catalog.upsert_custom(updated).unwrap();
    }

    // Retry with identical call_id and identical raw args (`fork_turns: None`) returns original receipt.
    let retry = h
        .manager
        .spawn_agent(
            &h.root_id,
            "ex_retry",
            "scan files".into(),
            Some("custom_probe"),
            None,
            None,
            None,
            Some("t1"),
            "sc-retry-reload",
            &cancel,
        )
        .await
        .expect("idempotent retry after role reload must return cached receipt");
    assert_eq!(retry, first);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_agents_md_uses_live_bridge() {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    fn assert_nested_and_startup_reminders(
        label: &str,
        items: &[ConversationItem],
        expected_nested_path: &Path,
        expected_startup_path: &Path,
        forbidden_texts: &[&str],
    ) {
        let mut nested_count = 0usize;
        let mut startup_count = 0usize;
        for item in items {
            if let ConversationItem::SystemReminder(rem) = item {
                for forbidden in forbidden_texts {
                    assert!(
                        !rem.content.contains(forbidden),
                        "{label} reminder leaked forbidden text {forbidden:?}: {}",
                        rem.content
                    );
                }
                if let Some(paths) = tools::parse_agents_md_discovery_reminder(&rem.content) {
                    for p in paths {
                        let norm = protocol::workspace::normalize_lexically(&p);
                        if norm == protocol::workspace::normalize_lexically(expected_nested_path) {
                            nested_count += 1;
                        }
                        if norm == protocol::workspace::normalize_lexically(expected_startup_path) {
                            startup_count += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(
            nested_count, 1,
            "{label} expected exactly 1 nested AGENTS.md reminder, got {nested_count} in {items:?}"
        );
        assert_eq!(
            startup_count, 0,
            "{label} expected 0 startup AGENTS.md reminders, got {startup_count} in {items:?}"
        );
    }

    // 1. Local repo: root + live child, consecutive double-read of same nested file.
    {
        let dir = tempfile::tempdir().unwrap();
        let root_dir = std::fs::canonicalize(dir.path()).unwrap();
        let ws = root_dir.join("local_ws");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::create_dir_all(ws.join("nested")).unwrap();
        let startup_agents = ws.join("AGENTS.md");
        let nested_agents = ws.join("nested/AGENTS.md");
        let target_file = ws.join("nested/target.rs");
        std::fs::write(&startup_agents, "LOCAL-STARTUP-RULE\n").unwrap();
        std::fs::write(&nested_agents, "LOCAL-NESTED-RULE\n").unwrap();
        std::fs::write(&target_file, "pub fn local_target() {}\n").unwrap();

        let route = test_route("gpt-5");
        let sampler_cfg = crate::sampler_config_from_route(&route, 85).unwrap();
        let resolver = ScriptedTestResolver::ok();

        let (root_sampler, root_probe) = scripted_handle(vec![
            calls_response(vec![make_tool_call(
                "r1",
                "read_file",
                serde_json::json!({ "file_path": target_file.display().to_string() }),
            )]),
            calls_response(vec![make_tool_call(
                "r2",
                "read_file",
                serde_json::json!({ "file_path": target_file.display().to_string() }),
            )]),
            calls_response(vec![make_tool_call(
                "sp",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "local_child",
                    "fork_turns": "none",
                    "message": "read nested twice"
                }),
            )]),
            calls_response(vec![make_tool_call(
                "w",
                "wait_agent",
                serde_json::json!({}),
            )]),
            completed_text_response("local root done"),
        ]);

        let child_probes: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
        let child_probes_obs = Arc::clone(&child_probes);
        let child_bridges: Arc<Mutex<Vec<Option<Arc<tools::ToolBridge>>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let child_bridges_obs = Arc::clone(&child_bridges);
        let child_refs: Arc<Mutex<HashMap<String, SessionRef>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let child_refs_obs = Arc::clone(&child_refs);

        let child_target_str = target_file.display().to_string();
        let wiring = SessionWiring::new(sampler_cfg.provider_scope.clone())
            .with_active_route(route.clone())
            .with_route_catalog(vec![route], ThinkingLevel::Medium)
            .with_storage(chat::SessionStorageLayout {
                root: root_dir.join("local_sessions"),
            })
            .with_skill_roots(None, None, None)
            .with_sampler_override(root_sampler)
            .with_file_op_lock(FileOpLock::new())
            .with_child_config_resolver(resolver)
            .with_child_sampler_factory(move |_| {
                let (s, p) = scripted_handle(vec![
                    calls_response(vec![make_tool_call(
                        "cr1",
                        "read_file",
                        serde_json::json!({ "file_path": child_target_str }),
                    )]),
                    calls_response(vec![make_tool_call(
                        "cr2",
                        "read_file",
                        serde_json::json!({ "file_path": child_target_str }),
                    )]),
                    completed_text_response("local child done"),
                ]);
                child_probes_obs.lock().unwrap().push(p);
                s
            })
            .with_child_observer(move |h| {
                child_bridges_obs.lock().unwrap().push(h.tool_bridge());
                child_refs_obs
                    .lock()
                    .unwrap()
                    .insert(h.session_id(), h.session_ref());
            });

        let root_handle = AgentHost::new_session_with_max_turns(
            ws.clone(),
            sampler_cfg,
            Arc::new(AtomicPermission::allow_all()),
            None,
            None,
            wiring,
        )
        .await
        .unwrap();

        let outcome = prompt_outcome(&root_handle, "p-local", "run local nested read").await;
        assert!(matches!(outcome, crate::TurnOutcome::Completed { .. }));

        let mgr = root_handle.cleanup_coordinator().manager().unwrap();
        let child_sid = mgr
            .resolve_target(&root_handle.session_id(), "/root/local_child")
            .unwrap();
        wait_for_status(
            &mgr,
            &root_handle.session_id(),
            "/root/local_child",
            AgentStatus::Completed,
        )
        .await;

        assert_eq!(
            root_handle.tool_bridge().unwrap().initial_agents_md_paths(),
            Some(HashSet::from([startup_agents.clone()]))
        );
        {
            let captured_child_bridges = child_bridges.lock().unwrap();
            assert_eq!(captured_child_bridges.len(), 1);
            assert_eq!(
                captured_child_bridges[0]
                    .as_ref()
                    .unwrap()
                    .initial_agents_md_paths(),
                Some(HashSet::from([startup_agents.clone()]))
            );
        }

        let root_reqs = root_probe.captured_requests();
        let root_sys = match root_reqs[0].items.first() {
            Some(ConversationItem::System(s)) => s.content.as_str(),
            other => panic!("missing local root system: {other:?}"),
        };
        assert!(root_sys.contains("LOCAL-STARTUP-RULE"), "{root_sys}");
        let root_items = root_handle.items().await.unwrap();
        assert_nested_and_startup_reminders(
            "local root",
            &root_items,
            &nested_agents,
            &startup_agents,
            &["LOCAL-NESTED-RULE", "LOCAL-STARTUP-RULE"],
        );

        let child_probe_reqs = child_probes.lock().unwrap()[0].captured_requests();
        let child_sys = match child_probe_reqs[0].items.first() {
            Some(ConversationItem::System(s)) => s.content.as_str(),
            other => panic!("missing local child system: {other:?}"),
        };
        assert!(child_sys.contains("LOCAL-STARTUP-RULE"), "{child_sys}");
        let child_ref = child_refs.lock().unwrap()[&child_sid].clone();
        let child_snap = child_ref.snapshot_for_fork().await.unwrap();
        assert_nested_and_startup_reminders(
            "local child",
            &child_snap.items,
            &nested_agents,
            &startup_agents,
            &["LOCAL-NESTED-RULE", "LOCAL-STARTUP-RULE"],
        );

        root_handle.shutdown().await.unwrap();
        root_handle.shutdown_history().await.unwrap();
    }

    // 2. Simulated remote workspace: host same-path decoys must be ignored by root & live child.
    {
        struct RemoteMemFiles {
            authority: String,
            files: Mutex<BTreeMap<PathBuf, String>>,
        }

        impl RemoteMemFiles {
            fn new(authority: &str) -> Arc<Self> {
                Arc::new(Self {
                    authority: authority.to_string(),
                    files: Mutex::new(BTreeMap::new()),
                })
            }

            fn insert(self: &Arc<Self>, path: PathBuf, text: &str) -> Arc<Self> {
                self.files.lock().unwrap().insert(
                    protocol::workspace::normalize_lexically(&path),
                    text.to_string(),
                );
                Arc::clone(self)
            }
        }

        #[async_trait]
        impl tools::FileBackend for RemoteMemFiles {
            fn authority(&self) -> String {
                self.authority.clone()
            }

            async fn resolve(
                &self,
                path: &Path,
                _intent: tools::FileIntent,
                _op: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::PathIdentity> {
                let logical = protocol::workspace::normalize_lexically(path);
                Ok(tools::PathIdentity {
                    authority: self.authority.clone(),
                    namespace: self.authority.clone(),
                    logical_path: logical.clone(),
                    verified: logical.to_string_lossy().into_owned(),
                })
            }

            async fn read_text(
                &self,
                path: &tools::PathIdentity,
                _op: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::TextSnapshot> {
                let key = protocol::workspace::normalize_lexically(&path.logical_path);
                match self.files.lock().unwrap().get(&key).cloned() {
                    Some(text) => Ok(tools::TextSnapshot::Present {
                        text,
                        revision: tools::TextRevision {
                            token: "rev-1".into(),
                        },
                    }),
                    None => Ok(tools::TextSnapshot::Missing),
                }
            }

            async fn read_binary(
                &self,
                path: &tools::PathIdentity,
                op: &tools::BackendOperationContext,
            ) -> tools::BackendResult<Vec<u8>> {
                match self.read_text(path, op).await? {
                    tools::TextSnapshot::Present { text, .. } => Ok(text.into_bytes()),
                    tools::TextSnapshot::Missing => Err(tools::BackendError::not_found("missing")),
                }
            }

            async fn list_dir(
                &self,
                path: &tools::PathIdentity,
                _op: &tools::BackendOperationContext,
            ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
                let dir = protocol::workspace::normalize_lexically(&path.logical_path);
                let mut names: BTreeMap<String, tools::DirectoryEntryKind> = BTreeMap::new();
                for stored in self.files.lock().unwrap().keys() {
                    let Ok(rest) = stored.strip_prefix(&dir) else {
                        continue;
                    };
                    let mut parts = rest.components();
                    let Some(std::path::Component::Normal(name)) = parts.next() else {
                        continue;
                    };
                    let kind = if parts.next().is_some() {
                        tools::DirectoryEntryKind::Directory
                    } else {
                        tools::DirectoryEntryKind::File
                    };
                    names
                        .entry(name.to_string_lossy().into_owned())
                        .or_insert(kind);
                }
                Ok(names
                    .into_iter()
                    .map(|(name, kind)| tools::DirectoryEntry {
                        path: dir.join(name),
                        kind,
                    })
                    .collect())
            }

            async fn write_text(
                &self,
                _path: &tools::PathIdentity,
                _text: &str,
                _precondition: tools::WritePrecondition,
                _op: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::WriteReceipt> {
                Err(tools::BackendError::unsupported("read-only test backend"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root_dir = std::fs::canonicalize(dir.path()).unwrap();
        let ws = root_dir.join("remote_ws");
        std::fs::create_dir_all(ws.join("nested")).unwrap();
        let startup_agents = ws.join("AGENTS.md");
        let nested_agents = ws.join("nested/AGENTS.md");
        let target_file = ws.join("nested/target.rs");

        // Host disk decoys at exact same paths.
        std::fs::write(&startup_agents, "HOST-DECOY-STARTUP-TEXT\n").unwrap();
        std::fs::write(&nested_agents, "HOST-DECOY-NESTED-TEXT\n").unwrap();
        std::fs::write(&target_file, "pub fn host_decoy() {}\n").unwrap();

        let remote_backend = RemoteMemFiles::new("container")
            .insert(ws.join(".git/HEAD"), "ref: refs/heads/remote-main\n")
            .insert(startup_agents.clone(), "REMOTE-STARTUP-RULE\n")
            .insert(nested_agents.clone(), "REMOTE-NESTED-RULE\n")
            .insert(target_file.clone(), "pub fn remote_target() {}\n");

        let workspace =
            protocol::WorkspaceIdentity::new("container".into(), ws.clone(), vec![]).unwrap();
        let backends = crate::ToolBackends {
            files: Arc::clone(&remote_backend) as Arc<dyn tools::FileBackend>,
            commands: Arc::new(tools::NativeCommandBackend::new()),
            discovery_files: Arc::clone(&remote_backend) as Arc<dyn tools::FileBackend>,
        };

        let route = test_route("gpt-5");
        let sampler_cfg = crate::sampler_config_from_route(&route, 85).unwrap();
        let resolver = ScriptedTestResolver::ok();

        let (root_sampler, root_probe) = scripted_handle(vec![
            calls_response(vec![make_tool_call(
                "r1",
                "read_file",
                serde_json::json!({ "file_path": target_file.display().to_string() }),
            )]),
            calls_response(vec![make_tool_call(
                "r2",
                "read_file",
                serde_json::json!({ "file_path": target_file.display().to_string() }),
            )]),
            calls_response(vec![make_tool_call(
                "sp",
                "spawn_agent",
                serde_json::json!({
                    "task_name": "remote_child",
                    "fork_turns": "none",
                    "message": "read remote nested twice"
                }),
            )]),
            calls_response(vec![make_tool_call(
                "w",
                "wait_agent",
                serde_json::json!({}),
            )]),
            completed_text_response("remote root done"),
        ]);

        let child_probes: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
        let child_probes_obs = Arc::clone(&child_probes);
        let child_bridges: Arc<Mutex<Vec<Option<Arc<tools::ToolBridge>>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let child_bridges_obs = Arc::clone(&child_bridges);
        let child_refs: Arc<Mutex<HashMap<String, SessionRef>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let child_refs_obs = Arc::clone(&child_refs);

        let child_target_str = target_file.display().to_string();
        let wiring = SessionWiring::new(sampler_cfg.provider_scope.clone())
            .with_active_route(route.clone())
            .with_route_catalog(vec![route], ThinkingLevel::Medium)
            .with_storage(chat::SessionStorageLayout {
                root: root_dir.join("remote_sessions"),
            })
            .with_skill_roots(None, None, None)
            .with_backends(workspace.clone(), backends)
            .with_sampler_override(root_sampler)
            .with_file_op_lock(FileOpLock::new())
            .with_child_config_resolver(resolver)
            .with_child_sampler_factory(move |_| {
                let (s, p) = scripted_handle(vec![
                    calls_response(vec![make_tool_call(
                        "cr1",
                        "read_file",
                        serde_json::json!({ "file_path": child_target_str }),
                    )]),
                    calls_response(vec![make_tool_call(
                        "cr2",
                        "read_file",
                        serde_json::json!({ "file_path": child_target_str }),
                    )]),
                    completed_text_response("remote child done"),
                ]);
                child_probes_obs.lock().unwrap().push(p);
                s
            })
            .with_child_observer(move |h| {
                child_bridges_obs.lock().unwrap().push(h.tool_bridge());
                child_refs_obs
                    .lock()
                    .unwrap()
                    .insert(h.session_id(), h.session_ref());
            });

        let root_handle = AgentHost::new_session_in_workspace(
            workspace,
            sampler_cfg,
            Arc::new(AtomicPermission::allow_all()),
            None,
            None,
            wiring,
        )
        .await
        .unwrap();

        let outcome = prompt_outcome(&root_handle, "p-remote", "run remote nested read").await;
        assert!(matches!(outcome, crate::TurnOutcome::Completed { .. }));

        let mgr = root_handle.cleanup_coordinator().manager().unwrap();
        let child_sid = mgr
            .resolve_target(&root_handle.session_id(), "/root/remote_child")
            .unwrap();
        wait_for_status(
            &mgr,
            &root_handle.session_id(),
            "/root/remote_child",
            AgentStatus::Completed,
        )
        .await;

        assert_eq!(
            root_handle.tool_bridge().unwrap().initial_agents_md_paths(),
            Some(HashSet::from([startup_agents.clone()]))
        );
        {
            let captured_child_bridges = child_bridges.lock().unwrap();
            assert_eq!(captured_child_bridges.len(), 1);
            assert_eq!(
                captured_child_bridges[0]
                    .as_ref()
                    .unwrap()
                    .initial_agents_md_paths(),
                Some(HashSet::from([startup_agents.clone()]))
            );
        }

        let root_reqs = root_probe.captured_requests();
        let root_sys = match root_reqs[0].items.first() {
            Some(ConversationItem::System(s)) => s.content.as_str(),
            other => panic!("missing remote root system: {other:?}"),
        };
        assert!(root_sys.contains("REMOTE-STARTUP-RULE"), "{root_sys}");
        assert!(
            !root_sys.contains("HOST-DECOY-STARTUP-TEXT"),
            "remote root prompt must ignore host decoy: {root_sys}"
        );
        let root_env = root_reqs[0]
            .items
            .iter()
            .find_map(|item| match item {
                ConversationItem::User(u) if item.is_environment_context() => {
                    Some(u.content.as_str())
                }
                _ => None,
            })
            .expect("remote root environment context");
        assert!(root_env.contains("<shell>unknown</shell>"), "{root_env}");
        assert!(root_env.contains("<os>unknown</os>"), "{root_env}");

        let root_items = root_handle.items().await.unwrap();
        assert_nested_and_startup_reminders(
            "remote root",
            &root_items,
            &nested_agents,
            &startup_agents,
            &[
                "HOST-DECOY-STARTUP-TEXT",
                "HOST-DECOY-NESTED-TEXT",
                "REMOTE-NESTED-RULE",
                "REMOTE-STARTUP-RULE",
            ],
        );

        let child_probe_reqs = child_probes.lock().unwrap()[0].captured_requests();
        let child_sys = match child_probe_reqs[0].items.first() {
            Some(ConversationItem::System(s)) => s.content.as_str(),
            other => panic!("missing remote child system: {other:?}"),
        };
        assert!(child_sys.contains("REMOTE-STARTUP-RULE"), "{child_sys}");
        assert!(
            !child_sys.contains("HOST-DECOY-STARTUP-TEXT"),
            "remote child prompt must ignore host decoy: {child_sys}"
        );
        let child_env = child_probe_reqs[0]
            .items
            .iter()
            .find_map(|item| match item {
                ConversationItem::User(u) if item.is_environment_context() => {
                    Some(u.content.as_str())
                }
                _ => None,
            })
            .expect("remote child environment context");
        assert!(child_env.contains("<shell>unknown</shell>"), "{child_env}");
        assert!(child_env.contains("<os>unknown</os>"), "{child_env}");

        let child_ref = child_refs.lock().unwrap()[&child_sid].clone();
        let child_snap = child_ref.snapshot_for_fork().await.unwrap();
        assert_nested_and_startup_reminders(
            "remote child",
            &child_snap.items,
            &nested_agents,
            &startup_agents,
            &[
                "HOST-DECOY-STARTUP-TEXT",
                "HOST-DECOY-NESTED-TEXT",
                "REMOTE-NESTED-RULE",
                "REMOTE-STARTUP-RULE",
            ],
        );
        assert!(
            !format!("{:?}", child_snap.items).contains("host_decoy"),
            "remote child must not read host decoy target"
        );

        root_handle.shutdown().await.unwrap();
        root_handle.shutdown_history().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_role_uses_effective_fork_turns() {
    use std::collections::VecDeque;

    let dir = tempfile::tempdir().unwrap();
    let ws = std::fs::canonicalize(dir.path().join("workspace")).unwrap_or_else(|_| {
        let p = dir.path().join("workspace");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::canonicalize(p).unwrap()
    });
    std::fs::write(ws.join("AGENTS.md"), "ROOT-AGENTS-MARKER\n").unwrap();

    let mut catalog = RoleCatalog::builtin();
    catalog
        .register(agent::AgentRole {
            name: "full_default_all".to_string(),
            description: "Full role defaulting to all".to_string(),
            instructions: "BODY-DEFAULT-ALL".to_string(),
            fork_turns: Some(ForkTurns::All),
            prompt_mode: Some(agent::PromptMode::Full),
            ..Default::default()
        })
        .unwrap();
    catalog
        .register(agent::AgentRole {
            name: "full_default_none".to_string(),
            description: "Full role defaulting to none".to_string(),
            instructions: "BODY-DEFAULT-NONE".to_string(),
            fork_turns: Some(ForkTurns::None),
            prompt_mode: Some(agent::PromptMode::Full),
            ..Default::default()
        })
        .unwrap();
    catalog
        .register(agent::AgentRole {
            name: "full_default_omitted".to_string(),
            description: "Full role omitting fork_turns".to_string(),
            instructions: "BODY-DEFAULT-OMITTED".to_string(),
            fork_turns: None,
            prompt_mode: Some(agent::PromptMode::Full),
            ..Default::default()
        })
        .unwrap();

    let route = test_route("gpt-5");
    let sampler_cfg = crate::sampler_config_from_route(&route, 85).unwrap();
    let resolver = ScriptedTestResolver::ok();

    let (root_sampler1, root_probe1) = scripted_handle(vec![
        // 1. Explicit `none` overriding role default `all`
        calls_response(vec![make_tool_call(
            "sp1",
            "spawn_agent",
            serde_json::json!({
                "task_name": "override_none",
                "message": "m1",
                "agent_type": "full_default_all",
                "fork_turns": "none"
            }),
        )]),
        calls_response(vec![make_tool_call(
            "w1",
            "wait_agent",
            serde_json::json!({}),
        )]),
        // 2. Explicit `all` overriding role default `none`
        calls_response(vec![make_tool_call(
            "sp2",
            "spawn_agent",
            serde_json::json!({
                "task_name": "override_all",
                "message": "m2",
                "agent_type": "full_default_none",
                "fork_turns": "all"
            }),
        )]),
        calls_response(vec![make_tool_call(
            "w2",
            "wait_agent",
            serde_json::json!({}),
        )]),
        // 3. Both omitted -> defaults to `all`
        calls_response(vec![make_tool_call(
            "sp3",
            "spawn_agent",
            serde_json::json!({
                "task_name": "omitted_all",
                "message": "m3",
                "agent_type": "full_default_omitted"
            }),
        )]),
        calls_response(vec![make_tool_call(
            "w3",
            "wait_agent",
            serde_json::json!({}),
        )]),
        // 4. Role default `none` omitted at call site -> `none`
        calls_response(vec![make_tool_call(
            "sp4",
            "spawn_agent",
            serde_json::json!({
                "task_name": "natural_none",
                "message": "m4",
                "agent_type": "full_default_none"
            }),
        )]),
        calls_response(vec![make_tool_call(
            "w4",
            "wait_agent",
            serde_json::json!({}),
        )]),
        completed_text_response("root-create-done"),
    ]);

    let child_probes1: Arc<Mutex<Vec<(String, ScriptedProbe)>>> = Arc::new(Mutex::new(Vec::new()));
    let child_probes1_cb = Arc::clone(&child_probes1);
    let child_refs1: Arc<Mutex<HashMap<String, SessionRef>>> = Arc::new(Mutex::new(HashMap::new()));
    let child_refs1_cb = Arc::clone(&child_refs1);
    let batches1 = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![completed_text_response("c1-done")],
        vec![completed_text_response("c2-done")],
        vec![completed_text_response("c3-done")],
        vec![completed_text_response("c4-done")],
    ])));
    let sessions_root = dir.path().join("sessions");

    let wiring1 = SessionWiring::new(sampler_cfg.provider_scope.clone())
        .with_active_route(route.clone())
        .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: sessions_root.clone(),
        })
        .with_role_catalog(catalog.clone())
        .with_skill_roots(None, None, None)
        .with_max_resident_subagents(4)
        .with_sampler_override(root_sampler1)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_child_sampler_factory(move |cfg| {
            let batch = batches1.lock().unwrap().pop_front().unwrap();
            let (s, p) = scripted_handle(batch);
            child_probes1_cb
                .lock()
                .unwrap()
                .push((cfg.role.name.clone(), p));
            s
        })
        .with_child_observer(move |h| {
            child_refs1_cb
                .lock()
                .unwrap()
                .insert(h.session_id(), h.session_ref());
        });

    let h1 = AgentHost::new_session_with_max_turns(
        ws.clone(),
        sampler_cfg.clone(),
        Arc::new(AtomicPermission::allow_all()),
        None,
        None,
        wiring1,
    )
    .await
    .unwrap();
    let root_path = h1.session_path();
    let mgr1 = h1.cleanup_coordinator().manager().unwrap();
    assert!(matches!(
        prompt_outcome(&h1, "p-create", "spawn all four").await,
        crate::TurnOutcome::Completed { .. }
    ));

    let sid_override_none = mgr1
        .resolve_target(&h1.session_id(), "/root/override_none")
        .unwrap();
    let sid_override_all = mgr1
        .resolve_target(&h1.session_id(), "/root/override_all")
        .unwrap();
    let sid_omitted_all = mgr1
        .resolve_target(&h1.session_id(), "/root/omitted_all")
        .unwrap();
    let _sid_natural_none = mgr1
        .resolve_target(&h1.session_id(), "/root/natural_none")
        .unwrap();
    for path in [
        "/root/override_none",
        "/root/override_all",
        "/root/omitted_all",
        "/root/natural_none",
    ] {
        wait_for_status(&mgr1, &h1.session_id(), path, AgentStatus::Completed).await;
    }

    let root_reqs = root_probe1.captured_requests();
    let root_req_override_all = &root_reqs[2];
    let root_req_omitted_all = &root_reqs[4];
    let root_sys_override_all = root_req_override_all.items[0].clone();
    let root_env_override_all = root_req_override_all.items[1].clone();
    let root_tools_override_all = root_req_override_all.tools.clone();
    let root_sys_omitted_all = root_req_omitted_all.items[0].clone();
    let root_env_omitted_all = root_req_omitted_all.items[1].clone();
    let root_tools_omitted_all = root_req_omitted_all.tools.clone();

    let (
        create_sys_override_none,
        create_env_override_none,
        create_tools_override_none,
        create_sys_natural_none,
        create_env_natural_none,
        create_tools_natural_none,
    ) = {
        let probes = child_probes1.lock().unwrap();
        assert_eq!(probes.len(), 4);

        let r0 = probes[0].1.captured_requests()[0].clone();
        let sys0 = match &r0.items[0] {
            ConversationItem::System(s) => s.content.clone(),
            other => panic!("expected system: {other:?}"),
        };
        assert!(
            sys0.starts_with("BODY-DEFAULT-ALL\n\n## Host Security Invariants"),
            "override_none must use Custom base: {sys0}"
        );
        assert!(!sys0.contains("You are a Tandrio subagent"));
        assert!(!sys0.contains("## Role Instructions"));

        let r1 = probes[1].1.captured_requests()[0].clone();
        assert_eq!(r1.items[0], root_sys_override_all);
        assert_eq!(r1.items[1], root_env_override_all);
        assert_eq!(r1.tools, root_tools_override_all);

        let r2 = probes[2].1.captured_requests()[0].clone();
        assert_eq!(r2.items[0], root_sys_omitted_all);
        assert_eq!(r2.items[1], root_env_omitted_all);
        assert_eq!(r2.tools, root_tools_omitted_all);

        let r3 = probes[3].1.captured_requests()[0].clone();
        let sys3 = match &r3.items[0] {
            ConversationItem::System(s) => s.content.clone(),
            other => panic!("expected system: {other:?}"),
        };
        assert!(
            sys3.starts_with("BODY-DEFAULT-NONE\n\n## Host Security Invariants"),
            "natural_none must use Custom base: {sys3}"
        );
        assert!(!sys3.contains("You are a Tandrio subagent"));
        assert!(!sys3.contains("## Role Instructions"));

        (
            r0.items[0].clone(),
            r0.items[1].clone(),
            r0.tools.clone(),
            r3.items[0].clone(),
            r3.items[1].clone(),
            r3.tools.clone(),
        )
    };

    // Real child sessions return Ok(None) from scan_agents_and_roles_candidate even after disk updates.
    std::fs::write(ws.join("AGENTS.md"), "MODIFIED-AGENTS-AFTER-SPAWN\n").unwrap();
    let roles_dir = ws.join(".tandrio").join("agents");
    std::fs::create_dir_all(&roles_dir).unwrap();
    std::fs::write(
        roles_dir.join("late_role.md"),
        "---\nname: late_role\ndescription: Late role\n---\nLate\n",
    )
    .unwrap();
    for (label, sid) in [
        ("override_none", &sid_override_none),
        ("override_all", &sid_override_all),
    ] {
        let cref = child_refs1.lock().unwrap()[sid].clone();
        assert!(
            cref.scan_agents_and_roles_candidate_for_test(true)
                .await
                .unwrap()
                .is_none(),
            "{label}: real child scan_agents_and_roles_candidate(true) must return Ok(None)"
        );
        assert!(
            cref.scan_agents_and_roles_candidate_for_test(false)
                .await
                .unwrap()
                .is_none(),
            "{label}: real child scan_agents_and_roles_candidate(false) must return Ok(None)"
        );
    }
    std::fs::write(ws.join("AGENTS.md"), "ROOT-AGENTS-MARKER\n").unwrap();
    let _ = std::fs::remove_file(roles_dir.join("late_role.md"));

    h1.shutdown().await.unwrap();
    h1.shutdown_history().await.unwrap();

    // Check persisted v1 metadata on disk before cold recovery.
    let store = SubagentStore::open(&root_path).unwrap();
    let rec_override_none = store.read_record(&sid_override_none).unwrap();
    assert_eq!(rec_override_none.fork_turns, ForkTurns::None);
    assert_eq!(
        rec_override_none.creation_config.definition.prompt_mode,
        "full"
    );
    assert_eq!(
        rec_override_none
            .creation_config
            .definition
            .custom_system_prompt
            .as_deref(),
        Some("BODY-DEFAULT-ALL")
    );
    let rec_override_all = store.read_record(&sid_override_all).unwrap();
    assert_eq!(rec_override_all.fork_turns, ForkTurns::All);
    assert_eq!(
        rec_override_all.creation_config.definition.prompt_mode,
        "extend"
    );
    assert_eq!(
        rec_override_all
            .creation_config
            .definition
            .custom_system_prompt,
        None
    );
    assert!(store
        .fork_surface_path(&sid_override_all)
        .unwrap()
        .is_file());
    let rec_omitted_all = store.read_record(&sid_omitted_all).unwrap();
    assert_eq!(rec_omitted_all.fork_turns, ForkTurns::All);
    assert_eq!(
        rec_omitted_all.creation_config.definition.prompt_mode,
        "extend"
    );
    assert_eq!(
        rec_omitted_all
            .creation_config
            .definition
            .custom_system_prompt,
        None
    );
    assert!(store.fork_surface_path(&sid_omitted_all).unwrap().is_file());

    // Cold recovery via AgentHost resume: wake all 4 children and verify first requests & ordered tools.
    let (root_sampler2, _) = scripted_handle(vec![
        calls_response(vec![make_tool_call(
            "rw1",
            "send_agent_message",
            serde_json::json!({"target": "/root/override_none", "mode": "queue", "message": "wake1"}),
        )]),
        calls_response(vec![make_tool_call(
            "ww1",
            "wait_agent",
            serde_json::json!({}),
        )]),
        calls_response(vec![make_tool_call(
            "rw2",
            "send_agent_message",
            serde_json::json!({"target": "/root/override_all", "mode": "queue", "message": "wake2"}),
        )]),
        calls_response(vec![make_tool_call(
            "ww2",
            "wait_agent",
            serde_json::json!({}),
        )]),
        calls_response(vec![make_tool_call(
            "rw3",
            "send_agent_message",
            serde_json::json!({"target": "/root/omitted_all", "mode": "queue", "message": "wake3"}),
        )]),
        calls_response(vec![make_tool_call(
            "ww3",
            "wait_agent",
            serde_json::json!({}),
        )]),
        calls_response(vec![make_tool_call(
            "rw4",
            "send_agent_message",
            serde_json::json!({"target": "/root/natural_none", "mode": "queue", "message": "wake4"}),
        )]),
        calls_response(vec![make_tool_call(
            "ww4",
            "wait_agent",
            serde_json::json!({}),
        )]),
        completed_text_response("root-resume-done"),
    ]);
    let child_probes2: Arc<Mutex<Vec<ScriptedProbe>>> = Arc::new(Mutex::new(Vec::new()));
    let child_probes2_cb = Arc::clone(&child_probes2);
    let batches2 = Arc::new(Mutex::new(VecDeque::from(vec![
        vec![completed_text_response("r1-done")],
        vec![completed_text_response("r2-done")],
        vec![completed_text_response("r3-done")],
        vec![completed_text_response("r4-done")],
    ])));
    let wiring2 = SessionWiring::new(sampler_cfg.provider_scope.clone())
        .with_active_route(route.clone())
        .with_route_catalog(vec![route.clone()], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: sessions_root.clone(),
        })
        .with_role_catalog(catalog.clone())
        .with_skill_roots(None, None, None)
        .with_max_resident_subagents(4)
        .with_sampler_override(root_sampler2)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(Arc::clone(&resolver) as Arc<dyn ChildConfigResolver>)
        .with_child_sampler_factory(move |_| {
            let batch = batches2.lock().unwrap().pop_front().unwrap();
            let (s, p) = scripted_handle(batch);
            child_probes2_cb.lock().unwrap().push(p);
            s
        });
    let h2 = AgentHost::new_session_with_max_turns(
        ws.clone(),
        sampler_cfg.clone(),
        Arc::new(AtomicPermission::allow_all()),
        Some(root_path.clone()),
        None,
        wiring2,
    )
    .await
    .unwrap();
    assert!(matches!(
        prompt_outcome(&h2, "p-resume", "wake all four").await,
        crate::TurnOutcome::Completed { .. }
    ));
    let mgr2 = h2.cleanup_coordinator().manager().unwrap();
    for path in [
        "/root/override_none",
        "/root/override_all",
        "/root/omitted_all",
        "/root/natural_none",
    ] {
        wait_for_status(&mgr2, &h2.session_id(), path, AgentStatus::Completed).await;
    }
    {
        let probes = child_probes2.lock().unwrap();
        assert_eq!(probes.len(), 4);
        // `none + full` recompiled via PromptProfile matches creation request byte-for-byte.
        let r0 = probes[0].captured_requests()[0].clone();
        assert_eq!(r0.items[0], create_sys_override_none);
        assert_eq!(r0.items[1], create_env_override_none);
        assert_eq!(r0.tools, create_tools_override_none);

        let r1 = probes[1].captured_requests()[0].clone();
        assert_eq!(r1.items[0], root_sys_override_all);
        assert_eq!(r1.items[1], root_env_override_all);
        assert_eq!(r1.tools, root_tools_override_all);

        let r2 = probes[2].captured_requests()[0].clone();
        assert_eq!(r2.items[0], root_sys_omitted_all);
        assert_eq!(r2.items[1], root_env_omitted_all);
        assert_eq!(r2.tools, root_tools_omitted_all);

        let r3 = probes[3].captured_requests()[0].clone();
        assert_eq!(r3.items[0], create_sys_natural_none);
        assert_eq!(r3.items[1], create_env_natural_none);
        assert_eq!(r3.tools, create_tools_natural_none);
    }
    h2.shutdown().await.unwrap();
    h2.shutdown_history().await.unwrap();

    // Removing required `all` sidecar returns existing unrecoverable `missing_fork_surface` error on boot and wake.
    std::fs::remove_file(store.fork_surface_path(&sid_override_all).unwrap()).unwrap();
    let boot = SubagentBoot::load(root_path.clone(), resolver.as_ref())
        .await
        .unwrap();
    let missing_rec = boot
        .records
        .iter()
        .find(|r| r.session_id == sid_override_all)
        .unwrap();
    assert!(!missing_rec.resumable);
    assert_eq!(
        missing_rec.reload_failure,
        Some(ReloadConfigError::MissingForkSurface)
    );
    assert_eq!(
        missing_rec.snapshot.reload_failure.as_deref(),
        Some("missing_fork_surface")
    );

    let (root_sampler3, _) = scripted_handle(vec![completed_text_response("unused")]);
    let wiring3 = SessionWiring::new(sampler_cfg.provider_scope.clone())
        .with_active_route(route.clone())
        .with_route_catalog(vec![route], ThinkingLevel::Medium)
        .with_storage(chat::SessionStorageLayout {
            root: sessions_root,
        })
        .with_role_catalog(catalog)
        .with_skill_roots(None, None, None)
        .with_sampler_override(root_sampler3)
        .with_file_op_lock(FileOpLock::new())
        .with_child_config_resolver(resolver);
    let h3 = AgentHost::new_session_with_max_turns(
        ws,
        sampler_cfg,
        Arc::new(AtomicPermission::allow_all()),
        Some(root_path),
        None,
        wiring3,
    )
    .await
    .unwrap();
    let mgr3 = h3.cleanup_coordinator().manager().unwrap();
    let cancel = CancellationToken::new();
    let err = mgr3
        .send_agent_message(
            &h3.session_id(),
            "/root/override_all",
            AgentMessageMode::Queue,
            "wake missing sidecar".to_string(),
            Some("t-missing"),
            "c-missing",
            &cancel,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, SubagentError::NotResumable(ref msg) if msg == "missing_fork_surface"),
        "expected NotResumable(missing_fork_surface), got {err:?}"
    );
    h3.shutdown().await.unwrap();
    h3.shutdown_history().await.unwrap();
}

fn cache_test_routes(first: &str) -> Vec<RouteSnapshot> {
    std::iter::once(first)
        .chain(
            [
                "cache-A",
                "cache-B",
                "cache-pin",
                "cache-pin2",
                "cache-secret",
            ]
            .into_iter()
            .filter(|m| *m != first),
        )
        .map(|model| {
            let mut r = test_route(model);
            r.endpoint.prompt_cache.supports_prompt_cache_key = true;
            r.endpoint.prompt_cache.session_header = Some("x-session".into());
            r.endpoint.prompt_cache.shared_prompt_cache = model == "cache-A";
            if model.starts_with("cache-pin") {
                r.endpoint.prompt_cache.pinned_key = Some("parent-pin".into());
            }
            if model == "cache-secret" {
                r.endpoint.api_key = Some("SECRET_FIXTURE".into());
                r.endpoint.prompt_cache.pinned_key = Some("p_SECRET_FIXTURE".into());
            }
            r
        })
        .collect()
}

impl TreeHarness {
    async fn cache_harness(first: &str, capacity: usize) -> Self {
        let h = Self::with_routes(
            capacity,
            WaitBounds::default(),
            vec![],
            vec![],
            cache_test_routes(first),
            Some("cache-A"),
            false,
        )
        .await;
        h.begin_root_checkpoint(1);
        h
    }

    async fn cache_spawn(
        &self,
        parent: &str,
        name: &str,
        role: Option<&str>,
        fork: ForkTurns,
        model: Option<&str>,
    ) -> String {
        let child = self
            .manager
            .spawn_agent(
                parent,
                name,
                "run".into(),
                role,
                Some(fork),
                model,
                None,
                Some("t1"),
                &format!("spawn-{name}"),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        wait_for_status(
            &self.manager,
            &self.root_id,
            &child.task_name,
            AgentStatus::Completed,
        )
        .await;
        self.manager
            .resolve_target(&self.root_id, &child.task_name)
            .unwrap()
    }

    fn keys(&self, id: &str) -> Vec<(String, String)> {
        self.child_probes
            .lock()
            .unwrap()
            .values()
            .flatten()
            .flat_map(|probe| probe.captured_requests())
            .filter(|r| r.prompt_cache_session_id.as_deref() == Some(id))
            .map(|r| {
                (
                    r.model.clone(),
                    r.prompt_cache_key.clone().expect("body key"),
                )
            })
            .collect()
    }

    async fn cache_switch(&self, sid: &str, model: &str) {
        let child = self.child_handles.lock().unwrap()[sid].clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        child.send(SessionCommand::SetRoute {
            route_name: "test".into(),
            model_id: model.into(),
            respond_to: tx,
        });
        rx.await.unwrap().unwrap();
    }

    async fn cache_follow(&self, sid: &str) {
        let path = self.manager.snapshot(sid).unwrap().canonical_path;
        let sent = self
            .manager
            .send_agent_message(
                &self.root_id,
                &path,
                AgentMessageMode::Queue,
                "continue".into(),
                Some("t1"),
                &uuid::Uuid::now_v7().to_string(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(sent.accepted);
        wait_for_status(&self.manager, &self.root_id, &path, AgentStatus::Completed).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_request_switch_and_fork() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST")).respond_with(wiremock::ResponseTemplate::new(200)
        .set_body_string("data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")).mount(&server).await;
    let mut routes = cache_test_routes("cache-A");
    for r in &mut routes {
        r.endpoint.base_url = server.uri();
        r.endpoint.prompt_cache.session_header = Some("x-grok-conv-id".into());
    }
    let h = TreeHarness::with_routes(
        8,
        WaitBounds::default(),
        vec![],
        vec![],
        routes,
        Some("cache-A"),
        true,
    )
    .await;
    h.begin_root_checkpoint(1);
    let one = h
        .cache_spawn(&h.root_id, "one", None, ForkTurns::None, None)
        .await;
    let two = h
        .cache_spawn(&h.root_id, "two", None, ForkTurns::None, None)
        .await;
    let other = h
        .cache_spawn(
            &h.root_id,
            "explore",
            Some("explorer"),
            ForkTurns::None,
            None,
        )
        .await;
    for id in [&one, &two] {
        h.cache_switch(id, "cache-B").await;
        h.cache_follow(id).await;
    }
    let nested = h
        .cache_spawn(&one, "history", None, ForkTurns::All, None)
        .await;
    for id in [&nested, &one, &two] {
        h.cache_switch(id, "cache-A").await;
        h.cache_follow(id).await;
    }
    let grandchild = h
        .cache_spawn(&one, "fresh", None, ForkTurns::None, None)
        .await;
    let recorded = server.received_requests().await.unwrap();
    let keys = |id: &str| -> Vec<(String, String)> {
        recorded
            .iter()
            .filter(|r| {
                r.headers
                    .get("x-grok-conv-id")
                    .and_then(|v| v.to_str().ok())
                    == Some(id)
            })
            .map(|r| {
                let body = r.body_json::<serde_json::Value>().unwrap();
                let key = body["prompt_cache_key"]
                    .as_str()
                    .expect("OpenAI-family body key");
                assert!(!key.is_empty());
                (body["model"].as_str().unwrap().into(), key.into())
            })
            .collect()
    };
    let a = keys(&one);
    let b = keys(&two);
    assert_eq!(a.len(), 3);
    assert_eq!(b.len(), 3);
    assert_eq!(a[0], b[0]);
    assert_ne!(a[1], b[1]);
    assert_eq!(a[0], a[2]);
    assert_eq!(b[0], b[2]);
    assert_ne!(keys(&other)[0], a[0]);
    assert_eq!(keys(&nested), vec![a[1].clone(), a[0].clone()]);
    assert_eq!(keys(&grandchild)[0].1, "root-1:default:default:m:cache-A");
    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_request_parent_pinned_seed() {
    for (model, expected) in [
        ("cache-pin", Some("parent-pin:default:m:cache-A")),
        ("cache-secret", None),
    ] {
        let h = TreeHarness::cache_harness(model, 4).await;
        let child = h
            .cache_spawn(&h.root_id, "worker", None, ForkTurns::None, Some("small"))
            .await;
        let key = &h.keys(&child)[0].1;
        if let Some(expected) = expected {
            assert_eq!(key, expected);
            let pinned = h
                .cache_spawn(&h.root_id, "pinned", None, ForkTurns::None, None)
                .await;
            h.cache_switch(&pinned, "cache-pin2").await;
            h.cache_follow(&pinned).await;
            assert!(h.keys(&pinned).iter().all(|(_, key)| key == "parent-pin"));
            h.cache_switch(&pinned, "cache-A").await;
            h.cache_follow(&pinned).await;
            assert_eq!(h.keys(&pinned)[2].1, expected);
        } else {
            assert!(!key.contains("SECRET_FIXTURE"));
            let path = h.child_handles.lock().unwrap()[&child]
                .session_path()
                .clone();
            let sidecar = std::fs::read_to_string(chat::usage::meta_path_for(&path)).unwrap();
            assert!(!sidecar.contains("SECRET_FIXTURE"));
            assert!(serde_json::from_str::<serde_json::Value>(&sidecar).unwrap()
                ["task_prompt_cache_key"]
                .as_str()
                .unwrap()
                .starts_with("pc_"));
        }
        h.manager.on_host_shutdown_flush().await.unwrap();
        h.root_handle.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_request_child_padded_auth_header_is_never_a_lineage() {
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)
        .set_body_string("data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"))
        .expect(1).mount(&server).await;
    let mut routes = cache_test_routes("cache-pin");
    routes[0].endpoint.headers = vec![("x-auth".into(), " \tSECRET_FIXTURE\t ".into())];
    routes[0].endpoint.prompt_cache.pinned_key = Some(" \tpad_SECRET_FIXTURE\t ".into());
    routes[1].endpoint.base_url = server.uri();
    let h = TreeHarness::with_routes(
        4,
        WaitBounds::default(),
        vec![],
        vec![],
        routes,
        Some("cache-A"),
        true,
    )
    .await;
    h.begin_root_checkpoint(1);
    let child = h
        .cache_spawn(&h.root_id, "worker", None, ForkTurns::None, Some("small"))
        .await;
    let transcript = h.child_handles.lock().unwrap()[&child]
        .session_path()
        .clone();
    let sidecar = std::fs::read_to_string(chat::usage::meta_path_for(&transcript)).unwrap();
    let body = server.received_requests().await.unwrap()[0]
        .body_json::<serde_json::Value>()
        .unwrap();
    let family = "pc_ff48d584d23b5844bb3aa3978a00f2eb:default";
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&sidecar).unwrap()["task_prompt_cache_key"],
        family
    );
    assert_eq!(body["prompt_cache_key"], format!("{family}:m:cache-A"));
    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pc_request_warm_eviction() {
    let h = TreeHarness::cache_harness("cache-B", 2).await;
    let one = h
        .cache_spawn(&h.root_id, "one", None, ForkTurns::None, None)
        .await;
    let two = h
        .cache_spawn(&h.root_id, "two", None, ForkTurns::None, None)
        .await;
    // The lower-level fork runs before promotion and inherits only the ordinary lineage.
    let nested = h
        .cache_spawn(&two, "history", None, ForkTurns::All, None)
        .await;
    assert!(!h.manager.snapshot(&one).unwrap().resident);
    h.cache_switch(&nested, "cache-A").await;
    h.cache_follow(&nested).await;
    let nested_key = h.keys(&nested).last().unwrap().1.clone();
    h.cache_switch(&two, "cache-A").await;
    h.cache_follow(&two).await;
    let shared = h.keys(&two).last().unwrap().1.clone();
    assert_ne!(nested_key, shared);
    let path = h.child_handles.lock().unwrap()[&one].session_path().clone();
    let original = path.with_extension("saved-fixture");
    std::fs::rename(&path, &original).unwrap();
    std::fs::create_dir(&path).unwrap();
    let failed = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/one",
            AgentMessageMode::Queue,
            "retry reload".into(),
            Some("t1"),
            "fail-reload",
            &CancellationToken::new(),
        )
        .await;
    assert!(failed.is_err());
    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(original, &path).unwrap();
    h.cache_follow(&one).await;
    h.cache_switch(&one, "cache-A").await;
    h.cache_follow(&one).await;
    assert_eq!(h.keys(&one).last().unwrap().1, shared);
    let _ = h
        .cache_spawn(&h.root_id, "third", None, ForkTurns::None, None)
        .await;
    let pending = h
        .cache_spawn(&h.root_id, "fourth", None, ForkTurns::None, None)
        .await;
    assert!(!h.manager.snapshot(&one).unwrap().resident);
    h.cache_follow(&one).await;
    h.cache_switch(&one, "cache-A").await;
    h.cache_follow(&one).await;
    assert_eq!(h.keys(&one).last().unwrap().1, shared);
    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
    // A fresh factory has only disk state. A promoted child recovers its family,
    // while a sibling that never used a shared route starts from its own id.
    for (id, expected) in [(&one, shared), (&pending, format!("{pending}:m:cache-A"))] {
        let saved = h.manager.shared.store.read_record(id).unwrap();
        let config = h.resolver.resolve(&saved.creation_config).await.unwrap();
        let (sampler, probe) = scripted_handle(vec![completed_text_response("reopened")]);
        sampler
            .update_endpoint(config.route.endpoint.clone())
            .unwrap();
        let factory = ChildSessionFactory::new(
            Arc::new(AtomicPermission::allow_all()),
            h.manager.shared.store.directory().into(),
        )
        .with_sampler_factory(move |_| sampler.clone());
        let reopened = factory
            .reload(crate::ReloadRequest {
                pending_task_cache_key: None,
                config,
                origins: Default::default(),
                session_path: saved.snapshot.session_path.unwrap().into(),
                root_session_id: h.root_id.clone(),
                parent_session_id: h.root_id.clone(),
                session_id: id.to_string(),
                agent_path: saved.canonical_path,
                role_catalog: RoleCatalog::builtin(),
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
        reopened
            .set_route("test".into(), "cache-A".into())
            .await
            .unwrap();
        let prompt = reopened.submit_prompt("after restart".into()).unwrap();
        prompt.accepted.await.unwrap().unwrap();
        assert!(matches!(
            prompt.completion.await.unwrap(),
            crate::TurnOutcome::Completed { .. }
        ));
        assert_eq!(
            probe.captured_requests()[0].prompt_cache_key.as_deref(),
            Some(expected.as_str())
        );
        reopened.shutdown().await.unwrap();
        reopened.shutdown_history().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn structured_output_terminal_state_resolved_before_terminal_route_settles() {
    let invalid_output = "not-json ".repeat(1_100);
    assert!(invalid_output.len() > 8 * 1024);
    let oversized_output = serde_json::json!({
        "overall_correctness": "correct",
        "explanation": "ok ".repeat(24_000),
        "confidence": 0.9,
    })
    .to_string();
    assert!(oversized_output.len() > 64 * 1024);
    let valid_output = serde_json::json!({
        "overall_correctness": "correct",
        "explanation": "ok ".repeat(3_500),
        "confidence": 0.9,
    })
    .to_string();
    assert!(valid_output.len() > 8 * 1024 && valid_output.len() <= 64 * 1024);

    let h = TreeHarness::new_with_actor_batches(
        4,
        WaitBounds::default(),
        vec![],
        vec![(
            "structured_auditor",
            vec![
                vec![completed_text_response(&invalid_output)],
                vec![completed_text_response(&oversized_output)],
                vec![completed_text_response(&valid_output)],
            ],
        )],
    )
    .await;
    {
        let schema = agent::RoleOutputSchema::from_json(serde_json::json!({
            "type": "object",
            "required": ["overall_correctness", "explanation", "confidence"],
            "additionalProperties": false,
            "properties": {
                "overall_correctness": { "type": "string", "enum": ["correct", "incorrect"] },
                "explanation": { "type": "string" },
                "confidence": { "type": "number", "minimum": 0, "maximum": 1 }
            }
        }))
        .unwrap();
        let mut catalog = h.manager.shared.role_catalog.write().unwrap();
        catalog
            .register(agent::AgentRole {
                name: "structured_auditor".to_string(),
                description: "Structured audit".to_string(),
                fork_turns: Some(ForkTurns::None),
                output: Some(schema),
                ..Default::default()
            })
            .unwrap();
    }
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    for (idx, (task_name, expected_status, expected_substr, expect_truncated)) in [
        (
            "bad_rev",
            AgentStatus::Errored,
            "Structured output validation failed",
            true,
        ),
        (
            "oversized_rev",
            AgentStatus::Errored,
            "65536-byte agent message limit",
            true,
        ),
        ("valid_rev", AgentStatus::Completed, "explanation", true),
    ]
    .into_iter()
    .enumerate()
    {
        let route_gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
        h.manager.set_terminal_route_gate(Some(route_gate.clone()));
        let spawn = h
            .manager
            .spawn_agent(
                &h.root_id,
                task_name,
                format!("review {idx}"),
                Some("structured_auditor"),
                Some(ForkTurns::None),
                None,
                None,
                Some("u1"),
                &format!("c-rev-{idx}"),
                &cancel,
            )
            .await
            .unwrap();
        let sid = h
            .manager
            .resolve_target(&h.root_id, &spawn.task_name)
            .unwrap();
        let turn_settled = h.manager.turn_settled_notify_for_test();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let snap = loop {
            let notified = turn_settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let snap = h.manager.snapshot(&sid).unwrap();
            if snap.status != AgentStatus::Running {
                break snap;
            }
            tokio::time::timeout_at(deadline, notified).await.unwrap();
        };
        assert_eq!(
            snap.status, expected_status,
            "{task_name} snapshot before route_turn_terminal_shared: {snap:?}"
        );
        assert_eq!(snap.result_truncated, expect_truncated);
        assert!(
            snap.message
                .as_deref()
                .is_some_and(|m| m.contains(expected_substr)),
            "{task_name} missing preview {expected_substr}: {:?}",
            snap.message
        );

        h.manager.set_terminal_route_gate(None);
        route_gate.release.notify_waiters();
    }

    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_agents_returns_turn_id_and_last_assistant_message_only_when_latest_turn_ended() {
    use protocol::ToolCall;
    use tools::{AgentControl, LIST_AGENTS_TRUNCATION_PREFIX};

    fn streamed_tool_step(text: Option<&str>, call: ToolCall) -> ScriptedResponse {
        let mut events = vec![SamplingEvent::StreamStarted {
            request_id: String::new(),
        }];
        if let Some(t) = text {
            events.push(SamplingEvent::TextDelta {
                request_id: String::new(),
                text: t.to_string(),
            });
        }
        events.push(SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                text.unwrap_or(""),
                vec![call],
            )]),
        });
        ScriptedResponse::Events(events)
    }

    // 1. Reliable (workspace.is_some()) HostTreeFixture test covering:
    //    - >8 KiB (12 KiB) unclipped by notice budget (truncated: false)
    //    - >32 KiB (40 KiB UTF-8) tail-capped with prefix (truncated: true) while 8 KiB snapshot keeps head
    //    - multi-step tool turn cancelled (keeps ONLY last segment, not concatenated)
    //    - tool-only cancelled & tool-only errored (last_turn_id present, last_message & truncated omitted)
    //    - errored with streamed text (returns streamed text, not error message)
    //    - interrupted can continue via send_agent_message, running hides prior turn, completed replaces
    //    - empty turn (last_turn_id present, last_message & truncated omitted)
    //    - unread inbox preservation & no LRU bump
    //    - eviction hides from list_agents, reload & boot preserve last_turn_full_message
    let msg_12k = format!("HEAD12K_{}_TAIL12K", "m".repeat(12 * 1024));
    let msg_40k = format!("HEAD40K_{}_TAIL40K_中文🦀", "🦀中".repeat(7_500));
    assert!(msg_40k.len() > 32 * 1024);

    let step_running_started = Arc::new(Notify::new());
    let step_running_release = Arc::new(Notify::new());
    let cancel_multi_started = Arc::new(Notify::new());
    let cancel_multi_release = Arc::new(Notify::new());
    let cancel_tool_only_started = Arc::new(Notify::new());
    let cancel_tool_only_release = Arc::new(Notify::new());
    let step_after_int_started = Arc::new(Notify::new());
    let step_after_int_release = Arc::new(Notify::new());

    let f = tokio::time::timeout(
        Duration::from_secs(5),
        HostTreeFixture::new(
            vec![],
            vec![(
                "default",
                vec![
                    // worker 0 (/root/long12): Turn 1 = 12 KiB completed; Turn 2 = gated running -> completes "done-12k-turn2"
                    vec![
                        completed_text_response(&msg_12k),
                        ScriptedResponse::Gated {
                            started: Arc::clone(&step_running_started),
                            release: Arc::clone(&step_running_release),
                            events: vec![SamplingEvent::Completed {
                                request_id: String::new(),
                                response: ConversationResponse::with_items(vec![
                                    ConversationItem::assistant("done-12k-turn2", vec![]),
                                ]),
                            }],
                        },
                    ],
                    // worker 1 (/root/long40): Turn 1 = 40 KiB UTF-8 completed
                    vec![completed_text_response(&msg_40k)],
                    // worker 2 (/root/multi): Turn 1 = multi-step tool turn with 2 text segments, cancelled in step 2;
                    //   Turn 2 (after interrupt) = "recovered-after-interrupt"
                    vec![
                        streamed_tool_step(
                            Some("step-1-preamble"),
                            make_tool_call(
                                "tc-m1",
                                "list_dir",
                                serde_json::json!({"file_path": "."}),
                            ),
                        ),
                        ScriptedResponse::PrefixGated {
                            prefix: vec![
                                SamplingEvent::StreamStarted {
                                    request_id: String::new(),
                                },
                                SamplingEvent::TextDelta {
                                    request_id: String::new(),
                                    text: "step-2-latest".to_string(),
                                },
                            ],
                            started: Arc::clone(&cancel_multi_started),
                            release: Arc::clone(&cancel_multi_release),
                            suffix: vec![],
                        },
                        ScriptedResponse::Gated {
                            started: Arc::clone(&step_after_int_started),
                            release: Arc::clone(&step_after_int_release),
                            events: vec![SamplingEvent::Completed {
                                request_id: String::new(),
                                response: ConversationResponse::with_items(vec![
                                    ConversationItem::assistant(
                                        "recovered-after-interrupt",
                                        vec![],
                                    ),
                                ]),
                            }],
                        },
                    ],
                    // worker 3 (/root/tool_cancel): Turn 1 = tool-only (no text), cancelled in step 2
                    vec![
                        streamed_tool_step(
                            None,
                            make_tool_call(
                                "tc-tc1",
                                "list_dir",
                                serde_json::json!({"file_path": "."}),
                            ),
                        ),
                        ScriptedResponse::PrefixGated {
                            prefix: vec![SamplingEvent::StreamStarted {
                                request_id: String::new(),
                            }],
                            started: Arc::clone(&cancel_tool_only_started),
                            release: Arc::clone(&cancel_tool_only_release),
                            suffix: vec![],
                        },
                    ],
                    // worker 4 (/root/err_text): Turn 1 = StreamStarted + TextDelta + SamplingEvent::Error
                    vec![ScriptedResponse::Events(vec![
                        SamplingEvent::StreamStarted {
                            request_id: String::new(),
                        },
                        SamplingEvent::TextDelta {
                            request_id: String::new(),
                            text: "partial-before-error".to_string(),
                        },
                        SamplingEvent::Error {
                            request_id: String::new(),
                            error: sampler::SamplingError::Transport {
                                message: "synthetic transport boom".into(),
                            },
                        },
                    ])],
                    // worker 5 (/root/err_notext): Turn 1 = tool-only then SamplingEvent::Error (no assistant text)
                    vec![
                        streamed_tool_step(
                            None,
                            make_tool_call(
                                "tc-en1",
                                "list_dir",
                                serde_json::json!({"file_path": "."}),
                            ),
                        ),
                        ScriptedResponse::Events(vec![
                            SamplingEvent::StreamStarted {
                                request_id: String::new(),
                            },
                            SamplingEvent::Error {
                                request_id: String::new(),
                                error: sampler::SamplingError::Transport {
                                    message: "boom after tool".into(),
                                },
                            },
                        ]),
                    ],
                    // worker 6 (/root/empty_turn): Turn 1 = empty assistant response
                    vec![ScriptedResponse::Events(vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![]),
                    }])],
                ],
            )],
            |wiring, _| {
                let budget = protocol::ContentBudget::new(1024, 64 * 1024 * 1024);
                let admission =
                    crate::session::EventProcessingAdmission::new(Arc::clone(&budget), |ev, _| {
                        crate::session::EventProcessingEstimate {
                            workspace_items: 0,
                            workspace_bytes: if matches!(
                                ev,
                                crate::SessionEvent::HistoryPosition { .. }
                            ) {
                                0
                            } else {
                                2048
                            },
                            retained_growth: 0,
                        }
                    })
                    .unwrap();
                wiring
                    .with_wait_bounds(WaitBounds {
                        min_ms: 10,
                        default_ms: 100,
                        max_ms: 5_000,
                    })
                    .with_delivery_policy(crate::EventDeliveryPolicy::ReliablePrepared(
                        budget, admission,
                    ))
            },
        ),
    )
    .await
    .expect("HostTreeFixture::new timed out");

    // Drain root's reliable event stream (so child TurnEnded/StreamStarted/TextDelta are processed with workspace.is_some()).
    let mut root_rx = f.root_handle.subscribe().unwrap();
    let root_cmd = f.root_handle.command_sender();
    let drain_task = tokio::spawn(async move {
        while let Some(ev) = root_rx.recv().await {
            let release_id = match &ev {
                crate::SessionEvent::TurnEnded { prompt_id, .. }
                | crate::SessionEvent::PromptCompletedBeforeStart { prompt_id, .. } => {
                    Some(prompt_id.clone())
                }
                _ => None,
            };
            match &ev {
                crate::SessionEvent::OutputBarrier { receipt } => receipt.confirm(),
                crate::SessionEvent::SubagentTranscript {
                    written: Some(receipt),
                    ..
                } => receipt.confirm(crate::SubagentWriteStatus::Written),
                _ => {}
            }
            if let Some(tok) = root_rx.last_write_token() {
                root_rx.finish_write_token(tok);
            } else {
                root_rx.finish_write();
            }
            if let Some(prompt_id) = release_id {
                let _ = root_cmd.send(SessionCommand::ReleaseTurn { prompt_id });
            }
        }
    });

    let root_id = f.root_handle.session_id();
    f.root_handle.rewind_state().unwrap().begin_prompt(1);
    let cancel = CancellationToken::new();
    let root_ctrl = crate::subagents::root_control(&f.manager);

    // PendingInit guard on TreeState::list_resident_agents.
    {
        let mut tree = TreeState::new("root-check", 4);
        let slot = tree.try_reserve_residency_slot().unwrap();
        let gen1 = tree.allocate_runtime_gen();
        let mut node = TreeNode::new_child(
            "root-check".into(),
            "pending-1".into(),
            "root-check".into(),
            "/root/pending".into(),
            "pending".into(),
            "default".into(),
            ForkTurns::None,
        );
        node.status = AgentStatus::PendingInit;
        node.last_turn_id = Some("stale-turn".into());
        node.last_turn_full_message = Some("stale-msg".into());
        node.last_turn_full_truncated = true;
        tree.path_to_session.insert(
            "/root/pending".into(),
            PathEntry::Committed("pending-1".into()),
        );
        tree.nodes_by_session.insert("pending-1".into(), node);
        slot.commit(
            &mut tree,
            "pending-1".into(),
            crate::subagents::tree::ResidentRuntime::new(gen1),
        )
        .unwrap();
        let rows = tree.list_resident_agents("root-check", None).unwrap();
        let pending_row = rows
            .iter()
            .find(|r| r.agent_name == "/root/pending")
            .unwrap();
        assert_eq!(pending_row.agent_status, AgentStatus::PendingInit);
        assert_eq!(pending_row.last_turn_id, None);
        assert_eq!(pending_row.last_message, None);
        assert_eq!(pending_row.truncated, None);
    }

    // Helper to wait for TurnResult delivery so route_turn_terminal_shared has committed too.
    let wait_settled_msg = |sid: &str| {
        let mgr = f.manager.clone();
        let sid = sid.to_string();
        let root_id = root_id.clone();
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let snap = mgr.snapshot(&sid).unwrap();
                if snap.status != AgentStatus::Running
                    && snap.status != AgentStatus::PendingInit
                    && snap.last_turn_id.is_some()
                {
                    if let Ok(list) = mgr.list_agents(&root_id, Some(&snap.canonical_path)).await {
                        if let Some(row) = list.agents.first() {
                            if row.last_turn_id.is_some() {
                                return;
                            }
                        }
                    }
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out settling {sid}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };

    // Spawn /root/long12 & /root/long40 (both through reliable workspace.is_some()).
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "long12",
            "task 12k".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-l12",
            &cancel,
        ),
    )
    .await
    .expect("spawn_agent long12 timed out")
    .unwrap();
    wait_for_status(&f.manager, &root_id, "/root/long12", AgentStatus::Completed).await;
    let long12_sid = f.manager.resolve_target(&root_id, "/root/long12").unwrap();
    wait_settled_msg(&long12_sid).await;

    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "long40",
            "task 40k".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-l40",
            &cancel,
        ),
    )
    .await
    .expect("spawn_agent long40 timed out")
    .unwrap();
    wait_for_status(&f.manager, &root_id, "/root/long40", AgentStatus::Completed).await;
    let long40_sid = f.manager.resolve_target(&root_id, "/root/long40").unwrap();
    wait_settled_msg(&long40_sid).await;

    // Wait for TurnResult delivery into /root's inbox, then inspect WITHOUT consuming inbox or bumping LRU.
    let lru_before = (
        f.manager.last_used_seq_for_test(&long12_sid),
        f.manager.last_used_seq_for_test(&long40_sid),
    );
    let list_res = tokio::time::timeout(Duration::from_secs(5), root_ctrl.list_agents(None))
        .await
        .expect("list_agents 1 timed out")
        .unwrap();
    let list_res_2 = tokio::time::timeout(Duration::from_secs(5), root_ctrl.list_agents(None))
        .await
        .expect("list_agents 2 timed out")
        .unwrap();
    assert_eq!(list_res, list_res_2);
    assert_eq!(
        lru_before,
        (
            f.manager.last_used_seq_for_test(&long12_sid),
            f.manager.last_used_seq_for_test(&long40_sid),
        ),
        "repeated list_agents must not bump LRU"
    );

    let row_12k = list_res
        .agents
        .iter()
        .find(|r| r.agent_name == "/root/long12")
        .unwrap();
    let turn1_12k = row_12k.last_turn_id.clone().expect("last_turn_id for 12k");
    assert_eq!(row_12k.agent_status, AgentStatus::Completed);
    assert_eq!(row_12k.last_message.as_deref(), Some(msg_12k.as_str()));
    assert_eq!(row_12k.truncated, Some(false));
    let snap_12k = f.manager.snapshot(&long12_sid).unwrap();
    assert!(snap_12k.result_truncated);
    assert!(snap_12k.message.as_ref().unwrap().len() <= 8192);

    let row_40k = list_res
        .agents
        .iter()
        .find(|r| r.agent_name == "/root/long40")
        .unwrap();
    assert_eq!(row_40k.agent_status, AgentStatus::Completed);
    assert!(row_40k.last_turn_id.is_some());
    assert_eq!(row_40k.truncated, Some(true));
    let capped_40k = row_40k.last_message.as_ref().expect("capped 40k");
    assert!(capped_40k.len() <= 32 * 1024);
    assert!(capped_40k.starts_with(LIST_AGENTS_TRUNCATION_PREFIX));
    assert!(capped_40k.ends_with("_TAIL40K_中文🦀"));
    let snap_40k = f.manager.snapshot(&long40_sid).unwrap();
    assert!(snap_40k.result_truncated);
    assert!(snap_40k.message.as_ref().unwrap().starts_with("HEAD40K_"));

    // Inbox was NOT consumed by repeated list_agents calls -> wait_agent still sees unread TurnResult!
    let wait_unread =
        tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(50, &cancel))
            .await
            .expect("wait_agent unread timed out")
            .unwrap();
    assert!(!wait_unread.timed_out);
    assert!(
        wait_unread.message.contains("/root/long12")
            || wait_unread.message.contains("/root/long40"),
        "list_agents must not consume NodeInbox: {wait_unread:?}"
    );

    // Start Turn 2 on /root/long12 -> while Running, last_turn_id / last_message / truncated MUST be omitted!
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.send_agent_message(
            "/root/long12",
            "turn 2".into(),
            AgentMessageMode::Queue,
            Some("u1"),
            "c-l12-t2",
            &cancel,
        ),
    )
    .await
    .expect("send_agent_message long12 turn2 timed out")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), step_running_started.notified())
        .await
        .expect("step_running_started.notified() timed out");
    wait_for_status(&f.manager, &root_id, "/root/long12", AgentStatus::Running).await;
    let running_list = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.list_agents(Some("long12")),
    )
    .await
    .expect("list_agents long12 running timed out")
    .unwrap();
    assert_eq!(running_list.agents.len(), 1);
    let running_row = &running_list.agents[0];
    assert_eq!(running_row.agent_status, AgentStatus::Running);
    assert_eq!(running_row.last_turn_id, None);
    assert_eq!(running_row.last_message, None);
    assert_eq!(running_row.truncated, None);
    step_running_release.notify_waiters();
    wait_for_status(&f.manager, &root_id, "/root/long12", AgentStatus::Completed).await;
    let settled_t2 = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let l = root_ctrl.list_agents(Some("long12")).await.unwrap();
        if l.agents[0].last_message.as_deref() == Some("done-12k-turn2") {
            assert_ne!(
                l.agents[0].last_turn_id.as_deref(),
                Some(turn1_12k.as_str())
            );
            assert_eq!(l.agents[0].truncated, Some(false));
            break;
        }
        assert!(tokio::time::Instant::now() < settled_t2);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Spawn /root/multi -> multi-step tool turn, interrupt in step 2 -> keeps ONLY "step-2-latest".
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "multi",
            "multi step".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-multi",
            &cancel,
        ),
    )
    .await
    .expect("spawn_agent multi timed out")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), cancel_multi_started.notified())
        .await
        .expect("cancel_multi_started.notified() timed out");
    tokio::time::sleep(Duration::from_millis(25)).await;
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.interrupt_agent("/root/multi", Some("u1"), "c-int-multi", &cancel),
    )
    .await
    .expect("interrupt_agent multi timed out")
    .unwrap();
    wait_for_status(
        &f.manager,
        &root_id,
        "/root/multi",
        AgentStatus::Interrupted,
    )
    .await;
    let multi_sid = f.manager.resolve_target(&root_id, "/root/multi").unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let rows = root_ctrl.list_agents(Some("multi")).await.unwrap();
        if rows.agents[0].last_message.is_some() {
            assert_eq!(rows.agents[0].agent_status, AgentStatus::Interrupted);
            assert!(rows.agents[0].last_turn_id.is_some());
            assert_eq!(
                rows.agents[0].last_message.as_deref(),
                Some("step-2-latest")
            );
            assert_eq!(rows.agents[0].truncated, Some(false));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Interrupted agent can STILL receive send_agent_message to run a new turn!
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.send_agent_message(
            "/root/multi",
            "resume after interrupt".into(),
            AgentMessageMode::Queue,
            Some("u1"),
            "c-multi-resume",
            &cancel,
        ),
    )
    .await
    .expect("send_agent_message multi resume timed out")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), step_after_int_started.notified())
        .await
        .expect("step_after_int_started.notified() timed out");
    wait_for_status(&f.manager, &root_id, "/root/multi", AgentStatus::Running).await;
    let multi_running =
        tokio::time::timeout(Duration::from_secs(5), root_ctrl.list_agents(Some("multi")))
            .await
            .expect("list_agents multi running timed out")
            .unwrap();
    assert_eq!(multi_running.agents[0].last_turn_id, None);
    assert_eq!(multi_running.agents[0].last_message, None);
    assert_eq!(multi_running.agents[0].truncated, None);
    step_after_int_release.notify_waiters();
    wait_for_status(&f.manager, &root_id, "/root/multi", AgentStatus::Completed).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let rows = root_ctrl.list_agents(Some("multi")).await.unwrap();
        if rows.agents[0].last_message.as_deref() == Some("recovered-after-interrupt") {
            assert_eq!(rows.agents[0].truncated, Some(false));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Spawn /root/tool_cancel -> tool-only turn cancelled -> last_turn_id present, last_message & truncated omitted!
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "tool_cancel",
            "tools only".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-tc",
            &cancel,
        ),
    )
    .await
    .expect("spawn_agent tool_cancel timed out")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), cancel_tool_only_started.notified())
        .await
        .expect("cancel_tool_only_started.notified() timed out");
    tokio::time::sleep(Duration::from_millis(25)).await;
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.interrupt_agent("/root/tool_cancel", Some("u1"), "c-int-tc", &cancel),
    )
    .await
    .expect("interrupt_agent tool_cancel timed out")
    .unwrap();
    wait_for_status(
        &f.manager,
        &root_id,
        "/root/tool_cancel",
        AgentStatus::Interrupted,
    )
    .await;
    let tc_sid = f
        .manager
        .resolve_target(&root_id, "/root/tool_cancel")
        .unwrap();
    wait_settled_msg(&tc_sid).await;
    let tc_rows = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.list_agents(Some("tool_cancel")),
    )
    .await
    .expect("list_agents tool_cancel timed out")
    .unwrap();
    assert_eq!(tc_rows.agents[0].agent_status, AgentStatus::Interrupted);
    assert!(tc_rows.agents[0].last_turn_id.is_some());
    assert_eq!(tc_rows.agents[0].last_message, None);
    assert_eq!(tc_rows.agents[0].truncated, None);
    let tc_json = serde_json::to_string(&tc_rows.agents[0]).unwrap();
    assert!(!tc_json.contains("last_message"), "{tc_json}");
    assert!(!tc_json.contains("truncated"), "{tc_json}");
    assert!(!tc_json.contains("The turn was cancelled"), "{tc_json}");

    // Spawn /root/err_text -> errored after streamed text -> returns streamed text (not error string).
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "err_text",
            "err with text".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-et",
            &cancel,
        ),
    )
    .await
    .expect("spawn_agent err_text timed out")
    .unwrap();
    wait_for_status(&f.manager, &root_id, "/root/err_text", AgentStatus::Errored).await;
    let et_sid = f
        .manager
        .resolve_target(&root_id, "/root/err_text")
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let rows = root_ctrl.list_agents(Some("err_text")).await.unwrap();
        if rows.agents[0].last_message.is_some() {
            assert_eq!(rows.agents[0].agent_status, AgentStatus::Errored);
            assert!(rows.agents[0].last_turn_id.is_some());
            assert_eq!(
                rows.agents[0].last_message.as_deref(),
                Some("partial-before-error")
            );
            assert_eq!(rows.agents[0].truncated, Some(false));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Spawn /root/err_notext -> tool-only errored -> omits last_message & truncated.
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "err_notext",
            "err no text".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-ent",
            &cancel,
        ),
    )
    .await
    .expect("spawn_agent err_notext timed out")
    .unwrap();
    wait_for_status(
        &f.manager,
        &root_id,
        "/root/err_notext",
        AgentStatus::Errored,
    )
    .await;
    let ent_sid = f
        .manager
        .resolve_target(&root_id, "/root/err_notext")
        .unwrap();
    wait_settled_msg(&ent_sid).await;
    let ent_rows = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.list_agents(Some("err_notext")),
    )
    .await
    .expect("list_agents err_notext timed out")
    .unwrap();
    assert_eq!(ent_rows.agents[0].agent_status, AgentStatus::Errored);
    assert!(ent_rows.agents[0].last_turn_id.is_some());
    assert_eq!(ent_rows.agents[0].last_message, None);
    assert_eq!(ent_rows.agents[0].truncated, None);

    // Spawn /root/empty_turn -> TurnOutcome::Empty -> omits last_message & truncated.
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "empty_turn",
            "empty".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-empty",
            &cancel,
        ),
    )
    .await
    .expect("spawn_agent empty_turn timed out")
    .unwrap();
    wait_for_status(
        &f.manager,
        &root_id,
        "/root/empty_turn",
        AgentStatus::Completed,
    )
    .await;
    let emp_sid = f
        .manager
        .resolve_target(&root_id, "/root/empty_turn")
        .unwrap();
    wait_settled_msg(&emp_sid).await;
    let emp_rows = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.list_agents(Some("empty_turn")),
    )
    .await
    .expect("list_agents empty_turn timed out")
    .unwrap();
    assert_eq!(emp_rows.agents[0].agent_status, AgentStatus::Completed);
    assert!(emp_rows.agents[0].last_turn_id.is_some());
    assert_eq!(emp_rows.agents[0].last_message, None);
    assert_eq!(emp_rows.agents[0].truncated, None);

    // Evict /root/long40 -> omitted from list_agents while unloaded; reload -> restored with 32 KiB tail!
    let mut excl = std::collections::HashSet::new();
    for sid in [
        &long12_sid,
        &multi_sid,
        &tc_sid,
        &et_sid,
        &ent_sid,
        &emp_sid,
    ] {
        excl.insert(sid.clone());
    }
    assert!(tokio::time::timeout(
        Duration::from_secs(5),
        f.manager.evict_lru_victim(&excl, &cancel),
    )
    .await
    .expect("evict_lru_victim timed out")
    .unwrap());
    let after_evict = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.list_agents(Some("long40")),
    )
    .await
    .expect("list_agents after_evict timed out")
    .unwrap();
    assert!(
        after_evict.agents.is_empty(),
        "evicted agent must not be listed"
    );
    assert_eq!(after_evict.resumable_path.as_deref(), Some("/root/long40"));
    let absolute = root_ctrl.list_agents(Some("/root/long40")).await.unwrap();
    assert_eq!(absolute, after_evict);
    for prefix in [None, Some("missing")] {
        let listed = root_ctrl.list_agents(prefix).await.unwrap();
        assert!(listed.resumable_path.is_none());
    }
    assert!(!f.manager.snapshot(&long40_sid).unwrap().resident);
    let (reload_pin, _) = tokio::time::timeout(
        Duration::from_secs(5),
        f.manager
            .ensure_resident_and_pinned_for_test(&long40_sid, &cancel),
    )
    .await
    .expect("ensure_resident_and_pinned_for_test long40 timed out")
    .unwrap();
    drop(reload_pin);
    let after_reload = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.list_agents(Some("long40")),
    )
    .await
    .expect("list_agents after_reload timed out")
    .unwrap();
    assert_eq!(after_reload.agents.len(), 1);
    assert!(after_reload.resumable_path.is_none());
    assert_eq!(after_reload.agents[0].agent_status, AgentStatus::Completed);
    assert_eq!(after_reload.agents[0].truncated, Some(true));
    assert_eq!(
        after_reload.agents[0].last_message.as_deref(),
        Some(capped_40k.as_str())
    );

    // Verify persistence across disk boot (AgentRecord -> SubagentBoot::load -> TreeNode::from_record).
    let root_jsonl_path = f.root_handle.session_path();
    tokio::time::timeout(Duration::from_secs(5), f.manager.on_host_shutdown_flush())
        .await
        .expect("on_host_shutdown_flush timed out")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), f.root_handle.shutdown())
        .await
        .expect("root_handle.shutdown timed out")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), f.root_handle.shutdown_history())
        .await
        .expect("root_handle.shutdown_history timed out")
        .unwrap();
    drain_task.abort();

    let boot = tokio::time::timeout(
        Duration::from_secs(5),
        SubagentBoot::load(root_jsonl_path, &*ScriptedTestResolver::ok()),
    )
    .await
    .expect("SubagentBoot::load timed out")
    .unwrap();
    let rec_40k = boot
        .records
        .iter()
        .find(|r| r.canonical_path == "/root/long40")
        .expect("persisted long40 record");
    assert_eq!(
        rec_40k.last_turn_full_message.as_deref(),
        Some(capped_40k.as_str())
    );
    assert!(rec_40k.last_turn_full_truncated);
    let restored_node = TreeNode::from_record(rec_40k);
    assert_eq!(
        restored_node.last_turn_full_message.as_deref(),
        Some(capped_40k.as_str())
    );
    assert!(restored_node.last_turn_full_truncated);
    let _ = et_sid;
}

#[test]
fn list_agents_event_turn_state_isolates_segments_without_per_delta_clones() {
    let mut st = super::EventTurnState::default();

    // 1. Streaming deltas only append to current_assistant_segment without cloning into last_assistant_text.
    st.on_prompt_started();
    st.on_stream_started();
    for ch in ["he", "", "llo", " ", "world"] {
        st.on_text_delta(ch);
    }
    assert_eq!(st.last_assistant_text, None);
    assert_eq!(st.current_assistant_segment, "hello world");
    assert_eq!(
        st.resolve_turn_capture("t1", false),
        ("hello world".to_string(), Some("hello world".to_string()))
    );
    assert_eq!(
        st.take_active_on_turn_ended(),
        ("hello world".to_string(), Some("hello world".to_string()))
    );
    assert_eq!(st.current_assistant_segment, "");
    assert_eq!(st.last_assistant_text, None);

    // 2. Subsequent StreamStarted archives prior non-empty segment, and empty segments do not clobber it.
    st.on_prompt_started();
    st.on_stream_started();
    st.on_text_delta("seg-1");
    st.on_stream_started();
    assert_eq!(st.current_assistant_segment, "");
    assert_eq!(st.last_assistant_text.as_deref(), Some("seg-1"));
    st.on_text_delta("");
    st.on_stream_started();
    assert_eq!(st.last_assistant_text.as_deref(), Some("seg-1"));
    assert_eq!(
        st.take_active_on_turn_ended(),
        ("seg-1".to_string(), Some("seg-1".to_string()))
    );

    // 3. Non-empty second segment overrides archived first segment and PromptStarted wipes all buffers.
    st.on_prompt_started();
    st.on_stream_started();
    st.on_text_delta("seg-1");
    st.on_stream_started();
    st.on_text_delta("seg-2");
    assert_eq!(
        st.resolve_turn_capture("t3", false),
        ("seg-1seg-2".to_string(), Some("seg-2".to_string()))
    );
    assert_eq!(
        st.take_active_on_turn_ended(),
        ("seg-1seg-2".to_string(), Some("seg-2".to_string()))
    );
    assert_eq!(st.last_assistant_text, None);

    st.on_stream_started();
    st.on_text_delta("stale");
    st.on_stream_started();
    assert_eq!(st.last_assistant_text.as_deref(), Some("stale"));
    st.on_prompt_started();
    assert_eq!(st.stream_partial, "");
    assert_eq!(st.current_assistant_segment, "");
    assert_eq!(st.last_assistant_text, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_agent_turn_distinguishes_confirmed_stale_and_timeout_and_checks_root() {
    let t1_started = Arc::new(Notify::new());
    let t2_started = Arc::new(Notify::new());
    let t2_release = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        4,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                ScriptedResponse::Gated {
                    started: Arc::clone(&t1_started),
                    release: Arc::new(Notify::new()),
                    events: vec![],
                },
                ScriptedResponse::Gated {
                    started: Arc::clone(&t2_started),
                    release: Arc::clone(&t2_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("turn2-completed", vec![]),
                        ]),
                    }],
                },
                completed_text_response("preserved follow-up"),
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();

    tokio::time::timeout(
        Duration::from_secs(5),
        h.manager.spawn_agent(
            &h.root_id,
            "worker",
            "initial hang".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-cancel-1",
            &cancel,
        ),
    )
    .await
    .expect("spawn_agent timeout")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), t1_started.notified())
        .await
        .expect("turn 1 did not start");
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();

    // Wait for Turn 1 to expose active_turn_id in snapshot while running.
    let t1_id = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let snap = h.manager.snapshot(&worker_sid).unwrap();
            if snap.status == AgentStatus::Running {
                if let Some(tid) = snap.active_turn_id.clone() {
                    break tid;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for worker active_turn_id"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };

    // Wrong root_session_id is rejected explicitly.
    let bad_root = h
        .manager
        .cancel_agent_turn("wrong-root", &worker_sid, Some(&t1_id))
        .await;
    assert!(
        bad_root.is_err(),
        "mismatched root_session_id must be rejected"
    );
    // /root itself is rejected.
    let root_target = h
        .manager
        .cancel_agent_turn(&h.root_id, &h.root_id, None)
        .await;
    assert!(root_target.is_err(), "/root target must be rejected");

    // Matching expected_turn_id confirms cancellation.
    let confirmed = tokio::time::timeout(
        Duration::from_secs(5),
        h.manager
            .cancel_agent_turn(&h.root_id, &worker_sid, Some(&t1_id)),
    )
    .await
    .expect("cancel_agent_turn confirmed timeout")
    .unwrap();
    assert_eq!(confirmed, tools::HostCancelOutcome::Confirmed);
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/worker",
        AgentStatus::Interrupted,
    )
    .await;

    // Cancelled/idle turn returns StaleOrIdle.
    let stale_idle = tokio::time::timeout(
        Duration::from_secs(5),
        h.manager
            .cancel_agent_turn(&h.root_id, &worker_sid, Some(&t1_id)),
    )
    .await
    .expect("cancel_agent_turn stale_idle timeout")
    .unwrap();
    assert_eq!(stale_idle, tools::HostCancelOutcome::StaleOrIdle);

    // Start Turn 2; cancelling with stale Turn 1 id must return StaleOrIdle and keep Turn 2 alive.
    h.begin_root_checkpoint(2);
    tokio::time::timeout(
        Duration::from_secs(5),
        h.manager.send_agent_message(
            &h.root_id,
            "/root/worker",
            AgentMessageMode::Queue,
            "second turn".into(),
            Some("u2"),
            "c-send-cancel-2",
            &cancel,
        ),
    )
    .await
    .expect("send_agent_message timeout")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), t2_started.notified())
        .await
        .expect("turn 2 did not start");

    h.manager
        .send_agent_message(
            &h.root_id,
            "/root/worker",
            AgentMessageMode::Queue,
            "must survive stale Ctrl+C".into(),
            Some("u2"),
            "queued-after-t2",
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        h.root_handle
            .subagent_host()
            .cancel_idle_followups(&h.root_id, &worker_sid)
            .await
            .unwrap(),
        tools::HostCancelOutcome::StaleOrIdle,
        "an idle-view keypress must not touch the new turn or its pending work"
    );
    let mismatched_t2 = tokio::time::timeout(
        Duration::from_secs(5),
        h.manager
            .cancel_agent_turn(&h.root_id, &worker_sid, Some(&t1_id)),
    )
    .await
    .expect("cancel_agent_turn mismatched_t2 timeout")
    .unwrap();
    assert_eq!(mismatched_t2, tools::HostCancelOutcome::StaleOrIdle);
    assert_eq!(
        h.manager.snapshot(&worker_sid).unwrap().status,
        AgentStatus::Running
    );

    // Model the tree snapshot taken before a handoff reaches the actor. Even a caller
    // without an explicit ID must be bound to that snapshot's turn.
    let t2_id = h
        .manager
        .snapshot(&worker_sid)
        .unwrap()
        .active_turn_id
        .unwrap();
    h.manager
        .set_active_turn_id_for_test(&worker_sid, Some(t1_id));
    let stale = tokio::time::timeout(
        Duration::from_secs(5),
        h.manager.cancel_agent_turn(&h.root_id, &worker_sid, None),
    )
    .await
    .unwrap()
    .unwrap();
    h.manager
        .set_active_turn_id_for_test(&worker_sid, Some(t2_id));
    assert_eq!(stale, tools::HostCancelOutcome::StaleOrIdle);

    assert_eq!(h.manager.pending_inbox_len(&worker_sid), 1);
    // Unresponsive actor returns TimedOut instead of faking Confirmed.
    let hold_started = Arc::new(Notify::new());
    let hold_release = Arc::new(Notify::new());
    h.manager.set_child_taint_test_hold(
        &worker_sid,
        Some(crate::session::SubagentTaintTestHold {
            started: Arc::clone(&hold_started),
            release: Arc::clone(&hold_release),
        }),
    );
    let worker_ref = h.child_handles.lock().unwrap()[&worker_sid].clone();
    let (taint_tx, _taint_rx) = tokio::sync::oneshot::channel();
    worker_ref
        .command_sender()
        .send(SessionCommand::MarkSubagentTaint {
            reason: "park-actor".into(),
            rollback: false,
            target_checkpoint: None,
            preserve: None,
            max_epoch: None,
            epoch_out: None,
            respond_to: taint_tx,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), hold_started.notified())
        .await
        .expect("actor hold did not enter");

    h.manager
        .set_cancel_turn_timeout_for_test(Some(Duration::from_millis(50)));
    let timed_out = tokio::time::timeout(
        Duration::from_secs(5),
        h.manager.cancel_agent_turn(&h.root_id, &worker_sid, None),
    )
    .await
    .expect("cancel_agent_turn timeout branch hung")
    .unwrap();
    assert_eq!(timed_out, tools::HostCancelOutcome::TimedOut);

    hold_release.notify_waiters();
    h.manager.set_cancel_turn_timeout_for_test(None);
    assert_eq!(h.manager.pending_inbox_len(&worker_sid), 1);
    t2_release.notify_one();
    wait_for_published_result(&h.manager, &worker_sid, "preserved follow-up").await;
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        h.manager.wait_agent(&h.root_id, Some(500), &cancel),
    )
    .await;
    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown()).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown_history()).await;
}

async fn idle_worker_for_human_start(next_response: ScriptedResponse) -> (TreeHarness, String) {
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![completed_text_response("ready"), next_response]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "boot".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("t1"),
            "spawn-worker",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    wait_for_published_result(&h.manager, &sid, "ready").await;
    (h, sid)
}

async fn queue_during_human_start(h: &TreeHarness, sid: &str) {
    assert!(h.manager.snapshot(sid).unwrap().active_turn_id.is_some());
    let queued = h
        .manager
        .send_agent_message(
            &h.root_id,
            "/root/worker",
            AgentMessageMode::Queue,
            "agent followup".into(),
            Some("t1"),
            "queue-followup",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(queued.accepted);
    assert_eq!(h.manager.pending_inbox_len(sid), 1);
}

// Dispatch on the current-thread runtime, then leave the coordinator unpolled while the
// test controls the actor and admission fence independently.
async fn poll_human_start_once<F: std::future::Future>(submit: std::pin::Pin<&mut F>) {
    tokio::select! {
        biased;
        _ = submit => panic!("human start settled before actor admission"),
        _ = std::future::ready(()) => {}
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_cancel_at_settlement_drops_queue_before_next_claim() {
    let started = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let (h, sid) = idle_worker_for_human_start(ScriptedResponse::Gated {
        started: started.clone(),
        release: finish.clone(),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("finished first", vec![]),
        }],
    })
    .await;
    let ctrl = crate::subagents::root_control(&h.manager);
    let cancel = CancellationToken::new();
    ctrl.send_agent_message(
        "/root/worker",
        "first".into(),
        AgentMessageMode::Steer,
        Some("t1"),
        "first",
        &cancel,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let turn_id = h.manager.snapshot(&sid).unwrap().active_turn_id.unwrap();
    ctrl.send_agent_message(
        "/root/worker",
        "discard me".into(),
        AgentMessageMode::Queue,
        Some("t1"),
        "queue",
        &cancel,
    )
    .await
    .unwrap();
    let at_boundary = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    h.manager.set_child_inject_test_pause(
        &sid,
        Some(crate::session::InjectTestPause {
            after_usage: Some(at_boundary.clone()),
            resume: resume.clone(),
            after_lease: None,
            after_persist: None,
            after_empty_lease: None,
            after_config_commit: None,
        }),
    );
    finish.notify_one();
    tokio::time::timeout(Duration::from_secs(5), at_boundary.notified())
        .await
        .unwrap();
    let stop = h
        .manager
        .cancel_agent_turn(&h.root_id, &sid, Some(&turn_id));
    tokio::pin!(stop);
    // Poll through dispatch before allowing T1 to publish TurnEnded.
    tokio::select! {
        biased;
        reply = &mut stop => panic!("unexpected early receipt: {reply:?}"),
        _ = tokio::task::yield_now() => {}
    }
    h.manager.set_child_inject_test_pause(&sid, None);
    resume.notify_one();
    assert_eq!(stop.await.unwrap(), tools::HostCancelOutcome::Confirmed);
    let snap = wait_for_published_result(&h.manager, &sid, "finished first").await;
    assert_eq!(snap.last_turn_id.as_ref(), Some(&turn_id));
    assert_eq!(h.manager.pending_inbox_len(&sid), 0);
    assert!(!h.manager.has_open_agents());
    h.close().await;
}

#[tokio::test]
async fn human_start_admission_acceptance_survives_barrier() {
    for drop_after_accept in [false, true] {
        let release = Arc::new(Notify::new());
        let (h, sid) = idle_worker_for_human_start(ScriptedResponse::Gated {
            started: Arc::new(Notify::new()),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                    "human done",
                    vec![],
                )]),
            }],
        })
        .await;
        let accepted = notify_on_child_prompt_accept(&h.manager, &sid);
        let baseline = h.manager.shared.tree.lock().unwrap().active_turn_count();
        let mut submit =
            Box::pin(
                h.manager
                    .submit_user_message(&h.root_id, &sid, "human".into(), vec![], None),
            );
        poll_human_start_once(submit.as_mut()).await;
        tokio::time::timeout(Duration::from_secs(5), accepted.notified())
            .await
            .unwrap();
        let turn_id = h.manager.snapshot(&sid).unwrap().active_turn_id.unwrap();
        let barrier = super::TreeBarrierScope::enter(&h.manager.shared);
        h.manager.shared.fence.cancel_barriers();
        if drop_after_accept {
            drop(submit);
        } else {
            assert_eq!(
                submit.await.unwrap(),
                tools::SubagentUserSubmitOutcome::StartedTurn {
                    turn_id: turn_id.clone()
                }
            );
        }
        assert_eq!(
            h.manager.snapshot(&sid).unwrap().active_turn_id,
            Some(turn_id)
        );
        assert_eq!(
            h.manager.shared.tree.lock().unwrap().active_turn_count(),
            baseline + 1
        );
        drop(barrier);
        release.notify_one();
        wait_for_published_result(&h.manager, &sid, "human done").await;
        assert_eq!(
            h.manager.shared.tree.lock().unwrap().active_turn_count(),
            baseline
        );
        h.root_handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn human_start_admission_rejection_wakes_queued_followup() {
    for wait_inside_barrier in [None, Some(true), Some(false)] {
        let (h, sid) = idle_worker_for_human_start(completed_text_response("followup done")).await;
        // Limit the real child queue budget so the public submission reaches actor rejection.
        let events = h.manager.shared.live_handles.lock().unwrap()[&sid]
            .handle
            .as_ref()
            .unwrap()
            .frozen_event_sender_for_test()
            .unwrap();
        let budget = protocol::ContentBudget::new(128, 16 * 1024);
        let processing = crate::session::EventProcessingAdmission::new(budget.clone(), |_, _| {
            crate::session::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 0,
                retained_growth: 0,
            }
        })
        .unwrap();
        let events = events.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget, processing,
        ));
        let mut submit = Box::pin(h.manager.submit_user_message(
            &h.root_id,
            &sid,
            "h".repeat(32 * 1024),
            vec![],
            None,
        ));
        poll_human_start_once(submit.as_mut()).await;
        queue_during_human_start(&h, &sid).await;
        assert_eq!(
            submit.await.unwrap(),
            tools::SubagentUserSubmitOutcome::Rejected("content budget exceeded".into())
        );
        events.with_policy(crate::EventDeliveryPolicy::Native);
        if let Some(wait) = wait_inside_barrier {
            // The replacement has been claimed, but its spawned task has not yet run.
            let barrier = super::TreeBarrierScope::enter(&h.manager.shared);
            h.manager.shared.fence.cancel_barriers();
            if wait {
                tokio::time::timeout(Duration::from_secs(5), h.manager.shared.fence.wait())
                    .await
                    .unwrap();
                assert_eq!(h.manager.snapshot(&sid).unwrap().active_turn_id, None);
                assert_eq!(h.manager.pending_inbox_len(&sid), 1);
                assert_eq!(
                    h.child_probes.lock().unwrap()["default"][0]
                        .captured_requests()
                        .len(),
                    1
                );
            }
            drop(barrier);
        }
        wait_for_published_result(&h.manager, &sid, "followup done").await;
        assert_eq!(h.manager.pending_inbox_len(&sid), 0);
        h.root_handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn human_start_admission_drop_settles_pending_receipt() {
    let (h, sid) =
        idle_worker_for_human_start(completed_text_response("unexpected human start")).await;
    let before = h.manager.snapshot(&sid).unwrap();
    let mut submit =
        Box::pin(
            h.manager
                .submit_user_message(&h.root_id, &sid, "human".into(), vec![], None),
        );
    poll_human_start_once(submit.as_mut()).await;
    assert_eq!(
        h.manager.snapshot(&sid).unwrap().status,
        AgentStatus::Running
    );
    drop(submit);
    // Synchronize with the child command FIFO after it attempts the closed receipt.
    let (tx, rx) = tokio::sync::oneshot::channel();
    h.child_handles.lock().unwrap()[&sid].send(SessionCommand::DrainAgentInbox {
        wake_if_idle: false,
        turn_id: None,
        origin_message_id: None,
        execution_permit: None,
        accept: tx,
    });
    rx.await.unwrap().unwrap();
    let after = h.manager.snapshot(&sid).unwrap();
    assert_eq!(after.active_turn_id, None);
    assert_eq!(after.status, before.status);
    assert_eq!(after.task_line, before.task_line);
    assert_eq!(
        h.child_probes.lock().unwrap()["default"][0]
            .captured_requests()
            .len(),
        1
    );
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn human_start_admission_rejection_defers_wake_while_closed() {
    for permanent in [false, true] {
        let (h, sid) = idle_worker_for_human_start(completed_text_response("followup done")).await;
        let hold = crate::session::SubagentAcceptSendHold {
            reached: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            sent: Arc::new(Notify::new()),
            after_sent: None,
        };
        h.manager.shared.live_handles.lock().unwrap()[&sid]
            .handle
            .as_ref()
            .unwrap()
            .set_subagent_accept_send_hold(Some(hold.clone()));
        let mut submit =
            Box::pin(
                h.manager
                    .submit_user_message(&h.root_id, &sid, "human".into(), vec![], None),
            );
        poll_human_start_once(submit.as_mut()).await;
        tokio::time::timeout(Duration::from_secs(5), hold.reached.notified())
            .await
            .unwrap();
        queue_during_human_start(&h, &sid).await;
        let barrier = super::TreeBarrierScope::enter(&h.manager.shared);
        if permanent {
            h.manager.shared.fence.close();
            h.manager.shared.shutdown_cancel.cancel();
            h.manager.shared.tree.lock().unwrap().close_permanently();
        } else {
            h.manager.shared.fence.cancel_barriers();
        }
        assert!(matches!(submit.await, Err(SubagentError::ShuttingDown)));
        hold.release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), hold.sent.notified())
            .await
            .unwrap();
        h.manager.shared.fence.wait().await;
        assert_eq!(h.manager.snapshot(&sid).unwrap().active_turn_id, None);
        assert_eq!(h.manager.pending_inbox_len(&sid), 1);
        drop(barrier);
        if permanent {
            assert_eq!(h.manager.snapshot(&sid).unwrap().active_turn_id, None);
        } else {
            wait_for_published_result(&h.manager, &sid, "followup done").await;
        }
        h.root_handle.shutdown().await.unwrap();
    }
}

fn notify_on_child_prompt_accept(manager: &AgentTreeManager, session_id: &str) -> Arc<Notify> {
    let accepted = Arc::new(Notify::new());
    manager.set_child_taint_test_hold(
        session_id,
        Some(crate::session::SubagentTaintTestHold {
            started: accepted.clone(),
            release: Arc::new(Notify::new()),
        }),
    );
    accepted
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn human_steer_preserves_model_turn_ownership_and_completion_notice() {
    let t1_started = Arc::new(Notify::new());
    let t1_release = Arc::new(Notify::new());
    let t2_started = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        4,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                ScriptedResponse::Gated {
                    started: Arc::clone(&t1_started),
                    release: Arc::clone(&t1_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("before-steer", vec![]),
                        ]),
                    }],
                },
                completed_text_response("steered-turn1-done"),
                ScriptedResponse::Gated {
                    started: t2_started.clone(),
                    release: Arc::new(Notify::new()),
                    events: vec![],
                },
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let root_ctrl = crate::subagents::root_control(&h.manager);

    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "worker",
            "initial model work".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-steer",
            &cancel,
        ),
    )
    .await
    .expect("spawn_agent timeout")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), t1_started.notified())
        .await
        .expect("turn 1 did not start");

    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let t1_id = h
        .manager
        .snapshot(&worker_sid)
        .unwrap()
        .active_turn_id
        .expect("active_turn_id during running turn 1");

    let accepted = notify_on_child_prompt_accept(&h.manager, &worker_sid);
    let steer = root_ctrl.submit_subagent_user_message(
        &h.root_id,
        &worker_sid,
        "human steer during model turn".into(),
        vec![],
        Some(&t1_id),
    );
    let finish_sample = async {
        accepted.notified().await;
        {
            let tree = h.manager.shared.tree.lock().unwrap();
            let (admitted_tid, initiator) =
                tree.active_turn_initiator_for_test(&worker_sid).unwrap();
            assert_eq!(initiator.as_deref(), Some(h.root_id.as_str()));
            assert_eq!(admitted_tid, t1_id);
        }
        t1_release.notify_one();
    };
    let (steer_res, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(steer, finish_sample)
    })
    .await
    .unwrap();
    assert_eq!(
        steer_res.unwrap(),
        tools::SubagentUserSubmitOutcome::SteeredTurn {
            turn_id: t1_id.clone(),
        }
    );

    let wait_res =
        tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(2_000, &cancel))
            .await
            .expect("wait_agent timed out waiting for steered completion")
            .unwrap();
    assert!(!wait_res.timed_out);
    assert_eq!(
        h.manager.snapshot(&worker_sid).unwrap().status,
        AgentStatus::Completed
    );

    // Turn 2: model starts turn, human steers, then human cancels -> still delivers Interrupted TurnResult to parent.
    h.begin_root_checkpoint(2);
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.send_agent_message(
            "/root/worker",
            "model turn 2".into(),
            AgentMessageMode::Queue,
            Some("u2"),
            "c-send-t2",
            &cancel,
        ),
    )
    .await
    .expect("send_agent_message timeout")
    .unwrap();
    // Running is published before sampling. A steer sent in that gap can be
    // injected into the first request before the cancellation reaches the actor.
    tokio::time::timeout(Duration::from_secs(5), t2_started.notified())
        .await
        .expect("turn 2 did not start sampling");
    let t2_id = h
        .manager
        .snapshot(&worker_sid)
        .unwrap()
        .active_turn_id
        .expect("active_turn_id for turn 2");
    let steer = root_ctrl.submit_subagent_user_message(
        &h.root_id,
        &worker_sid,
        "human steer before cancel".into(),
        vec![],
        Some(&t2_id),
    );
    let cancel_turn = async {
        accepted.notified().await;
        root_ctrl
            .cancel_subagent_turn(&h.root_id, &worker_sid, Some(&t2_id))
            .await
    };
    let (steer_t2, cancelled) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(steer, cancel_turn)
    })
    .await
    .unwrap();
    assert_eq!(cancelled.unwrap(), tools::HostCancelOutcome::Confirmed);
    assert_eq!(
        steer_t2.unwrap(),
        tools::SubagentUserSubmitOutcome::Rejected("steer cancelled before injection".into())
    );
    let wait_int =
        tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(2_000, &cancel))
            .await
            .expect("wait_agent timed out waiting for cancelled steered turn")
            .unwrap();
    assert!(!wait_int.timed_out);
    assert_eq!(
        h.manager.snapshot(&worker_sid).unwrap().status,
        AgentStatus::Interrupted
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown()).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown_history()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn human_started_turn_skips_parent_notice_and_wins_over_unstarted_inbox() {
    let human_started = Arc::new(Notify::new());
    let human_release = Arc::new(Notify::new());
    let inbox_started = Arc::new(Notify::new());
    let inbox_release = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        4,
        WaitBounds {
            min_ms: 50,
            default_ms: 500,
            max_ms: 5_000,
        },
        vec![],
        vec![(
            "default",
            vec![vec![
                completed_text_response("initial-done"),
                ScriptedResponse::Gated {
                    started: Arc::clone(&human_started),
                    release: Arc::clone(&human_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("human-turn-reply", vec![]),
                        ]),
                    }],
                },
                ScriptedResponse::Gated {
                    started: Arc::clone(&inbox_started),
                    release: Arc::clone(&inbox_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("chained-inbox-reply", vec![]),
                        ]),
                    }],
                },
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let root_ctrl = crate::subagents::root_control(&h.manager);

    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "worker",
            "boot".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-prio",
            &cancel,
        ),
    )
    .await
    .expect("spawn timeout")
    .unwrap();
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let w1 = tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(2_000, &cancel))
        .await
        .expect("wait initial timeout")
        .unwrap();
    assert!(!w1.timed_out);
    assert_eq!(
        h.manager.snapshot(&worker_sid).unwrap().status,
        AgentStatus::Completed
    );

    // Seed an unstarted Followup directly into NodeInbox while child is idle.
    h.manager.enqueue_followup_raw_for_test(
        &worker_sid,
        protocol::AgentMessageDraft {
            message_id: "queued-model-followup-1".into(),
            sender_session_id: h.root_id.clone(),
            sender_path: "/root".into(),
            recipient_session_id: worker_sid.clone(),
            recipient_path: "/root/worker".into(),
            kind: AgentMessageKind::Followup,
            turn_id: None,
            status: None,
            body: "queued model followup".into(),
            background_tasks: None,
            truncated: false,
        },
    );
    assert_eq!(h.manager.pending_inbox_len(&worker_sid), 1);
    assert!(h
        .manager
        .snapshot(&worker_sid)
        .unwrap()
        .active_turn_id
        .is_none());

    // Human submits message while child is idle and NodeInbox still holds unstarted followup.
    let submit_res = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.submit_subagent_user_message(
            &h.root_id,
            &worker_sid,
            "human wins over inbox".into(),
            vec![],
            None,
        ),
    )
    .await
    .expect("submit_subagent_user_message timeout")
    .unwrap();
    let human_turn_id = match submit_res {
        tools::SubagentUserSubmitOutcome::StartedTurn { turn_id } => turn_id,
        other => panic!("expected StartedTurn, got {other:?}"),
    };
    tokio::time::timeout(Duration::from_secs(5), human_started.notified())
        .await
        .expect("human turn did not start");

    // Verify human turn started WITHOUT placing human message in NodeInbox and with initiator None.
    {
        let tree = h.manager.shared.tree.lock().unwrap();
        let (admitted_tid, initiator) = tree
            .active_turn_initiator_for_test(&worker_sid)
            .expect("admitted human turn");
        assert_eq!(admitted_tid, human_turn_id);
        assert_eq!(initiator, None);
    }

    // While human turn is running, unstarted NodeInbox followup MUST remain pending and NOT start yet.
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(h.manager.pending_inbox_len(&worker_sid), 1);
    assert_eq!(
        h.child_probes.lock().unwrap()["default"][0]
            .captured_requests()
            .len(),
        2,
        "inbox turn must not start while human turn is running"
    );

    // Finish human turn -> must NOT deliver TurnResult to parent or wake wait_agent,
    // must update snapshot/list_agents, AND must chain the waiting NodeInbox followup next.
    human_release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), inbox_started.notified())
        .await
        .expect("chained inbox turn did not start after human turn");

    // No TurnResult for human turn reached root's inbox (wait_agent timeout = timed_out because inbox turn hasn't finished yet).
    let wait_during_chained =
        tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(120, &cancel))
            .await
            .expect("wait_agent check timeout")
            .unwrap();
    assert!(
        wait_during_chained.timed_out,
        "human turn must skip parent TurnResult notice: {wait_during_chained:?}"
    );

    // Inspect captured requests on worker probe:
    // req[1] = human turn ("human wins over inbox"), req[2] = chained inbox ("queued model followup").
    let reqs = h.child_probes.lock().unwrap()["default"][0].captured_requests();
    assert!(reqs.len() >= 3);
    let has_human_in_req1 = reqs[1].items.iter().any(|item| match item {
        ConversationItem::User(u) => u.content == "human wins over inbox",
        _ => false,
    });
    assert!(has_human_in_req1, "req[1] must be the human message");
    let has_inbox_in_req2 = reqs[2].items.iter().any(|item| match item {
        ConversationItem::AgentMessage(m) => {
            m.kind == AgentMessageKind::Followup && m.body == "queued model followup"
        }
        _ => false,
    });
    assert!(
        has_inbox_in_req2,
        "req[2] must be the chained inbox followup"
    );

    // Release chained inbox turn -> parent DOES get notified now.
    inbox_release.notify_waiters();
    let wait_chained =
        tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(2_000, &cancel))
            .await
            .expect("wait_agent chained timeout")
            .unwrap();
    assert!(!wait_chained.timed_out);
    assert_eq!(
        h.manager.snapshot(&worker_sid).unwrap().status,
        AgentStatus::Completed
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown()).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown_history()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn human_steer_race_on_ended_turn_opens_human_turn_or_steers_chained_inbox() {
    let t1_started = Arc::new(Notify::new());
    let t1_release = Arc::new(Notify::new());
    let t2_human_started = Arc::new(Notify::new());
    let t2_human_release = Arc::new(Notify::new());
    let t3_gated_started = Arc::new(Notify::new());
    let t3_gated_release = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        4,
        WaitBounds {
            min_ms: 50,
            default_ms: 500,
            max_ms: 5_000,
        },
        vec![],
        vec![(
            "default",
            vec![vec![
                ScriptedResponse::Gated {
                    started: Arc::clone(&t1_started),
                    release: Arc::clone(&t1_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("turn1-ended", vec![]),
                        ]),
                    }],
                },
                ScriptedResponse::Gated {
                    started: Arc::clone(&t2_human_started),
                    release: Arc::clone(&t2_human_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("human-opened-turn", vec![]),
                        ]),
                    }],
                },
                ScriptedResponse::Gated {
                    started: Arc::clone(&t3_gated_started),
                    release: Arc::clone(&t3_gated_release),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("model-chained-before-steer", vec![]),
                        ]),
                    }],
                },
                completed_text_response("model-chained-turn"),
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let root_ctrl = crate::subagents::root_control(&h.manager);

    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "worker",
            "turn 1".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-race",
            &cancel,
        ),
    )
    .await
    .expect("spawn timeout")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), t1_started.notified())
        .await
        .expect("t1 did not start");
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let stale_t1 = h
        .manager
        .snapshot(&worker_sid)
        .unwrap()
        .active_turn_id
        .expect("t1 active_turn_id");

    // Case A: Turn 1 has closed injection (`input closure` pauses turn-1 worker before
    // TreeState settles). `StepPlan::Steer` sees stale_t1, actor rejects `"steer target is not active"`,
    // manager releases pin and waits on `turn_settled`, then opens human Turn 2!
    let t1_closed_hit = Arc::new(Notify::new());
    let t1_closed_resume = Arc::new(Notify::new());
    h.manager.hold_child_input_closed(
        &worker_sid,
        Arc::clone(&t1_closed_hit),
        Arc::clone(&t1_closed_resume),
    );
    t1_release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), t1_closed_hit.notified())
        .await
        .expect("t1 did not pause at input closure");

    let race_idle_task = tokio::spawn({
        let mgr = h.manager.clone();
        let root_id = h.root_id.clone();
        let worker_sid = worker_sid.clone();
        let stale_t1 = stale_t1.clone();
        async move {
            mgr.submit_user_message(
                &root_id,
                &worker_sid,
                "human after ended turn".into(),
                vec![],
                Some(&stale_t1),
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !race_idle_task.is_finished(),
        "steer rejected by actor must wait for turn_settled in TreeState before retrying"
    );
    t1_closed_resume.notify_waiters();

    let race_idle = tokio::time::timeout(Duration::from_secs(5), race_idle_task)
        .await
        .expect("submit after ended turn timeout")
        .unwrap()
        .unwrap();
    let human_t2 = match race_idle {
        tools::SubagentUserSubmitOutcome::StartedTurn { turn_id } => turn_id,
        other => panic!("expected StartedTurn when turn-1 already ended idle, got {other:?}"),
    };
    assert_ne!(human_t2, stale_t1);
    tokio::time::timeout(Duration::from_secs(5), t2_human_started.notified())
        .await
        .expect("human turn 2 did not start");

    // Consume Turn 1's checkpoint-1 completion notice while human Turn 2 is gated.
    let w1 = tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(2_000, &cancel))
        .await
        .expect("wait t1 timeout")
        .unwrap();
    assert!(!w1.timed_out);

    // Seed NodeInbox followup so when human Turn 2 ends, Turn 3 chains immediately as model-initiated!
    h.begin_root_checkpoint(2);
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.send_agent_message(
            "/root/worker",
            "chained model turn 3".into(),
            AgentMessageMode::Queue,
            Some("u2"),
            "c-send-t3",
            &cancel,
        ),
    )
    .await
    .expect("send_agent_message timeout")
    .unwrap();

    // Case B: Pause human Turn 2 at `input closure` so `StepPlan::Steer` reads `human_t2`,
    // actor rejects `"steer target is not active"`, manager waits on `turn_settled`, and when Turn 2
    // finishes and chains Turn 3 (`active_t3`), retry steers into `active_t3` and keeps Turn 3 ownership!
    let t2_closed_hit = Arc::new(Notify::new());
    let t2_closed_resume = Arc::new(Notify::new());
    h.manager.hold_child_input_closed(
        &worker_sid,
        Arc::clone(&t2_closed_hit),
        Arc::clone(&t2_closed_resume),
    );
    t2_human_release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), t2_closed_hit.notified())
        .await
        .expect("t2 did not pause at input closure");

    let accepted = notify_on_child_prompt_accept(&h.manager, &worker_sid);
    let race_chained_task = tokio::spawn({
        let mgr = h.manager.clone();
        let root_id = h.root_id.clone();
        let worker_sid = worker_sid.clone();
        let stale_t2 = human_t2.clone();
        async move {
            mgr.submit_user_message(
                &root_id,
                &worker_sid,
                "human steer landed on chained inbox turn".into(),
                vec![],
                Some(&stale_t2),
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !race_chained_task.is_finished(),
        "steer rejected on closing human Turn 2 must wait on turn_settled"
    );

    t2_closed_resume.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), t3_gated_started.notified())
        .await
        .expect("chained Turn 3 did not start");

    let active_t3 = h
        .manager
        .snapshot(&worker_sid)
        .unwrap()
        .active_turn_id
        .expect("active Turn 3 id");
    assert_ne!(active_t3, human_t2);

    tokio::time::timeout(Duration::from_secs(5), accepted.notified())
        .await
        .expect("chained turn accepted steer");
    {
        let tree = h.manager.shared.tree.lock().unwrap();
        let (admitted_tid, initiator) = tree
            .active_turn_initiator_for_test(&worker_sid)
            .expect("chained turn 3 admitted");
        assert_eq!(admitted_tid, active_t3);
        assert_eq!(
            initiator.as_deref(),
            Some(h.root_id.as_str()),
            "chained Turn 3 must keep original model initiator_session_id"
        );
    }

    t3_gated_release.notify_one();
    let race_chained = tokio::time::timeout(Duration::from_secs(5), race_chained_task)
        .await
        .expect("submit steer into chained turn timeout")
        .unwrap()
        .unwrap();
    assert_eq!(
        race_chained,
        tools::SubagentUserSubmitOutcome::SteeredTurn {
            turn_id: active_t3.clone()
        }
    );

    let w3 = tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(2_000, &cancel))
        .await
        .expect("wait_agent Turn 3 timeout")
        .unwrap();
    assert!(!w3.timed_out);
    assert_eq!(
        h.manager.snapshot(&worker_sid).unwrap().status,
        AgentStatus::Completed
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown()).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown_history()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_terminate_agent_does_not_deadlock_while_human_steer_waits_on_turn_settled() {
    let t1_started = Arc::new(Notify::new());
    let t1_release = Arc::new(Notify::new());
    let t1_closed_hit = Arc::new(Notify::new());
    let t1_closed_resume = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        4,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![ScriptedResponse::Gated {
                started: Arc::clone(&t1_started),
                release: Arc::clone(&t1_release),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::with_items(vec![ConversationItem::assistant(
                        "t1 done",
                        vec![],
                    )]),
                }],
            }]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let root_ctrl = crate::subagents::root_control(&h.manager);

    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "worker",
            "turn 1".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-term-race",
            &cancel,
        ),
    )
    .await
    .expect("spawn timeout")
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), t1_started.notified())
        .await
        .expect("t1 did not start");
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();

    // Pause turn 1 after `close_if_empty` so actor rejects StrictSteer immediately while
    // TreeState still keeps `active_turn_id`, parking submit_user_message in the `turn_settled` loop.
    h.manager.hold_child_input_closed(
        &worker_sid,
        Arc::clone(&t1_closed_hit),
        Arc::clone(&t1_closed_resume),
    );
    t1_release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), t1_closed_hit.notified())
        .await
        .expect("t1 did not reach input closure");

    let submit_task = tokio::spawn({
        let mgr = h.manager.clone();
        let root_id = h.root_id.clone();
        let worker_sid = worker_sid.clone();
        async move {
            mgr.submit_user_message(
                &root_id,
                &worker_sid,
                "race with terminate".into(),
                vec![],
                None,
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !submit_task.is_finished(),
        "submit_user_message must be parked on turn_settled while Turn 1 has not settled"
    );

    // Concurrent terminate_agent MUST NOT deadlock on residency_gate while submit_user_message waits.
    // Timeout < 5s (ACCEPT_RECEIPT_TIMEOUT) ensures any pin lock-order inversion fails deterministically.
    tokio::time::timeout(
        Duration::from_millis(1_000),
        root_ctrl.terminate_agent("/root/worker"),
    )
    .await
    .expect("terminate_agent deadlocked on residency_gate against turn_settled wait!")
    .unwrap();

    // Release the input closure pause in case shutdown awaits worker exit cleanly, then ensure submit exits cleanly.
    t1_closed_resume.notify_waiters();
    let submit_res = tokio::time::timeout(Duration::from_secs(2), submit_task)
        .await
        .expect("parked submit_user_message did not unwind after terminate_agent")
        .unwrap();
    assert!(
        submit_res.is_err(),
        "submit_user_message against terminated child must return Err, got {submit_res:?}"
    );
    assert_eq!(
        h.manager.snapshot(&worker_sid).unwrap().status,
        AgentStatus::Shutdown
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown()).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown_history()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unloaded_resumable_child_reloads_on_human_submit_and_validates_images_and_skills() {
    let mut vision_route = test_route("vision-model");
    vision_route.route_name = "vision".into();
    vision_route.endpoint.accepts_images = true;
    let mut text_route = test_route("text-model");
    text_route.route_name = "text".into();
    text_route.endpoint.accepts_images = false;

    let h = TreeHarness::with_routes(
        1,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![
                vec![completed_text_response("vision-init")],
                vec![completed_text_response("evictor-init")],
                vec![completed_text_response("textonly-init")],
                vec![completed_text_response("vision-reloaded-msg")],
                vec![completed_text_response("evictor2-init")],
                vec![completed_text_response("vision-reloaded-skill")],
            ],
        )],
        vec![vision_route.clone(), text_route.clone()],
        Some("text-model"),
        false,
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let root_ctrl = crate::subagents::root_control(&h.manager);

    // Prepare root SkillCatalog with one valid skill inside root workspace.
    let root_cwd_canon = std::fs::canonicalize(h.root_handle.cwd()).unwrap();
    let skill_subdir = root_cwd_canon.join(".tandrio/skills/inspect");
    std::fs::create_dir_all(&skill_subdir).unwrap();
    let skill_file = skill_subdir.join("SKILL.md");
    std::fs::write(
        &skill_file,
        "---\nname: inspect\ndescription: Inspect target workspace\n---\nRun inspection on $ARGUMENTS carefully.",
    )
    .unwrap();
    let catalog = Arc::new(
        skills::discover(
            &skills::DiscoveryRoots {
                cwd: root_cwd_canon,
                git_root: None,
                user_dir: None,
                home: None,
                config_dir: None,
            },
            &skills::SkillsConfig::default(),
        )
        .unwrap(),
    );
    struct LocalTestSkillSource;
    impl skills::DiscoverySource for LocalTestSkillSource {
        fn read(
            &self,
            path: std::path::PathBuf,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<u8>, skills::SkillSourceError>> + Send>,
        > {
            Box::pin(async move {
                std::fs::read(&path).map_err(|err| skills::SkillSourceError::new(err.to_string()))
            })
        }

        fn list(
            &self,
            _path: std::path::PathBuf,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<skills::SkillSourceEntry>, skills::SkillSourceError>,
                    > + Send,
            >,
        > {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    h.root_handle
        .extensions()
        .set_discovery_source(Some(Arc::new(LocalTestSkillSource)));
    h.root_handle.extensions().replace_skills(catalog);

    // 1. Spawn /root/vision on vision route, complete & consume TurnResult.
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "vision",
            "init vision".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-vis",
            &cancel,
        ),
    )
    .await
    .expect("spawn vision timeout")
    .unwrap();
    let vis_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/vision")
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(2_000, &cancel))
        .await
        .unwrap();

    // Validate in-workspace image file and out-of-workspace file.
    let valid_img = h.root_handle.cwd().join("ok.png");
    std::fs::write(&valid_img, b"fake-png").unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_img = outside_dir.path().join("secret.png");
    std::fs::write(&outside_img, b"secret").unwrap();

    // 2. Evict /root/vision by spawning /root/evictor (max_resident=1).
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "evictor",
            "evict vision".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-ev1",
            &cancel,
        ),
    )
    .await
    .expect("spawn evictor timeout")
    .unwrap();
    let _ev1_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/evictor")
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(2_000, &cancel))
        .await
        .unwrap();
    assert!(!h.manager.snapshot(&vis_sid).unwrap().resident);
    assert!(h.manager.snapshot(&vis_sid).unwrap().resumable);

    // Reject out-of-bounds image BEFORE reloading unloaded child.
    let bad_path_placeholder = "[img #1]";
    let bad_span = protocol::ImageSpan {
        id: "img1".into(),
        start: 0,
        end: bad_path_placeholder.len(),
        placeholder: bad_path_placeholder.into(),
        image: protocol::ImageRef::Path {
            path: outside_img.display().to_string(),
        },
    };
    let rej_oob = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.submit_subagent_user_message(
            &h.root_id,
            &vis_sid,
            format!("{bad_path_placeholder} check"),
            vec![bad_span],
            None,
        ),
    )
    .await
    .expect("oob image timeout")
    .unwrap();
    assert!(matches!(
        rej_oob,
        tools::SubagentUserSubmitOutcome::Rejected(_)
    ));
    assert!(
        !h.manager.snapshot(&vis_sid).unwrap().resident,
        "rejected image path must not reload evicted child"
    );

    // Spawn text-only child and reject valid image when accepts_images == false.
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "textonly",
            "init text".into(),
            None,
            Some(ForkTurns::None),
            Some("small"),
            None,
            Some("u1"),
            "c-spawn-txt",
            &cancel,
        ),
    )
    .await
    .expect("spawn textonly timeout")
    .unwrap();
    let txt_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/textonly")
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(2_000, &cancel))
        .await
        .unwrap();
    let ok_span = protocol::ImageSpan {
        id: "img2".into(),
        start: 0,
        end: bad_path_placeholder.len(),
        placeholder: bad_path_placeholder.into(),
        image: protocol::ImageRef::Path {
            path: valid_img.display().to_string(),
        },
    };
    let rej_cap = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.submit_subagent_user_message(
            &h.root_id,
            &txt_sid,
            format!("{bad_path_placeholder} describe"),
            vec![ok_span.clone()],
            None,
        ),
    )
    .await
    .expect("textonly image timeout")
    .unwrap();
    assert!(matches!(
        rej_cap,
        tools::SubagentUserSubmitOutcome::Rejected(_)
    ));

    // Submit valid image to unloaded /root/vision -> reloads and starts turn!
    let reloaded_msg = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.submit_subagent_user_message(
            &h.root_id,
            &vis_sid,
            format!("{bad_path_placeholder} look"),
            vec![ok_span],
            None,
        ),
    )
    .await
    .expect("reloaded valid image timeout")
    .unwrap();
    assert!(matches!(
        reloaded_msg,
        tools::SubagentUserSubmitOutcome::ReloadedAndStarted { ref session_id, .. }
            if session_id == &vis_sid
    ));
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/vision",
        AgentStatus::Completed,
    )
    .await;

    // Missing skill must return Rejected.
    let missing_skill = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.submit_subagent_user_skill(
            &h.root_id,
            &vis_sid,
            "does-not-exist",
            "".into(),
            "/does-not-exist".into(),
            None,
        ),
    )
    .await
    .expect("missing skill timeout")
    .unwrap();
    assert!(matches!(
        missing_skill,
        tools::SubagentUserSubmitOutcome::Rejected(_)
    ));

    // Evict /root/vision again, then submit valid skill on unloaded child -> ReloadedAndStarted!
    tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.spawn_agent(
            "evictor2",
            "evict again".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-spawn-ev2",
            &cancel,
        ),
    )
    .await
    .expect("spawn evictor2 timeout")
    .unwrap();
    let _ev2_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/evictor2")
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(2_000, &cancel))
        .await
        .unwrap();
    assert!(!h.manager.snapshot(&vis_sid).unwrap().resident);

    let reloaded_skill = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.submit_subagent_user_skill(
            &h.root_id,
            &vis_sid,
            "inspect",
            "crates/shell".into(),
            "/inspect crates/shell".into(),
            None,
        ),
    )
    .await
    .expect("reloaded valid skill timeout")
    .unwrap();
    assert!(
        matches!(
            reloaded_skill,
            tools::SubagentUserSubmitOutcome::ReloadedAndStarted { ref session_id, .. }
                if session_id == &vis_sid
        ),
        "unexpected reloaded_skill outcome: {reloaded_skill:?}"
    );
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/vision",
        AgentStatus::Completed,
    )
    .await;

    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown()).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown_history()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_view_agent_cwd_is_fail_closed() {
    let h = TreeHarness::new(2, WaitBounds::default(), vec![], vec![]).await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let root_ctrl = crate::subagents::root_control(&h.manager);

    let alpha_dir = h._dir.path().join("alpha-ws");
    let beta_dir = h._dir.path().join("beta-ws");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::create_dir_all(&beta_dir).unwrap();

    // Update manager creation configs or spawn children via ChildConfig:
    // Spawn /root/alpha and /root/beta using standard spawns, then verify committed vs reserved/sibling/sid.
    root_ctrl
        .spawn_agent(
            "alpha",
            "alpha".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-alpha",
            &cancel,
        )
        .await
        .unwrap();
    root_ctrl
        .spawn_agent(
            "beta",
            "beta".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-beta",
            &cancel,
        )
        .await
        .unwrap();
    let alpha_sid = h.manager.resolve_target(&h.root_id, "/root/alpha").unwrap();
    let beta_sid = h.manager.resolve_target(&h.root_id, "/root/beta").unwrap();

    let expected_cwd = {
        let mut state = h.manager.shared.tree.lock().unwrap();
        if let Some(cfg) = state
            .nodes_by_session
            .get_mut(&alpha_sid)
            .and_then(|n| n.creation_config.as_mut())
        {
            cfg.cwd = alpha_dir.clone();
        }
        if let Some(cfg) = state
            .nodes_by_session
            .get_mut(&beta_sid)
            .and_then(|n| n.creation_config.as_mut())
        {
            cfg.cwd = beta_dir.clone();
        }
        state
            .path_to_session
            .insert("/root/reserved".into(), PathEntry::ReservedPlaceholder);
        (alpha_dir.clone(), beta_dir.clone())
    };

    // Root control accepts canonical child path and relative child path, rejects NonPathId, /root, and Reserved.
    assert_eq!(
        root_ctrl.agent_cwd("/root/alpha"),
        Some(expected_cwd.0.clone())
    );
    assert_eq!(root_ctrl.agent_cwd("alpha"), Some(expected_cwd.0.clone()));
    assert_eq!(root_ctrl.agent_cwd(&alpha_sid), None);
    assert_eq!(root_ctrl.agent_cwd("/root"), None);
    assert_eq!(root_ctrl.agent_cwd("/root/reserved"), None);
    assert_eq!(h.manager.agent_cwd(&alpha_sid), None);
    assert_eq!(h.manager.agent_cwd("/root/reserved"), None);

    // Child control view for /root/alpha rejects sibling /root/beta, /root, and raw session_id.
    let alpha_ctrl = crate::subagents::child_control_for(
        &h.manager,
        &alpha_sid,
        tools::AgentPath::root().child("alpha").unwrap(),
    );
    assert_eq!(alpha_ctrl.agent_cwd("/root/alpha"), Some(expected_cwd.0));
    assert_eq!(alpha_ctrl.agent_cwd("/root/beta"), None);
    assert_eq!(alpha_ctrl.agent_cwd("/root"), None);
    assert_eq!(alpha_ctrl.agent_cwd(&beta_sid), None);
    assert_eq!(alpha_ctrl.agent_cwd(&alpha_sid), None);

    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown()).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown_history()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submit_user_skill_refreshes_dirty_catalog_without_prior_reload() {
    let h = TreeHarness::new(1, WaitBounds::default(), vec![], vec![]).await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let root_ctrl = crate::subagents::root_control(&h.manager);

    struct LocalDirtySkillSource;
    impl skills::DiscoverySource for LocalDirtySkillSource {
        fn read(
            &self,
            path: std::path::PathBuf,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<u8>, skills::SkillSourceError>> + Send>,
        > {
            Box::pin(async move {
                match std::fs::read(&path) {
                    Ok(bytes) => Ok(bytes),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        Err(skills::SkillSourceError::not_found())
                    }
                    Err(err) => Err(skills::SkillSourceError::new(err.to_string())),
                }
            })
        }

        fn list(
            &self,
            path: std::path::PathBuf,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<skills::SkillSourceEntry>, skills::SkillSourceError>,
                    > + Send,
            >,
        > {
            Box::pin(async move {
                let entries = match std::fs::read_dir(&path) {
                    Ok(rd) => rd,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(Vec::new());
                    }
                    Err(err) => return Err(skills::SkillSourceError::new(err.to_string())),
                };
                let mut out = Vec::new();
                for entry in entries {
                    let entry =
                        entry.map_err(|err| skills::SkillSourceError::new(err.to_string()))?;
                    let is_dir = entry
                        .file_type()
                        .map_err(|err| skills::SkillSourceError::new(err.to_string()))?
                        .is_dir();
                    out.push(skills::SkillSourceEntry {
                        is_dir,
                        path: entry.path(),
                    });
                }
                Ok(out)
            })
        }
    }

    let root_cwd_canon = std::fs::canonicalize(h.root_handle.cwd()).unwrap();
    h.root_handle
        .extensions()
        .set_discovery_source(Some(Arc::new(LocalDirtySkillSource)));
    h.root_handle.extensions().configure_skills(
        skills::SkillsConfig::default(),
        skills::DiscoveryRoots {
            cwd: root_cwd_canon.clone(),
            git_root: None,
            user_dir: None,
            home: None,
            config_dir: None,
        },
        Arc::new(skills::SkillCatalog::default()),
    );

    root_ctrl
        .spawn_agent(
            "worker",
            "init".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-worker",
            &cancel,
        )
        .await
        .unwrap();
    let worker_sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), root_ctrl.wait_agent(2_000, &cancel))
        .await
        .unwrap();

    // Write a new skill on disk and only mark skills dirty (no prior /reload).
    let skill_dir = root_cwd_canon.join(".tandrio/skills/fresh");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: fresh\ndescription: Fresh skill\n---\nFRESH-BODY $ARGUMENTS",
    )
    .unwrap();
    h.root_handle.extensions().mark_skills_dirty();

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        root_ctrl.submit_subagent_user_skill(
            &h.root_id,
            &worker_sid,
            "fresh",
            "arg1".into(),
            "/fresh arg1".into(),
            None,
        ),
    )
    .await
    .expect("dirty skill submit timeout")
    .unwrap();
    assert!(
        matches!(
            outcome,
            tools::SubagentUserSubmitOutcome::StartedTurn { .. }
        ),
        "expected StartedTurn after dirty catalog refresh, got {outcome:?}"
    );
    assert!(!h.root_handle.skills_dirty());
    assert!(h
        .root_handle
        .skills_status()
        .iter()
        .any(|s| s.name == "fresh"));

    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown()).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), h.root_handle.shutdown_history()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_regression_resubmits_accepted_steer_when_turn_hits_limit_before_injection() {
    let sample_started = Arc::new(Notify::new());
    let sample_release = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        4,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                ScriptedResponse::Gated {
                    started: sample_started.clone(),
                    release: sample_release.clone(),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::with_items(vec![
                            ConversationItem::assistant("finished at limit", vec![]),
                        ]),
                    }],
                },
                completed_text_response("new turn"),
            ]],
        )],
    )
    .await;
    {
        let mut catalog = h.manager.shared.role_catalog.write().unwrap();
        let mut role = catalog.get("default").unwrap().clone();
        role.max_turns = Some(1);
        catalog.upsert_md_override(role, "test").unwrap();
    }
    h.begin_root_checkpoint(1);
    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "initial".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "c-steer-limit",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), sample_started.notified())
        .await
        .unwrap();
    let sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let first_turn = h.manager.snapshot(&sid).unwrap().active_turn_id.unwrap();
    let accepted = notify_on_child_prompt_accept(&h.manager, &sid);
    let submit = h.manager.submit_user_message(
        &h.root_id,
        &sid,
        "saved human input".into(),
        vec![],
        Some(&first_turn),
    );
    let complete_first_sample = async {
        accepted.notified().await;
        sample_release.notify_one();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(submit, complete_first_sample)
    })
    .await
    .unwrap();
    assert!(
        matches!(outcome.unwrap(), tools::SubagentUserSubmitOutcome::StartedTurn { turn_id }
        if turn_id != first_turn)
    );
    let probe = h.child_probes.lock().unwrap()["default"][0].clone();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if probe.requests.lock().unwrap().iter().any(|request| request.items.iter().any(|item| {
                matches!(item, ConversationItem::User(user) if user.content == "saved human input" && !user.interjection)
            })) {
                break;
            }
            tokio::task::yield_now().await;
        }
    }).await.expect("human message sampled in its new turn");
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_regression_list_agents_preserves_last_message_boundaries_and_silent_tail() {
    let multiple_messages = ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::with_items(vec![
            ConversationItem::assistant("commentary", vec![]),
            ConversationItem::assistant("final only", vec![]),
        ]),
    }]);
    let tool_step = ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::with_items(vec![ConversationItem::assistant(
            "last text before silent sample",
            vec![make_tool_call(
                "list",
                "list_dir",
                serde_json::json!({"file_path": "."}),
            )],
        )]),
    }]);
    let silent = ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::with_items(vec![]),
    }]);
    let h = TreeHarness::new_with_actor_batches(
        4,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![multiple_messages], vec![tool_step, silent]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let control = crate::subagents::root_control(&h.manager);
    for (name, call_id) in [("multi", "c-multi"), ("silent_tail", "c-silent")] {
        control
            .spawn_agent(
                name,
                "initial".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("u1"),
                call_id,
                &cancel,
            )
            .await
            .unwrap();
        let result = control.wait_agent(2_000, &cancel).await.unwrap();
        assert!(!result.timed_out);
    }
    let list = control.list_agents(None).await.unwrap();
    let messages: Vec<_> = list
        .agents
        .iter()
        .filter(|row| row.agent_name != "/root")
        .map(|row| row.last_message.as_deref())
        .collect();
    assert_eq!(
        messages,
        [Some("final only"), Some("last text before silent sample")]
    );
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn human_steer_on_agent_wake_binds_only_the_new_human_directive() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let batch = vec![
        ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant("before-steer", vec![]),
            }],
        },
        calls_response(vec![
            make_tool_call(
                "review",
                "spawn_agent",
                serde_json::json!({"task_name":"review","agent_type":"reviewer","message":"review"}),
            ),
            make_tool_call(
                "explore",
                "spawn_agent",
                serde_json::json!({"task_name":"explore","agent_type":"explorer","message":"trace"}),
            ),
        ]),
        completed_text_response("finished"),
    ];
    let h = TreeHarness::with_routes(
        4,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![batch])],
        vec![
            test_route("main"),
            test_route("fast"),
            test_route("ignored"),
        ],
        None,
        false,
    )
    .await;
    h.begin_root_checkpoint(1);
    let ctl = crate::subagents::root_control(&h.manager);
    ctl.spawn_agent(
        "worker",
        "让 explorer 使用 test/ignored".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        Some("u1"),
        "steer-spawn",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let tid = h.manager.snapshot(&sid).unwrap().active_turn_id.unwrap();
    let accepted = notify_on_child_prompt_accept(&h.manager, &sid);
    let steer = ctl.submit_subagent_user_message(
        &h.root_id,
        &sid,
        "请让 reviewer 使用 test/fast 审查。".into(),
        vec![],
        Some(&tid),
    );
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(steer, async {
            accepted.notified().await;
            release.notify_one();
        })
    })
    .await
    .unwrap();
    assert!(matches!(
        result,
        Ok(tools::SubagentUserSubmitOutcome::SteeredTurn { .. })
    ));
    for (target, expected) in [
        ("/root/worker/review", "fast"),
        ("/root/worker/explore", "scripted"),
    ] {
        wait_for_status(&h.manager, &h.root_id, target, AgentStatus::Completed).await;
        let id = h.manager.resolve_target(&h.root_id, target).unwrap();
        let rec = h.manager.shared.store.read_record(&id).unwrap();
        assert_eq!(rec.creation_config.route.model_id, expected);
    }
    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_fixed_role_model_falls_back_to_parent_emits_notice_and_inherits_history() {
    let mut custom_omitted_fork = agent::AgentRole {
        name: "legacy_specialist".to_string(),
        description: "Legacy role with missing model".to_string(),
        default_model: Some("missing-legacy-model".to_string()),
        ..Default::default()
    };
    custom_omitted_fork.can_delegate = true;
    let mut custom_fresh = custom_omitted_fork.clone();
    custom_fresh.name = "fresh_specialist".to_string();
    custom_fresh.fork_turns = Some(ForkTurns::None);

    let h = TreeHarness::with_routes(
        4,
        WaitBounds::default(),
        vec![],
        vec![
            (
                "legacy_specialist",
                vec![vec![completed_text_response("ok-all")]],
            ),
            (
                "fresh_specialist",
                vec![vec![completed_text_response("ok-none")]],
            ),
        ],
        vec![test_route("main")],
        None,
        false,
    )
    .await;
    {
        let mut catalog = h.manager.shared.role_catalog.write().unwrap();
        catalog.register(custom_omitted_fork).unwrap();
        catalog.register(custom_fresh).unwrap();
    }
    let mut root_events = h.root_handle.subscribe().unwrap();
    h.begin_root_checkpoint(1);
    let ctl = crate::subagents::root_control(&h.manager);

    let res_all = ctl
        .spawn_agent(
            "legacy_worker",
            "check with omitted fork_turns".into(),
            Some("legacy_specialist"),
            None,
            None,
            None,
            Some("u1"),
            "c-fb-all",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res_all.task_name, "/root/legacy_worker");
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/legacy_worker",
        AgentStatus::Completed,
    )
    .await;
    let sid_all = h
        .manager
        .resolve_target(&h.root_id, "/root/legacy_worker")
        .unwrap();
    let rec_all = h.manager.shared.store.read_record(&sid_all).unwrap();
    assert_eq!(rec_all.fork_turns, ForkTurns::All);
    assert_eq!(rec_all.creation_config.route.model_id, "scripted");

    let mut saw_notice = false;
    while let Ok(Some(ev)) =
        tokio::time::timeout(Duration::from_millis(200), root_events.recv()).await
    {
        if let crate::SessionEvent::Notice { text } = ev {
            if text.contains("legacy_specialist")
                && text.contains("missing-legacy-model")
                && text.contains("scripted")
                && text.contains("fork_turns='all'")
                && text.contains("inheriting full parent history")
            {
                saw_notice = true;
                break;
            }
        }
    }
    assert!(saw_notice, "expected visible fallback Notice event");

    ctl.spawn_agent(
        "fresh_worker",
        "check explicit fork_turns none".into(),
        Some("fresh_specialist"),
        None,
        None,
        None,
        Some("u1"),
        "c-fb-none",
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    wait_for_status(
        &h.manager,
        &h.root_id,
        "/root/fresh_worker",
        AgentStatus::Completed,
    )
    .await;
    let sid_none = h
        .manager
        .resolve_target(&h.root_id, "/root/fresh_worker")
        .unwrap();
    let rec_none = h.manager.shared.store.read_record(&sid_none).unwrap();
    assert_eq!(rec_none.fork_turns, ForkTurns::None);
    assert_eq!(rec_none.creation_config.route.model_id, "scripted");

    h.manager.on_host_shutdown_flush().await.unwrap();
    h.root_handle.shutdown().await.unwrap();
}

#[test]
fn fixed_role_missing_model_honors_explicit_caller_grade_and_keeps_fork_none() {
    use crate::subagents::fork::resolve_child_route_with_fallback;
    use crate::subagents::model::SpawnModels;
    use crate::SmallModelRoute;

    let small_route = test_route("small-model");
    let parent_route = test_route("parent-model");
    let routes = [parent_route.clone(), small_route.clone()];
    let models = SpawnModels::configured(&SmallModelRoute::Available(small_route));

    let fixed_missing = agent::AgentRole {
        name: "missing_fixed".to_string(),
        description: "Fixed missing model".to_string(),
        default_model: Some("nonexistent-fixed".to_string()),
        ..Default::default()
    };

    // 1. Explicit model="small" on fixed missing role selects the small route and keeps fork_turns=None.
    let sel_small = models.select(&fixed_missing, None, Some("small")).unwrap();
    assert!(sel_small.caller_model_requested);
    assert_eq!(sel_small.fork_turns, ForkTurns::None);
    assert_eq!(sel_small.fallback_model, Some("test/small-model"));
    let resolved_small = resolve_child_route_with_fallback(
        &parent_route,
        None,
        &routes,
        &fixed_missing,
        sel_small.fork_turns,
        sel_small.model,
        sel_small.fallback_model,
        None,
        ThinkingLevel::Medium,
    )
    .unwrap();
    assert_eq!(resolved_small.route.model_id, "small-model");
    let fb_small = resolved_small.role_model_fallback.unwrap();
    assert!(!fb_small.fell_back_to_parent);
    assert!(fb_small.format_notice().contains("test/small-model"));

    // 2. Explicit model="default" falls back to parent model and keeps fork_turns=None (never flips to All).
    let sel_default = models
        .select(&fixed_missing, None, Some("default"))
        .unwrap();
    assert!(sel_default.caller_model_requested);
    assert_eq!(sel_default.fork_turns, ForkTurns::None);
    assert_eq!(sel_default.fallback_model, None);
    let resolved_default = resolve_child_route_with_fallback(
        &parent_route,
        None,
        &routes,
        &fixed_missing,
        sel_default.fork_turns,
        sel_default.model,
        sel_default.fallback_model,
        None,
        ThinkingLevel::Medium,
    )
    .unwrap();
    assert_eq!(resolved_default.route.model_id, "parent-model");
    assert!(resolved_default
        .role_model_fallback
        .as_ref()
        .is_some_and(|fb| fb.fell_back_to_parent));
    assert!(models
        .select(&fixed_missing, Some(ForkTurns::All), Some("small"))
        .is_err());
}

#[test]
fn small_model_slot_live_update_updates_child_factory_and_unconfigured_hint() {
    use crate::aux_model::{SmallModelRoute, SmallModelSlot};
    use crate::subagents::factory::ChildSessionFactory;

    let slot = SmallModelSlot::new(SmallModelRoute::Unconfigured);
    let factory = ChildSessionFactory::new(
        Arc::new(tools::AtomicPermission::deny_by_default()),
        std::env::temp_dir(),
    )
    .with_small_model_slot(slot.clone());

    let small_route = test_route("small-model");
    let parent_route = test_route("parent-model");
    let routes = [parent_route, small_route.clone()];

    assert!(!factory.allows_subagent_grade_for(&routes));
    let unconfigured = factory.spawn_models_for_routes(&routes);
    assert!(!unconfigured.has_grades());
    let explorer = agent::AgentRole {
        name: "explorer".to_string(),
        description: "Explore".to_string(),
        default_model: Some("@small".to_string()),
        fork_turns: Some(ForkTurns::None),
        ..Default::default()
    };
    let err = match unconfigured.select(&explorer, None, Some("small")) {
        Ok(_) => panic!("expected small grade error when unconfigured"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("/model --small <model>"),
        "unexpected error: {err}"
    );
    let fallback_sel = unconfigured.select(&explorer, None, None).unwrap();
    assert_eq!(fallback_sel.model, None);
    assert!(fallback_sel.small_grade_unconfigured);

    slot.set(SmallModelRoute::Available(small_route));
    assert!(factory.allows_subagent_grade_for(&routes));
    let configured = factory.spawn_models_for_routes(&routes);
    assert!(configured.has_grades());
    let small_sel = configured.select(&explorer, None, Some("small")).unwrap();
    assert_eq!(small_sel.model, Some("test/small-model"));
    assert!(!small_sel.small_grade_unconfigured);

    slot.set(SmallModelRoute::Unconfigured);
    assert!(!factory.allows_subagent_grade_for(&routes));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_stranded_followups_preserves_last_result_and_notifies_sibling() {
    check_stranded_followups(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_cancel_idle_followups_preserves_last_result_and_notifies_sibling() {
    check_stranded_followups(true).await;
}

async fn check_stranded_followups(host: bool) {
    let h = TreeHarness::new_with_actor_batches(
        3,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![
                vec![completed_text_response("last result")],
                vec![completed_text_response("peer")],
            ],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    for name in ["worker", "sender"] {
        h.manager
            .spawn_agent(
                &h.root_id,
                name,
                "start".into(),
                None,
                Some(ForkTurns::None),
                None,
                None,
                Some("u1"),
                name,
                &cancel,
            )
            .await
            .unwrap();
        wait_for_status(
            &h.manager,
            &h.root_id,
            &format!("/root/{name}"),
            AgentStatus::Completed,
        )
        .await;
    }
    let target = "/root/worker";
    let sid = h.manager.resolve_target(&h.root_id, target).unwrap();
    let sender = h
        .manager
        .resolve_target(&h.root_id, "/root/sender")
        .unwrap();
    for (idx, status) in [
        AgentStatus::Completed,
        AgentStatus::Errored,
        AgentStatus::Interrupted,
        AgentStatus::Completed,
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("stranded-{idx}");
        if idx == 3 {
            assert!(h
                .manager
                .evict_lru_victim(&std::collections::HashSet::from([sender.clone()]), &cancel)
                .await
                .unwrap());
        }
        {
            let mut tree = h.manager.shared.tree.lock().unwrap();
            let node = tree.nodes_by_session.get_mut(&sid).unwrap();
            node.status = status;
            let seq = node.inbox.enqueue(
                protocol::AgentMessageDraft {
                    message_id: id.clone(),
                    sender_session_id: sender.clone(),
                    sender_path: "/root/sender".into(),
                    recipient_session_id: sid.clone(),
                    recipient_path: target.into(),
                    kind: AgentMessageKind::Followup,
                    turn_id: None,
                    status: None,
                    body: "do not run".into(),
                    background_tasks: None,
                    truncated: false,
                },
                DeliveryTiming::Queue,
            );
            node.activity_log.push(
                Some(seq),
                Some(id.clone()),
                "/root/sender",
                AgentMessageKind::Followup,
                None,
                "queued followup",
            );
        }
        h.begin_root_checkpoint(2 + idx as u64);
        let before = h.manager.snapshot(&sid).unwrap();
        if host {
            let host = h.root_handle.subagent_host();
            assert_eq!(
                host.cancel_idle_followups(&h.root_id, &sid).await.unwrap(),
                tools::HostCancelOutcome::Confirmed
            );
            assert_eq!(
                host.cancel_idle_followups(&h.root_id, &sid).await.unwrap(),
                tools::HostCancelOutcome::StaleOrIdle
            );
        } else {
            let result = h
                .manager
                .interrupt_agent(&h.root_id, target, None, &id, &cancel)
                .await
                .unwrap();
            assert_eq!(result.previous_status, status);
            assert_eq!(result.dropped_followups, 1);
            assert_eq!(
                h.manager
                    .interrupt_agent(&h.root_id, target, None, &id, &cancel)
                    .await
                    .unwrap(),
                result
            );
        }
        assert_eq!(h.manager.pending_inbox_len(&sid), 0);
        let after = h.manager.snapshot(&sid).unwrap();
        assert_eq!(after.status, status);
        assert_eq!(before.last_turn_id, after.last_turn_id);
        assert_eq!(before.message, after.message);
        assert_eq!(before.result_truncated, after.result_truncated);
        assert_eq!(after.resident, idx != 3);
        assert!(!h
            .root_handle
            .open_checkpoint_taints()
            .unwrap_or_default()
            .iter()
            .any(|t| matches!(t, chat::rewind::CheckpointTaint::Subagent { .. })));
        assert!(!h.manager.has_open_agents());
        let waited = tokio::time::timeout(
            Duration::from_secs(2),
            h.manager.wait_agent(&sender, Some(1000), &cancel),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            !waited.timed_out
                && waited.message.contains(&id)
                && waited.message.contains("cancelled"),
            "{waited:?}"
        );
        let tree = h.manager.shared.tree.lock().unwrap();
        assert!(!tree.nodes_by_session[&sid]
            .activity_log
            .peek_unobserved()
            .iter()
            .any(|ev| ev.message_id.as_ref() == Some(&id)));
        assert!(!tree.nodes_by_session[&sender].activity_log.has_unobserved());
    }
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_agent_cancels_human_turn_and_rejects_uninjected_correction() {
    let started = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                completed_text_response("ready"),
                ScriptedResponse::Gated {
                    started: started.clone(),
                    release: Arc::new(Notify::new()),
                    events: vec![],
                },
                completed_text_response("resumed"),
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let target = "/root/worker";
    let ctrl = crate::subagents::root_control(&h.manager);
    ctrl.spawn_agent(
        "worker",
        "start".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        Some("u1"),
        "spawn",
        &cancel,
    )
    .await
    .unwrap();
    let sid = h.manager.resolve_target(&h.root_id, target).unwrap();
    wait_for_published_result(&h.manager, &sid, "ready").await;
    let tools::SubagentUserSubmitOutcome::StartedTurn { turn_id } = ctrl
        .submit_subagent_user_message(&h.root_id, &sid, "human turn".into(), vec![], None)
        .await
        .unwrap()
    else {
        panic!("expected a human turn")
    };
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let accepted = notify_on_child_prompt_accept(&h.manager, &sid);
    let correction = ctrl.submit_subagent_user_message(
        &h.root_id,
        &sid,
        "only-this-turn".into(),
        vec![],
        Some(&turn_id),
    );
    let interrupt = async {
        accepted.notified().await;
        ctrl.interrupt_agent(target, Some("u1"), "stop", &cancel)
            .await
    };
    let (submitted, receipt) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(correction, interrupt)
    })
    .await
    .unwrap();
    assert_eq!(
        submitted.unwrap(),
        tools::SubagentUserSubmitOutcome::Rejected("steer cancelled before injection".into())
    );
    assert_eq!(receipt.unwrap().dropped_followups, 0);
    assert_eq!(
        h.manager.snapshot(&sid).unwrap().status,
        AgentStatus::Interrupted
    );
    h.manager.set_child_taint_test_hold(&sid, None);
    ctrl.send_agent_message(
        target,
        "new direction".into(),
        AgentMessageMode::Steer,
        Some("u1"),
        "resume",
        &cancel,
    )
    .await
    .unwrap();
    wait_for_published_result(&h.manager, &sid, "resumed").await;
    let requests = h.child_probes.lock().unwrap()["default"][0].captured_requests();
    assert_eq!(requests.len(), 3);
    assert!(!format!("{:?}", requests[2].items).contains("only-this-turn"));
    h.close().await;
}

async fn hold_child_actor(h: &TreeHarness, sid: &str) -> Arc<Notify> {
    let held = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    h.manager.set_child_taint_test_hold(
        sid,
        Some(crate::session::SubagentTaintTestHold {
            started: held.clone(),
            release: resume.clone(),
        }),
    );
    let (tx, _rx) = tokio::sync::oneshot::channel();
    h.child_handles.lock().unwrap()[sid]
        .command_sender()
        .send(SessionCommand::MarkSubagentTaint {
            reason: "hold".into(),
            rollback: false,
            target_checkpoint: None,
            preserve: None,
            max_epoch: None,
            epoch_out: None,
            respond_to: tx,
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), held.notified())
        .await
        .unwrap();
    resume
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_agent_excludes_delivered_steer_and_preserves_post_cutoff_send() {
    let first = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let second = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                ScriptedResponse::Gated {
                    started: first.clone(),
                    release: release.clone(),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("first", vec![]),
                    }],
                },
                ScriptedResponse::Gated {
                    started: second.clone(),
                    release: Arc::new(Notify::new()),
                    events: vec![],
                },
                completed_text_response("fresh result"),
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let target = "/root/work";
    h.manager
        .spawn_agent(
            &h.root_id,
            "work",
            "initial".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "spawn",
            &cancel,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), first.notified())
        .await
        .unwrap();
    let sid = h.manager.resolve_target(&h.root_id, target).unwrap();
    let delivered = h
        .manager
        .send_agent_message(
            &h.root_id,
            target,
            AgentMessageMode::Steer,
            "already injected".into(),
            Some("u1"),
            "old",
            &cancel,
        )
        .await
        .unwrap();
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), second.notified())
        .await
        .unwrap();
    let probe = h.child_probes.lock().unwrap()["default"][0].clone();
    assert!(format!("{:?}", probe.captured_requests()[1].items).contains(&delivered.message_id));
    h.manager
        .send_agent_message(
            &h.root_id,
            target,
            AgentMessageMode::Queue,
            "obsolete".into(),
            Some("u1"),
            "drop",
            &cancel,
        )
        .await
        .unwrap();

    // Hold the actor after the interrupt has retired old mail, before T1 can settle.
    let resume = hold_child_actor(&h, &sid).await;
    let mgr = h.manager.clone();
    let root = h.root_id.clone();
    let interrupt = tokio::spawn(async move {
        mgr.interrupt_agent(&root, target, Some("u1"), "stop", &CancellationToken::new())
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while h.manager.pending_inbox_len(&sid) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    h.manager
        .send_agent_message(
            &h.root_id,
            target,
            AgentMessageMode::Steer,
            "post cutoff".into(),
            Some("u1"),
            "fresh",
            &cancel,
        )
        .await
        .unwrap();
    h.manager.set_child_taint_test_hold(&sid, None);
    resume.notify_one();
    assert_eq!(interrupt.await.unwrap().unwrap().dropped_followups, 1);
    wait_for_status(&h.manager, &h.root_id, target, AgentStatus::Completed).await;
    let requests = probe.captured_requests();
    assert_eq!(requests.len(), 3);
    let history = format!("{:?}", requests[2].items);
    assert!(
        history.contains("post cutoff")
            && history.contains("already injected")
            && !history.contains("obsolete")
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_agent_counts_only_accepted_followups_during_idle_wake_reservation() {
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![],
        vec![("default", vec![completed_text_response("init")])],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let target = "/root/worker";
    h.manager
        .spawn_agent(
            &h.root_id,
            "worker",
            "start".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some("u1"),
            "spawn",
            &cancel,
        )
        .await
        .unwrap();
    let sid = h.manager.resolve_target(&h.root_id, target).unwrap();
    let initial = wait_for_published_result(&h.manager, &sid, "init").await;
    let gate = SpawnTestGate::new(SpawnPause::BeforeInitialSubmit);
    h.manager.set_test_gate(Some(gate.clone()));
    let mgr = h.manager.clone();
    let root = h.root_id.clone();
    let pending = tokio::spawn(async move {
        mgr.send_agent_message(
            &root,
            target,
            AgentMessageMode::Queue,
            "reservation".into(),
            Some("u1"),
            "reserved",
            &CancellationToken::new(),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .unwrap();
    h.manager.set_test_gate(None);
    let accepted = h
        .manager
        .send_agent_message(
            &h.root_id,
            target,
            AgentMessageMode::Queue,
            "accepted".into(),
            Some("u1"),
            "accepted",
            &cancel,
        )
        .await
        .unwrap();
    let mgr = h.manager.clone();
    let root = h.root_id.clone();
    let stop = tokio::spawn(async move {
        mgr.interrupt_agent(&root, target, Some("u1"), "stop", &CancellationToken::new())
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while h.manager.pending_inbox_len(&sid) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    gate.release.notify_one();
    assert_eq!(stop.await.unwrap().unwrap().dropped_followups, 1);
    assert!(pending.await.unwrap().is_err());
    assert_eq!(
        h.manager.snapshot(&sid).unwrap().last_turn_id,
        initial.last_turn_id
    );
    assert_eq!(
        h.manager.snapshot(&sid).unwrap().status,
        AgentStatus::Completed
    );
    let activity = h
        .manager
        .wait_agent(&h.root_id, Some(1000), &cancel)
        .await
        .unwrap();
    assert_eq!(activity.message.matches(&accepted.message_id).count(), 1);
    assert_eq!(activity.message.matches("cancelled").count(), 1);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_agent_fresh_steer_before_held_human_turn_settles() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("fresh")).await;
    // Hold the tree slot as it would be while a human start awaits ReleaseTurn.
    let generation = h.manager.runtime_gen_for_test(&sid).unwrap();
    let permit = {
        let mut tree = h.manager.shared.tree.lock().unwrap();
        let permit = tree.acquire_execution_permit().unwrap();
        tree.record_turn_started(&sid, generation, "human", None, Some(&permit), None)
            .unwrap();
        assert_eq!(tree.interrupt_followups(&sid, Some("human")).0, 0);
        permit
    };
    h.manager
        .send_agent_message(
            &h.root_id,
            "/root/worker",
            AgentMessageMode::Steer,
            "after stop".into(),
            Some("t1"),
            "fresh",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(h.manager.pending_inbox_len(&sid), 1);
    // Unstarted prompts settle without an inline actor handoff.
    let drainer = super::NodeInboxDrainer::for_session(&h.manager.shared, sid.clone(), generation);
    assert!(drainer
        .on_turn_finished_and_claim_next("human", &crate::TurnOutcome::Cancelled, false, false)
        .is_none());
    drop(permit);
    let result = wait_for_published_result(&h.manager, &sid, "fresh").await;
    assert_eq!(result.task_line.as_deref(), Some("after stop"));
    assert_eq!(h.manager.pending_inbox_len(&sid), 0);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_agent_rolled_back_handoff_notifies_once_and_releases_slot() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("fresh")).await;
    let target = "/root/worker";
    h.manager
        .shared
        .tree
        .lock()
        .unwrap()
        .nodes_by_session
        .get_mut(&h.root_id)
        .unwrap()
        .activity_log
        .claim_new();
    h.manager.enqueue_followup_raw_for_test(
        &sid,
        protocol::AgentMessageDraft {
            message_id: "aborted-handoff".into(),
            sender_session_id: h.root_id.clone(),
            sender_path: "/root".into(),
            recipient_session_id: sid.clone(),
            recipient_path: target.into(),
            kind: AgentMessageKind::Followup,
            turn_id: None,
            status: None,
            body: "never delivered".into(),
            background_tasks: None,
            truncated: false,
        },
    );
    let (_, generation, status, line, pin, wake) = h
        .manager
        .shared
        .tree
        .lock()
        .unwrap()
        .claim_stranded_followup_wakes(None)
        .pop()
        .unwrap();
    let mgr = h.manager.clone();
    let root = h.root_id.clone();
    let stop = tokio::spawn(async move {
        mgr.interrupt_agent(&root, target, Some("t1"), "stop", &CancellationToken::new())
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while h.manager.pending_inbox_len(&sid) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // The actor never accepted DrainAgentInbox. Simulate the dispatcher's failure path.
    super::rollback_handoff_turn(
        &h.manager.shared,
        &sid,
        generation,
        &wake.turn_id,
        status,
        line,
    );
    drop(pin);
    drop(wake.execution_permit);
    assert_eq!(stop.await.unwrap().unwrap().dropped_followups, 1);
    let after = h.manager.snapshot(&sid).unwrap();
    assert_eq!(after.status, AgentStatus::Completed);
    assert_eq!(after.task_line.as_deref(), Some("boot"));
    assert!(!h.manager.has_open_agents());
    let cancel = CancellationToken::new();
    let wait = h
        .manager
        .wait_agent(&h.root_id, Some(1000), &cancel)
        .await
        .unwrap();
    assert_eq!(
        wait.message.matches("aborted-handoff").count(),
        1,
        "{wait:?}"
    );
    assert!(wait.message.contains(&wake.turn_id));
    assert!(wait.message.contains("cancelled"));
    // A duplicate terminal from the same generation cannot deliver a second receipt.
    super::route_turn_terminal_shared(
        &h.manager.shared,
        &sid,
        generation,
        &wake.turn_id,
        protocol::AgentTurnStatus::Interrupted,
        None,
        false,
        None,
        None,
    )
    .await;
    assert!(
        !h.manager.shared.tree.lock().unwrap().nodes_by_session[&h.root_id]
            .activity_log
            .has_unobserved()
    );
    h.manager
        .send_agent_message(
            &h.root_id,
            target,
            AgentMessageMode::Steer,
            "new".into(),
            Some("t1"),
            "again",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_published_result(&h.manager, &sid, "fresh").await;
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_agent_removes_pending_steer_preview_even_after_late_commit() {
    let started = Arc::new(Notify::new());
    let (h, sid) = idle_worker_for_human_start(ScriptedResponse::Gated {
        started: started.clone(),
        release: Arc::new(Notify::new()),
        events: vec![],
    })
    .await;
    let target = "/root/worker";
    let cancel = CancellationToken::new();
    for message in ["active", "preview"] {
        h.manager
            .send_agent_message(
                &h.root_id,
                target,
                AgentMessageMode::Steer,
                message.into(),
                Some("t1"),
                message,
                &cancel,
            )
            .await
            .unwrap();
        if message == "active" {
            tokio::time::timeout(Duration::from_secs(3), started.notified())
                .await
                .unwrap();
        }
        assert_eq!(
            h.manager.snapshot(&sid).unwrap().task_line.as_deref(),
            Some(message)
        );
    }
    let gate = SpawnTestGate::new(SpawnPause::AfterAcceptBeforeCommit);
    h.manager.set_test_gate(Some(gate.clone()));
    let mgr = h.manager.clone();
    let root = h.root_id.clone();
    let late = tokio::spawn(async move {
        mgr.send_agent_message(
            &root,
            target,
            AgentMessageMode::Steer,
            "late".into(),
            Some("t1"),
            "late",
            &CancellationToken::new(),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
        .await
        .unwrap();
    h.manager.set_test_gate(None);
    let result = h
        .manager
        .interrupt_agent(&h.root_id, target, Some("t1"), "stop", &cancel)
        .await
        .unwrap();
    gate.release.notify_one();
    assert!(late.await.unwrap().unwrap().accepted);
    assert_eq!(result.dropped_followups, 2);
    assert_eq!(
        h.manager.snapshot(&sid).unwrap().task_line.as_deref(),
        Some("active")
    );
    assert_eq!(
        h.manager
            .store()
            .read_record(&sid)
            .unwrap()
            .snapshot
            .task_line
            .as_deref(),
        Some("active")
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_race_human_submit_after_interrupt_command() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("must not run")).await;
    let generation = h.manager.runtime_gen_for_test(&sid).unwrap();
    let previous = h.manager.snapshot(&sid).unwrap();
    // Stop between the tree reservation and SubmitSubagentUserPrompt reaching the actor.
    let permit = {
        let mut tree = h.manager.shared.tree.lock().unwrap();
        let permit = Arc::new(tree.acquire_execution_permit().unwrap());
        tree.record_turn_started(
            &sid,
            generation,
            "reserved-human",
            None,
            Some(&permit),
            None,
        )
        .unwrap();
        permit
    };
    let (accept, accept_rx) = tokio::sync::oneshot::channel();
    let mut admission = super::PendingHumanStart {
        shared: &h.manager.shared,
        target_sid: &sid,
        runtime_gen: generation,
        turn_id: "reserved-human",
        prev_status: previous.status,
        prev_task_line: previous.task_line,
        accept_rx,
        accepted: false,
        runtime: tokio::runtime::Handle::current(),
    };
    let (_, running) = super::dispatch_agent_interrupt(
        &h.manager.shared,
        &sid,
        Some(generation),
        Some("reserved-human"),
        true,
    )
    .unwrap()
    .unwrap();
    running.unwrap().ack.await.unwrap();
    let (respond_to, outcome) = tokio::sync::oneshot::channel();
    h.child_handles.lock().unwrap()[&sid]
        .command_sender()
        .send(SessionCommand::SubmitSubagentUserPrompt {
            prompt_id: "reserved-human".into(),
            text: "cancel before submission".into(),
            image_spans: vec![],
            skill: None,
            expected_running_turn_id: None,
            steer_only: false,
            execution_permit: Some(permit),
            accept,
            respond_to,
        })
        .unwrap();
    let receipt = (&mut admission.accept_rx).await.unwrap();
    admission.accepted = receipt.is_ok();
    drop(admission);
    assert!(
        receipt.is_err(),
        "late human turn was accepted: {receipt:?}"
    );
    assert_eq!(outcome.await.unwrap(), crate::TurnOutcome::Cancelled);
    assert_eq!(
        h.manager.snapshot(&sid).unwrap().last_turn_id,
        previous.last_turn_id
    );
    assert!(!h.manager.has_open_agents());
    assert_eq!(
        h.child_probes.lock().unwrap()["default"][0]
            .captured_requests()
            .len(),
        1
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_race_human_interrupt_before_acceptance_restores_draft() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("fresh")).await;
    let hold = crate::session::SubagentAcceptSendHold {
        reached: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
        sent: Arc::new(Notify::new()),
        after_sent: None,
    };
    h.manager.shared.live_handles.lock().unwrap()[&sid]
        .handle
        .as_ref()
        .unwrap()
        .set_subagent_accept_send_hold(Some(hold.clone()));
    let mgr = h.manager.clone();
    let root = h.root_id.clone();
    let child = sid.clone();
    let submit = tokio::spawn(async move {
        mgr.submit_user_message(&root, &child, "withdrawn input".into(), vec![], None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), hold.reached.notified())
        .await
        .unwrap();
    let turn = h.manager.snapshot(&sid).unwrap().active_turn_id.unwrap();
    let mgr = h.manager.clone();
    let root = h.root_id.clone();
    let stop = tokio::spawn(async move {
        mgr.interrupt_agent(
            &root,
            "/root/worker",
            Some("u2"),
            "stop",
            &CancellationToken::new(),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !h
            .manager
            .shared
            .tree
            .lock()
            .unwrap()
            .interrupt_requested(&sid, &turn)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    hold.release.notify_one();
    let receipt = submit.await.unwrap().unwrap();
    assert!(
        matches!(receipt, tools::SubagentUserSubmitOutcome::Rejected(_)),
        "{receipt:?}"
    );
    assert_eq!(stop.await.unwrap().unwrap().dropped_followups, 0);
    assert_eq!(
        h.manager.snapshot(&sid).unwrap().status,
        AgentStatus::Completed
    );
    let cancel = CancellationToken::new();
    h.manager
        .send_agent_message(
            &h.root_id,
            "/root/worker",
            AgentMessageMode::Steer,
            "new direction".into(),
            Some("t1"),
            "fresh",
            &cancel,
        )
        .await
        .unwrap();
    wait_for_published_result(&h.manager, &sid, "fresh").await;
    let requests = h.child_probes.lock().unwrap()["default"][0].captured_requests();
    assert_eq!(requests.len(), 2);
    assert!(!format!("{:?}", requests[1].items).contains("withdrawn input"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_race_completed_turn_chains_fresh_work_without_interrupt_taint() {
    let started = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let h = TreeHarness::new_with_actor_batches(
        2,
        WaitBounds::default(),
        vec![],
        vec![(
            "default",
            vec![vec![
                ScriptedResponse::Gated {
                    started: started.clone(),
                    release: finish.clone(),
                    events: vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("first", vec![]),
                    }],
                },
                completed_text_response("fresh"),
            ]],
        )],
    )
    .await;
    h.begin_root_checkpoint(1);
    let cancel = CancellationToken::new();
    let target = "/root/worker";
    let ctrl = crate::subagents::root_control(&h.manager);
    ctrl.spawn_agent(
        "worker",
        "first".into(),
        None,
        Some(ForkTurns::None),
        None,
        None,
        Some("t1"),
        "spawn",
        &cancel,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    let sid = h.manager.resolve_target(&h.root_id, target).unwrap();
    queue_during_human_start(&h, &sid).await;
    let boundary = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    h.manager.set_child_inject_test_pause(
        &sid,
        Some(crate::session::InjectTestPause {
            after_usage: Some(boundary.clone()),
            resume: resume.clone(),
            after_lease: None,
            after_persist: None,
            after_empty_lease: None,
            after_config_commit: None,
        }),
    );
    finish.notify_one();
    tokio::time::timeout(Duration::from_secs(3), boundary.notified())
        .await
        .unwrap();
    h.begin_root_checkpoint(2);
    let gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    h.manager.set_terminal_route_gate(Some(gate.clone()));
    let mgr = h.manager.clone();
    let root = h.root_id.clone();
    let stop = tokio::spawn(async move {
        mgr.interrupt_agent(&root, target, Some("t2"), "stop", &CancellationToken::new())
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while h.manager.pending_inbox_len(&sid) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // Insert a fresh steer without charging its send to the interrupting checkpoint.
    {
        let mut tree = h.manager.shared.tree.lock().unwrap();
        tree.nodes_by_session.get_mut(&sid).unwrap().inbox.enqueue(
            protocol::AgentMessageDraft {
                message_id: "after-stop".into(),
                sender_session_id: h.root_id.clone(),
                sender_path: "/root".into(),
                recipient_session_id: sid.clone(),
                recipient_path: target.into(),
                kind: AgentMessageKind::Followup,
                turn_id: None,
                status: None,
                body: "new work".into(),
                background_tasks: None,
                truncated: false,
            },
            DeliveryTiming::Steer,
        );
    }
    h.manager.set_child_inject_test_pause(&sid, None);
    resume.notify_one();
    let receipt = tokio::time::timeout(Duration::from_secs(3), stop)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    h.manager.set_terminal_route_gate(None);
    gate.release.notify_waiters();
    assert_eq!(receipt.dropped_followups, 1);
    wait_for_published_result(&h.manager, &sid, "fresh").await;
    assert!(
        h.root_handle
            .open_checkpoint_taints()
            .unwrap_or_default()
            .is_empty(),
        "only the queue was cancelled, T1 completed normally"
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_agent_new_steer_during_claimed_wake_cancellation_is_not_stranded() {
    check_stop_before_dispatch(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_race_host_before_claim_dispatch() {
    check_stop_before_dispatch(true).await;
}

async fn check_stop_before_dispatch(host: bool) {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("fresh")).await;
    let target = "/root/worker";
    let cancel = CancellationToken::new();
    let ctrl = crate::subagents::root_control(&h.manager);
    let prior = h.manager.snapshot(&sid).unwrap();
    // Hold a real claim before its handoff command reaches the actor.
    h.manager.enqueue_followup_raw_for_test(
        &sid,
        protocol::AgentMessageDraft {
            message_id: "old-claim".into(),
            sender_session_id: h.root_id.clone(),
            sender_path: "/root".into(),
            recipient_session_id: sid.clone(),
            recipient_path: target.into(),
            kind: AgentMessageKind::Followup,
            turn_id: None,
            status: None,
            body: "discard claimed".into(),
            background_tasks: None,
            truncated: false,
        },
    );
    let (_, _, _, _, pin, wake) = h
        .manager
        .shared
        .tree
        .lock()
        .unwrap()
        .claim_stranded_followup_wakes(None)
        .pop()
        .unwrap();
    let send_fresh = ctrl.send_agent_message(
        target,
        "new direction".into(),
        AgentMessageMode::Steer,
        Some("u1"),
        "fresh",
        &cancel,
    );
    if host {
        assert_eq!(
            h.manager
                .cancel_agent_turn(&h.root_id, &sid, Some(&wake.turn_id))
                .await
                .unwrap(),
            tools::HostCancelOutcome::Confirmed
        );
        assert_eq!(
            h.manager.snapshot(&sid).unwrap().last_turn_id,
            prior.last_turn_id
        );
        assert!(!h.manager.has_open_agents());
        send_fresh.await.unwrap();
    } else {
        let resume = hold_child_actor(&h, &sid).await;
        let stop_ctrl = ctrl.clone();
        let stop = tokio::spawn(async move {
            stop_ctrl
                .interrupt_agent(target, Some("t1"), "stop", &CancellationToken::new())
                .await
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while h.manager.pending_inbox_len(&sid) != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        send_fresh.await.unwrap();
        assert_eq!(
            h.manager
                .drainer_for_session(&sid)
                .wake_prompt_text(wake.origin_message_id.as_deref()),
            None
        );
        h.manager.set_child_taint_test_hold(&sid, None);
        resume.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(2), stop)
            .await
            .expect("stop must not wait for a handoff that has not been dispatched")
            .unwrap()
            .unwrap();
        assert_eq!(result.dropped_followups, 1);
    }
    let child = h.child_handles.lock().unwrap()[&sid].clone();
    let late = child
        .drain_agent_inbox(
            true,
            Some(wake.turn_id),
            wake.origin_message_id,
            wake.execution_permit,
        )
        .await;
    assert!(
        late.is_err(),
        "cancelled wake must be rejected before PromptStarted: {late:?}"
    );
    wait_for_published_result(&h.manager, &sid, "fresh").await;
    assert_eq!(h.manager.pending_inbox_len(&sid), 0);
    let requests = h.child_probes.lock().unwrap()["default"][0].captured_requests();
    assert_eq!(requests.len(), 2);
    let items = format!("{:?}", requests[1].items);
    assert!(items.contains("new direction") && !items.contains("discard claimed"));
    drop(pin);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_parent_budget() {
    let h = TreeHarness::new(2, WaitBounds::default(), vec![], vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let budget = protocol::ContentBudget::new(256, 128 * 1024);
    let busy = budget.try_reserve(0, 96 * 1024).unwrap();
    let chat = ChatStateHandle::spawn_with_environment_budget(
        dir.path().join("limited-inbox.jsonl"),
        "sys".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let root_gen = {
        let mut handles = h.manager.shared.live_handles.lock().unwrap();
        let live = handles.get_mut(&h.root_id).unwrap();
        live.session_ref.set_chat_for_test(Some(chat.clone()));
        live.runtime_gen
    };
    let output = serde_json::json!({"explanation":"Verified behavior. ".repeat(2_500)}).to_string();
    assert!(output.len() > 32 * 1024 && output.len() < 64 * 1024);
    {
        let mut state = h.manager.shared.tree.lock().unwrap();
        let root = state.nodes_by_session.get_mut(&h.root_id).unwrap();
        for (id, kind, body) in [
            (
                "turn-result:child-1:review-turn",
                AgentMessageKind::TurnResult,
                output,
            ),
            (
                "next-note",
                AgentMessageKind::Message,
                "The tests are ready.".into(),
            ),
        ] {
            let is_result = kind == AgentMessageKind::TurnResult;
            root.inbox.enqueue(
                protocol::AgentMessageDraft {
                    message_id: id.into(),
                    sender_session_id: "child-1".into(),
                    sender_path: "/root/reviewer".into(),
                    recipient_session_id: h.root_id.clone(),
                    recipient_path: "/root".into(),
                    kind,
                    turn_id: is_result.then(|| "review-turn".to_owned()),
                    status: is_result.then_some(protocol::AgentTurnStatus::Completed),
                    body,
                    background_tasks: is_result.then(|| {
                        serde_json::from_value(serde_json::json!({
                            "owner_agent_path":"/root/reviewer","reason":"missing_report"
                        }))
                        .unwrap()
                    }),
                    truncated: false,
                },
                DeliveryTiming::Note,
            );
        }
    }
    let drainer =
        super::NodeInboxDrainer::for_session(&h.manager.shared, h.root_id.clone(), root_gen);
    assert_eq!(drainer.drain_ready(false, false, "").await.unwrap(), 2);
    // History fits, but the independent model request and history snapshot do not.
    let used = budget.snapshot();
    let rest = budget.try_reserve(0, used.max_bytes - used.bytes).unwrap();
    let scope =
        protocol::ProviderScope::new(protocol::ApiBackend::ChatCompletions, "test", "model");
    assert!(matches!(
        chat.build_request(vec![], scope.clone()).await,
        Err(chat::ChatError::ContentBudgetExceeded)
    ));
    assert_eq!(chat.pending_results().await.unwrap().len(), 1);
    drop(rest);
    drop(busy);
    let request = chat.build_request(vec![], scope).await.unwrap();
    assert!(request.request.items.iter().any(
        |item| matches!(item,ConversationItem::AgentMessage(msg) if msg.background_tasks.is_some())
    ));
    drop(request);
    let history = chat.items().await.unwrap();
    assert!(history.iter().any(|item| matches!(
        item, ConversationItem::AgentMessage(msg) if msg.message_id == "turn-result:child-1:review-turn"
            && msg.status == Some(protocol::AgentTurnStatus::Completed) && msg.truncated
            && msg.background_tasks.is_some() && !msg.body.is_empty()
    )));
    assert!(history.iter().any(|item| matches!(
        item, ConversationItem::AgentMessage(msg) if msg.message_id == "next-note"
    )));
    assert_eq!(drainer.drain_ready(false, false, "").await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_parent_budget_blocked_json_and_release() {
    blocked_json_and_release(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_parent_budget_blocked_json_after_interrupted_drain() {
    blocked_json_and_release(true).await;
}

async fn blocked_json_and_release(interrupt: bool) {
    let h = TreeHarness::new(2, WaitBounds::default(), vec![], vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let budget = protocol::ContentBudget::new(256, 128 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        dir.path().join("limited.jsonl"),
        "sys".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let generation = {
        let mut handles = h.manager.shared.live_handles.lock().unwrap();
        let live = handles.get_mut(&h.root_id).unwrap();
        live.session_ref.set_chat_for_test(Some(chat.clone()));
        live.runtime_gen
    };
    let reserve = budget.try_reserve(0, 106 * 1024).unwrap();
    let draft:protocol::AgentMessageDraft=serde_json::from_value(serde_json::json!({
        "message_id":"turn-result:c:t","sender_session_id":"c","sender_path":"/root/child",
        "recipient_session_id":h.root_id,"recipient_path":"/root","kind":"turn_result","turn_id":"t","status":"completed",
        "body":serde_json::json!({"text":"中\"".repeat(4000)}).to_string(),
        "background_tasks":{"owner_agent_path":"/root/child","reason":"missing_report"}
    })).unwrap();
    let original = {
        let mut tree = h.manager.shared.tree.lock().unwrap();
        let inbox = &mut tree.nodes_by_session.get_mut(&h.root_id).unwrap().inbox;
        let seq = inbox.reserve_seq();
        let mail = super::PendingResultMail::new(uuid::Uuid::now_v7(), seq, draft.clone(), true);
        inbox.accept_mail(mail.clone(), false);
        let mut note = draft.clone();
        note.kind = AgentMessageKind::Message;
        note.message_id = "note".into();
        note.status = None;
        note.turn_id = None;
        note.background_tasks = None;
        note.body = "later".into();
        inbox.enqueue(note, DeliveryTiming::Note);
        mail
    };
    let drainer =
        super::NodeInboxDrainer::for_session(&h.manager.shared, h.root_id.clone(), generation);
    assert_eq!(drainer.drain_ready(false, false, "").await.unwrap(), 1);
    assert_eq!(drainer.drain_ready(false, false, "").await.unwrap(), 0);
    let held = h.manager.shared.store.pending_mail().unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].identity, original.identity);
    assert_eq!(held[0].original, draft);
    assert!(held[0].diagnosed);
    assert_eq!(held[0].phase, super::MailPhase::BudgetBlocked);
    let events = h.manager.shared.tree.lock().unwrap().nodes_by_session[&h.root_id]
        .activity_log
        .peek_unobserved();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.message_id.as_deref() == Some("delivery-error:c:t"))
            .count(),
        1
    );
    assert!(chat.pending_results().await.unwrap().is_empty());
    if interrupt {
        let turn = "interrupted-parent";
        {
            let mut tree = h.manager.shared.tree.lock().unwrap();
            tree.record_turn_started(&h.root_id, generation, turn, None, None, None)
                .unwrap();
            tree.interrupt_followups(&h.root_id, Some(turn));
            assert!(tree.interrupt_requested(&h.root_id, turn));
        }
        assert_eq!(drainer.drain_ready(true, false, turn).await.unwrap(), 0);
        assert_eq!(h.manager.shared.store.pending_mail().unwrap(), held);
    }
    // Budget relief alone must deliver the parked report, without a new turn.
    drop(reserve);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !h.manager.shared.store.pending_mail().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let (a, b) = tokio::join!(
        drainer.drain_ready(false, false, ""),
        drainer.drain_ready(false, false, "")
    );
    assert_eq!((a.unwrap(), b.unwrap()), (0, 0));
    let pending = chat.pending_results().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0], draft.into_item(pending[0].notice_seq));
    assert_eq!(
        chat.items()
            .await
            .unwrap()
            .iter()
            .filter(|i| matches!(i, ConversationItem::AgentMessage(_)))
            .count(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_reloaded_child_quarantine_reaches_root_once() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("unused")).await;
    let mut root = h.root_handle.subscribe().unwrap();
    let cancel = CancellationToken::new();
    assert!(h
        .manager
        .evict_lru_victim(&Default::default(), &cancel)
        .await
        .unwrap());
    let path = h.manager.snapshot(&sid).unwrap().session_path.unwrap();
    let mut record =
        crate::session::tasks::tests::dummy_snapshot("b-secret", tools::TerminationReason::Unknown);
    record.owner_session_id = Some("untrusted".into());
    record.owner_agent_path = Some("/root/untrusted".into());
    record.command = "secret".into();
    std::fs::write(
        tools::tasks_meta_path_for(std::path::Path::new(&path)),
        serde_json::to_vec(&[record]).unwrap(),
    )
    .unwrap();
    drop(
        h.manager
            .ensure_resident_and_pinned_for_test(&sid, &cancel)
            .await
            .unwrap(),
    );
    // Commands are handled only after recovery, so the root queue now
    // contains every warning for this load even on slow builders.
    let (tx, rx) = tokio::sync::oneshot::channel();
    h.child_handles.lock().unwrap()[&sid]
        .command_sender()
        .send(SessionCommand::GetItems { respond_to: tx })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let mut warnings = Vec::new();
    while let Ok(ev) = root.try_recv() {
        if let crate::SessionEvent::Notice { text } = ev {
            if text.contains("quarantined") {
                warnings.push(text);
            }
        }
        root.finish_write();
    }
    assert_eq!(warnings.len(), 1);
    let text = &warnings[0];
    assert!(
        text.contains("/root/worker quarantined 1 background task ") && text.contains("/tasks")
    );
    assert!(!text.contains("secret") && !text.contains("untrusted"));
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_mail_identity_terminal_race_and_reboot() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("unused")).await;
    let generation = h.manager.runtime_gen_for_test(&sid).unwrap();
    let root = &h.root_id;
    let manager = &h.manager;
    manager
        .drainer_for_session(root)
        .drain_ready(false, false, "")
        .await
        .unwrap();
    manager.record_root_status(AgentStatus::Running);
    let turn = "review";
    let status = protocol::AgentTurnStatus::Completed;
    {
        let mut tree = manager.shared.tree.lock().unwrap();
        tree.record_turn_started(&sid, generation, turn, Some(root.clone()), None, None)
            .unwrap();
    }
    let report: protocol::BackgroundTaskReport = serde_json::from_value(
        serde_json::json!({"owner_agent_path":"/root/worker","reason":"missing_report"}),
    )
    .unwrap();
    let output = super::resolve_terminal_output(status, "original".into(), false, None);
    let store = &manager.shared.store;
    let marks = store.directory().join("inbox-sequences.json");
    let old_marks = marks.with_extension("saved");
    std::fs::rename(&marks, &old_marks).unwrap();
    std::fs::create_dir(&marks).unwrap();
    let (first, saved) = super::journal_terminal(
        &manager.shared,
        &sid,
        generation,
        turn,
        &output,
        false,
        Some(report.clone()),
    )
    .unwrap();
    assert!(!saved);
    std::fs::remove_dir(&marks).unwrap();
    std::fs::rename(&old_marks, &marks).unwrap();
    let (second, saved) = super::journal_terminal(
        &manager.shared,
        &sid,
        generation,
        turn,
        &output,
        false,
        None,
    )
    .unwrap();
    assert_eq!(first, second);
    assert!(
        saved,
        "the recovered journal must persist the original reservation"
    );
    assert_eq!(store.pending_mail().unwrap(), std::slice::from_ref(&first));
    assert_eq!(
        store.mail_high_water().unwrap()[root],
        first.identity.inbox_seq
    );
    let (_, ()) = tokio::join!(
        manager.route_turn_terminal_with_report(
            &sid,
            generation,
            turn,
            status,
            Some("later".into()),
            false,
            None,
            Some(report)
        ),
        manager.route_turn_terminal(
            &sid,
            generation,
            turn,
            status,
            Some("another".into()),
            false,
            None
        )
    );
    {
        let tree = manager.shared.tree.lock().unwrap();
        let node = &tree.nodes_by_session[root];
        assert_eq!(node.inbox.reports.len(), 1);
        assert_eq!(node.inbox.reports[&first.identity.inbox_seq], first);
        assert_eq!(
            node.activity_log
                .peek_unobserved()
                .iter()
                .filter(|e| e.turn_id.as_deref() == Some(turn))
                .count(),
            1
        );
    }
    assert_eq!(store.pending_mail().unwrap(), std::slice::from_ref(&first));
    let persisted = store.read_record(&sid).unwrap();
    assert_eq!(
        persisted.last_turn_background_report,
        first.original.background_tasks
    );
    let reboot = h.reboot_manager().await;
    assert_eq!(
        reboot.last_turn_background_report("/root/worker", &sid, turn),
        first.original.background_tasks
    );
    assert!(reboot
        .last_turn_background_report("/root/other", &sid, turn)
        .is_none());
    let drainer = reboot.drainer_for_session(root);
    drainer.retry_reports().await;
    let items = h.root_handle.items().await.unwrap();
    assert_eq!(items.iter().filter(|i|matches!(i,ConversationItem::AgentMessage(m) if m.message_id==first.identity.message_id && m.body=="original" && m.background_tasks==first.original.background_tasks)).count(),1);
    assert!(store.pending_mail().unwrap().is_empty());
    let mut replay = first.clone();
    replay.phase = super::MailPhase::AwaitingHistory;
    replay.selected = Some(first.original.clone());
    store.save_mail(&replay).unwrap();
    let recovered = h.reboot_manager().await;
    recovered.drainer_for_session(root).retry_reports().await;
    assert!(store.pending_mail().unwrap().is_empty());
    {
        let mut tree = recovered.shared.tree.lock().unwrap();
        let node = tree.nodes_by_session.get_mut(root).unwrap();
        assert!(node.inbox.reserve_seq() > first.identity.inbox_seq);
        assert!(node
            .activity_log
            .peek_unobserved()
            .iter()
            .all(|e| e.turn_id.as_deref() != Some(turn)));
    }
    assert_eq!(h.root_handle.items().await.unwrap().iter().filter(|i|matches!(i,ConversationItem::AgentMessage(m) if m.message_id==first.identity.message_id)).count(),1);
    manager.shutdown_descendants().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_parent_budget_minimum_and_failed_delete() {
    let h = TreeHarness::new(2, WaitBounds::default(), vec![], vec![]).await;
    let dir = tempfile::tempdir().unwrap();
    let budget = protocol::ContentBudget::new(256, 128 * 1024);
    let chat = ChatStateHandle::spawn_with_environment_budget(
        dir.path().join("report.jsonl"),
        "sys".into(),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let shared = &h.manager.shared;
    shared
        .live_handles
        .lock()
        .unwrap()
        .get_mut(&h.root_id)
        .unwrap()
        .session_ref
        .set_chat_for_test(Some(chat.clone()));
    let usage = budget.snapshot();
    let reserved = budget
        .try_reserve(0, usage.max_bytes - usage.bytes)
        .unwrap();
    let draft:protocol::AgentMessageDraft=serde_json::from_value(serde_json::json!({
        "message_id":"turn-result:c:min","sender_session_id":"c","sender_path":format!("/root/{}","中<&".repeat(100)),
        "recipient_session_id":h.root_id,"recipient_path":"/root","kind":"turn_result","turn_id":"min","status":"errored",
        "body":"","background_tasks":{"owner_agent_path":format!("/root/{}","中<&".repeat(100)),"reason":"missing_report","unresolved":[{"task_id":"b-42","status":"running"}]}
    })).unwrap();
    {
        let mut tree = shared.tree.lock().unwrap();
        tree.nodes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .inbox
            .enqueue(draft.clone(), DeliveryTiming::Note);
    }
    let drainer = h.manager.drainer_for_session(&h.root_id);
    assert_eq!(drainer.drain_ready(false, false, "").await.unwrap(), 0);
    let mail = shared.store.pending_mail().unwrap().pop().unwrap();
    assert_eq!(mail.original, draft);
    assert_eq!(mail.phase, super::MailPhase::BudgetBlocked);
    assert_eq!(h.manager.pending_inbox_len(&h.root_id), 0);
    drop(reserved);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !shared.store.pending_mail().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let rows = chat.pending_results().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0], draft.into_item(rows[0].notice_seq));
    // The unlink is visible before directory sync and cleanup bookkeeping.
    // Cross the recipient drain lock before injecting a separate deletion failure.
    assert_eq!(drainer.drain_ready(false, false, "").await.unwrap(), 0);
    let id = mail.identity.uuid;
    let path = shared.store.directory().join(format!("pending-{id}.mail"));
    std::fs::create_dir(&path).unwrap();
    super::retire_mail(shared, &h.root_id, id);
    assert!(shared.tree.lock().unwrap().nodes_by_session[&h.root_id]
        .inbox
        .cleanup
        .contains(&id));
    std::fs::remove_dir(&path).unwrap();
    shared.store.save_mail(&mail).unwrap();
    drainer.retry_reports().await;
    assert!(shared.store.pending_mail().unwrap().is_empty());
    assert_eq!(chat.pending_results().await.unwrap(), rows);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_guidance_handoff_persists_frozen_report_without_parent_mail() {
    use crate::{FrozenTurn, TurnKey, TurnOutcome};
    let (h, sid) = idle_worker_for_human_start(completed_text_response("unused")).await;
    let manager = &h.manager;
    let drainer = manager.drainer_for_session(&sid);
    let generation = drainer.runtime_generation();
    let turn = "denied";
    let permit = {
        let mut tree = manager.shared.tree.lock().unwrap();
        let permit = tree.acquire_execution_permit().unwrap();
        tree.record_turn_started(&sid, generation, turn, None, Some(&permit), None)
            .unwrap();
        permit
    };
    let report = protocol::BackgroundTaskReport {
        owner_agent_path: "/root/worker".into(),
        reason: Some(protocol::BackgroundReportReason::DeliveryError),
        ..Default::default()
    };
    drainer.finalize_background_turn(
        Arc::new(FrozenTurn {
            key: TurnKey {
                prompt_id: turn.into(),
                generation: 1,
            },
            candidate: TurnOutcome::PermissionDenied,
            report: Some(Arc::new(report.clone())),
            original_stop: None,
            vetoed_through: None,
        }),
        TurnOutcome::PermissionDenied,
    );
    let super::GuidanceHandoff::Handoff(next) = drainer.on_turn_denied_with_guidance(turn) else {
        panic!("missing handoff")
    };
    let record = manager.shared.store.read_record(&sid).unwrap();
    assert_eq!(record.last_turn_id.as_deref(), Some(turn));
    assert_eq!(record.status, AgentStatus::Running);
    assert_eq!(record.last_turn_background_report.as_ref(), Some(&report));
    assert!(!manager
        .shared
        .store
        .pending_mail()
        .unwrap()
        .iter()
        .any(|mail| mail.original.turn_id.as_deref() == Some(turn)));
    drop(permit);
    drainer.on_turn_finished_and_claim_next(&next.turn_id, &TurnOutcome::Cancelled, false, true);
    manager.shutdown_descendants().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_finalize_once_role_and_queued_successor() {
    use crate::{FrozenTurn, TurnKey, TurnOutcome};
    let (h, sid) = idle_worker_for_human_start(completed_text_response("unused")).await;
    let manager = &h.manager;
    let root = &h.root_id;
    manager
        .drainer_for_session(root)
        .drain_ready(false, false, "")
        .await
        .unwrap();
    manager.record_root_status(AgentStatus::Running);
    let drainer = manager.drainer_for_session(&sid);
    let slot = AgentInboxDrainerSlot::default();
    slot.bind(drainer);
    let generation = slot.runtime_generation();
    let turn = "t1";
    let permit = {
        let mut tree = manager.shared.tree.lock().unwrap();
        let permit = tree.acquire_execution_permit().unwrap();
        tree.record_turn_started(
            &sid,
            generation,
            turn,
            Some(root.clone()),
            Some(&permit),
            None,
        )
        .unwrap();
        let node = tree.nodes_by_session.get_mut(&sid).unwrap();
        node.creation_config.as_mut().unwrap().output=Some(agent::RoleOutputSchema::from_json(serde_json::json!({"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false})).unwrap());
        permit
    };
    let probe = || {
        let mut result = None;
        assert!(slot.with_turn_input(turn, &mut |p| result = Some(p)));
        result.unwrap()
    };
    let enqueue = |id: &str, timing| {
        let mut tree = manager.shared.tree.lock().unwrap();
        let node = tree.nodes_by_session.get_mut(&sid).unwrap();
        node.inbox.enqueue(
            protocol::AgentMessageDraft {
                sender_session_id: root.clone(),
                sender_path: "/root".into(),
                recipient_session_id: sid.clone(),
                recipient_path: node.canonical_path.clone(),
                message_id: id.into(),
                kind: if timing == DeliveryTiming::Note {
                    AgentMessageKind::Message
                } else {
                    AgentMessageKind::Followup
                },
                turn_id: None,
                status: None,
                body: id.into(),
                truncated: false,
                background_tasks: None,
            },
            timing,
        )
    };
    let initial = probe();
    assert_eq!(probe(), initial);
    enqueue("note", DeliveryTiming::Note);
    enqueue("t2", DeliveryTiming::Queue);
    assert!(!probe().steer);
    let seq = enqueue("active", DeliveryTiming::Steer);
    assert!(probe().steer);
    assert_ne!(probe().version, initial.version);
    {
        let mut tree = manager.shared.tree.lock().unwrap();
        assert_eq!(tree.active_turn_count(), 1);
        tree.nodes_by_session
            .get_mut(&sid)
            .unwrap()
            .inbox
            .commit_delivered(&[seq]);
    }
    let report = protocol::BackgroundTaskReport {
        owner_agent_path: initial.owner,
        reason: Some(protocol::BackgroundReportReason::DeliveryError),
        ..Default::default()
    };
    let candidate = TurnOutcome::Completed {
        final_text: "not JSON".into(),
    };
    let frozen = Arc::new(FrozenTurn {
        key: TurnKey {
            prompt_id: turn.into(),
            generation: 3,
        },
        candidate: candidate.clone(),
        report: Some(Arc::new(report.clone())),
        original_stop: None,
        vetoed_through: Some(1),
    });
    let settled = slot.finalize_background_turn(frozen.clone(), candidate.clone());
    assert!(
        matches!(&settled.outcome,TurnOutcome::Error{message} if message.contains("Structured output validation failed"))
    );
    assert!(Arc::ptr_eq(
        &settled,
        &slot.finalize_background_turn(frozen, candidate)
    ));
    assert_eq!(manager.shared.tree.lock().unwrap().active_turn_count(), 1);
    let next = slot
        .on_turn_finished_and_claim_next(turn, &settled.outcome, true, false)
        .unwrap();
    let handoff = manager.shared.store.read_record(&sid).unwrap();
    assert_eq!(handoff.status, AgentStatus::Running);
    assert_eq!(handoff.last_turn_id.as_deref(), Some(turn));
    assert_eq!(handoff.last_turn_background_report.as_ref(), Some(&report));
    manager
        .route_turn_terminal(
            &sid,
            generation,
            turn,
            protocol::AgentTurnStatus::Completed,
            Some("stale preview".into()),
            false,
            Some("stale".into()),
        )
        .await;
    {
        let tree = manager.shared.tree.lock().unwrap();
        let node = &tree.nodes_by_session[root];
        let mail = node
            .inbox
            .reports
            .values()
            .find(|m| m.original.turn_id.as_deref() == Some(turn))
            .unwrap();
        assert_eq!(mail.original.background_tasks.as_ref(), Some(&report));
        assert_eq!(
            mail.original.status,
            Some(protocol::AgentTurnStatus::Errored)
        );
        assert!(mail
            .original
            .body
            .contains("Structured output validation failed"));
        assert_eq!(
            node.activity_log
                .peek_unobserved()
                .iter()
                .filter(|e| e.turn_id.as_deref() == Some(turn))
                .count(),
            1
        );
        assert_eq!(tree.nodes_by_session[&sid].status, AgentStatus::Running);
        assert_eq!(tree.active_turn_count(), 1);
        assert!(tree.finalized_turn(&sid, generation, turn).is_none());
        assert_eq!(
            tree.runtimes_by_session[&sid].active_turn_id.as_deref(),
            Some(next.turn_id.as_str())
        );
    }
    let reboot = h.reboot_manager().await;
    assert_eq!(
        reboot
            .last_turn_background_report("/root/worker", &sid, turn)
            .as_ref(),
        Some(&report)
    );
    assert!(reboot
        .last_turn_background_report("/root/worker", &sid, &next.turn_id)
        .is_none());
    drop(permit);
    slot.on_turn_finished_and_claim_next(&next.turn_id, &TurnOutcome::Cancelled, false, true);
    manager.shutdown_descendants().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_finalize_once_plain_preview_waits_for_inbox() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("unused")).await;
    let manager = &h.manager;
    let generation = manager.runtime_gen_for_test(&sid).unwrap();
    let drainer = manager.drainer_for_session(&sid);
    let turn = "plain";
    manager
        .shared
        .tree
        .lock()
        .unwrap()
        .record_turn_started(&sid, generation, turn, Some(h.root_id.clone()), None, None)
        .unwrap();
    let gate = SpawnTestGate::new(SpawnPause::BeforeListMerge);
    manager.set_terminal_route_gate(Some(gate.clone()));
    let outcome = crate::TurnOutcome::Completed {
        final_text: "full reply".into(),
    };
    let frozen = Arc::new(crate::FrozenTurn {
        key: crate::TurnKey {
            prompt_id: turn.into(),
            generation: 2,
        },
        candidate: outcome.clone(),
        report: None,
        original_stop: None,
        vetoed_through: None,
    });
    let settled = drainer.finalize_background_turn(frozen, outcome);
    drainer.on_turn_finished_and_claim_next(turn, &settled.outcome, false, false);
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let snapshot = manager.snapshot(&sid).unwrap();
    manager.set_terminal_route_gate(None);
    gate.release.notify_waiters();
    assert_ne!(snapshot.message.as_deref(), Some("full reply"));
    wait_for_published_result(manager, &sid, "full reply").await;
    manager.shutdown_descendants().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bg_contract_abnormal_exit_inbox_guard_survives_interrupt_only_for_original_runtime() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("unused")).await;
    let manager = &h.manager;
    let slot = AgentInboxDrainerSlot::default();
    slot.bind(manager.drainer_for_session(&sid));
    let generation = slot.runtime_generation();
    let turn = "failed-worker";
    let permit = {
        let mut tree = manager.shared.tree.lock().unwrap();
        let permit = tree.acquire_execution_permit().unwrap();
        tree.record_turn_started(
            &sid,
            generation,
            turn,
            Some(h.root_id.clone()),
            Some(&permit),
            None,
        )
        .unwrap();
        tree.interrupt_followups(&sid, Some(turn));
        permit
    };
    assert!(!slot.with_turn_input(turn, &mut |_| panic!("cancelled worker admitted input")));
    let gate = std::sync::Barrier::new(2);
    let mut version = None;
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            gate.wait();
            // Admission cannot get between checking the version and freezing.
            let blocked = manager.shared.tree.try_lock().is_err();
            gate.wait();
            let mut tree = manager.shared.tree.lock().unwrap();
            let node = tree.nodes_by_session.get_mut(&sid).unwrap();
            node.inbox.enqueue(
                protocol::AgentMessageDraft {
                    message_id: "later".into(),
                    sender_session_id: h.root_id.clone(),
                    sender_path: "/root".into(),
                    recipient_session_id: sid.clone(),
                    recipient_path: node.canonical_path.clone(),
                    kind: AgentMessageKind::Followup,
                    turn_id: None,
                    status: None,
                    body: "later".into(),
                    truncated: false,
                    background_tasks: None,
                },
                DeliveryTiming::Steer,
            );
            blocked
        });
        let visited = slot.with_turn_exit(turn, &mut |p| {
            gate.wait();
            version = Some(p);
            gate.wait();
        });
        if !visited {
            gate.wait();
            gate.wait();
        }
        assert!(writer.join().unwrap());
        assert!(visited);
    });
    let before = version.unwrap();
    assert_eq!(before.generation, generation);
    assert!(!before.steer);
    assert!(slot.with_turn_exit(turn, &mut |p| {
        assert!(p.steer);
        assert_ne!(p.version, before.version);
    }));
    assert!(!slot.with_turn_exit("other", &mut |_| panic!("wrong turn")));
    let stale = super::NodeInboxDrainer::for_session(&manager.shared, sid.clone(), generation - 1);
    assert!(!stale.with_turn_exit(turn, &mut |_| panic!("wrong generation")));
    assert_eq!(manager.shared.tree.lock().unwrap().active_turn_count(), 1);
    slot.on_turn_finished_and_claim_next(turn, &crate::TurnOutcome::Cancelled, false, true);
    drop(permit);
    manager.shutdown_descendants().await.unwrap();
}

#[test]
fn bg_contract_invalidated_report_late_stream() {
    let mut state = super::EventTurnState {
        invalidated: Some(("old".to_string(), 2)),
        ..Default::default()
    };
    state.on_text_delta("已修复");
    assert_eq!(
        state.resolve_turn_capture("old", false),
        (String::new(), None)
    );
    state.on_prompt_started();
    state.on_text_delta("new");
    assert_eq!(
        state.resolve_turn_capture("old", true),
        (String::new(), None)
    );
    assert_eq!(
        state.resolve_turn_capture("next", false).1.as_deref(),
        Some("new")
    );
}

#[tokio::test]
async fn bg_p0_parent_wait_keeps_child_exit_unobserved() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("unexpected wake")).await;
    let manager = &h.manager;
    let turn = manager.snapshot(&sid).unwrap().last_turn_id.unwrap();
    let tasks = manager.shared.live_handles.lock().unwrap()[&sid]
        .handle
        .as_ref()
        .unwrap()
        .tasks()
        .unwrap();
    let id = tasks.register_reserved(
        tasks.reserve_capacity().unwrap(),
        "verify".into(),
        1,
        Default::default(),
        None,
    );
    assert!(manager
        .running_descendant_task_ids()
        .contains(&(sid.clone(), id.clone())));
    tasks
        .commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None)
        .unwrap();

    // Consume the published result and the parent's wait cursor. Neither can
    // discharge an ordinary task that terminated in the idle child's registry.
    let waited = manager
        .wait_agent(&h.root_id, Some(1000), &CancellationToken::new())
        .await
        .unwrap();
    assert!(
        !waited.timed_out && waited.message.contains("/root/worker"),
        "{waited:?}"
    );
    manager
        .drainer_for_session(&h.root_id)
        .drain_ready(false, false, "")
        .await
        .unwrap();
    let listed = manager.list_tree_tasks().await.unwrap();
    let [entry] = listed.as_slice() else {
        panic!("{listed:?}")
    };
    assert_eq!(entry.id, id);
    assert_eq!(entry.owner_session_id.as_ref(), Some(&sid));
    assert_eq!(entry.owner_agent_path.as_deref(), Some("/root/worker"));
    assert_eq!(
        entry.confirmed_termination(),
        Some(&tools::TerminationReason::Exited(7))
    );
    assert!(entry.delivery.is_none());
    let child = manager.snapshot(&sid).unwrap();
    assert_eq!(child.last_turn_id, Some(turn));
    assert!(child.active_turn_id.is_none());
    let record = tasks.record_snapshot(&id).unwrap();
    assert!(record.delivery.is_none() && record.needs_model_delivery);
    manager.shutdown_descendants().await.unwrap();
}

#[test]
fn bg_p1_b04_receiver_requires_callable_builtin_management() {
    let snapshot = tools::ToolBridge::mvp().snapshot();
    let declared = |names: &[&str]| {
        snapshot.with_inherited_declared_names(Some(names.iter().map(|s| s.to_string()).collect()))
    };
    for names in [
        vec!["get_task_output", "kill_task"],
        vec!["tool_search", "tool_call"],
        vec!["get_task_output", "tool_search", "tool_call"],
    ] {
        assert!(
            super::task_management_available(&declared(&names)),
            "{names:?}"
        );
    }
    for names in [
        vec!["tool_search"],
        vec!["tool_call"],
        vec!["kill_task"],
        vec!["get_task_output"],
    ] {
        assert!(
            !super::task_management_available(&declared(&names)),
            "{names:?}"
        );
    }
    for missing in ["kill_task", "get_task_output", "tool_search", "tool_call"] {
        let restricted = tools::ToolBridge::mvp()
            .with_inherited_declared_names(Some(["tool_search".into(), "tool_call".into()].into()))
            .with_tool_scope(tools::ToolScope::Exclude([missing.into()].into()));
        assert!(
            !super::task_management_available(&restricted.snapshot()),
            "{missing}"
        );

        // The tool name and schema stay byte-identical. Neither external
        // provenance nor a non-builtin access route can receive ownership.
        let mut alias = snapshot.get(missing).unwrap();
        alias.origin = tools::ToolOrigin::Mcp {
            server: "other".into(),
            tool: missing.into(),
            config_fingerprint: String::new(),
        };
        assert!(!super::builtin_registration(alias.clone()));
        alias.origin = tools::ToolOrigin::Builtin;
        alias.access = tools::RegistrationAccess::Mcp;
        assert!(!super::builtin_registration(alias));
    }
}

#[tokio::test]
async fn bg_p1_b04_receiver_rechecks_workspace_runtime_scope_and_wake_claim() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("unused")).await;
    let manager = &h.manager;
    let shared = &manager.shared;
    let tasks = h.child_handles.lock().unwrap()[&sid]
        .bridge()
        .unwrap()
        .tasks
        .clone();
    let (from, to) = shared.service_pair(&sid).unwrap();
    assert_eq!(from.session_id, sid);
    assert_eq!(to.session_id, h.root_id);
    assert_eq!(tasks.service_context("valid result").unwrap().1, from);
    assert_eq!(tasks.fallback_context().unwrap().1, from);
    {
        let mut tree = shared.tree.lock().unwrap();
        let child = tree.nodes_by_session.get_mut(&sid).unwrap();
        child.creation_config.as_mut().unwrap().output = Some(agent::RoleOutputSchema::from_json(
            serde_json::json!({"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false})
        ).unwrap());
    }
    assert!(tasks.service_context("invalid").is_none());
    assert!(tasks.service_context(r#"{"ok":true}"#).is_some());
    assert!(tasks.fallback_context().is_some());
    let root = h.root_handle.tool_bridge().unwrap();
    let names = root.snapshot().inherited_declared_names().cloned();
    root.set_inherited_declared_names(Some(["get_task_output".into()].into()));
    assert!(tasks.fallback_context().is_none());
    root.set_inherited_declared_names(names);

    {
        let mut tree = shared.tree.lock().unwrap();
        tree.runtimes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .mark_stopping();
    }
    assert!(tasks.service_context("result").is_none());
    assert!(tasks.fallback_context().is_none());
    let original = {
        let mut tree = shared.tree.lock().unwrap();
        tree.runtimes_by_session
            .get_mut(&h.root_id)
            .unwrap()
            .stopping = false;
        let child = tree.nodes_by_session.get_mut(&sid).unwrap();
        let cwd = &mut child.creation_config.as_mut().unwrap().cwd;
        std::mem::replace(cwd, h._dir.path().join("isolated-child"))
    };
    assert!(tasks.fallback_context().is_none());
    {
        let mut tree = shared.tree.lock().unwrap();
        tree.nodes_by_session
            .get_mut(&sid)
            .unwrap()
            .creation_config
            .as_mut()
            .unwrap()
            .cwd = original;
        tree.runtimes_by_session.get_mut(&sid).unwrap().runtime_gen += 1;
    }
    assert!(tasks.fallback_context().is_none());
    shared
        .tree
        .lock()
        .unwrap()
        .runtimes_by_session
        .get_mut(&sid)
        .unwrap()
        .runtime_gen = from.generation;
    assert_eq!(tasks.fallback_context().unwrap().1, from);

    let drainer = manager.drainer_for_session(&sid);
    let permit = drainer.claim_background_wake("wake").unwrap().unwrap();
    assert!(drainer.with_turn_input("wake", &mut |probe| {
        assert_eq!(probe.receiver.as_ref(), Some(&to));
    }));
    assert!(drainer.claim_background_wake("duplicate").is_err());
    drainer.on_turn_finished_and_claim_next("wake", &crate::TurnOutcome::Cancelled, false, true);
    drop(permit);
    assert_eq!(shared.tree.lock().unwrap().active_turn_count(), 0);
    assert!(manager
        .terminate_agent("/root/worker")
        .await
        .unwrap()
        .is_clean());
    assert!(drainer.claim_background_wake("retired").is_err());
    assert!(tasks.fallback_context().is_none());
    h.close().await;
}

fn register_control_task(registry: &tools::TaskRegistry, name: &str, turn: &str) -> String {
    let origin = tools::TaskOriginRef {
        origin_session_id: registry.owner_session_id().unwrap(),
        origin_agent_path: "/root/worker".into(),
        started_turn_id: turn.into(),
        generation: 1,
    };
    registry.register_reserved(
        registry.reserve_capacity().unwrap().with_origin(origin),
        name.into(),
        0,
        Default::default(),
        None,
    )
}

#[tokio::test]
async fn bg_p1_b03_interrupt_refuses_active_task_and_host_cancel_preserves_transfers() {
    let started = Arc::new(Notify::new());
    let (h, sid) = idle_worker_for_human_start(ScriptedResponse::Gated {
        started: started.clone(),
        release: Arc::new(Notify::new()),
        events: vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("unexpected", vec![]),
        }],
    })
    .await;
    let ctrl = h.manager.root_control();
    let cancel = CancellationToken::new();
    ctrl.send_agent_message(
        "/root/worker",
        "work".into(),
        AgentMessageMode::Queue,
        Some("u2"),
        "queue",
        &cancel,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let turn = h.manager.snapshot(&sid).unwrap().active_turn_id.unwrap();
    let child = h.child_handles.lock().unwrap()[&sid]
        .bridge()
        .unwrap()
        .tasks
        .clone();
    let root = h.root_handle.tasks().unwrap();
    let held = register_control_task(&child, "held", &turn);
    let moved = register_control_task(&child, "moved", &turn);
    let (directory, from) = child.fallback_context().unwrap();
    let to = directory.receiver(&moved, &from).unwrap();
    let handoff = directory
        .reserve_transfer(std::slice::from_ref(&moved), &from, &to)
        .unwrap();
    handoff.prepare().await.unwrap();
    handoff
        .commit_at(&child, child.versioned_records().0, || true)
        .unwrap();
    handoff.publish().await.unwrap();
    // PreparedLogs owns the receiver's transfer lock until the ticket drops.
    // Mirror the actor's per-item scope before preparing the second transfer.
    drop(handoff);
    let pending = directory
        .reserve_transfer(std::slice::from_ref(&held), &from, &to)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), pending.prepare())
        .await
        .expect("second transfer blocked on the first log reservation")
        .unwrap();
    assert!(matches!(
        ctrl.interrupt_agent("/root/worker", Some("u2"), "interrupt", &cancel)
            .await,
        Err(SubagentError::InvalidArguments(_))
    ));
    assert_eq!(
        h.manager
            .cancel_agent_turn(&h.root_id, &sid, Some("wrong"))
            .await
            .unwrap(),
        tools::HostCancelOutcome::StaleOrIdle
    );
    assert_eq!(directory.lookup(&held), Some(from.clone()));
    assert_eq!(child.stop_reason(&held), None);
    assert_eq!(root.stop_reason(&moved), None);

    let stopped = child.stop_notify(&held).unwrap();
    let cancel_worker = h
        .root_handle
        .cancel_subagent_turn_with_report(&h.root_id, &sid, &turn);
    tokio::pin!(cancel_worker);
    tokio::select! {
        _ = stopped.notified() => {}
        result = &mut cancel_worker => panic!("cancel acknowledged before termination: {result:?}"),
        _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("no host cleanup"),
    }
    assert_eq!(
        child.stop_reason(&held),
        Some(tools::TerminationReason::SessionClosed)
    );
    assert!(child.reserve_capacity().is_err());
    assert!(pending
        .commit_at(&child, child.versioned_records().0, || panic!("cancel won"))
        .is_err());
    drop(pending);
    child
        .commit_terminal(
            &held,
            tools::TerminationReason::SessionClosed,
            false,
            false,
            None,
        )
        .unwrap();
    let (outcome, items) = cancel_worker.await.unwrap();
    assert_eq!(outcome, tools::HostCancelOutcome::Confirmed);
    assert_eq!(items.len(), 2);
    let stopped = items.iter().find(|item| item.id == held).unwrap();
    assert_eq!(stopped.owner_session_id.as_ref(), Some(&sid));
    assert_eq!(
        stopped.confirmed_termination(),
        Some(&tools::TerminationReason::SessionClosed)
    );
    let transferred = items.iter().find(|item| item.id == moved).unwrap();
    assert_eq!(transferred.owner_session_id.as_ref(), Some(&h.root_id));
    assert_eq!(
        transferred.provenance.as_ref().unwrap().origin_session_id,
        sid
    );
    assert_eq!(transferred.phase, tools::TaskPhase::Running);
    assert_eq!(directory.lookup(&moved), Some(to));
    assert_eq!(root.stop_reason(&moved), None);
    assert!(child.reserve_capacity().is_ok());
    root.commit_terminal(
        &moved,
        tools::TerminationReason::Exited(0),
        false,
        false,
        None,
    )
    .unwrap();
    h.close().await;
}

#[tokio::test]
async fn bg_p1_review_cancel_admitted_registers_and_confirms() {
    check_admitted_cancellation(AdmittedLaunch::Confirmed).await;
}

#[tokio::test]
async fn bg_p1_review_cancel_admitted_registration_does_not_renew_budget() {
    check_admitted_cancellation(AdmittedLaunch::LateTerminal).await;
}

#[tokio::test]
async fn bg_p1_review_cancel_admitted_still_unregistered_at_deadline() {
    check_admitted_cancellation(AdmittedLaunch::LateRegistration).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdmittedLaunch {
    Confirmed,
    LateTerminal,
    LateRegistration,
}

async fn check_admitted_cancellation(order: AdmittedLaunch) {
    use tokio::time::{sleep_until, timeout_at, Instant};
    use tools::{OwnerKey, TaskPhase, TaskRegistry, TerminationReason};

    let h = TreeHarness::new(1, WaitBounds::default(), vec![], vec![]).await;
    let child = Arc::new(TaskRegistry::new());
    let parent = Arc::new(TaskRegistry::new());
    child.set_owner_session_id("worker");
    parent.set_owner_session_id("parent");
    let from = OwnerKey {
        session_id: "worker".into(),
        generation: 1,
    };
    let to = OwnerKey {
        session_id: "parent".into(),
        generation: 1,
    };
    let directory = Arc::new(tools::TaskDirectory::default());
    directory.bind(from.clone(), Some(to.session_id.clone()), &child);
    directory.bind(to.clone(), None, &parent);
    let unrelated = register_control_task(&parent, "parent job", "other");
    let moved = register_control_task(&child, "already transferred", "current");
    let transfer = directory
        .reserve_transfer(std::slice::from_ref(&moved), &from, &to)
        .unwrap();
    transfer.prepare().await.unwrap();
    transfer
        .commit_at(&child, child.versioned_records().0, || true)
        .unwrap();
    transfer.publish().await.unwrap();
    drop(transfer);

    // Hold Bash's actual reservation across the cancellation cut. No task
    // record or stop notification exists yet. Only its origin is known.
    let origin = tools::TaskOriginRef {
        origin_session_id: from.session_id.clone(),
        origin_agent_path: "/root/worker".into(),
        started_turn_id: "current".into(),
        generation: 2,
    };
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let launch = tokio::spawn({
        let registry = child.clone();
        let barrier = barrier.clone();
        let origin = origin.clone();
        async move {
            let reservation = registry.reserve_capacity().unwrap().with_origin(origin);
            barrier.wait().await;
            barrier.wait().await;
            registry.register_reserved(
                reservation,
                "delayed launch".into(),
                0,
                Default::default(),
                None,
            )
        }
    });
    barrier.wait().await;
    assert!(child.running_snapshots().is_empty());
    tokio::time::pause();
    let mut cancel = super::HostCancellation::new("current");
    let mut receipt = cancel.records.subscribe();
    let deadline = Instant::now() + tools::SHUTDOWN_BUDGET;
    cancel.accept(&h.manager.shared, from.session_id.clone(), child.clone());
    assert!(child.reserve_capacity().is_err());
    sleep_until(deadline - Duration::from_millis(100)).await;
    assert!(
        receipt.borrow().is_none(),
        "host omitted the admitted launch"
    );
    if order == AdmittedLaunch::LateRegistration {
        timeout_at(deadline + Duration::from_millis(5), receipt.changed())
            .await
            .expect("registration must not extend cancellation")
            .unwrap();
        assert!(Instant::now() >= deadline);
        // Simulate the cancelled actor releasing its own pause. A delayed
        // registration must still honor the cancellation it raced with.
        cancel.pause.take();
    }
    barrier.wait().await;
    let id = launch.await.unwrap();
    let stop = child.stop_notify(&id).unwrap();
    tokio::time::timeout(Duration::from_millis(10), stop.notified())
        .await
        .expect("late registration must request a stop");
    assert_eq!(
        child.stop_reason(&id),
        Some(TerminationReason::SessionClosed)
    );
    assert!(directory
        .reserve_transfer(std::slice::from_ref(&id), &from, &to)
        .is_err());
    let confirm = || {
        child
            .commit_terminal(&id, TerminationReason::SessionClosed, false, false, None)
            .unwrap()
    };
    if order != AdmittedLaunch::LateRegistration {
        sleep_until(deadline - Duration::from_millis(50)).await;
        assert!(
            receipt.borrow().is_none(),
            "stop intent is not confirmation"
        );
        if order == AdmittedLaunch::Confirmed {
            confirm();
        }
        timeout_at(deadline + Duration::from_millis(5), receipt.changed())
            .await
            .expect("cleanup must use the original deadline")
            .unwrap();
        assert_eq!(
            Instant::now() < deadline,
            order == AdmittedLaunch::Confirmed
        );
    }
    let frozen = receipt.borrow().clone().unwrap();
    assert_eq!(frozen.len(), 2, "{frozen:?}");
    let item = frozen
        .iter()
        .find(|item| item.id == id)
        .expect("admitted task missing");
    assert_eq!(item.owner_session_id.as_ref(), Some(&from.session_id));
    assert_eq!(item.provenance.as_ref(), Some(&origin));
    if order == AdmittedLaunch::Confirmed {
        assert_eq!(
            item.confirmed_termination(),
            Some(&TerminationReason::SessionClosed)
        );
        assert!(!item.output_drain_incomplete);
    } else {
        assert!(item.cleanup_unconfirmed && item.confirmed_termination().is_none());
        assert!(item.termination.is_none());
        assert!(!confirm().cleanup_unconfirmed);
        assert!(
            item.cleanup_unconfirmed,
            "late facts cannot rewrite the receipt"
        );
    }
    let forwarded = frozen.iter().find(|item| item.id == moved).unwrap();
    assert_eq!(forwarded.owner_session_id.as_ref(), Some(&to.session_id));
    assert_eq!(forwarded.phase, TaskPhase::Running);
    assert_eq!(directory.lookup(&id), Some(from));
    for other in [&moved, &unrelated] {
        assert_eq!(directory.lookup(other).as_ref(), Some(&to));
        assert_eq!(parent.stop_reason(other), None);
        assert_eq!(
            parent.record_snapshot(other).unwrap().phase,
            TaskPhase::Running
        );
        parent
            .commit_terminal(other, TerminationReason::Exited(0), false, false, None)
            .unwrap();
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(1), stop.notified())
            .await
            .is_err()
    );
    assert!(!receipt.has_changed().unwrap());
    tokio::time::resume();
    h.close().await;
}

#[tokio::test]
async fn bg_p1_b03_cancel_budget_freezes_unverified_and_preserves_natural_exit() {
    let h = TreeHarness::new(1, WaitBounds::default(), vec![], vec![]).await;
    let tasks = Arc::new(tools::TaskRegistry::new());
    tasks.set_owner_session_id("worker");
    let slow = register_control_task(&tasks, "slow release", "previous");
    let exited = register_control_task(&tasks, "test", "current");
    tasks
        .commit_terminal(
            &exited,
            tools::TerminationReason::Exited(7),
            false,
            false,
            None,
        )
        .unwrap();
    let signal = tasks.stop_notify(&slow).unwrap();
    tokio::time::pause();
    let mut cancel = super::HostCancellation::new("current");
    let mut receipt = cancel.records.subscribe();
    cancel.accept(&h.manager.shared, "worker".into(), tasks.clone());
    signal.notified().await;
    assert_eq!(
        tasks.stop_reason(&slow),
        Some(tools::TerminationReason::SessionClosed)
    );
    assert_eq!(tasks.stop_reason(&exited), None);
    assert!(receipt.borrow().is_none());
    tokio::time::advance(tools::SHUTDOWN_BUDGET).await;
    receipt.changed().await.unwrap();
    let frozen = receipt.borrow().clone().unwrap();
    assert_eq!(frozen.len(), 2);
    let stopped = frozen.iter().find(|r| r.id == slow).unwrap();
    assert!(stopped.cleanup_unconfirmed);
    assert!(stopped.confirmed_termination().is_none());
    assert_eq!(
        frozen
            .iter()
            .find(|r| r.id == exited)
            .unwrap()
            .confirmed_termination(),
        Some(&tools::TerminationReason::Exited(7))
    );
    tasks
        .commit_terminal(
            &slow,
            tools::TerminationReason::SessionClosed,
            false,
            false,
            None,
        )
        .unwrap();
    assert!(!tasks.record_snapshot(&slow).unwrap().cleanup_unconfirmed);
    assert!(stopped.cleanup_unconfirmed);
    assert!(!receipt.has_changed().unwrap());
    tokio::time::resume();
    h.close().await;
}

#[tokio::test]
async fn bg_p1_b03_idle_followup_cancel_cannot_clean_up_inherited_work() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("unexpected")).await;
    let tasks = h.child_handles.lock().unwrap()[&sid]
        .bridge()
        .unwrap()
        .tasks
        .clone();
    let id = register_control_task(&tasks, "service", "previous");
    assert_eq!(
        h.manager
            .cancel_idle_followups(&h.root_id, &sid)
            .await
            .unwrap(),
        tools::HostCancelOutcome::StaleOrIdle
    );
    assert_eq!(tasks.stop_reason(&id), None);
    assert!(h
        .manager
        .root_control()
        .interrupt_agent(
            "/root/worker",
            None,
            "model-interrupt",
            &CancellationToken::new()
        )
        .await
        .is_err());
    assert_eq!(tasks.stop_reason(&id), None);
    let stop = tasks.stop_notify(&id).unwrap();
    let control = h.manager.root_control();
    let (reply, ()) = tokio::join!(control.cancel_agent("/root/worker"), async {
        tokio::time::timeout(Duration::from_secs(5), stop.notified())
            .await
            .unwrap();
        assert_eq!(
            tasks.stop_reason(&id),
            Some(tools::TerminationReason::SessionClosed)
        );
        tasks
            .commit_terminal(
                &id,
                tools::TerminationReason::SessionClosed,
                false,
                false,
                None,
            )
            .unwrap();
    });
    assert_eq!(reply.unwrap().previous_status, AgentStatus::Completed);
    assert_eq!(
        tasks.record_snapshot(&id).unwrap().owner_session_id,
        Some(sid)
    );
    h.close().await;
}

#[tokio::test]
async fn bg_p1_b04_takeover_matches_only_the_current_delegating_turn() {
    use tools::TaskSupervisor;
    let gate =
        |label: &str, started: &Arc<Notify>, release: &Arc<Notify>| ScriptedResponse::Gated {
            started: started.clone(),
            release: release.clone(),
            events: vec![SamplingEvent::Completed {
                request_id: String::new(),
                response: ConversationResponse::assistant(label, vec![]),
            }],
        };
    let root_started = Arc::new(Notify::new());
    let finish_root = Arc::new(Notify::new());
    let next_started = Arc::new(Notify::new());
    let finish_next = Arc::new(Notify::new());
    let child_started = Arc::new(Notify::new());
    let finish_child = Arc::new(Notify::new());
    let h = TreeHarness::new(
        2,
        WaitBounds::default(),
        vec![
            gate("delegated", &root_started, &finish_root),
            gate("unrelated", &next_started, &finish_next),
        ],
        vec![("default", vec![gate("done", &child_started, &finish_child)])],
    )
    .await;
    let root = h.root_handle.submit_prompt("delegate".into()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), root_started.notified())
        .await
        .unwrap();
    let key = h.root_handle.running_turn().unwrap();
    assert_eq!(key.prompt_id, root.prompt_id);
    h.manager
        .root_control()
        .spawn_agent(
            "worker",
            "work".into(),
            None,
            Some(ForkTurns::None),
            None,
            None,
            Some(&key.prompt_id),
            "delegate",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), child_started.notified())
        .await
        .unwrap();
    let sid = h
        .manager
        .resolve_target(&h.root_id, "/root/worker")
        .unwrap();
    let (from, parent) = h.manager.shared.service_pair(&sid).unwrap();
    assert!(h.root_handle.close_completed_subagent(&sid).await.is_err());
    assert_eq!(
        h.manager.snapshot(&sid).unwrap().status,
        AgentStatus::Running
    );
    let supervisor = super::TreeTaskSupervisor {
        tree: Arc::downgrade(&h.manager.shared),
        session_id: sid.clone(),
        generation: from.generation,
    };
    let drainer = h.manager.drainer_for_session(&sid);
    let child_turn = h.manager.snapshot(&sid).unwrap().active_turn_id.unwrap();
    let probe = || {
        let mut cut = None;
        assert!(drainer.with_turn_input(&child_turn, &mut |input| {
            assert!(h.manager.shared.tree.try_lock().is_err());
            cut = Some(input);
        }));
        cut.unwrap()
    };
    let active = probe();
    assert_eq!(active.receiver.as_ref(), Some(&parent));
    assert_eq!(active.takeover_turn, Some((key.prompt_id, key.generation)));
    assert_eq!(supervisor.takeover_turn(&parent), active.takeover_turn);
    // A receiver losing its management chain must also lose the turn binding.
    let bridge = h.root_handle.tool_bridge().unwrap();
    let saved = bridge.snapshot().inherited_declared_names().cloned();
    bridge.set_inherited_declared_names(Some(["get_task_output".into()].into()));
    let denied = probe();
    assert!(denied.receiver.is_none() && denied.takeover_turn.is_none());
    bridge.set_inherited_declared_names(saved);
    let mut stale = parent.clone();
    stale.generation += 1;
    assert_eq!(supervisor.takeover_turn(&stale), None);
    finish_root.notify_one();
    root.completion.await.unwrap();
    assert_eq!(supervisor.takeover_turn(&parent), None);
    let idle = probe();
    assert_eq!(idle.receiver, active.receiver);
    assert!(idle.takeover_turn.is_none());
    assert_ne!(
        idle, active,
        "the earlier preparation must not authorize the old turn"
    );
    let next = h
        .root_handle
        .submit_prompt("different request".into())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), next_started.notified())
        .await
        .unwrap();
    assert_eq!(supervisor.takeover_turn(&parent), None);
    let unrelated = probe();
    assert_eq!(unrelated.receiver.as_ref(), Some(&parent));
    assert!(unrelated.takeover_turn.is_none());
    finish_child.notify_one();
    wait_for_published_result(&h.manager, &sid, "done").await;
    finish_next.notify_one();
    next.completion.await.unwrap();
    h.close().await;
}

#[tokio::test]
async fn bg_p1_b01_ui_close_requires_exact_completed_instance_and_keeps_transferred_job() {
    let (h, sid) = idle_worker_for_human_start(completed_text_response("unexpected")).await;
    let handle = &h.root_handle;
    let manager = &h.manager;
    let shared = &manager.shared;
    for invalid in ["/root/worker", "worker", &h.root_id, "unknown"] {
        assert!(handle.close_completed_subagent(invalid).await.is_err());
    }
    let forged = manager.child_control_for(&h.root_id, tools::AgentPath::root());
    assert!(forged.cancel_agent("/root/worker").await.is_err());
    assert!(forged.terminate_agent("/root/worker").await.is_err());
    {
        let mut tree = shared.tree.lock().unwrap();
        tree.runtimes_by_session.get_mut(&sid).unwrap().runtime_gen += 1;
    }
    assert!(handle.close_completed_subagent(&sid).await.is_err());
    {
        let mut tree = shared.tree.lock().unwrap();
        tree.runtimes_by_session.get_mut(&sid).unwrap().runtime_gen -= 1;
        tree.path_to_session.insert(
            "/root/worker".into(),
            PathEntry::Committed("replacement".into()),
        );
    }
    assert!(handle.close_completed_subagent(&sid).await.is_err());
    shared
        .tree
        .lock()
        .unwrap()
        .path_to_session
        .insert("/root/worker".into(), PathEntry::Committed(sid.clone()));
    let child = h.child_handles.lock().unwrap()[&sid]
        .bridge()
        .unwrap()
        .tasks
        .clone();
    let root = handle.tasks().unwrap();
    let id = register_control_task(&child, "job", "previous");
    assert!(handle.close_completed_subagent(&sid).await.is_err());
    assert_eq!(child.stop_reason(&id), None);
    let (dir, from) = child.fallback_context().unwrap();
    let to = dir.receiver(&id, &from).unwrap();
    let transfer = dir
        .reserve_transfer(std::slice::from_ref(&id), &from, &to)
        .unwrap();
    transfer.prepare().await.unwrap();
    transfer
        .commit_at(&child, child.versioned_records().0, || true)
        .unwrap();
    transfer.publish().await.unwrap();
    let report = handle.close_completed_subagent(&sid).await.unwrap();
    assert!(report.is_clean(), "{report:?}");
    let closed = manager.snapshot(&sid).unwrap();
    assert_eq!(closed.status, AgentStatus::Shutdown);
    assert!(!closed.resumable && !closed.resident);
    let saved = manager.store().read_record(&sid).unwrap();
    assert_eq!(saved.status, AgentStatus::Shutdown);
    assert!(!saved.resumable);
    assert!(handle.close_completed_subagent(&sid).await.is_err());
    assert_eq!(dir.lookup(&id), Some(to));
    assert_eq!(root.stop_reason(&id), None);
    assert_eq!(
        root.record_snapshot(&id).unwrap().phase,
        tools::TaskPhase::Running
    );
    root.commit_terminal(&id, tools::TerminationReason::Exited(0), false, false, None)
        .unwrap();
    h.close().await;
}
