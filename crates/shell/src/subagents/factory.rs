use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use sampler::SamplerHandle;
use tokio::sync::{oneshot, Notify};
use tokio_util::sync::CancellationToken;
use tools::{FileOpLock, PermissionHandle};

use super::permission::ChildPermissionHandle;
use super::ChildSessionConfig;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnPause {
    BeforeTaint,
    BeforeFactoryReturn,
    /// Cancellation observed while the real factory operation has not handed off.
    CancelledFactoryBeforeHandoff,
    /// A parent stop captured its runtime IDs before late factory handoff.
    AfterStopRuntimeSnapshot,
    BeforeStopReplyConsume,
    AfterStopReplySent,
    AfterActorCreated,
    BeforeInitialSubmit,
    AfterAcceptBeforeCommit,
    /// Reload child shutdown has completed; its uncommitted cancellation notice is next.
    ReloadStoppedBeforeCancelledNotice,
    /// Mark command is queued and its receipt has not been observed.
    AfterTaintQueued,
    /// Initial submit is queued and its accept receipt has not been observed.
    BeforeAcceptObserve,
    /// Cancel won and the accept receiver is still open. `try_recv` here is empty.
    CancelledAcceptBeforeClose,
    /// Cancel won and the accept receiver has been closed.
    CancelledAcceptAfterClose,
    /// Records have been scanned, before assembling a list snapshot.
    BeforeListMerge,
}

#[derive(Clone)]
pub struct SpawnTestGate {
    pub pause_at: SpawnPause,
    pub entered: Arc<Notify>,
    pub release: Arc<Notify>,
    pub entered_count: Arc<AtomicUsize>,
}

impl SpawnTestGate {
    pub fn new(phase: SpawnPause) -> Self {
        Self {
            pause_at: phase,
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            entered_count: Arc::new(AtomicUsize::new(0)),
        }
    }
}
use crate::host::{finish_child_session, load_child_chat};
use crate::session::SessionHandle;
use crate::HostError;

pub(crate) type ChildSamplerFactory =
    Arc<dyn Fn(&ChildSessionConfig) -> SamplerHandle + Send + Sync>;
pub(crate) type ChildSessionObserver = Arc<dyn Fn(&SessionHandle) + Send + Sync>;

struct FactoryHooks {
    sampler_factory: Mutex<Option<ChildSamplerFactory>>,
    on_created: Mutex<Option<ChildSessionObserver>>,
    create_count: AtomicUsize,
    fail_remaining: AtomicUsize,
    shutdown_before_return: AtomicBool,
    return_gate: Mutex<Option<SpawnTestGate>>,
}

impl FactoryHooks {
    fn new() -> Self {
        Self {
            sampler_factory: Mutex::new(None),
            on_created: Mutex::new(None),
            create_count: AtomicUsize::new(0),
            fail_remaining: AtomicUsize::new(0),
            shutdown_before_return: AtomicBool::new(false),
            return_gate: Mutex::new(None),
        }
    }
}

/// Puts a child handle back into the supervisor slot if this future is dropped mid-await.
struct ReturnToSlot {
    slot: Arc<Mutex<Option<SessionHandle>>>,
    handle: Option<SessionHandle>,
}

impl Drop for ReturnToSlot {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            *self
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
        }
    }
}

/// A dormant factory borrows its live channel's admission. The receiver and
/// exact source claims own it; keeping a factory after shutdown must not pin it.
#[derive(Clone)]
enum FactoryDelivery {
    Native,
    Reliable(Arc<protocol::ContentBudget>),
    Prepared(
        Arc<protocol::ContentBudget>,
        std::sync::Weak<crate::EventProcessingAdmission>,
    ),
    Completion(
        Arc<protocol::ContentBudget>,
        std::sync::Weak<crate::ChildCompletionAdmission>,
    ),
}
impl FactoryDelivery {
    fn from_policy(policy: crate::EventDeliveryPolicy) -> Self {
        match policy {
            crate::EventDeliveryPolicy::Native => Self::Native,
            crate::EventDeliveryPolicy::Reliable(budget) => Self::Reliable(budget),
            crate::EventDeliveryPolicy::ReliablePrepared(budget, admission) => {
                Self::Prepared(budget, Arc::downgrade(&admission))
            }
            crate::EventDeliveryPolicy::ReliableCompletion(budget, admission) => {
                Self::Completion(budget, Arc::downgrade(&admission))
            }
        }
    }
    fn policy(&self) -> Result<crate::EventDeliveryPolicy, HostError> {
        let closed = || HostError::Resume("parent event processing is closed".into());
        Ok(match self {
            Self::Native => crate::EventDeliveryPolicy::Native,
            Self::Reliable(budget) => crate::EventDeliveryPolicy::Reliable(budget.clone()),
            Self::Prepared(budget, admission) => crate::EventDeliveryPolicy::ReliablePrepared(
                budget.clone(),
                admission.upgrade().ok_or_else(closed)?,
            ),
            Self::Completion(budget, admission) => crate::EventDeliveryPolicy::ReliableCompletion(
                budget.clone(),
                admission.upgrade().ok_or_else(closed)?,
            ),
        })
    }
}

#[derive(Clone)]
pub struct ChildSessionFactory {
    turn_admission: Option<crate::session::ChildTurnAdmission>,
    resident_budget: Option<Arc<protocol::ContentBudget>>,
    diagnostic_budget: Option<Arc<protocol::ContentBudget>>,
    permission: Arc<dyn PermissionHandle>,
    file_op_lock: FileOpLock,
    sessions_dir: PathBuf,
    hooks: Arc<FactoryHooks>,
    changes: Option<Arc<crate::ChangesLedger>>,
    inherited: Option<crate::SessionInheritance>,
    delivery: FactoryDelivery,
    sampling_access: Option<Arc<dyn sampler::SamplingAccess>>,
    disabled_providers: Option<Arc<crate::session::DisabledProviderReader>>,
}

impl ChildSessionFactory {
    pub(crate) fn with_diagnostic_budget(
        mut self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Self {
        self.diagnostic_budget = budget;
        self
    }

    pub fn with_resident_budget(mut self, budget: Option<Arc<protocol::ContentBudget>>) -> Self {
        self.resident_budget = budget;
        self
    }

    pub fn new(
        permission: Arc<dyn PermissionHandle>,
        file_op_lock: FileOpLock,
        sessions_dir: PathBuf,
    ) -> Self {
        Self {
            resident_budget: None,
            diagnostic_budget: None,
            turn_admission: None,
            permission,
            file_op_lock,
            sessions_dir,
            hooks: Arc::new(FactoryHooks::new()),
            changes: None,
            inherited: None,
            delivery: FactoryDelivery::Native,
            sampling_access: None,
            disabled_providers: None,
        }
    }

    pub fn with_sampling_access(mut self, access: Arc<dyn sampler::SamplingAccess>) -> Self {
        self.sampling_access = Some(access);
        self
    }

    pub fn with_disabled_providers(
        mut self,
        providers: Arc<crate::session::DisabledProviderReader>,
    ) -> Self {
        self.disabled_providers = Some(providers);
        self
    }

    pub fn with_inherited(mut self, inherited: crate::SessionInheritance) -> Self {
        self.inherited = Some(inherited);
        self
    }

    pub fn with_delivery(mut self, delivery: crate::EventDeliveryPolicy) -> Self {
        self.delivery = FactoryDelivery::from_policy(delivery);
        self
    }

    pub fn with_changes(mut self, ledger: Arc<crate::ChangesLedger>) -> Self {
        self.changes = Some(ledger);
        self
    }

    pub(crate) fn with_changes_if_absent(self, ledger: Option<Arc<crate::ChangesLedger>>) -> Self {
        if self.changes.is_some() {
            return self;
        }
        match ledger {
            Some(ledger) => self.with_changes(ledger),
            None => self,
        }
    }

    pub fn with_turn_admission<F>(mut self, check: F) -> Self
    where
        F: Fn(&protocol::ProviderScope) -> Result<(), String> + Send + Sync + 'static,
    {
        self.turn_admission = Some(Arc::new(check));
        self
    }

    pub fn with_sampler_factory<F>(self, factory: F) -> Self
    where
        F: Fn(&ChildSessionConfig) -> SamplerHandle + Send + Sync + 'static,
    {
        *self
            .hooks
            .sampler_factory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(factory));
        self
    }

    pub fn on_created<F>(self, hook: F) -> Self
    where
        F: Fn(&SessionHandle) + Send + Sync + 'static,
    {
        *self
            .hooks
            .on_created
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(hook));
        self
    }

    pub fn create_count(&self) -> usize {
        self.hooks.create_count.load(Ordering::SeqCst)
    }

    pub fn fail_next_creates(&self, count: usize) {
        self.hooks.fail_remaining.store(count, Ordering::SeqCst);
    }

    pub fn shutdown_child_before_return(&self, enabled: bool) {
        self.hooks
            .shutdown_before_return
            .store(enabled, Ordering::SeqCst);
    }

    pub(crate) fn set_return_gate(&self, gate: Option<SpawnTestGate>) {
        *self
            .hooks
            .return_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = gate;
    }

    pub async fn create(&self, config: ChildSessionConfig) -> Result<SessionHandle, HostError> {
        let slot = Arc::new(Mutex::new(None));
        self.create_tracked(config, Arc::clone(&slot)).await?;
        let handle = slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        handle.ok_or_else(|| HostError::Resume("child session handle missing".into()))
    }

    /// Leaves the child handle in `slot` until the caller takes it.
    ///
    /// The handle is stored before the first await that follows actor startup, so dropping
    /// this future cannot lose an actor that the supervisor has not yet observed.
    pub(crate) async fn create_tracked(
        &self,
        config: ChildSessionConfig,
        slot: Arc<Mutex<Option<SessionHandle>>>,
    ) -> Result<(), HostError> {
        self.create_tracked_with_id(config, slot, None).await
    }

    pub(crate) async fn create_tracked_with_id(
        &self,
        config: ChildSessionConfig,
        slot: Arc<Mutex<Option<SessionHandle>>>,
        agent_id: Option<String>,
    ) -> Result<(), HostError> {
        self.create_tracked_with_handoff(config, slot, agent_id, None, None)
            .await
    }

    pub(crate) async fn create_tracked_with_handoff(
        &self,
        config: ChildSessionConfig,
        slot: Arc<Mutex<Option<SessionHandle>>>,
        agent_id: Option<String>,
        bootstrap_started: Option<Arc<AtomicBool>>,
        handed_off: Option<oneshot::Sender<()>>,
    ) -> Result<(), HostError> {
        self.hooks.create_count.fetch_add(1, Ordering::SeqCst);
        if self.take_injected_failure() {
            return Err(HostError::Resume("injected child create failure".into()));
        }
        chat::ensure_private_session_dir(&self.sessions_dir)?;
        let (_id, path) = chat::create_session_file(&self.sessions_dir)?;
        let handle = self
            .start_with_bootstrap(config, path, false, agent_id, bootstrap_started)
            .await?;
        {
            *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
        }
        if let Some(handed_off) = handed_off {
            let _ = handed_off.send(());
        }
        self.pause_before_return().await;
        if self.hooks.shutdown_before_return.load(Ordering::SeqCst) {
            let handle = slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            let parked = ReturnToSlot {
                slot: Arc::clone(&slot),
                handle,
            };
            if let Some(handle) = parked.handle.as_ref() {
                handle.shutdown().await.map_err(HostError::Resume)?;
            }
            drop(parked);
        }
        Ok(())
    }

    pub async fn reload(
        &self,
        config: ChildSessionConfig,
        session_path: PathBuf,
    ) -> Result<SessionHandle, HostError> {
        self.start(config, session_path, true, None).await
    }

    pub async fn reload_with_id(
        &self,
        config: ChildSessionConfig,
        session_path: PathBuf,
        agent_id: Option<String>,
    ) -> Result<SessionHandle, HostError> {
        self.start(config, session_path, true, agent_id).await
    }

    pub(crate) async fn reload_tracked_with_handoff(
        &self,
        config: ChildSessionConfig,
        session_path: PathBuf,
        slot: Arc<Mutex<Option<SessionHandle>>>,
        agent_id: Option<String>,
        bootstrap_started: Arc<AtomicBool>,
        handed_off: oneshot::Sender<()>,
    ) -> Result<(), HostError> {
        let handle = self
            .start_with_bootstrap(
                config,
                session_path,
                true,
                agent_id,
                Some(bootstrap_started),
            )
            .await?;
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        let _ = handed_off.send(());
        Ok(())
    }

    fn take_injected_failure(&self) -> bool {
        loop {
            let current = self.hooks.fail_remaining.load(Ordering::SeqCst);
            if current == 0 {
                return false;
            }
            if self
                .hooks
                .fail_remaining
                .compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
        }
    }

    async fn pause_before_return(&self) {
        let gate = self
            .hooks
            .return_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(gate) = gate else {
            return;
        };
        if gate.pause_at != SpawnPause::BeforeFactoryReturn {
            return;
        }
        gate.entered_count.fetch_add(1, Ordering::SeqCst);
        gate.entered.notify_one();
        gate.release.notified().await;
    }

    async fn start(
        &self,
        config: ChildSessionConfig,
        session_path: PathBuf,
        reload: bool,
        agent_id: Option<String>,
    ) -> Result<SessionHandle, HostError> {
        self.start_with_bootstrap(config, session_path, reload, agent_id, None)
            .await
    }

    async fn start_with_bootstrap(
        &self,
        mut config: ChildSessionConfig,
        session_path: PathBuf,
        reload: bool,
        agent_id: Option<String>,
        bootstrap_started: Option<Arc<AtomicBool>>,
    ) -> Result<SessionHandle, HostError> {
        let remote = self.inherited.as_ref().is_some_and(|inherited| {
            !matches!(inherited.workspace.namespace(), "native" | "local")
        });
        config.policy.policy = config
            .policy
            .policy
            .clone()
            .with_workspace_path_mode(remote);
        let resident = self
            .resident_budget
            .as_ref()
            .map(|b| b.try_reserve(1, 0))
            .transpose()
            .map_err(|_| HostError::Resume("resident session limit".into()))?;
        let endpoint = &config.route.endpoint;
        let provider_scope = sampler::derive_provider_scope(
            endpoint.api_backend,
            None,
            config.route.model_id.clone(),
            &endpoint.base_url,
        )
        .map_err(|e| HostError::Resume(e.to_string()))?;
        if let Some(check) = &self.turn_admission {
            let mut admission_scope = provider_scope.clone();
            if !config.route.route_name.is_empty() {
                admission_scope.provider_id = config.route.route_name.clone();
            }
            check(&admission_scope).map_err(HostError::Resume)?;
        }
        let parent_delivery = self.delivery.policy()?;
        let delivery = match (&parent_delivery, agent_id.as_deref()) {
            (crate::EventDeliveryPolicy::ReliablePrepared(budget, admission), Some(agent_id)) => {
                if self
                    .inherited
                    .as_ref()
                    .and_then(|i| i.budget.as_ref())
                    .is_some_and(|inherited| !Arc::ptr_eq(inherited, budget))
                {
                    return Err(HostError::Resume("child processing budget mismatch".into()));
                }
                let native = session_path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| HostError::Resume("invalid child native identity".into()))?;
                let completion =
                    crate::ChildCompletionAdmission::new(admission.clone(), agent_id, native)
                        .map_err(|error| HostError::Resume(error.to_string()))?;
                crate::EventDeliveryPolicy::ReliableCompletion(budget.clone(), completion)
            }
            (crate::EventDeliveryPolicy::ReliableCompletion(budget, parent), Some(agent_id)) => {
                let native = session_path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| HostError::Resume("invalid child native identity".into()))?;
                let child =
                    crate::ChildCompletionAdmission::nested(parent.clone(), agent_id, native)
                        .map_err(|error| HostError::Resume(error.to_string()))?;
                crate::EventDeliveryPolicy::ReliableCompletion(budget.clone(), child)
            }
            _ => parent_delivery.clone(),
        };
        let actual_budget = self
            .inherited
            .as_ref()
            .and_then(|inherited| inherited.budget.as_ref())
            .or_else(|| delivery.budget());
        if self
            .diagnostic_budget
            .as_ref()
            .zip(actual_budget)
            .is_some_and(|(diagnostic, actual)| !Arc::ptr_eq(diagnostic, actual))
        {
            return Err(HostError::Resume(
                "child diagnostic content budget mismatch".into(),
            ));
        }
        let diagnostic_budget = self.diagnostic_budget.as_ref().or(actual_budget);
        let diagnostic_id = agent_id.as_deref().unwrap_or_else(|| {
            session_path
                .file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
        });
        let stop_funding = super::manager::StopFunding::prepare(diagnostic_id, diagnostic_budget)
            .map_err(|_| {
            HostError::Resume("child diagnostic content budget exhausted".into())
        })?;
        let permission = match agent_id {
            Some(agent_id) => Arc::new(ChildPermissionHandle::new(
                Arc::clone(&self.permission),
                agent_id,
            )) as Arc<dyn PermissionHandle>,
            None => Arc::clone(&self.permission),
        };
        // A failed explicit catalog aborts before the child writer starts. Disk skills
        // are not installed while that read is still pending.
        let explicit_discovery = self.inherited.as_ref().is_some_and(|inherited| {
            crate::discovery_backend::uses_explicit_discovery(
                inherited.backends.discovery_files.as_ref(),
            )
        });
        if explicit_discovery {
            let inherited = self.inherited.as_ref().expect("explicit discovery");
            let workspace = inherited.authorized_workspace.as_ref().ok_or_else(|| {
                HostError::Resume("remote discovery requires an authorized workspace".into())
            })?;
            if !config.cwd.is_absolute()
                || !workspace.roots().iter().any(|root| {
                    protocol::workspace::normalize_lexically(&config.cwd).starts_with(root)
                })
            {
                return Err(HostError::Resume(
                    "child cwd is outside authorized workspace".into(),
                ));
            }
            config.discovery_roots.cwd = config.cwd.clone();
            config.discovery_roots.git_root = crate::discovery_backend::workspace_git_root(
                Arc::clone(&inherited.backends.discovery_files),
                workspace,
                &config.cwd,
                CancellationToken::new(),
            )
            .await;
        }
        let skill_config = config.skills.clone();
        let skill_roots = config.discovery_roots.clone();
        let authorized_skills = if explicit_discovery {
            let inherited = self.inherited.as_ref().expect("explicit discovery");
            let cancel = CancellationToken::new();
            Some(
                crate::discovery_backend::discover_authorized(
                    Arc::clone(&inherited.backends.discovery_files),
                    &skill_roots,
                    &skill_config,
                    cancel,
                )
                .await
                .map_err(HostError::Resume)?,
            )
        } else {
            None
        };
        // Validate the fallible sampler configuration before starting history.
        // The sampler actor itself is created only after the protected real
        // bootstrap handoff; discovery awaits above remain cancellable.
        let sampler_factory = self
            .hooks
            .sampler_factory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let sampler_config = if sampler_factory.is_none() {
            let mut built = crate::session::sampler_config_from_route(
                &config.route,
                config.auto_compact_threshold_percent,
            )
            .map_err(HostError::Resume)?;
            if !config.route.route_name.is_empty() {
                built.provider_scope = protocol::ProviderScope::new(
                    built.api_backend,
                    config.route.route_name.clone(),
                    config.route.model_id.clone(),
                );
            }
            Some(built)
        } else {
            None
        };
        let loaded = load_child_chat(
            &config,
            session_path,
            self.file_op_lock.clone(),
            reload,
            self.inherited.clone(),
            bootstrap_started.as_deref(),
        )
        .await?;
        let sampler = match sampler_factory {
            Some(factory) => factory(&config),
            None => {
                let built = sampler_config.expect("validated sampler configuration");
                match &self.sampling_access {
                    Some(access) => SamplerHandle::spawn_with_access(built, access.clone()),
                    None => SamplerHandle::spawn(built),
                }
            }
        };
        let handle = finish_child_session(
            config,
            loaded,
            crate::host::ChildSessionRuntime {
                sampler,
                permission,
                provider_scope,
            },
            self.changes.clone(),
            delivery,
            self.inherited.clone(),
        )
        .with_stop_funding(stop_funding);
        *handle
            .hub()
            .turn_admission
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = self.turn_admission.clone();
        if let Some(providers) = &self.disabled_providers {
            handle.hub().set_disabled_providers(providers.clone());
        }
        if let Some(resident) = resident {
            handle.hold_residency(resident);
        }
        if let Some(catalog) = authorized_skills {
            handle
                .extensions()
                .configure_skills(skill_config, skill_roots, Arc::new(catalog));
            if let Some(bridge) = handle.tool_bridge() {
                handle.extensions().publish_skills(&bridge);
            }
        }
        if let Some(hook) = self
            .hooks
            .on_created
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            hook(&handle);
        }
        Ok(handle)
    }
}
