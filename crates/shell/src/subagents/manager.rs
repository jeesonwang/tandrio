use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    FileOpLock, PermissionHandle, SubagentError, SubagentListResult, SubagentListRow,
    SubagentSnapshot, SubagentSpawnResult, SubagentStatus,
};

use super::config::{ChildConfigResolver, ChildSessionConfig};
use super::factory::{ChildSessionFactory, SpawnPause, SpawnTestGate};
use super::store::{valid_agent_id, SubagentRecord, SubagentStore};
use crate::session::{SessionCommand, SessionEventSender, SessionHandle};
use crate::HostError;

const MAX_RESIDENT: usize = 4;
const MAX_LIST_ROWS: usize = 64;
const SUBAGENT_TAINT_REASON: &str =
    "subagent uses an independent checkpoint; parent rewind cannot cover all of its changes";

#[derive(Clone)]
pub struct SubagentParent {
    session_id: String,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<SessionCommand>,
    #[allow(dead_code)]
    permission: Arc<dyn PermissionHandle>,
    #[allow(dead_code)]
    file_lock: FileOpLock,
    #[allow(dead_code)]
    events: SessionEventSender,
    #[allow(dead_code)]
    parent_path: PathBuf,
    #[allow(dead_code)]
    config_resolver: Arc<dyn ChildConfigResolver>,
    subagents_enabled: bool,
}

impl SubagentParent {
    pub fn from_session(
        handle: &SessionHandle,
        config_resolver: Arc<dyn ChildConfigResolver>,
    ) -> Result<Self, SubagentError> {
        let file_lock = handle
            .file_op_lock()
            .ok_or_else(|| SubagentError::Runtime("session file lock unavailable".into()))?;
        let events = handle
            .event_sender()
            .ok_or_else(|| SubagentError::Runtime("session events unavailable".into()))?;
        Ok(Self {
            session_id: handle.session_id(),
            cmd_tx: handle.command_sender(),
            permission: handle.permission(),
            file_lock,
            events,
            parent_path: handle.session_path(),
            config_resolver,
            subagents_enabled: handle.subagents_enabled(),
        })
    }

    async fn snapshot(&self) -> Result<ChildSessionConfig, SubagentError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::SnapshotForSubagent { respond_to: tx })
            .map_err(|_| SubagentError::Runtime("session actor closed".into()))?;
        match rx.await {
            Ok(Ok(config)) => Ok(config),
            Ok(Err(message)) => Err(SubagentError::Runtime(message)),
            Err(_) => Err(SubagentError::Runtime("session actor closed".into())),
        }
    }

    fn begin_mark(&self) -> Result<oneshot::Receiver<Result<u64, String>>, SubagentError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::MarkSubagentTaint {
                reason: SUBAGENT_TAINT_REASON.to_string(),
                rollback: false,
                preserve: None,
                respond_to: tx,
            })
            .map_err(|_| SubagentError::Runtime("session actor closed".into()))?;
        Ok(rx)
    }

    async fn rollback_mark(&self, preserve: Option<u64>) -> Result<(), SubagentError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::MarkSubagentTaint {
                reason: SUBAGENT_TAINT_REASON.to_string(),
                rollback: true,
                preserve,
                respond_to: tx,
            })
            .map_err(|_| SubagentError::Runtime("session actor closed".into()))?;
        match rx.await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(message)) => Err(SubagentError::Runtime(message)),
            Err(_) => Err(SubagentError::Runtime("session actor closed".into())),
        }
    }
}

/// Pins for one open checkpoint. A new id from `begin_prompt` starts at zero;
/// sticky pins from the previous checkpoint do not block its rollback.
#[derive(Default)]
struct TaintLedger {
    checkpoint_id: Option<u64>,
    kept: usize,
    pending: usize,
}

enum PinRollback {
    No,
    Clear { preserve: Option<u64> },
}

impl TaintLedger {
    fn charge_pending(&mut self) {
        self.pending += 1;
    }

    fn keep(&mut self, id: u64) {
        self.pending = self.pending.saturating_sub(1);
        if self.checkpoint_id != Some(id) {
            self.checkpoint_id = Some(id);
            self.kept = 0;
        }
        self.kept += 1;
    }

    fn discard_pending(&mut self, landed: Option<u64>) -> PinRollback {
        self.pending = self.pending.saturating_sub(1);
        if let Some(id) = landed {
            if self.checkpoint_id != Some(id) {
                return PinRollback::Clear {
                    preserve: self.checkpoint_id,
                };
            }
        }
        if self.pending > 0 || self.kept > 0 {
            if landed.is_none() && self.kept > 0 {
                return PinRollback::Clear {
                    preserve: self.checkpoint_id,
                };
            }
            return PinRollback::No;
        }
        PinRollback::Clear { preserve: None }
    }

    fn release_kept(&mut self, id: u64) -> PinRollback {
        if self.checkpoint_id != Some(id) {
            return PinRollback::No;
        }
        self.kept = self.kept.saturating_sub(1);
        if self.kept == 0 && self.pending == 0 {
            PinRollback::Clear { preserve: None }
        } else {
            PinRollback::No
        }
    }
}

pub struct SubagentBoot {
    store: SubagentStore,
    records: Vec<SubagentRecord>,
}

impl SubagentBoot {
    pub fn empty(store: SubagentStore) -> Self {
        Self {
            store,
            records: Vec::new(),
        }
    }
}

#[allow(dead_code)]
struct Resident {
    handle: SessionHandle,
    events: JoinHandle<()>,
}

struct ManagerState {
    generation: u64,
    reserved: usize,
    resident: usize,
    taint: TaintLedger,
    records: BTreeMap<String, SubagentRecord>,
    runtimes: BTreeMap<String, Resident>,
}

struct Shared {
    state: Arc<Mutex<ManagerState>>,
    parent: SubagentParent,
    factory: ChildSessionFactory,
    store: SubagentStore,
    gate: Mutex<Option<SpawnTestGate>>,
    live: Arc<AtomicUsize>,
    lifetime: CancellationToken,
    taint_lock: tokio::sync::Mutex<()>,
}

struct ManagerLifetime {
    token: CancellationToken,
}

impl Drop for ManagerLifetime {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

struct LiveGuard(Arc<AtomicUsize>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct SlotGuard {
    state: Arc<Mutex<ManagerState>>,
    armed: AtomicBool,
}

impl SlotGuard {
    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if self.armed.swap(false, Ordering::SeqCst) {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.reserved = state.reserved.saturating_sub(1);
        }
    }
}

struct CallAbort(CancellationToken);

impl Drop for CallAbort {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Clone)]
pub struct SubagentManager {
    shared: Arc<Shared>,
    _lifetime: Arc<ManagerLifetime>,
}

impl SubagentManager {
    pub fn new(parent: SubagentParent, factory: ChildSessionFactory, boot: SubagentBoot) -> Self {
        let mut records = BTreeMap::new();
        for record in boot.records {
            records.insert(record.snapshot.agent_id.clone(), record);
        }
        let lifetime = CancellationToken::new();
        let shared = Arc::new(Shared {
            state: Arc::new(Mutex::new(ManagerState {
                generation: 1,
                reserved: 0,
                resident: 0,
                taint: TaintLedger::default(),
                records,
                runtimes: BTreeMap::new(),
            })),
            parent,
            factory,
            store: boot.store,
            gate: Mutex::new(None),
            live: Arc::new(AtomicUsize::new(0)),
            lifetime: lifetime.clone(),
            taint_lock: tokio::sync::Mutex::new(()),
        });
        Self {
            shared,
            _lifetime: Arc::new(ManagerLifetime { token: lifetime }),
        }
    }

    pub fn set_spawn_test_gate(&self, gate: Option<SpawnTestGate>) {
        self.shared.factory.set_return_gate(gate.clone());
        *self
            .shared
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = gate;
    }

    pub fn has_open_agents(&self) -> bool {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.reserved.saturating_add(state.resident) > 0
    }

    pub fn live_supervisors(&self) -> usize {
        self.shared.live.load(Ordering::SeqCst)
    }

    pub fn lookup(&self, id: &str) -> Result<SubagentSnapshot, SubagentError> {
        if !valid_agent_id(id) {
            return Err(SubagentError::NotFound);
        }
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .records
            .get(id)
            .map(|record| record.snapshot.clone())
            .ok_or(SubagentError::NotFound)
    }

    pub async fn list(&self) -> Result<SubagentListResult, SubagentError> {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut agents: Vec<SubagentListRow> = state
            .records
            .values()
            .map(|record| SubagentListRow {
                agent_id: record.snapshot.agent_id.clone(),
                status: record.snapshot.status,
                resident: record.resident,
                reloadable: record.reloadable,
                submission_id: record.snapshot.submission_id.clone(),
            })
            .collect();
        agents.sort_by(|left, right| left.agent_id.cmp(&right.agent_id));
        let truncated = agents.len() > MAX_LIST_ROWS;
        agents.truncate(MAX_LIST_ROWS);
        Ok(SubagentListResult { agents, truncated })
    }

    pub async fn snapshots(&self) -> Result<Vec<SubagentSnapshot>, SubagentError> {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut snaps: Vec<SubagentSnapshot> = state
            .records
            .values()
            .map(|record| record.snapshot.clone())
            .collect();
        snaps.sort_by(|left, right| left.agent_id.cmp(&right.agent_id));
        snaps.truncate(MAX_LIST_ROWS);
        Ok(snaps)
    }

    pub async fn spawn(
        &self,
        message: String,
        cancel: &CancellationToken,
    ) -> Result<SubagentSpawnResult, SubagentError> {
        if !self.shared.parent.subagents_enabled {
            return Err(SubagentError::Runtime("subagents cannot spawn".into()));
        }
        let call = CancellationToken::new();
        let abort = CallAbort(call.clone());
        let (tx, rx) = oneshot::channel();
        self.shared.live.fetch_add(1, Ordering::SeqCst);
        let shared = Arc::clone(&self.shared);
        let caller = cancel.clone();
        let call_for_task = call.clone();
        tokio::spawn(async move {
            let _live = LiveGuard(Arc::clone(&shared.live));
            let result = run_spawn(shared, caller, call_for_task, message).await;
            let _ = tx.send(result);
        });
        let result = match rx.await {
            Ok(result) => result,
            Err(_) => Err(SubagentError::Cancelled),
        };
        drop(abort);
        result
    }
}

fn try_reserve(shared: &Shared) -> Result<(SlotGuard, u64), SubagentError> {
    let mut state = shared
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.reserved.saturating_add(state.resident) >= MAX_RESIDENT {
        return Err(SubagentError::CapacityExceeded);
    }
    state.reserved += 1;
    let generation = state.generation;
    drop(state);
    Ok((
        SlotGuard {
            state: Arc::clone(&shared.state),
            armed: AtomicBool::new(true),
        },
        generation,
    ))
}

struct Attempt {
    shared: Arc<Shared>,
    guard: Option<SlotGuard>,
    agent_id: Option<String>,
    handle: Option<SessionHandle>,
    slot: Option<Arc<Mutex<Option<SessionHandle>>>>,
    drain: Option<JoinHandle<()>>,
    pinned: bool,
    checkpoint_id: Option<u64>,
    accepted: bool,
}

async fn run_spawn(
    shared: Arc<Shared>,
    caller: CancellationToken,
    call: CancellationToken,
    message: String,
) -> Result<SubagentSpawnResult, SubagentError> {
    let (guard, generation) = try_reserve(&shared)?;
    let mut attempt = Attempt {
        shared: Arc::clone(&shared),
        guard: Some(guard),
        agent_id: None,
        handle: None,
        slot: None,
        drain: None,
        pinned: false,
        checkpoint_id: None,
        accepted: false,
    };
    let result = attempt.execute(&caller, &call, message, generation).await;
    if result.is_err() {
        let rollback = matches!(result, Err(SubagentError::Cancelled));
        attempt.cleanup(rollback).await;
    }
    result
}

impl Attempt {
    async fn execute(
        &mut self,
        caller: &CancellationToken,
        call: &CancellationToken,
        message: String,
        generation: u64,
    ) -> Result<SubagentSpawnResult, SubagentError> {
        let config = until_stop(
            call,
            caller,
            &self.shared.lifetime,
            self.shared.parent.snapshot(),
        )
        .await??;
        self.remember_pending(&config)?;
        self.pause(SpawnPause::BeforeTaint, call, caller).await?;
        self.mark(call, caller).await?;
        self.create_child(config, call, caller).await?;
        self.pause(SpawnPause::AfterActorCreated, call, caller)
            .await?;
        self.subscribe()?;
        self.pause(SpawnPause::BeforeInitialSubmit, call, caller)
            .await?;
        self.accept_initial(message, call, caller).await?;
        self.pause(SpawnPause::AfterAcceptBeforeCommit, call, caller)
            .await?;
        self.commit(generation)
    }

    fn remember_pending(&mut self, config: &ChildSessionConfig) -> Result<(), SubagentError> {
        let id = uuid::Uuid::now_v7().to_string();
        let now = utc_now();
        let record = SubagentRecord {
            version: 1,
            parent_session_id: self.shared.parent.session_id.clone(),
            depth: 1,
            created_at: now.clone(),
            updated_at: now,
            resident: false,
            reloadable: false,
            creation_config: config.reload_spec.clone(),
            reload_failure: None,
            snapshot: SubagentSnapshot {
                agent_id: id.clone(),
                submission_id: None,
                status: SubagentStatus::Pending,
                resident: false,
                reloadable: false,
                message: None,
                result_truncated: false,
                session_path: None,
                reload_failure: None,
            },
        };
        self.shared.store.write_record(&record)?;
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .records
            .insert(id.clone(), record);
        self.agent_id = Some(id);
        Ok(())
    }

    async fn pause(
        &self,
        phase: SpawnPause,
        call: &CancellationToken,
        caller: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let gate = self
            .shared
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(gate) = gate else {
            return Ok(());
        };
        if gate.pause_at != phase {
            return Ok(());
        }
        gate.entered_count.fetch_add(1, Ordering::SeqCst);
        gate.entered.notify_one();
        until_stop(call, caller, &self.shared.lifetime, gate.release.notified()).await?;
        Ok(())
    }

    async fn mark(
        &mut self,
        call: &CancellationToken,
        caller: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let shared = Arc::clone(&self.shared);
        let _lock = shared.taint_lock.lock().await;
        if stopped(call, caller, &shared.lifetime) {
            return Err(SubagentError::Cancelled);
        }
        self.lock_state().taint.charge_pending();
        self.pinned = true;
        // Pin before the command is queued. Cancel wins a biased select over a
        // receipt already sitting in the oneshot, so failure still rolls back.
        let rx = match shared.parent.begin_mark() {
            Ok(rx) => rx,
            Err(err) => {
                self.abandon_unobserved(None).await;
                return Err(err);
            }
        };
        if let Err(err) = self.pause(SpawnPause::AfterTaintQueued, call, caller).await {
            self.abandon_unobserved_rx(rx).await;
            return Err(err);
        }
        let mut rx = rx;
        let outcome = tokio::select! {
            biased;
            _ = call.cancelled() => Err(SubagentError::Cancelled),
            _ = caller.cancelled() => Err(SubagentError::Cancelled),
            _ = shared.lifetime.cancelled() => Err(SubagentError::Cancelled),
            value = &mut rx => Ok(value),
        };
        match outcome {
            Ok(Ok(Ok(id))) => {
                self.lock_state().taint.keep(id);
                self.checkpoint_id = Some(id);
                Ok(())
            }
            Ok(Ok(Err(message))) => {
                drop(rx);
                self.abandon_unobserved(None).await;
                Err(SubagentError::Runtime(message))
            }
            Ok(Err(_)) => {
                drop(rx);
                self.abandon_unobserved(None).await;
                Err(SubagentError::Runtime("session actor closed".into()))
            }
            Err(err) => {
                let landed = match rx.try_recv() {
                    Ok(Ok(id)) => Some(id),
                    Ok(Err(message)) => {
                        drop(rx);
                        self.abandon_unobserved(None).await;
                        return Err(SubagentError::Runtime(message));
                    }
                    Err(_) => None,
                };
                drop(rx);
                self.abandon_unobserved(landed).await;
                Err(err)
            }
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ManagerState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn abandon_unobserved_rx(&mut self, mut rx: oneshot::Receiver<Result<u64, String>>) {
        let landed = match rx.try_recv() {
            Ok(Ok(id)) => Some(id),
            _ => None,
        };
        drop(rx);
        self.abandon_unobserved(landed).await;
    }

    /// Drops the in-flight pin. Rollback is sent only after the mark command.
    async fn abandon_unobserved(&mut self, landed: Option<u64>) {
        let action = self.lock_state().taint.discard_pending(landed);
        self.pinned = false;
        self.checkpoint_id = None;
        if let PinRollback::Clear { preserve } = action {
            let _ = self.shared.parent.rollback_mark(preserve).await;
        }
    }

    async fn create_child(
        &mut self,
        config: ChildSessionConfig,
        call: &CancellationToken,
        caller: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let slot = Arc::new(Mutex::new(None));
        self.slot = Some(Arc::clone(&slot));
        let factory = self.shared.factory.clone();
        let create = factory.create_tracked(config, Arc::clone(&slot));
        tokio::pin!(create);
        let created = tokio::select! {
            biased;
            _ = call.cancelled() => Err(SubagentError::Cancelled),
            _ = caller.cancelled() => Err(SubagentError::Cancelled),
            _ = self.shared.lifetime.cancelled() => Err(SubagentError::Cancelled),
            result = &mut create => result.map_err(host_err),
        };
        drop(create);
        let leftover = self.slot.as_ref().and_then(|slot| {
            slot.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
        });
        if let Err(err) = created {
            if let Some(handle) = leftover {
                let _ = handle.shutdown().await;
            }
            return Err(err);
        }
        let Some(handle) = leftover else {
            return Err(SubagentError::Runtime(
                "child session handle missing".into(),
            ));
        };
        let path = handle.session_path().to_string_lossy().into_owned();
        self.handle = Some(handle);
        self.update_record(|record| {
            record.snapshot.session_path = Some(path);
            record.updated_at = utc_now();
        })?;
        Ok(())
    }

    fn subscribe(&mut self) -> Result<(), SubagentError> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| SubagentError::Runtime("child session handle missing".into()))?;
        let mut events = handle
            .subscribe()
            .map_err(|_| SubagentError::Runtime("child events unavailable".into()))?;
        self.drain = Some(tokio::spawn(async move {
            while events.recv().await.is_some() {}
        }));
        Ok(())
    }

    async fn accept_initial(
        &mut self,
        message: String,
        call: &CancellationToken,
        caller: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let handle = self
            .handle
            .as_ref()
            .ok_or_else(|| SubagentError::Runtime("child session handle missing".into()))?;
        let submitted = handle
            .submit_prompt(message)
            .map_err(SubagentError::Runtime)?;
        let prompt_id = submitted.prompt_id.clone();
        self.update_record(|record| {
            record.snapshot.submission_id = Some(prompt_id);
            record.updated_at = utc_now();
        })?;
        let mut accepted = submitted.accepted;
        if let Err(err) = self
            .pause(SpawnPause::BeforeAcceptObserve, call, caller)
            .await
        {
            return self.note_cancelled_accept(accepted, err).await;
        }
        let outcome = tokio::select! {
            biased;
            _ = call.cancelled() => Err(SubagentError::Cancelled),
            _ = caller.cancelled() => Err(SubagentError::Cancelled),
            _ = self.shared.lifetime.cancelled() => Err(SubagentError::Cancelled),
            value = &mut accepted => Ok(value),
        };
        match outcome {
            Ok(Ok(Ok(()))) => {
                self.accepted = true;
                Ok(())
            }
            Ok(Ok(Err(message))) => Err(SubagentError::Runtime(message)),
            Ok(Err(_)) => Err(SubagentError::Runtime("session actor closed".into())),
            Err(err) => self.note_cancelled_accept(accepted, err).await,
        }
    }

    /// The child sending `Ok(())` is the linearization point, even if cancel won the select.
    /// `close` leaves a value sent before it visible to `try_recv` and rejects a later send.
    async fn note_cancelled_accept(
        &mut self,
        mut accepted: oneshot::Receiver<Result<(), String>>,
        err: SubagentError,
    ) -> Result<(), SubagentError> {
        self.park_spawn_gate(SpawnPause::CancelledAcceptBeforeClose)
            .await;
        accepted.close();
        match accepted.try_recv() {
            Ok(Ok(())) => {
                self.accepted = true;
                Err(SubagentError::Cancelled)
            }
            Ok(Err(message)) => Err(SubagentError::Runtime(message)),
            Err(_) => Err(err),
        }
    }

    /// Waits even though cancel has already won. `until_stop` would return immediately.
    async fn park_spawn_gate(&self, phase: SpawnPause) {
        let gate = self
            .shared
            .gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(gate) = gate else {
            return;
        };
        if gate.pause_at != phase {
            return;
        }
        let release = gate.release.notified();
        tokio::pin!(release);
        gate.entered_count.fetch_add(1, Ordering::SeqCst);
        gate.entered.notify_one();
        release.await;
    }

    fn commit(&mut self, generation: u64) -> Result<SubagentSpawnResult, SubagentError> {
        let id = self
            .agent_id
            .clone()
            .ok_or_else(|| SubagentError::Runtime("subagent id missing".into()))?;
        let running = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.generation != generation {
                return Err(SubagentError::Cancelled);
            }
            let mut record = state
                .records
                .get(&id)
                .cloned()
                .ok_or(SubagentError::Cancelled)?;
            record.resident = true;
            record.reloadable = true;
            record.updated_at = utc_now();
            record.snapshot.status = SubagentStatus::Running;
            record.snapshot.resident = true;
            record.snapshot.reloadable = true;
            record
        };
        self.shared.store.write_record(&running)?;
        let handle = self
            .handle
            .take()
            .ok_or_else(|| SubagentError::Runtime("child session handle missing".into()))?;
        let events = self
            .drain
            .take()
            .ok_or_else(|| SubagentError::Runtime("child events unavailable".into()))?;
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.generation != generation {
                self.handle = Some(handle);
                self.drain = Some(events);
                return Err(SubagentError::Cancelled);
            }
            state.reserved = state.reserved.saturating_sub(1);
            state.resident += 1;
            if let Some(guard) = self.guard.as_ref() {
                guard.disarm();
            }
            state.records.insert(id.clone(), running.clone());
            state
                .runtimes
                .insert(id.clone(), Resident { handle, events });
        }
        Ok(SubagentSpawnResult {
            agent_id: id,
            submission_id: running.snapshot.submission_id.clone().unwrap_or_default(),
            status: SubagentStatus::Running,
            resident: true,
            reloadable: true,
        })
    }

    fn update_record(&self, mutate: impl FnOnce(&mut SubagentRecord)) -> Result<(), SubagentError> {
        let id = self
            .agent_id
            .clone()
            .ok_or_else(|| SubagentError::Runtime("subagent id missing".into()))?;
        let record = {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(record) = state.records.get_mut(&id) else {
                return Err(SubagentError::NotFound);
            };
            mutate(record);
            record.clone()
        };
        self.shared.store.write_record(&record)
    }

    async fn cleanup(&mut self, rollback_taint: bool) {
        if let Some(task) = self.drain.take() {
            task.abort();
        }
        let mut handle = self.handle.take();
        if handle.is_none() {
            if let Some(slot) = self.slot.take() {
                handle = slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
            }
        }
        if let Some(handle) = handle {
            let _ = handle.shutdown().await;
        }
        if let Some(id) = self.agent_id.clone() {
            self.shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .records
                .remove(&id);
            let _ = self.shared.store.remove_record(&id);
        }
        self.guard.take();
        if rollback_taint && self.pinned && !self.accepted {
            let shared = Arc::clone(&self.shared);
            let _lock = shared.taint_lock.lock().await;
            let action = match self.checkpoint_id {
                Some(id) => self.lock_state().taint.release_kept(id),
                None => self.lock_state().taint.discard_pending(None),
            };
            self.pinned = false;
            if let PinRollback::Clear { preserve } = action {
                let _ = shared.parent.rollback_mark(preserve).await;
            }
        }
    }
}

fn stopped(call: &CancellationToken, caller: &CancellationToken, life: &CancellationToken) -> bool {
    call.is_cancelled() || caller.is_cancelled() || life.is_cancelled()
}

async fn until_stop<T>(
    call: &CancellationToken,
    caller: &CancellationToken,
    life: &CancellationToken,
    fut: impl std::future::Future<Output = T>,
) -> Result<T, SubagentError> {
    tokio::select! {
        biased;
        _ = call.cancelled() => Err(SubagentError::Cancelled),
        _ = caller.cancelled() => Err(SubagentError::Cancelled),
        _ = life.cancelled() => Err(SubagentError::Cancelled),
        value = fut => Ok(value),
    }
}

fn host_err(err: HostError) -> SubagentError {
    SubagentError::Runtime(err.to_string())
}

fn utc_now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}
