use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;

use crate::presentation::ToolDisplayStatus;
use crate::task_logs::TaskLogStore;

pub const MAX_ACTIVE_TASKS: usize = 32;
pub const MAX_UNDELIVERED_TASKS: usize = 256;
pub const MAX_COMPLETED_TASKS: usize = 64;
pub const SIGTERM_GRACE: Duration = Duration::from_millis(200);
pub const DEFAULT_PIPE_DRAIN: Duration = Duration::from_millis(2000);
pub const STOP_POST_KILL_DRAIN: Duration = Duration::from_millis(200);
pub const REAP_TIMEOUT: Duration = Duration::from_millis(500);
pub const SHUTDOWN_BUDGET: Duration = Duration::from_millis(3000);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskPhase {
    Starting,
    Running,
    Draining,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopOrigin {
    Model,
    User,
    SessionClosed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminationReason {
    Exited(i32),
    Signaled(i32),
    TimedOut,
    UserStopped,
    ModelStopped,
    SessionClosed,
    InterruptedOnRestart,
    WaitError(String),
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogAvailability {
    Available,
    Unavailable,
    Incomplete(String),
    Evicted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputDrainState {
    Complete,
    Incomplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Running,
    Exited(i32),
    Signaled(i32),
    Killed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillOutcome {
    Killed,
    AlreadyExited,
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CapacityError {
    #[error("Maximum active background tasks ({0}) reached")]
    TooManyActive(usize),
    #[error("Maximum undelivered background tasks ({0}) reached")]
    TooManyUndelivered(usize),
    #[error("Task registry is shutting down")]
    ShuttingDown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecordSnapshot {
    pub id: String,
    pub tool_call_id: Option<String>,
    pub owner_session_id: Option<String>,
    pub command: String,
    pub description: Option<String>,
    pub cwd: Option<String>,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    pub phase: TaskPhase,
    pub termination: Option<TerminationReason>,
    pub cleanup_unconfirmed: bool,
    pub output_drain_incomplete: bool,
    pub log_availability: LogAvailability,
    pub output_bytes: u64,
    pub tail_preview: String,
    #[serde(default)]
    pub needs_model_delivery: bool,
    #[serde(default = "default_true")]
    pub origin_branch_active: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStartEvent {
    pub id: String,
    pub command: String,
    pub description: Option<String>,
    pub cwd: Option<String>,
    pub started_at_ms: u64,
    pub tool_call_id: Option<String>,
    pub owner_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCompleteEvent {
    pub id: String,
    pub snapshot: TaskRecordSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskLifecycleEvent {
    Started(TaskStartEvent),
    Completed(TaskCompleteEvent),
    ForegroundSpawned { call_id: String },
    ForegroundCleared { call_id: String },
}

#[derive(Clone)]
pub struct TaskEventSink {
    sender: tokio::sync::mpsc::UnboundedSender<TaskLifecycleEvent>,
}

impl TaskEventSink {
    pub fn new(sender: tokio::sync::mpsc::UnboundedSender<TaskLifecycleEvent>) -> Self {
        Self { sender }
    }

    pub fn channel() -> (Self, tokio::sync::mpsc::UnboundedReceiver<TaskLifecycleEvent>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Self::new(tx), rx)
    }

    pub fn emit_started(&self, event: TaskStartEvent) {
        let _ = self.sender.send(TaskLifecycleEvent::Started(event));
    }

    pub fn emit_completed(&self, event: TaskCompleteEvent) {
        let _ = self.sender.send(TaskLifecycleEvent::Completed(event));
    }

    pub fn emit_foreground_spawned(&self, call_id: String) {
        let _ = self.sender.send(TaskLifecycleEvent::ForegroundSpawned { call_id });
    }

    pub fn emit_foreground_cleared(&self, call_id: String) {
        let _ = self.sender.send(TaskLifecycleEvent::ForegroundCleared { call_id });
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShutdownCleanupReport {
    pub cleanup_unconfirmed_task_ids: Vec<String>,
    pub timed_out: bool,
}

impl TaskStatus {
    pub fn is_running(self) -> bool {
        matches!(self, TaskStatus::Running)
    }

    pub fn as_line(&self) -> String {
        match self {
            TaskStatus::Running => "running".into(),
            TaskStatus::Exited(code) => format!("exit: {code}"),
            TaskStatus::Signaled(sig) => format!("signal: {sig}"),
            TaskStatus::Killed => "killed".into(),
        }
    }
}

pub(crate) fn display_status(status: TaskStatus) -> ToolDisplayStatus {
    match status {
        TaskStatus::Running => ToolDisplayStatus::Running,
        TaskStatus::Exited(0) => ToolDisplayStatus::Completed { exit_code: Some(0) },
        TaskStatus::Exited(code) => ToolDisplayStatus::Failed {
            exit_code: Some(code),
        },
        TaskStatus::Signaled(signal) => ToolDisplayStatus::Signaled { signal },
        TaskStatus::Killed => ToolDisplayStatus::Killed,
    }
}

#[derive(Debug, Clone)]
pub struct TaskSnapshot {
    pub id: String,
    pub command: String,
    pub status: TaskStatus,
    pub output: String,
}

/// Live background command, without status or output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningTaskSnapshot {
    pub id: String,
    pub command: String,
}

pub struct BackgroundTask {
    pub command: String,
    pub description: Option<String>,
    pub tool_call_id: Option<String>,
    pub owner_session_id: Option<String>,
    pub cwd: Option<String>,
    pub started_at_ms: u64,
    pub finished_at_ms: Mutex<Option<u64>>,
    pub pgid: i32,
    pub output: Arc<Mutex<String>>,
    pub status: Arc<Mutex<TaskStatus>>,
    pub notify: Arc<Notify>,
    pub waiter: Mutex<Option<JoinHandle<()>>>,
    pub pump: Mutex<Option<JoinHandle<()>>>,
    pub completed_seq: Arc<AtomicU64>,
    pub active_waiters: Arc<AtomicUsize>,
    pub phase: Mutex<TaskPhase>,
    pub provisional_exit: Mutex<Option<TerminationReason>>,
    pub final_termination: Mutex<Option<TerminationReason>>,
    pub stop_intent: Mutex<Option<StopOrigin>>,
    pub stop_notify: Arc<Notify>,
    pub terminal_tx: watch::Sender<Option<TaskRecordSnapshot>>,
    pub terminal_rx: watch::Receiver<Option<TaskRecordSnapshot>>,
    pub cleanup_unconfirmed: Arc<AtomicBool>,
    pub output_drain_incomplete: Arc<AtomicBool>,
    pub log_availability: Mutex<LogAvailability>,
    pub needs_model_delivery: Arc<AtomicBool>,
    pub origin_branch_active: Arc<AtomicBool>,
}

impl BackgroundTask {
    pub fn new_test(
        command: String,
        pgid: i32,
        output: Arc<Mutex<String>>,
        status: TaskStatus,
    ) -> Self {
        let (terminal_tx, terminal_rx) = watch::channel(None);
        let phase = if status.is_running() {
            TaskPhase::Running
        } else {
            TaskPhase::Terminal
        };
        let final_termination = match status {
            TaskStatus::Exited(c) => Some(TerminationReason::Exited(c)),
            TaskStatus::Signaled(s) => Some(TerminationReason::Signaled(s)),
            TaskStatus::Killed => Some(TerminationReason::UserStopped),
            TaskStatus::Running => None,
        };
        Self {
            command,
            description: None,
            tool_call_id: None,
            owner_session_id: None,
            cwd: None,
            started_at_ms: 0,
            finished_at_ms: Mutex::new(None),
            pgid,
            output,
            status: Arc::new(Mutex::new(status)),
            notify: Arc::new(Notify::new()),
            waiter: Mutex::new(None),
            pump: Mutex::new(None),
            completed_seq: Arc::new(AtomicU64::new(0)),
            active_waiters: Arc::new(AtomicUsize::new(0)),
            phase: Mutex::new(phase),
            provisional_exit: Mutex::new(None),
            final_termination: Mutex::new(final_termination),
            stop_intent: Mutex::new(None),
            stop_notify: Arc::new(Notify::new()),
            terminal_tx,
            terminal_rx,
            cleanup_unconfirmed: Arc::new(AtomicBool::new(false)),
            output_drain_incomplete: Arc::new(AtomicBool::new(false)),
            log_availability: Mutex::new(LogAvailability::Available),
            needs_model_delivery: Arc::new(AtomicBool::new(false)),
            origin_branch_active: Arc::new(AtomicBool::new(true)),
        }
    }

    pub fn new_with_handles(
        command: String,
        pgid: i32,
        output: Arc<Mutex<String>>,
        status: Arc<Mutex<TaskStatus>>,
        notify: Arc<Notify>,
        waiter: Option<JoinHandle<()>>,
        pump: Option<JoinHandle<()>>,
        completed_seq: Arc<AtomicU64>,
    ) -> Self {
        let (terminal_tx, terminal_rx) = watch::channel(None);
        Self {
            command,
            description: None,
            tool_call_id: None,
            owner_session_id: None,
            cwd: None,
            started_at_ms: 0,
            finished_at_ms: Mutex::new(None),
            pgid,
            output,
            status,
            notify,
            waiter: Mutex::new(waiter),
            pump: Mutex::new(pump),
            completed_seq,
            active_waiters: Arc::new(AtomicUsize::new(0)),
            phase: Mutex::new(TaskPhase::Running),
            provisional_exit: Mutex::new(None),
            final_termination: Mutex::new(None),
            stop_intent: Mutex::new(None),
            stop_notify: Arc::new(Notify::new()),
            terminal_tx,
            terminal_rx,
            cleanup_unconfirmed: Arc::new(AtomicBool::new(false)),
            output_drain_incomplete: Arc::new(AtomicBool::new(false)),
            log_availability: Mutex::new(LogAvailability::Available),
            needs_model_delivery: Arc::new(AtomicBool::new(true)),
            origin_branch_active: Arc::new(AtomicBool::new(true)),
        }
    }
}

pub struct TaskReservation {
    registry: TaskRegistry,
    active_reserved: bool,
    undelivered_reserved: bool,
}

impl TaskReservation {
    pub fn release_foreground_completed(mut self) {
        self.release_internal();
    }

    pub fn release_start_failed(mut self) {
        self.release_internal();
    }

    fn release_internal(&mut self) {
        if self.active_reserved || self.undelivered_reserved {
            let mut inner = self.registry.inner.lock().expect("task registry");
            if self.active_reserved {
                inner.active_count = inner.active_count.saturating_sub(1);
                self.active_reserved = false;
            }
            if self.undelivered_reserved {
                inner.undelivered_count = inner.undelivered_count.saturating_sub(1);
                self.undelivered_reserved = false;
            }
        }
    }
}

impl Drop for TaskReservation {
    fn drop(&mut self) {
        self.release_internal();
    }
}

struct RegistryInner {
    tasks: HashMap<String, BackgroundTask>,
    active_count: usize,
    undelivered_count: usize,
    shutting_down: bool,
    event_sink: Option<TaskEventSink>,
    log_store: Option<Arc<TaskLogStore>>,
    owner_session_id: Option<String>,
}

#[derive(Clone)]
pub struct TaskRegistry {
    inner: Arc<Mutex<RegistryInner>>,
    completion_counter: Arc<AtomicU64>,
}

impl Default for TaskRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(RegistryInner {
                tasks: HashMap::new(),
                active_count: 0,
                undelivered_count: 0,
                shutting_down: false,
                event_sink: None,
                log_store: None,
                owner_session_id: None,
            })),
            completion_counter: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn with_event_sink(sink: TaskEventSink) -> Self {
        let registry = Self::new();
        registry.inner.lock().expect("task registry").event_sink = Some(sink);
        registry
    }

    pub fn set_event_sink(&self, sink: TaskEventSink) {
        self.inner.lock().expect("task registry").event_sink = Some(sink);
    }

    pub fn set_owner_session_id(&self, session_id: impl Into<String>) {
        self.inner.lock().expect("task registry").owner_session_id = Some(session_id.into());
    }

    pub fn owner_session_id(&self) -> Option<String> {
        self.inner.lock().expect("task registry").owner_session_id.clone()
    }

    pub fn with_log_store(self, store: Arc<TaskLogStore>) -> Self {
        self.inner.lock().expect("task registry").log_store = Some(store);
        self
    }

    pub fn set_log_store(&self, store: Arc<TaskLogStore>) {
        self.inner.lock().expect("task registry").log_store = Some(store);
    }

    pub fn log_store(&self) -> Option<Arc<TaskLogStore>> {
        self.inner.lock().expect("task registry").log_store.clone()
    }

    pub fn read_task_log_page(
        &self,
        task_id: &str,
        offset: u64,
        length: usize,
    ) -> Result<crate::task_logs::TaskLogPage, String> {
        if self.snapshot(task_id).is_none() && self.record_snapshot(task_id).is_none() {
            return Err(format!("task '{task_id}' not found in current session"));
        }
        let store = self.log_store().ok_or_else(|| {
            format!("task log unavailable for {task_id} (no log storage configured)")
        })?;
        store
            .read_log_page(task_id, offset, length)
            .map_err(|e| e.to_string())
    }

    pub fn append_log_chunk(&self, id: &str, chunk: &[u8]) {
        let store = {
            let inner = self.inner.lock().expect("task registry");
            inner.log_store.clone()
        };
        if let Some(s) = store {
            s.append_chunk(id, chunk);
        }
    }

    pub fn reserve_capacity(&self) -> Result<TaskReservation, CapacityError> {
        let mut inner = self.inner.lock().expect("task registry");
        if inner.shutting_down {
            return Err(CapacityError::ShuttingDown);
        }
        if inner.active_count >= MAX_ACTIVE_TASKS {
            return Err(CapacityError::TooManyActive(MAX_ACTIVE_TASKS));
        }
        if inner.undelivered_count >= MAX_UNDELIVERED_TASKS {
            return Err(CapacityError::TooManyUndelivered(MAX_UNDELIVERED_TASKS));
        }
        inner.active_count += 1;
        inner.undelivered_count += 1;
        Ok(TaskReservation {
            registry: self.clone(),
            active_reserved: true,
            undelivered_reserved: true,
        })
    }

    pub fn register_reserved(
        &self,
        reservation: TaskReservation,
        command: String,
        pgid: i32,
        output: Arc<Mutex<String>>,
        description: Option<String>,
    ) -> String {
        self.register_reserved_full(reservation, command, pgid, output, description, None, None)
    }

    pub fn register_reserved_full(
        &self,
        mut reservation: TaskReservation,
        command: String,
        pgid: i32,
        output: Arc<Mutex<String>>,
        description: Option<String>,
        tool_call_id: Option<String>,
        cwd: Option<String>,
    ) -> String {
        reservation.active_reserved = false;
        reservation.undelivered_reserved = false;

        let id = format!("b-{}", uuid::Uuid::now_v7());
        let (terminal_tx, terminal_rx) = watch::channel(None);
        let started_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let owner_session_id = self.inner.lock().expect("task registry").owner_session_id.clone();

        let task = BackgroundTask {
            command: command.clone(),
            description: description.clone(),
            tool_call_id: tool_call_id.clone(),
            owner_session_id: owner_session_id.clone(),
            cwd: cwd.clone(),
            started_at_ms,
            finished_at_ms: Mutex::new(None),
            pgid,
            output,
            status: Arc::new(Mutex::new(TaskStatus::Running)),
            notify: Arc::new(Notify::new()),
            waiter: Mutex::new(None),
            pump: Mutex::new(None),
            completed_seq: Arc::new(AtomicU64::new(0)),
            active_waiters: Arc::new(AtomicUsize::new(0)),
            phase: Mutex::new(TaskPhase::Running),
            provisional_exit: Mutex::new(None),
            final_termination: Mutex::new(None),
            stop_intent: Mutex::new(None),
            stop_notify: Arc::new(Notify::new()),
            terminal_tx,
            terminal_rx,
            cleanup_unconfirmed: Arc::new(AtomicBool::new(false)),
            output_drain_incomplete: Arc::new(AtomicBool::new(false)),
            log_availability: Mutex::new(LogAvailability::Available),
            needs_model_delivery: Arc::new(AtomicBool::new(true)),
            origin_branch_active: Arc::new(AtomicBool::new(true)),
        };

        let start_event = TaskStartEvent {
            id: id.clone(),
            command,
            description,
            cwd,
            started_at_ms,
            tool_call_id,
            owner_session_id,
        };

        {
            let mut inner = self.inner.lock().expect("task registry");
            let snap = self.record_snapshot_locked(&id, &task);
            inner.tasks.insert(id.clone(), task);
            prune_completed_locked(&mut inner);
            if let Some(store) = inner.log_store.clone() {
                store.register_task(&id, snap);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = store.sync_meta().await;
                    });
                }
            }
            if let Some(sink) = inner.event_sink.as_ref() {
                sink.emit_started(start_event);
            }
        }

        id
    }

    pub fn insert(&self, task: BackgroundTask) -> String {
        let id = format!("b-{}", uuid::Uuid::now_v7());
        let is_running = task.status.lock().expect("status").is_running();
        let start_event = TaskStartEvent {
            id: id.clone(),
            command: task.command.clone(),
            description: task.description.clone(),
            cwd: task.cwd.clone(),
            started_at_ms: task.started_at_ms,
            tool_call_id: task.tool_call_id.clone(),
            owner_session_id: task.owner_session_id.clone(),
        };

        {
            let mut inner = self.inner.lock().expect("task registry");
            if is_running {
                inner.active_count += 1;
            }
            if task.needs_model_delivery.load(Ordering::Acquire) {
                inner.undelivered_count += 1;
            }
            let snap = self.record_snapshot_locked(&id, &task);
            inner.tasks.insert(id.clone(), task);
            prune_completed_locked(&mut inner);
            if let Some(store) = inner.log_store.clone() {
                store.register_task(&id, snap);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = store.sync_meta().await;
                    });
                }
            }
            if let Some(sink) = inner.event_sink.as_ref() {
                sink.emit_started(start_event);
            }
        }

        id
    }

    pub fn insert_test_task(
        &self,
        command: &str,
        output: Arc<Mutex<String>>,
        status: TaskStatus,
    ) -> String {
        let task = BackgroundTask::new_test(command.to_string(), 1, output, status);
        self.insert(task)
    }

    pub fn transition_to_draining(
        &self,
        id: &str,
        candidate_natural_exit: TerminationReason,
    ) -> bool {
        let inner = self.inner.lock().expect("task registry");
        let Some(task) = inner.tasks.get(id) else {
            return false;
        };
        let mut phase = task.phase.lock().expect("task phase");
        if *phase == TaskPhase::Starting || *phase == TaskPhase::Running {
            *phase = TaskPhase::Draining;
            *task.provisional_exit.lock().expect("provisional exit") =
                Some(candidate_natural_exit);
            true
        } else {
            false
        }
    }

    pub fn commit_terminal(
        &self,
        id: &str,
        candidate_reason: TerminationReason,
        cleanup_unconfirmed: bool,
        output_drain_incomplete: bool,
        log_avail: Option<LogAvailability>,
    ) -> Option<TaskRecordSnapshot> {
        let (snapshot, notify) = {
            let mut inner = self.inner.lock().expect("task registry");
            let (snap, complete_event, notify) = {
                let task = inner.tasks.get(id)?;
                let mut phase = task.phase.lock().expect("task phase");
                if *phase == TaskPhase::Terminal {
                    drop(phase);
                    return self.record_snapshot_locked(id, task);
                }

                let stop_intent = *task.stop_intent.lock().expect("stop intent");
                let final_reason = match stop_intent {
                    Some(StopOrigin::User) => TerminationReason::UserStopped,
                    Some(StopOrigin::Model) => TerminationReason::ModelStopped,
                    Some(StopOrigin::SessionClosed) => TerminationReason::SessionClosed,
                    None => candidate_reason,
                };

                *phase = TaskPhase::Terminal;
                drop(phase);

                *task.final_termination.lock().expect("final termination") =
                    Some(final_reason.clone());
                let finished_at_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                *task.finished_at_ms.lock().expect("finished at") = Some(finished_at_ms);

                let legacy_status = match &final_reason {
                    TerminationReason::Exited(c) => TaskStatus::Exited(*c),
                    TerminationReason::Signaled(s) => TaskStatus::Signaled(*s),
                    TerminationReason::TimedOut
                    | TerminationReason::UserStopped
                    | TerminationReason::ModelStopped
                    | TerminationReason::SessionClosed
                    | TerminationReason::InterruptedOnRestart
                    | TerminationReason::WaitError(_)
                    | TerminationReason::Unknown => TaskStatus::Killed,
                };
                *task.status.lock().expect("task status") = legacy_status;

                let seq = self.completion_counter.fetch_add(1, Ordering::AcqRel) + 1;
                task.completed_seq.store(seq, Ordering::Release);

                task.cleanup_unconfirmed
                    .store(cleanup_unconfirmed, Ordering::Release);
                task.output_drain_incomplete
                    .store(output_drain_incomplete, Ordering::Release);
                if let Some(la) = log_avail {
                    *task.log_availability.lock().expect("log availability") = la;
                }

                let snap = self.record_snapshot_locked(id, task)?;
                let _ = task.terminal_tx.send(Some(snap.clone()));

                let complete_event = TaskCompleteEvent {
                    id: id.to_string(),
                    snapshot: snap.clone(),
                };

                (snap, complete_event, task.notify.clone())
            };

            inner.active_count = inner.active_count.saturating_sub(1);
            prune_completed_locked(&mut inner);
            if let Some(store) = inner.log_store.clone() {
                store.mark_terminal_with_snapshot(id, snap.clone());
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = store.sync_meta().await;
                    });
                }
            }
            if let Some(sink) = inner.event_sink.as_ref() {
                sink.emit_completed(complete_event);
            }

            (snap, notify)
        };

        notify.notify_waiters();

        Some(snapshot)
    }

    pub fn mark_cleanup_unconfirmed(&self, id: &str) {
        let inner = self.inner.lock().expect("task registry");
        if let Some(task) = inner.tasks.get(id) {
            task.cleanup_unconfirmed.store(true, Ordering::Release);
        }
    }

    pub fn stop_notify(&self, id: &str) -> Option<Arc<Notify>> {
        let inner = self.inner.lock().expect("task registry");
        let task = inner.tasks.get(id)?;
        Some(task.stop_notify.clone())
    }

    pub fn mark_delivered(&self, id: &str) {
        let mut inner = self.inner.lock().expect("task registry");
        if let Some(task) = inner.tasks.get(id) {
            if task.needs_model_delivery.swap(false, Ordering::AcqRel) {
                inner.undelivered_count = inner.undelivered_count.saturating_sub(1);
            }
        }
        if let Some(store) = inner.log_store.clone() {
            store.mark_delivered(id);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = store.sync_meta().await;
                });
            }
        }
        prune_completed_locked(&mut inner);
    }

    pub fn mark_completed(&self, completed_seq: &AtomicU64) {
        let seq = self.completion_counter.fetch_add(1, Ordering::AcqRel) + 1;
        completed_seq.store(seq, Ordering::Release);
        prune_completed_locked(&mut self.inner.lock().expect("task registry"));
    }

    pub fn attach_pump(&self, id: &str, pump: JoinHandle<()>) {
        let inner = self.inner.lock().expect("task registry");
        if let Some(task) = inner.tasks.get(id) {
            *task.pump.lock().expect("task pump") = Some(pump);
        }
    }

    pub fn known_ids(&self) -> Vec<String> {
        let inner = self.inner.lock().expect("task registry");
        let mut ids: Vec<String> = inner.tasks.keys().cloned().collect();
        ids.sort();
        ids
    }

    pub fn snapshots(&self) -> Vec<TaskSnapshot> {
        self.known_ids()
            .into_iter()
            .filter_map(|id| self.snapshot(&id))
            .collect()
    }

    /// Running tasks only, ordered like `snapshots`. Does not read task output.
    pub fn running_snapshots(&self) -> Vec<RunningTaskSnapshot> {
        let inner = self.inner.lock().expect("task registry");
        let mut rows = Vec::new();
        for (id, task) in inner.tasks.iter() {
            let status = *task.status.lock().expect("task status");
            if !status.is_running() {
                continue;
            }
            rows.push(RunningTaskSnapshot {
                id: id.clone(),
                command: task.command.clone(),
            });
        }
        rows.sort_by(|left, right| left.id.cmp(&right.id));
        rows
    }

    pub fn not_found_message(&self, id: &str, bash_label: bool) -> String {
        let known = self.known_ids();
        if known.is_empty() {
            format!("Task {id} not found. No background tasks exist in this session.")
        } else if bash_label {
            format!(
                "Task {id} not found. Known bash task IDs: [{}]",
                known.join(", ")
            )
        } else {
            format!(
                "Task {id} not found. Known task IDs: [{}]",
                known.join(", ")
            )
        }
    }

    pub fn snapshot(&self, id: &str) -> Option<TaskSnapshot> {
        let inner = self.inner.lock().expect("task registry");
        let task = inner.tasks.get(id)?;
        let status = *task.status.lock().expect("task status");
        let output = task.output.lock().expect("task output").clone();
        Some(TaskSnapshot {
            id: id.to_string(),
            command: task.command.clone(),
            status,
            output,
        })
    }

    fn record_snapshot_locked(
        &self,
        id: &str,
        task: &BackgroundTask,
    ) -> Option<TaskRecordSnapshot> {
        let output = task.output.lock().expect("task output");
        let output_bytes = output.len() as u64;
        let tail_preview = if output.len() > 500 {
            output[output.len() - 500..].to_string()
        } else {
            output.clone()
        };
        Some(TaskRecordSnapshot {
            id: id.to_string(),
            tool_call_id: task.tool_call_id.clone(),
            owner_session_id: task.owner_session_id.clone(),
            command: task.command.clone(),
            description: task.description.clone(),
            cwd: task.cwd.clone(),
            started_at_ms: task.started_at_ms,
            finished_at_ms: *task.finished_at_ms.lock().expect("finished at"),
            phase: *task.phase.lock().expect("task phase"),
            termination: task
                .final_termination
                .lock()
                .expect("final termination")
                .clone(),
            cleanup_unconfirmed: task.cleanup_unconfirmed.load(Ordering::Acquire),
            output_drain_incomplete: task.output_drain_incomplete.load(Ordering::Acquire),
            log_availability: task.log_availability.lock().expect("log availability").clone(),
            output_bytes,
            tail_preview,
            needs_model_delivery: task.needs_model_delivery.load(Ordering::Acquire),
            origin_branch_active: task.origin_branch_active.load(Ordering::Acquire),
        })
    }

    pub fn set_origin_branch_active(&self, id: &str, active: bool) {
        let inner = self.inner.lock().expect("task registry");
        if let Some(task) = inner.tasks.get(id) {
            task.origin_branch_active.store(active, Ordering::Release);
        }
    }

    pub fn record_snapshot(&self, id: &str) -> Option<TaskRecordSnapshot> {
        let inner = self.inner.lock().expect("task registry");
        let task = inner.tasks.get(id)?;
        self.record_snapshot_locked(id, task)
    }

    pub fn record_snapshots(&self) -> Vec<TaskRecordSnapshot> {
        let inner = self.inner.lock().expect("task registry");
        let mut ids: Vec<String> = inner.tasks.keys().cloned().collect();
        ids.sort();
        ids.into_iter()
            .filter_map(|id| self.record_snapshot_locked(&id, inner.tasks.get(&id)?))
            .collect()
    }

    pub fn close_admissions(&self) {
        let mut inner = self.inner.lock().expect("task registry");
        inner.shutting_down = true;
    }

    pub fn force_reclaim_undelivered_slot(&self, id: &str) {
        let mut inner = self.inner.lock().expect("task registry");
        if let Some(task) = inner.tasks.get(id) {
            if !task.needs_model_delivery.swap(true, Ordering::AcqRel) {
                inner.undelivered_count += 1;
            }
        } else {
            inner.undelivered_count += 1;
        }
    }

    pub fn release_undelivered_slot(&self, id: &str) {
        let mut inner = self.inner.lock().expect("task registry");
        if let Some(task) = inner.tasks.get(id) {
            if task.needs_model_delivery.swap(false, Ordering::AcqRel) {
                inner.undelivered_count = inner.undelivered_count.saturating_sub(1);
            }
        } else {
            inner.undelivered_count = inner.undelivered_count.saturating_sub(1);
        }
    }

    pub fn undelivered_count(&self) -> usize {
        let inner = self.inner.lock().expect("task registry");
        inner.undelivered_count
    }

    pub async fn wait(&self, id: &str, timeout_ms: u64) -> Option<TaskSnapshot> {
        let (notify, active_waiters) = {
            let inner = self.inner.lock().expect("task registry");
            let task = inner.tasks.get(id)?;
            task.active_waiters.fetch_add(1, Ordering::AcqRel);
            (task.notify.clone(), task.active_waiters.clone())
        };
        let _waiter = ActiveWaiter {
            active_waiters,
            tasks: self.clone(),
        };
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        match self.snapshot(id) {
            Some(snap) if !snap.status.is_running() => return Some(snap),
            Some(_) => {}
            None => return None,
        }
        tokio::select! {
            _ = notified => self.snapshot(id),
            _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => self.snapshot(id),
        }
    }

    pub async fn wait_all(
        &self,
        ids: &[String],
        timeout_ms: u64,
    ) -> Vec<(String, Option<TaskSnapshot>)> {
        let snapshots = || {
            ids.iter()
                .map(|id| (id.clone(), self.snapshot(id)))
                .collect::<Vec<_>>()
        };
        if timeout_ms == 0 {
            return snapshots();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let pending: Vec<String> = ids
                .iter()
                .filter(|id| {
                    self.snapshot(id)
                        .is_some_and(|snap| snap.status.is_running())
                })
                .cloned()
                .collect();
            if pending.is_empty() {
                return snapshots();
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return snapshots();
            }
            let _ = self.wait(&pending[0], remaining.as_millis() as u64).await;
        }
    }

    pub async fn kill(&self, id: &str) -> KillOutcome {
        self.kill_with_origin(id, StopOrigin::User).await
    }

    pub async fn kill_with_origin(&self, id: &str, origin: StopOrigin) -> KillOutcome {
        let (mut terminal_rx, stop_notify, pgid, cleanup_unconfirmed) = {
            let inner = self.inner.lock().expect("task registry");
            let Some(task) = inner.tasks.get(id) else {
                return KillOutcome::NotFound;
            };
            let phase = *task.phase.lock().expect("task phase");
            let status = *task.status.lock().expect("task status");
            if phase == TaskPhase::Terminal || !status.is_running() {
                return KillOutcome::AlreadyExited;
            }
            let mut intent = task.stop_intent.lock().expect("stop intent");
            if intent.is_none() {
                *intent = Some(origin);
            }
            (
                task.terminal_rx.clone(),
                task.stop_notify.clone(),
                task.pgid,
                task.cleanup_unconfirmed.clone(),
            )
        };

        stop_notify.notify_waiters();

        if pgid > 1 && !cleanup_unconfirmed.load(Ordering::Acquire) {
            kill_pgid(pgid, libc::SIGTERM);
        }

        let converged = if let Some(snap) = wait_for_terminal(&mut terminal_rx, SIGTERM_GRACE).await {
            Some(snap)
        } else {
            if pgid > 1 && !cleanup_unconfirmed.load(Ordering::Acquire) {
                kill_pgid(pgid, libc::SIGKILL);
            }
            wait_for_terminal(&mut terminal_rx, REAP_TIMEOUT).await
        };

        if let Some(snap) = converged {
            match snap.termination {
                Some(
                    TerminationReason::UserStopped
                    | TerminationReason::ModelStopped
                    | TerminationReason::SessionClosed
                    | TerminationReason::TimedOut,
                ) => KillOutcome::Killed,
                _ => KillOutcome::AlreadyExited,
            }
        } else {
            let candidate = match origin {
                StopOrigin::User => TerminationReason::UserStopped,
                StopOrigin::Model => TerminationReason::ModelStopped,
                StopOrigin::SessionClosed => TerminationReason::SessionClosed,
            };
            self.commit_terminal(id, candidate, true, true, None);
            KillOutcome::Killed
        }
    }

    pub async fn kill_all(&self) {
        self.shutdown_all_bounded(SHUTDOWN_BUDGET).await;
    }

    pub async fn shutdown_all_bounded(&self, budget: Duration) -> ShutdownCleanupReport {
        let non_terminal_tasks: Vec<(
            String,
            i32,
            watch::Receiver<Option<TaskRecordSnapshot>>,
            Arc<Notify>,
            Arc<AtomicBool>,
        )> = {
            let mut inner = self.inner.lock().expect("task registry");
            inner.shutting_down = true;
            inner
                .tasks
                .iter()
                .filter_map(|(id, task)| {
                    let phase = *task.phase.lock().expect("task phase");
                    if phase != TaskPhase::Terminal {
                        let mut intent = task.stop_intent.lock().expect("stop intent");
                        if intent.is_none() {
                            *intent = Some(StopOrigin::SessionClosed);
                        }
                        Some((
                            id.clone(),
                            task.pgid,
                            task.terminal_rx.clone(),
                            task.stop_notify.clone(),
                            task.cleanup_unconfirmed.clone(),
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        };

        for (_, pgid, _, notify, cleanup_unconfirmed) in &non_terminal_tasks {
            notify.notify_waiters();
            if *pgid > 1 && !cleanup_unconfirmed.load(Ordering::Acquire) {
                kill_pgid(*pgid, libc::SIGTERM);
            }
        }

        let mut join_set = tokio::task::JoinSet::new();
        for (id, pgid, mut rx, _, cleanup_unconfirmed) in non_terminal_tasks {
            let sc = self.clone();
            join_set.spawn(async move {
                let converged = if wait_for_terminal(&mut rx, SIGTERM_GRACE).await.is_some() {
                    true
                } else {
                    if pgid > 1 && !cleanup_unconfirmed.load(Ordering::Acquire) {
                        kill_pgid(pgid, libc::SIGKILL);
                    }
                    wait_for_terminal(&mut rx, REAP_TIMEOUT).await.is_some()
                };

                if !converged {
                    if pgid > 1 && !cleanup_unconfirmed.load(Ordering::Acquire) {
                        kill_pgid(pgid, libc::SIGKILL);
                    }
                    sc.commit_terminal(
                        &id,
                        TerminationReason::SessionClosed,
                        true,
                        false,
                        None,
                    );
                }
            });
        }

        let timed_out = match tokio::time::timeout(budget, async {
            while join_set.join_next().await.is_some() {}
        })
        .await
        {
            Ok(_) => false,
            Err(_) => {
                let inner = self.inner.lock().expect("task registry");
                for (_, task) in inner.tasks.iter() {
                    if *task.phase.lock().expect("task phase") != TaskPhase::Terminal {
                        if task.pgid > 1 && !task.cleanup_unconfirmed.load(Ordering::Acquire) {
                            kill_pgid(task.pgid, libc::SIGKILL);
                        }
                        task.cleanup_unconfirmed.store(true, Ordering::Release);
                    }
                }
                true
            }
        };

        let unconfirmed_ids = {
            let inner = self.inner.lock().expect("task registry");
            inner
                .tasks
                .iter()
                .filter(|(_, task)| task.cleanup_unconfirmed.load(Ordering::Acquire))
                .map(|(id, _)| id.clone())
                .collect()
        };

        ShutdownCleanupReport {
            cleanup_unconfirmed_task_ids: unconfirmed_ids,
            timed_out,
        }
    }
}

async fn wait_for_terminal(
    rx: &mut watch::Receiver<Option<TaskRecordSnapshot>>,
    timeout: Duration,
) -> Option<TaskRecordSnapshot> {
    if let Some(snap) = rx.borrow().as_ref() {
        return Some(snap.clone());
    }
    let sleep = tokio::time::sleep(timeout);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            res = rx.changed() => {
                if res.is_ok() {
                    if let Some(snap) = rx.borrow().as_ref() {
                        return Some(snap.clone());
                    }
                } else {
                    return None;
                }
            }
            _ = &mut sleep => {
                return None;
            }
        }
    }
}

struct ActiveWaiter {
    active_waiters: Arc<AtomicUsize>,
    tasks: TaskRegistry,
}

impl Drop for ActiveWaiter {
    fn drop(&mut self) {
        self.active_waiters.fetch_sub(1, Ordering::AcqRel);
        prune_completed_locked(&mut self.tasks.inner.lock().expect("task registry"));
    }
}

fn prune_completed_locked(inner: &mut RegistryInner) {
    let mut eligible = inner
        .tasks
        .iter()
        .filter_map(|(id, task)| {
            let phase = *task.phase.lock().expect("task phase");
            let needs_delivery = task.needs_model_delivery.load(Ordering::Acquire);
            let active_waiters = task.active_waiters.load(Ordering::Acquire);
            let seq = task.completed_seq.load(Ordering::Acquire);
            if phase == TaskPhase::Terminal && !needs_delivery && active_waiters == 0 && seq > 0 {
                Some((id.clone(), seq))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();

    if eligible.len() <= MAX_COMPLETED_TASKS {
        return;
    }
    eligible.sort_unstable_by_key(|(_, seq)| *seq);
    let remove_count = eligible.len().saturating_sub(MAX_COMPLETED_TASKS);
    for (id, _) in eligible.into_iter().take(remove_count) {
        inner.tasks.remove(&id);
    }
}

pub(crate) fn kill_pgid(pgid: i32, sig: i32) {
    // Safety: `pgid` is the process group created for a bash child via
    // `process_group(0)`. Negating it addresses the group, not a single PID.
    let _ = unsafe { libc::kill(-pgid, sig) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use crate::process_group::{
        reap_leader, terminate_controlled_pgid, wait_leader_unreaped, ChildOwnershipGuard,
    };

    fn completed_task(seq: u64) -> BackgroundTask {
        let (terminal_tx, terminal_rx) = watch::channel(None);
        BackgroundTask {
            command: format!("command-{seq}"),
            description: None,
            tool_call_id: None,
            owner_session_id: None,
            cwd: None,
            started_at_ms: 0,
            finished_at_ms: Mutex::new(Some(0)),
            pgid: 1,
            output: Arc::new(Mutex::new(String::new())),
            status: Arc::new(Mutex::new(TaskStatus::Exited(0))),
            notify: Arc::new(Notify::new()),
            waiter: Mutex::new(None),
            pump: Mutex::new(None),
            completed_seq: Arc::new(AtomicU64::new(seq)),
            active_waiters: Arc::new(AtomicUsize::new(0)),
            phase: Mutex::new(TaskPhase::Terminal),
            provisional_exit: Mutex::new(Some(TerminationReason::Exited(0))),
            final_termination: Mutex::new(Some(TerminationReason::Exited(0))),
            stop_intent: Mutex::new(None),
            stop_notify: Arc::new(Notify::new()),
            terminal_tx,
            terminal_rx,
            cleanup_unconfirmed: Arc::new(AtomicBool::new(false)),
            output_drain_incomplete: Arc::new(AtomicBool::new(false)),
            log_availability: Mutex::new(LogAvailability::Available),
            needs_model_delivery: Arc::new(AtomicBool::new(false)),
            origin_branch_active: Arc::new(AtomicBool::new(true)),
        }
    }

    #[test]
    fn completed_task_retention_is_bounded() {
        let registry = TaskRegistry::new();
        {
            let mut inner = registry.inner.lock().expect("registry");
            for seq in 1..=(MAX_COMPLETED_TASKS as u64 + 5) {
                inner
                    .tasks
                    .insert(format!("task-{seq}"), completed_task(seq));
            }
            inner.tasks["task-1"].active_waiters.store(1, Ordering::Release);
            prune_completed_locked(&mut inner);
            assert_eq!(inner.tasks.len(), MAX_COMPLETED_TASKS + 1);
            assert!(inner.tasks.contains_key("task-1"));
            assert!(inner.tasks.contains_key(&format!("task-{}", MAX_COMPLETED_TASKS + 5)));

            inner.tasks["task-1"].active_waiters.store(0, Ordering::Release);
            prune_completed_locked(&mut inner);
            assert_eq!(inner.tasks.len(), MAX_COMPLETED_TASKS);
            assert!(!inner.tasks.contains_key("task-1"));
        }
    }

    #[tokio::test]
    async fn kill_unknown_task_is_not_found() {
        let tasks = TaskRegistry::new();
        assert_eq!(tasks.kill("b-nope").await, KillOutcome::NotFound);
    }

    #[test]
    fn display_status_maps_task_status() {
        assert_eq!(
            display_status(TaskStatus::Running),
            ToolDisplayStatus::Running
        );
        assert_eq!(
            display_status(TaskStatus::Exited(0)),
            ToolDisplayStatus::Completed { exit_code: Some(0) }
        );
        assert_eq!(
            display_status(TaskStatus::Exited(7)),
            ToolDisplayStatus::Failed { exit_code: Some(7) }
        );
        assert_eq!(
            display_status(TaskStatus::Signaled(15)),
            ToolDisplayStatus::Signaled { signal: 15 }
        );
        assert_eq!(
            display_status(TaskStatus::Killed),
            ToolDisplayStatus::Killed
        );
    }

    fn registered_task(
        command: &str,
        output: Arc<Mutex<String>>,
        status: TaskStatus,
    ) -> BackgroundTask {
        BackgroundTask::new_test(command.to_string(), 1, output, status)
    }

    fn snapshot_bytes(snaps: &[RunningTaskSnapshot]) -> usize {
        snaps
            .iter()
            .map(|snap| snap.id.len() + snap.command.len())
            .sum()
        }

    #[test]
    fn running_snapshots_skip_output_and_finished_tasks() {
        let tasks = TaskRegistry::new();
        let running_output = Arc::new(Mutex::new(String::from("partial")));
        let finished_output = Arc::new(Mutex::new("z".repeat(250_000)));
        let running_id = tasks.insert(registered_task(
            "echo hello",
            Arc::clone(&running_output),
            TaskStatus::Running,
        ));
        let finished_id = tasks.insert(registered_task(
            "echo bye",
            finished_output,
            TaskStatus::Exited(0),
        ));

        let snaps = tasks.running_snapshots();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].id, running_id);
        assert_eq!(snaps[0].command, "echo hello");
        let running_ids: Vec<String> = tasks
            .snapshots()
            .into_iter()
            .filter(|snap| snap.status.is_running())
            .map(|snap| snap.id)
            .collect();
        let light_ids: Vec<String> = tasks
            .running_snapshots()
            .into_iter()
            .map(|snap| snap.id)
            .collect();
        assert_eq!(light_ids, running_ids);
        assert!(!light_ids.contains(&finished_id));

        let before = snapshot_bytes(&snaps);
        *running_output.lock().expect("running output") = "x".repeat(2_000_000);
        let after = tasks.running_snapshots();
        assert_eq!(snapshot_bytes(&after), before);
        assert!(before < 1_000);
        assert!(!format!("{after:?}").contains("xxxxx"));
    }

    #[tokio::test]
    async fn single_convergence_natural_exit_and_draining_stop_arbitration() {
        let tasks = TaskRegistry::new();
        let reservation = tasks.reserve_capacity().expect("reservation");
        let id = tasks.register_reserved(
            reservation,
            "test-cmd".into(),
            1,
            Arc::new(Mutex::new(String::new())),
            None,
        );

        let ok = tasks.transition_to_draining(&id, TerminationReason::Exited(0));
        assert!(ok);

        let snapshot = tasks
            .commit_terminal(
                &id,
                TerminationReason::Exited(0),
                false,
                false,
                None,
            )
            .expect("terminal snapshot");
        assert_eq!(snapshot.termination, Some(TerminationReason::Exited(0)));

        let outcome = tasks.kill_with_origin(&id, StopOrigin::Model).await;
        assert_eq!(outcome, KillOutcome::AlreadyExited);
        let final_snap = tasks.snapshot(&id).expect("snapshot");
        assert_eq!(final_snap.status, TaskStatus::Exited(0));

        let reservation2 = tasks.reserve_capacity().expect("reservation");
        let id2 = tasks.register_reserved(
            reservation2,
            "test-cmd-2".into(),
            1,
            Arc::new(Mutex::new(String::new())),
            None,
        );
        tasks.transition_to_draining(&id2, TerminationReason::Exited(0));

        let stop_notify2 = tasks.stop_notify(&id2).unwrap();
        let tasks2 = tasks.clone();
        let id2_c = id2.clone();
        tokio::spawn(async move {
            stop_notify2.notified().await;
            tasks2.commit_terminal(&id2_c, TerminationReason::UserStopped, false, false, None);
        });

        let outcome2 = tasks.kill_with_origin(&id2, StopOrigin::User).await;
        assert_eq!(outcome2, KillOutcome::Killed);
        let final_snap2 = tasks.snapshot(&id2).expect("snapshot");
        assert_eq!(final_snap2.status, TaskStatus::Killed);
    }

    #[test]
    fn capacity_32_active_and_256_undelivered_and_pruning_preserves_pending() {
        let tasks = TaskRegistry::new();
        let mut active_reservations = Vec::new();
        for _ in 0..MAX_ACTIVE_TASKS {
            active_reservations.push(tasks.reserve_capacity().expect("active reservation"));
        }
        assert!(tasks.reserve_capacity().is_err());

        let res = active_reservations.pop().unwrap();
        res.release_foreground_completed();

        let res2 = tasks.reserve_capacity().expect("reserve after release");
        res2.release_start_failed();

        let prune_tasks = TaskRegistry::new();
        let mut unprunable_ids = Vec::new();
        for i in 0..100 {
            let res = prune_tasks.reserve_capacity().expect("res");
            let id = prune_tasks.register_reserved(
                res,
                format!("cmd-{i}"),
                1,
                Arc::new(Mutex::new(String::new())),
                None,
            );
            prune_tasks.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
            if i < 10 {
                unprunable_ids.push(id);
            } else {
                prune_tasks.mark_delivered(&id);
            }
        }

        let wait_res = prune_tasks.reserve_capacity().expect("res");
        let wait_id = prune_tasks.register_reserved(
            wait_res,
            "wait-cmd".into(),
            1,
            Arc::new(Mutex::new(String::new())),
            None,
        );
        prune_tasks.commit_terminal(&wait_id, TerminationReason::Exited(0), false, false, None);
        prune_tasks.mark_delivered(&wait_id);
        {
            let inner = prune_tasks.inner.lock().expect("task registry");
            let t = inner.tasks.get(&wait_id).unwrap();
            t.active_waiters.fetch_add(1, Ordering::SeqCst);
        }
        unprunable_ids.push(wait_id.clone());

        let known = prune_tasks.known_ids();
        for id in &unprunable_ids {
            assert!(known.contains(id), "unprunable id {id} must not be evicted");
        }
    }

    #[tokio::test]
    async fn task_started_always_emits_before_task_completed_and_concurrent_shutdown_is_bounded() {
        let (sink, mut rx) = TaskEventSink::channel();
        let tasks = TaskRegistry::with_event_sink(sink);

        let res = tasks.reserve_capacity().expect("reserve");
        let id = tasks.register_reserved(
            res,
            "fast-cmd".into(),
            1,
            Arc::new(Mutex::new(String::new())),
            None,
        );
        tasks.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);

        let ev1 = rx.recv().await.expect("event 1");
        assert!(matches!(ev1, TaskLifecycleEvent::Started(_)));
        let ev2 = rx.recv().await.expect("event 2");
        assert!(matches!(ev2, TaskLifecycleEvent::Completed(_)));

        let shutdown_tasks = TaskRegistry::new();
        for i in 0..10 {
            let res = shutdown_tasks.reserve_capacity().expect("reserve");
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg("trap '' TERM; sleep 60");
            cmd.process_group(0);
            let child = cmd.spawn().expect("spawn sleep");
            let pgid = child.id() as i32;
            let id = shutdown_tasks.register_reserved(
                res,
                format!("trapped-{i}"),
                pgid,
                Arc::new(Mutex::new(String::new())),
                None,
            );
            let guard = ChildOwnershipGuard::new(child);
            let st = shutdown_tasks.clone();
            tokio::spawn(async move {
                let mut guard = guard;
                let _ = wait_leader_unreaped(&mut guard, None).await;
                let _ = terminate_controlled_pgid(&mut guard, false).await;
                let _ = reap_leader(&mut guard);
                st.commit_terminal(&id, TerminationReason::SessionClosed, false, false, None);
            });
        }

        let start = std::time::Instant::now();
        let report = shutdown_tasks.shutdown_all_bounded(SHUTDOWN_BUDGET).await;
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(3000),
            "shutdown took {elapsed:?}, expected < 3s"
        );
        assert!(!report.timed_out);
    }

    #[tokio::test]
    async fn task_started_strictly_precedes_completed_under_concurrent_load() {
        let (sink, mut rx) = TaskEventSink::channel();
        let tasks = TaskRegistry::with_event_sink(sink);

        let collector = tokio::spawn(async move {
            let mut started = std::collections::HashSet::new();
            let mut completed_count = 0;
            while let Some(event) = rx.recv().await {
                match event {
                    TaskLifecycleEvent::Started(ev) => {
                        assert!(
                            !started.contains(&ev.id),
                            "duplicate Started for {}",
                            ev.id
                        );
                        started.insert(ev.id);
                    }
                    TaskLifecycleEvent::Completed(ev) => {
                        assert!(
                            started.contains(&ev.id),
                            "Completed({}) received before Started",
                            ev.id
                        );
                        completed_count += 1;
                        if completed_count == 200 {
                            break;
                        }
                    }
                    TaskLifecycleEvent::ForegroundSpawned { .. }
                    | TaskLifecycleEvent::ForegroundCleared { .. } => {}
                }
            }
            completed_count
        });

        let mut join_set = tokio::task::JoinSet::new();
        for worker_idx in 0..8 {
            let tasks = tasks.clone();
            join_set.spawn(async move {
                for i in 0..25 {
                    let res = tasks.reserve_capacity().expect("reservation");
                    let id = tasks.register_reserved(
                        res,
                        format!("cmd-{worker_idx}-{i}"),
                        1,
                        Arc::new(Mutex::new(String::new())),
                        None,
                    );
                    tasks.commit_terminal(
                        &id,
                        TerminationReason::Exited(0),
                        false,
                        false,
                        None,
                    );
                    tasks.mark_delivered(&id);
                }
            });
        }

        while join_set.join_next().await.is_some() {}
        let completed = collector.await.expect("collector finished");
        assert_eq!(completed, 200);
    }

    #[tokio::test]
    async fn lost_ownership_prevents_signals_in_kill_with_origin_and_shutdown_all() {
        let tasks = TaskRegistry::new();

        // 1. Test kill_with_origin skips signaling when cleanup_unconfirmed == true
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 60");
        cmd.process_group(0);
        let mut child = cmd.spawn().expect("spawn sleep");
        let pgid = child.id() as i32;

        let res = tasks.reserve_capacity().expect("reserve");
        let id = tasks.register_reserved(
            res,
            "sleep-cmd".into(),
            pgid,
            Arc::new(Mutex::new(String::new())),
            None,
        );
        tasks.mark_cleanup_unconfirmed(&id);

        let outcome = tasks.kill_with_origin(&id, StopOrigin::User).await;
        assert_eq!(outcome, KillOutcome::Killed);
        // Verify child process was NOT signaled and is still alive
        assert!(child.try_wait().unwrap().is_none());
        let _ = child.kill();
        let _ = child.wait();

        // 2. Test shutdown_all_bounded skips signaling when cleanup_unconfirmed == true
        let shutdown_tasks = TaskRegistry::new();
        let mut cmd2 = Command::new("sh");
        cmd2.arg("-c").arg("sleep 60");
        cmd2.process_group(0);
        let mut child2 = cmd2.spawn().expect("spawn sleep 2");
        let pgid2 = child2.id() as i32;

        let res2 = shutdown_tasks.reserve_capacity().expect("reserve 2");
        let id2 = shutdown_tasks.register_reserved(
            res2,
            "sleep-cmd-2".into(),
            pgid2,
            Arc::new(Mutex::new(String::new())),
            None,
        );
        shutdown_tasks.mark_cleanup_unconfirmed(&id2);

        let report = shutdown_tasks
            .shutdown_all_bounded(Duration::from_millis(500))
            .await;
        assert!(report.cleanup_unconfirmed_task_ids.contains(&id2));
        // Verify child2 process was NOT signaled and is still alive
        assert!(child2.try_wait().unwrap().is_none());
        let _ = child2.kill();
        let _ = child2.wait();
    }
}
