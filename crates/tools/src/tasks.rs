use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::backends::CommandHandle;
use crate::presentation::ToolDisplayStatus;
use crate::task_logs::TaskLogStore;

pub const MAX_ACTIVE_TASKS: usize = 32;
pub const MAX_UNDELIVERED_TASKS: usize = 256;
pub const MAX_COMPLETED_TASKS: usize = 64;
pub const SIGTERM_GRACE: Duration = Duration::from_millis(200);
pub const DEFAULT_PIPE_DRAIN: Duration = Duration::from_millis(2000);
pub const STOP_POST_KILL_DRAIN: Duration = Duration::from_millis(200);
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
pub enum TaskStatus {
    Running,
    Terminating,
    Unconfirmed,
    CleanupPending {
        code: Option<i32>,
        signal: Option<i32>,
        timed_out: bool,
        cancelled: bool,
        output_failed: bool,
    },
    CleanupUnconfirmed {
        code: Option<i32>,
        signal: Option<i32>,
        timed_out: bool,
        cancelled: bool,
        output_failed: bool,
    },
    Exited(i32),
    Signaled(i32),
    Killed,
    OutputFailed {
        code: Option<i32>,
        signal: Option<i32>,
        timed_out: bool,
        cancelled: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillOutcome {
    Killed,
    AlreadyExited,
    Unconfirmed,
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

/// How a process entered the registry. Reservations have no task record.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskOrigin {
    Background,
    CleanupOnly,
    #[default]
    Unknown,
}

/// Immutable lifecycle policy assigned when a task is registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskRegistration {
    pub origin: TaskOrigin,
    pub detached: bool,
}

impl TaskRegistration {
    pub fn background(detached: bool) -> Self {
        Self {
            origin: TaskOrigin::Background,
            detached,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecordSnapshot {
    #[serde(default)]
    pub origin: TaskOrigin,
    #[serde(default)]
    pub detached: bool,
    pub id: String,
    pub tool_call_id: Option<String>,
    pub owner_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_agent_path: Option<String>,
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

impl TaskRecordSnapshot {
    pub(crate) fn confirmed_termination(&self) -> Option<&TerminationReason> {
        if self.phase != TaskPhase::Terminal || self.cleanup_unconfirmed {
            return None;
        }
        self.termination
            .as_ref()
            .filter(|reason| !matches!(reason, TerminationReason::Unknown))
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStartEvent {
    #[serde(default)]
    pub origin: TaskOrigin,
    #[serde(default)]
    pub detached: bool,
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
}

#[derive(Clone)]
pub struct TaskEventSink {
    sender: tokio::sync::mpsc::UnboundedSender<TaskLifecycleEvent>,
}

impl TaskEventSink {
    pub fn new(sender: tokio::sync::mpsc::UnboundedSender<TaskLifecycleEvent>) -> Self {
        Self { sender }
    }

    pub fn channel() -> (
        Self,
        tokio::sync::mpsc::UnboundedReceiver<TaskLifecycleEvent>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Self::new(tx), rx)
    }

    pub fn emit_started(&self, event: TaskStartEvent) {
        let _ = self.sender.send(TaskLifecycleEvent::Started(event));
    }

    pub fn emit_completed(&self, event: TaskCompleteEvent) {
        let _ = self.sender.send(TaskLifecycleEvent::Completed(event));
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShutdownCleanupReport {
    pub cleanup_unconfirmed_task_ids: Vec<String>,
    pub timed_out: bool,
}

impl TaskStatus {
    pub fn is_running(self) -> bool {
        matches!(
            self,
            TaskStatus::Running
                | TaskStatus::Terminating
                | TaskStatus::Unconfirmed
                | TaskStatus::CleanupPending { .. }
                | TaskStatus::CleanupUnconfirmed { .. }
        )
    }

    pub fn is_waiting_for_completion(self) -> bool {
        matches!(
            self,
            TaskStatus::Running | TaskStatus::Terminating | TaskStatus::CleanupPending { .. }
        )
    }

    pub fn as_line(&self) -> String {
        match self {
            TaskStatus::Running => "running".into(),
            TaskStatus::Terminating => "terminating".into(),
            TaskStatus::Unconfirmed => "completion unconfirmed".into(),
            TaskStatus::CleanupPending { .. } => "cleaning up".into(),
            TaskStatus::CleanupUnconfirmed { .. } => "cleanup unconfirmed".into(),
            TaskStatus::Exited(code) => format!("exit: {code}"),
            TaskStatus::Signaled(sig) => format!("signal: {sig}"),
            TaskStatus::Killed => "killed".into(),
            TaskStatus::OutputFailed {
                code,
                signal,
                timed_out,
                cancelled,
            } => {
                let mut detail = Vec::new();
                if let Some(code) = code {
                    detail.push(format!("exit: {code}"));
                }
                if let Some(signal) = signal {
                    detail.push(format!("signal: {signal}"));
                }
                if *timed_out {
                    detail.push("timeout".into());
                }
                if *cancelled {
                    detail.push("cancelled".into());
                }
                if detail.is_empty() {
                    "output delivery failed".into()
                } else {
                    format!("output delivery failed ({})", detail.join(", "))
                }
            }
        }
    }
}

pub(crate) fn display_status(status: TaskStatus) -> ToolDisplayStatus {
    match status {
        TaskStatus::Running
        | TaskStatus::Terminating
        | TaskStatus::Unconfirmed
        | TaskStatus::CleanupPending { .. }
        | TaskStatus::CleanupUnconfirmed { .. } => ToolDisplayStatus::Running,
        TaskStatus::Exited(0) => ToolDisplayStatus::Completed { exit_code: Some(0) },
        TaskStatus::Exited(code) => ToolDisplayStatus::Failed {
            exit_code: Some(code),
        },
        TaskStatus::Signaled(signal) => ToolDisplayStatus::Signaled { signal },
        TaskStatus::Killed => ToolDisplayStatus::Killed,
        TaskStatus::OutputFailed { code, .. } => ToolDisplayStatus::Failed { exit_code: code },
    }
}

pub(crate) fn finished_status(
    code: Option<i32>,
    signal: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    output_failed: bool,
) -> TaskStatus {
    if output_failed {
        TaskStatus::OutputFailed {
            code,
            signal,
            timed_out,
            cancelled,
        }
    } else if timed_out || cancelled {
        TaskStatus::Killed
    } else if let Some(signal) = signal {
        TaskStatus::Signaled(signal)
    } else if let Some(code) = code {
        TaskStatus::Exited(code)
    } else {
        TaskStatus::Signaled(0)
    }
}

#[derive(Debug, Clone)]
pub struct TaskSnapshot {
    pub id: String,
    pub command: String,
    pub status: TaskStatus,
    pub output: String,
}

/// The disposition at the batch decision point. Deadline applies only to pending IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitReason {
    Snapshot,
    Completed,
    Deadline,
    Cancelled,
    NotFound,
    Unconfirmed,
}

#[derive(Debug)]
pub struct WaitItem {
    pub task_id: String,
    pub snapshot: Option<TaskSnapshot>,
    pub record: Option<TaskRecordSnapshot>,
    pub reason: WaitReason,
}

#[derive(Debug)]
pub struct WaitBatch {
    pub items: Vec<WaitItem>,
}

/// Live background command, without status or output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningTaskSnapshot {
    pub id: String,
    pub command: String,
    pub started_at_ms: u64,
}

pub struct BackgroundTask {
    pub registration: TaskRegistration,
    pub command: String,
    pub handle: Option<Arc<dyn CommandHandle>>,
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

#[cfg(any(test, feature = "test-support"))]
impl BackgroundTask {
    #[doc(hidden)]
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
            TaskStatus::Running
            | TaskStatus::Terminating
            | TaskStatus::Unconfirmed
            | TaskStatus::CleanupPending { .. }
            | TaskStatus::CleanupUnconfirmed { .. }
            | TaskStatus::OutputFailed { .. } => None,
        };
        Self {
            registration: TaskRegistration::background(false),
            command,
            handle: None,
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
        self.inner
            .lock()
            .expect("task registry")
            .owner_session_id
            .clone()
    }

    pub fn with_log_store(self, store: Arc<TaskLogStore>) -> Self {
        self.set_log_store(store);
        self
    }

    pub fn set_log_store(&self, store: Arc<TaskLogStore>) {
        let recovered_pending = store
            .record_snapshots()
            .iter()
            .filter(|s| s.needs_model_delivery && s.origin_branch_active)
            .count();
        let mut inner = self.inner.lock().expect("task registry");
        inner.undelivered_count += recovered_pending;
        inner.log_store = Some(store);
    }

    pub fn log_store(&self) -> Option<Arc<TaskLogStore>> {
        self.inner.lock().expect("task registry").log_store.clone()
    }

    pub fn log_path(&self, id: &str) -> Option<std::path::PathBuf> {
        self.log_store()?.log_path_for(id)
    }

    pub fn read_task_log_page(
        &self,
        task_id: &str,
        offset: u64,
        length: usize,
    ) -> Result<crate::task_logs::TaskLogPage, String> {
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

    pub fn mark_log_truncated(&self, id: &str, dropped: u64) {
        if let Some(store) = self.log_store() {
            store.mark_pre_promotion_loss(id, dropped);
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
        self.register_reserved_full(
            reservation,
            command,
            pgid,
            output,
            description,
            None,
            None,
            TaskRegistration::background(false),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_reserved_full(
        &self,
        mut reservation: TaskReservation,
        command: String,
        pgid: i32,
        output: Arc<Mutex<String>>,
        description: Option<String>,
        tool_call_id: Option<String>,
        cwd: Option<String>,
        registration: TaskRegistration,
    ) -> String {
        reservation.active_reserved = false;
        reservation.undelivered_reserved = false;

        let id = format!("b-{}", uuid::Uuid::now_v7());
        let (terminal_tx, terminal_rx) = watch::channel(None);
        let started_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let owner_session_id = self
            .inner
            .lock()
            .expect("task registry")
            .owner_session_id
            .clone();

        let task = BackgroundTask {
            registration,
            command: command.clone(),
            handle: None,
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
            origin: task.registration.origin,
            detached: task.registration.detached,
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
            let local_group = (task.pgid > 1).then_some(task.pgid);
            inner.tasks.insert(id.clone(), task);
            prune_completed_locked(&mut inner);
            if let Some(store) = inner.log_store.clone() {
                store.register_task_with_group(&id, snap, local_group);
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

    pub fn completed_limit(&self) -> usize {
        MAX_COMPLETED_TASKS
    }

    pub fn insert(&self, task: BackgroundTask) -> String {
        let id = format!("b-{}", uuid::Uuid::now_v7());
        let is_running = task.status.lock().expect("status").is_running();
        let start_event = TaskStartEvent {
            origin: task.registration.origin,
            detached: task.registration.detached,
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
            } else if task.completed_seq.load(Ordering::Acquire) == 0 {
                let seq = self.completion_counter.fetch_add(1, Ordering::AcqRel) + 1;
                task.completed_seq.store(seq, Ordering::Release);
            }
            if task.needs_model_delivery.load(Ordering::Acquire) {
                inner.undelivered_count += 1;
            }
            let snap = self.record_snapshot_locked(&id, &task);
            let local_group = (task.pgid > 1).then_some(task.pgid);
            inner.tasks.insert(id.clone(), task);
            prune_completed_locked(&mut inner);
            if let Some(store) = inner.log_store.clone() {
                store.register_task_with_group(&id, snap, local_group);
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

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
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
            *task.provisional_exit.lock().expect("provisional exit") = Some(candidate_natural_exit);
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
        self.commit_terminal_with_status(
            id,
            candidate_reason,
            None,
            cleanup_unconfirmed,
            output_drain_incomplete,
            log_avail,
        )
    }

    pub(crate) fn commit_terminal_with_status(
        &self,
        id: &str,
        candidate_reason: TerminationReason,
        legacy_status_override: Option<TaskStatus>,
        cleanup_unconfirmed: bool,
        output_drain_incomplete: bool,
        log_avail: Option<LogAvailability>,
    ) -> Option<TaskRecordSnapshot> {
        let (snapshot, notify) = {
            let mut inner = self.inner.lock().expect("task registry");
            let (snap, terminal_tx, notify) = {
                let task = inner.tasks.get(id)?;
                let mut phase = task.phase.lock().expect("task phase");
                if *phase == TaskPhase::Terminal {
                    drop(phase);
                    return self.record_snapshot_locked(id, task);
                }

                let final_reason = candidate_reason;

                *phase = TaskPhase::Terminal;
                drop(phase);

                *task.final_termination.lock().expect("final termination") =
                    Some(final_reason.clone());
                let finished_at_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                *task.finished_at_ms.lock().expect("finished at") = Some(finished_at_ms);

                let legacy_status = legacy_status_override.unwrap_or(match &final_reason {
                    TerminationReason::Exited(c) => TaskStatus::Exited(*c),
                    TerminationReason::Signaled(s) => TaskStatus::Signaled(*s),
                    TerminationReason::TimedOut
                    | TerminationReason::UserStopped
                    | TerminationReason::ModelStopped
                    | TerminationReason::SessionClosed
                    | TerminationReason::InterruptedOnRestart
                    | TerminationReason::WaitError(_)
                    | TerminationReason::Unknown => TaskStatus::Killed,
                });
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

                let mut snap = self.record_snapshot_locked(id, task)?;
                if let Some(log) = inner.log_store.as_ref().and_then(|s| s.record_snapshot(id)) {
                    snap.log_availability = log.log_availability;
                    snap.output_bytes = log.output_bytes;
                }
                (snap, task.terminal_tx.clone(), task.notify.clone())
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
                sink.emit_completed(TaskCompleteEvent {
                    id: id.to_string(),
                    snapshot: snap.clone(),
                });
            }
            // Shutdown drains lifecycle events immediately after its terminal
            // wait returns, so the completion must already be queued.
            let _ = terminal_tx.send(Some(snap.clone()));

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

    pub fn stop_reason(&self, id: &str) -> Option<TerminationReason> {
        let inner = self.inner.lock().expect("task registry");
        let task = inner.tasks.get(id)?;
        let origin = *task.stop_intent.lock().expect("stop intent");
        origin.map(|origin| match origin {
            StopOrigin::User => TerminationReason::UserStopped,
            StopOrigin::Model => TerminationReason::ModelStopped,
            StopOrigin::SessionClosed => TerminationReason::SessionClosed,
        })
    }

    pub fn mark_delivered(&self, id: &str) {
        let mut inner = self.inner.lock().expect("task registry");
        let mut decremented = false;
        if let Some(task) = inner.tasks.get(id) {
            if task.needs_model_delivery.swap(false, Ordering::AcqRel) {
                inner.undelivered_count = inner.undelivered_count.saturating_sub(1);
                decremented = true;
            }
        }
        if let Some(store) = inner.log_store.clone() {
            if store.mark_delivered(id) && !decremented {
                inner.undelivered_count = inner.undelivered_count.saturating_sub(1);
            }
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = store.sync_meta().await;
                });
            }
        }
        prune_completed_locked(&mut inner);
    }

    pub fn attach_waiter(&self, id: &str, waiter: JoinHandle<()>) {
        let inner = self.inner.lock().expect("task registry");
        if let Some(task) = inner.tasks.get(id) {
            *task.waiter.lock().expect("task waiter") = Some(waiter);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_external_reserved(
        &self,
        mut reservation: TaskReservation,
        command: String,
        handle: Arc<dyn CommandHandle>,
        output: Arc<Mutex<String>>,
        description: Option<String>,
        tool_call_id: Option<String>,
        cwd: Option<String>,
        registration: TaskRegistration,
    ) -> String {
        reservation.active_reserved = false;
        reservation.undelivered_reserved = false;

        let id = format!("b-{}", uuid::Uuid::now_v7());
        let (terminal_tx, terminal_rx) = watch::channel(None);
        let started_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let owner_session_id = self
            .inner
            .lock()
            .expect("task registry")
            .owner_session_id
            .clone();

        let pgid = handle.local_process_group().unwrap_or_default();
        let task = BackgroundTask {
            registration,
            command: command.clone(),
            handle: Some(handle),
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
            origin: task.registration.origin,
            detached: task.registration.detached,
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
            let local_group = (task.pgid > 1).then_some(task.pgid);
            inner.tasks.insert(id.clone(), task);
            prune_completed_locked(&mut inner);
            if let Some(store) = inner.log_store.clone() {
                store.register_task_with_group(&id, snap, local_group);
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

    pub fn retain_external_task(
        &self,
        command: String,
        handle: Arc<dyn CommandHandle>,
        output: Arc<Mutex<String>>,
        status: TaskStatus,
    ) -> String {
        self.retain_external_task_for_call(command, handle, output, status, None)
    }

    pub(crate) fn retain_external_task_for_call(
        &self,
        command: String,
        handle: Arc<dyn CommandHandle>,
        output: Arc<Mutex<String>>,
        status: TaskStatus,
        tool_call_id: Option<String>,
    ) -> String {
        let (terminal_tx, terminal_rx) = watch::channel(None);
        let started_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let owner_session_id = self
            .inner
            .lock()
            .expect("task registry")
            .owner_session_id
            .clone();
        let cleanup_unconfirmed = matches!(
            status,
            TaskStatus::Unconfirmed | TaskStatus::CleanupUnconfirmed { .. }
        );
        self.insert(BackgroundTask {
            registration: TaskRegistration {
                origin: TaskOrigin::CleanupOnly,
                detached: false,
            },
            command,
            handle: Some(handle),
            description: None,
            tool_call_id,
            owner_session_id,
            cwd: None,
            started_at_ms,
            finished_at_ms: Mutex::new(None),
            pgid: 0,
            output,
            status: Arc::new(Mutex::new(status)),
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
            cleanup_unconfirmed: Arc::new(AtomicBool::new(cleanup_unconfirmed)),
            output_drain_incomplete: Arc::new(AtomicBool::new(false)),
            log_availability: Mutex::new(LogAvailability::Available),
            needs_model_delivery: Arc::new(AtomicBool::new(false)),
            origin_branch_active: Arc::new(AtomicBool::new(true)),
        })
    }

    pub fn known_ids(&self) -> Vec<String> {
        let inner = self.inner.lock().expect("task registry");
        let mut ids: Vec<String> = inner.tasks.keys().cloned().collect();
        if let Some(store) = &inner.log_store {
            ids.extend(store.snapshot_ids());
        }
        ids.sort();
        ids.dedup();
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
                started_at_ms: task.started_at_ms,
            });
        }
        rows.sort_by(|left, right| left.id.cmp(&right.id));
        rows
    }

    pub fn not_found_message(&self, id: &str, bash_label: bool) -> String {
        const SHOW: usize = 8;
        let display = |value: &str| {
            if value.len() > 80 {
                format!(
                    "{}…",
                    &value[..crate::paths::floor_char_boundary(value, 80)]
                )
            } else {
                value.to_owned()
            }
        };
        let id = display(id);
        let known = self.known_ids();
        if known.is_empty() {
            return format!("Task {id} not found. No background tasks exist in this session.");
        }
        let omitted = known.len().saturating_sub(SHOW);
        let ids = known[omitted..]
            .iter()
            .map(|s| display(s))
            .collect::<Vec<_>>()
            .join(", ");
        let label = if bash_label { "bash task" } else { "task" };
        let more = if omitted == 0 {
            String::new()
        } else {
            format!(" ({omitted} more)")
        };
        format!("Task {id} not found. Known {label} IDs: [{ids}]{more}")
    }

    pub fn snapshot(&self, id: &str) -> Option<TaskSnapshot> {
        let inner = self.inner.lock().expect("task registry");
        self.snapshot_in(&inner, id)
    }

    fn snapshot_in(&self, inner: &RegistryInner, id: &str) -> Option<TaskSnapshot> {
        let Some(task) = inner.tasks.get(id) else {
            let saved = inner.log_store.as_ref()?.record_snapshot(id)?;
            let status = match saved.termination {
                Some(TerminationReason::Exited(code)) => TaskStatus::Exited(code),
                Some(TerminationReason::Signaled(signal)) => TaskStatus::Signaled(signal),
                _ => TaskStatus::Killed,
            };
            return Some(TaskSnapshot {
                id: saved.id,
                command: saved.command,
                status,
                output: saved.tail_preview,
            });
        };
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
            let mut start = output.len() - 500;
            while !output.is_char_boundary(start) {
                start += 1;
            }
            output[start..].to_string()
        } else {
            output.clone()
        };
        Some(TaskRecordSnapshot {
            origin: task.registration.origin,
            detached: task.registration.detached,
            id: id.to_string(),
            tool_call_id: task.tool_call_id.clone(),
            owner_session_id: task.owner_session_id.clone(),
            owner_agent_path: None,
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
            log_availability: task
                .log_availability
                .lock()
                .expect("log availability")
                .clone(),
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
        if let Some(store) = &inner.log_store {
            store.set_origin_branch_active(id, active);
        }
    }

    pub fn record_snapshot(&self, id: &str) -> Option<TaskRecordSnapshot> {
        let inner = self.inner.lock().expect("task registry");
        self.record_snapshot_in(&inner, id)
    }

    fn record_snapshot_in(&self, inner: &RegistryInner, id: &str) -> Option<TaskRecordSnapshot> {
        let stored = inner
            .log_store
            .as_ref()
            .and_then(|store| store.record_snapshot(id));
        let Some(task) = inner.tasks.get(id) else {
            return stored;
        };
        let mut snapshot = self.record_snapshot_locked(id, task)?;
        if let Some(log) = stored {
            snapshot.log_availability = log.log_availability;
            snapshot.output_bytes = log.output_bytes;
        }
        Some(snapshot)
    }

    pub fn record_snapshots(&self) -> Vec<TaskRecordSnapshot> {
        let inner = self.inner.lock().expect("task registry");
        let mut records: HashMap<String, TaskRecordSnapshot> = inner
            .log_store
            .as_ref()
            .map(|s| {
                s.record_snapshots()
                    .into_iter()
                    .map(|s| (s.id.clone(), s))
                    .collect()
            })
            .unwrap_or_default();
        for (id, task) in &inner.tasks {
            if let Some(mut snap) = self.record_snapshot_locked(id, task) {
                if let Some(log) = records.get(id) {
                    snap.log_availability = log.log_availability.clone();
                    snap.output_bytes = log.output_bytes;
                }
                records.insert(id.clone(), snap);
            }
        }
        let mut records: Vec<_> = records.into_values().collect();
        records.sort_by(|a, b| a.id.cmp(&b.id));
        records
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
        } else if inner
            .log_store
            .as_ref()
            .is_none_or(|s| s.record_snapshot(id).is_none() || s.set_delivery_pending(id, true))
        {
            inner.undelivered_count += 1;
        }
        if let Some(store) = &inner.log_store {
            store.set_delivery_pending(id, true);
        }
    }

    pub fn release_undelivered_slot(&self, id: &str) {
        let mut inner = self.inner.lock().expect("task registry");
        if let Some(task) = inner.tasks.get(id) {
            if task.needs_model_delivery.swap(false, Ordering::AcqRel) {
                inner.undelivered_count = inner.undelivered_count.saturating_sub(1);
            }
        } else if inner
            .log_store
            .as_ref()
            .is_none_or(|s| s.record_snapshot(id).is_none() || s.set_delivery_pending(id, false))
        {
            inner.undelivered_count = inner.undelivered_count.saturating_sub(1);
        }
        if let Some(store) = &inner.log_store {
            store.set_delivery_pending(id, false);
        }
    }

    /// Includes capacity reservations and draining processes until terminal commit.
    pub fn has_active_tasks(&self) -> bool {
        self.inner.lock().expect("task registry").active_count > 0
    }

    pub fn undelivered_count(&self) -> usize {
        let inner = self.inner.lock().expect("task registry");
        inner.undelivered_count
    }

    pub async fn wait(&self, id: &str, timeout_ms: u64) -> Option<TaskSnapshot> {
        if let Some(snapshot) = self.snapshot(id) {
            if !snapshot.status.is_waiting_for_completion() {
                return Some(snapshot);
            }
        }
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
        self.wait_all_with_reason(ids, timeout_ms, &CancellationToken::new())
            .await
            .items
            .into_iter()
            .map(|item| (item.task_id, item.snapshot))
            .collect()
    }

    /// Pin the requested tasks through the final sample. The registry lock also
    /// serializes terminal publication, so log flushing cannot upgrade a poll.
    pub async fn wait_all_with_reason(
        &self,
        ids: &[String],
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> WaitBatch {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        let _waiters: Vec<_> = {
            let inner = self.inner.lock().expect("task registry");
            ids.iter()
                .filter_map(|id| inner.tasks.get(id))
                .map(|task| {
                    task.active_waiters.fetch_add(1, Ordering::AcqRel);
                    ActiveWaiter {
                        active_waiters: task.active_waiters.clone(),
                        tasks: self.clone(),
                    }
                })
                .collect()
        };
        loop {
            let notified = {
                let inner = self.inner.lock().expect("task registry");
                let pending = if timeout_ms == 0 {
                    Some(WaitReason::Snapshot)
                } else if cancel.is_cancelled() {
                    Some(WaitReason::Cancelled)
                } else if tokio::time::Instant::now() >= deadline {
                    Some(WaitReason::Deadline)
                } else {
                    None
                };
                let mut items = Vec::with_capacity(ids.len());
                let mut next = None;
                for id in ids {
                    // CleanupAttempt can publish Unconfirmed under the status
                    // mutex alone. Subscribe before reading that status.
                    let notification =
                        inner
                            .tasks
                            .get(id)
                            .filter(|_| pending.is_none())
                            .map(|task| {
                                let mut notified = Box::pin(task.notify.clone().notified_owned());
                                notified.as_mut().enable();
                                notified
                            });
                    let snapshot = self.snapshot_in(&inner, id);
                    let record = self.record_snapshot_in(&inner, id);
                    let reason = match (&snapshot, &record) {
                        (None, _) => WaitReason::NotFound,
                        (_, Some(r)) if r.phase == TaskPhase::Terminal => {
                            if r.confirmed_termination().is_none() {
                                WaitReason::Unconfirmed
                            } else if timeout_ms == 0 {
                                WaitReason::Snapshot
                            } else {
                                WaitReason::Completed
                            }
                        }
                        (Some(s), _) if s.status.is_waiting_for_completion() => {
                            if let Some(reason) = pending {
                                reason
                            } else if let Some(notified) = notification {
                                next = Some(notified);
                                break;
                            } else {
                                WaitReason::Unconfirmed
                            }
                        }
                        _ => WaitReason::Unconfirmed,
                    };
                    items.push(WaitItem {
                        task_id: id.clone(),
                        snapshot,
                        record,
                        reason,
                    });
                }
                match next {
                    Some(n) => n,
                    None => return WaitBatch { items },
                }
            };
            tokio::select! {
                _ = notified => {},
                _ = cancel.cancelled() => {},
                _ = tokio::time::sleep_until(deadline) => {},
            }
        }
    }

    pub(crate) fn mark_external_unconfirmed(&self, id: &str) {
        let inner = self.inner.lock().expect("task registry");
        if let Some(task) = inner.tasks.get(id) {
            *task.status.lock().expect("task status") = TaskStatus::Unconfirmed;
            task.cleanup_unconfirmed.store(true, Ordering::Release);
            task.notify.notify_waiters();
        }
    }

    pub(crate) fn mark_external_cleanup_unconfirmed(&self, id: &str, status: TaskStatus) {
        let inner = self.inner.lock().expect("task registry");
        if let Some(task) = inner.tasks.get(id) {
            *task.status.lock().expect("task status") = status;
            task.cleanup_unconfirmed.store(true, Ordering::Release);
            task.notify.notify_waiters();
        }
    }

    pub async fn kill(&self, id: &str) -> KillOutcome {
        self.kill_with_origin(id, StopOrigin::User).await
    }

    pub async fn kill_with_origin(&self, id: &str, origin: StopOrigin) -> KillOutcome {
        let (mut terminal_rx, stop_notify, standalone_handle, cleanup_retry, needs_waiter_signal) = {
            let inner = self.inner.lock().expect("task registry");
            let Some(task) = inner.tasks.get(id) else {
                return if inner
                    .log_store
                    .as_ref()
                    .and_then(|s| s.record_snapshot(id))
                    .is_some()
                {
                    KillOutcome::AlreadyExited
                } else {
                    KillOutcome::NotFound
                };
            };
            if *task.phase.lock().expect("task phase") == TaskPhase::Terminal {
                return KillOutcome::AlreadyExited;
            }
            let current_status = *task.status.lock().expect("task status");
            let cleanup_retry = if matches!(
                current_status,
                TaskStatus::CleanupPending { .. } | TaskStatus::CleanupUnconfirmed { .. }
            ) {
                task.handle.clone().map(|handle| {
                    (
                        handle,
                        Arc::clone(&task.status),
                        Arc::clone(&task.output),
                        Arc::clone(&task.notify),
                    )
                })
            } else {
                None
            };
            if cleanup_retry.is_none() {
                let mut intent = task.stop_intent.lock().expect("stop intent");
                if intent.is_none() {
                    *intent = Some(origin);
                }
            }
            let has_live_waiter = task
                .waiter
                .lock()
                .expect("task waiter")
                .as_ref()
                .is_some_and(|w| !w.is_finished());
            let is_cleanup_retry = cleanup_retry.is_some();
            (
                task.terminal_rx.clone(),
                task.stop_notify.clone(),
                if !is_cleanup_retry && !has_live_waiter {
                    task.handle.clone()
                } else {
                    None
                },
                cleanup_retry,
                !is_cleanup_retry && (has_live_waiter || task.handle.is_none()),
            )
        };

        if let Some((handle, status_arc, output_arc, notify_arc)) = cleanup_retry {
            return self
                .retry_external_cleanup(id, &handle, &status_arc, &output_arc, &notify_arc)
                .await;
        }

        if let Some(handle) = standalone_handle {
            let reason = self
                .stop_reason(id)
                .unwrap_or(TerminationReason::UserStopped);
            return match terminate_external_handle(&handle, SHUTDOWN_BUDGET).await {
                Ok(()) => {
                    self.commit_terminal(id, reason, false, false, None);
                    KillOutcome::Killed
                }
                Err(()) => KillOutcome::Unconfirmed,
            };
        }

        // Only the waiter holding the unreaped Child may signal its process group.
        // notify_one retains a permit if the waiter has not reached its select yet.
        if needs_waiter_signal {
            stop_notify.notify_one();
        }
        match wait_for_terminal(&mut terminal_rx, SHUTDOWN_BUDGET).await {
            Some(snap) => match snap.termination {
                Some(
                    TerminationReason::UserStopped
                    | TerminationReason::ModelStopped
                    | TerminationReason::SessionClosed
                    | TerminationReason::TimedOut,
                ) => KillOutcome::Killed,
                _ => KillOutcome::AlreadyExited,
            },
            None => KillOutcome::Unconfirmed,
        }
    }

    async fn retry_external_cleanup(
        &self,
        id: &str,
        handle: &Arc<dyn CommandHandle>,
        status_arc: &Arc<Mutex<TaskStatus>>,
        output_arc: &Arc<Mutex<String>>,
        notify_arc: &Arc<Notify>,
    ) -> KillOutcome {
        let Some((pending, unconfirmed, resolved, owner, original)) = ({
            let mut status = status_arc.lock().expect("task status");
            if !status.is_running() {
                return KillOutcome::AlreadyExited;
            }
            let orig = *status;
            cleanup_states(orig).map(|(pending, unconfirmed, resolved)| {
                let owner = !matches!(orig, TaskStatus::CleanupPending { .. });
                if owner {
                    *status = pending;
                }
                (pending, unconfirmed, resolved, owner, orig)
            })
        }) else {
            return KillOutcome::AlreadyExited;
        };

        if !owner {
            let settled = tokio::time::timeout(SHUTDOWN_BUDGET, async {
                loop {
                    let notified = notify_arc.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let status = *status_arc.lock().expect("task status");
                    if !matches!(status, TaskStatus::CleanupPending { .. }) {
                        break status;
                    }
                    notified.await;
                }
            })
            .await;
            return match settled {
                Ok(status) if !status.is_running() => KillOutcome::AlreadyExited,
                _ => KillOutcome::Unconfirmed,
            };
        }

        let mut attempt = CleanupAttempt {
            status: Arc::clone(status_arc),
            notify: Arc::clone(notify_arc),
            pending,
            unconfirmed,
            armed: true,
        };
        if handle.release().await.is_ok() {
            {
                let mut output = output_arc.lock().expect("task output");
                if !output.is_empty() && !output.ends_with('\n') {
                    output.push('\n');
                }
                output.push_str("command cleanup confirmed");
            }
            attempt.armed = false;
            let (reason, output_failed) = cleanup_termination(original);
            self.commit_terminal_with_status(
                id,
                reason,
                Some(resolved),
                false,
                output_failed,
                None,
            );
            notify_arc.notify_waiters();
            KillOutcome::AlreadyExited
        } else {
            drop(attempt);
            KillOutcome::Unconfirmed
        }
    }

    pub async fn kill_all(&self) {
        self.shutdown_all_bounded(SHUTDOWN_BUDGET).await;
    }

    pub async fn shutdown_all_bounded(&self, budget: Duration) -> ShutdownCleanupReport {
        let (mut pending, standalone_external) = {
            let mut inner = self.inner.lock().expect("task registry");
            inner.shutting_down = true;
            let mut pending = Vec::new();
            let mut external = Vec::new();
            for (id, task) in &inner.tasks {
                if *task.phase.lock().expect("task phase") == TaskPhase::Terminal {
                    continue;
                }
                let mut intent = task.stop_intent.lock().expect("stop intent");
                if intent.is_none() {
                    *intent = Some(StopOrigin::SessionClosed);
                }
                let has_live_waiter = task
                    .waiter
                    .lock()
                    .expect("task waiter")
                    .as_ref()
                    .is_some_and(|w| !w.is_finished());
                if !has_live_waiter {
                    if let Some(handle) = task.handle.clone() {
                        external.push((id.clone(), handle, task.terminal_rx.clone()));
                        continue;
                    }
                }
                task.stop_notify.notify_one();
                pending.push((id.clone(), task.terminal_rx.clone()));
            }
            (pending, external)
        };
        let deadline = tokio::time::Instant::now() + budget;
        for (_, handle, _) in &standalone_external {
            handle.request_kill();
        }
        let mut joins = Vec::with_capacity(standalone_external.len());
        for (id, handle, rx) in standalone_external {
            let registry = self.clone();
            joins.push(tokio::spawn(async move {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if !remaining.is_zero()
                    && terminate_external_handle(&handle, remaining).await.is_ok()
                {
                    registry.commit_terminal(
                        &id,
                        TerminationReason::SessionClosed,
                        false,
                        false,
                        None,
                    );
                }
                (id, rx)
            }));
        }
        for join in joins {
            if let Ok(item) = join.await {
                pending.push(item);
            }
        }
        for (_, rx) in &mut pending {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let _ = wait_for_terminal(rx, remaining).await;
        }
        let mut unconfirmed = Vec::new();
        let mut timed_out = false;
        for (id, rx) in pending {
            match rx.borrow().as_ref() {
                Some(snap) if !snap.cleanup_unconfirmed => {}
                Some(_) => unconfirmed.push(id),
                None => {
                    timed_out = true;
                    unconfirmed.push(id);
                }
            }
        }
        ShutdownCleanupReport {
            timed_out,
            cleanup_unconfirmed_task_ids: unconfirmed,
        }
    }
}

struct CleanupAttempt {
    status: Arc<Mutex<TaskStatus>>,
    notify: Arc<Notify>,
    pending: TaskStatus,
    unconfirmed: TaskStatus,
    armed: bool,
}

impl Drop for CleanupAttempt {
    fn drop(&mut self) {
        if self.armed {
            let mut status = self.status.lock().expect("task status");
            if *status == self.pending {
                *status = self.unconfirmed;
            }
            drop(status);
            self.notify.notify_waiters();
        }
    }
}

fn cleanup_states(status: TaskStatus) -> Option<(TaskStatus, TaskStatus, TaskStatus)> {
    let (code, signal, timed_out, cancelled, output_failed) = match status {
        TaskStatus::CleanupPending {
            code,
            signal,
            timed_out,
            cancelled,
            output_failed,
        }
        | TaskStatus::CleanupUnconfirmed {
            code,
            signal,
            timed_out,
            cancelled,
            output_failed,
        } => (code, signal, timed_out, cancelled, output_failed),
        _ => return None,
    };
    Some((
        TaskStatus::CleanupPending {
            code,
            signal,
            timed_out,
            cancelled,
            output_failed,
        },
        TaskStatus::CleanupUnconfirmed {
            code,
            signal,
            timed_out,
            cancelled,
            output_failed,
        },
        finished_status(code, signal, timed_out, cancelled, output_failed),
    ))
}

fn cleanup_termination(status: TaskStatus) -> (TerminationReason, bool) {
    match status {
        TaskStatus::CleanupPending {
            code,
            signal,
            timed_out,
            cancelled,
            output_failed,
        }
        | TaskStatus::CleanupUnconfirmed {
            code,
            signal,
            timed_out,
            cancelled,
            output_failed,
        } => {
            let reason = if timed_out {
                TerminationReason::TimedOut
            } else if cancelled {
                TerminationReason::ModelStopped
            } else if let Some(sig) = signal {
                TerminationReason::Signaled(sig)
            } else if let Some(code) = code {
                TerminationReason::Exited(code)
            } else {
                TerminationReason::Unknown
            };
            (reason, output_failed)
        }
        _ => (TerminationReason::Unknown, false),
    }
}

async fn terminate_external_handle(
    handle: &Arc<dyn CommandHandle>,
    budget: Duration,
) -> Result<(), ()> {
    handle.request_kill();
    tokio::time::timeout(budget, async {
        handle.wait_completion().await.map_err(|_| ())?;
        handle.release().await.map_err(|_| ())
    })
    .await
    .map_err(|_| ())?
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process_group::{
        reap_leader, terminate_controlled_pgid, wait_leader_unreaped, ChildOwnershipGuard,
    };
    use crate::IdleCommandHandle;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    fn idle_handle() -> Arc<dyn CommandHandle> {
        Arc::new(IdleCommandHandle)
    }

    #[tokio::test]
    async fn delivered_history_is_bounded_across_restart_and_missing_id_hints_are_short() {
        use crate::task_logs::{TaskLogConfig, MAX_DELIVERED_HISTORY};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let store =
            Arc::new(TaskLogStore::new_persistent(&path, TaskLogConfig::default()).unwrap());
        let tasks = TaskRegistry::new().with_log_store(store.clone());
        let start = || {
            tasks.register_reserved(
                tasks.reserve_capacity().unwrap(),
                "job".into(),
                0,
                Arc::new(Mutex::new(String::new())),
                None,
            )
        };
        let pending = start();
        tasks.commit_terminal(&pending, TerminationReason::Exited(0), false, false, None);
        let live = start();
        let mut oldest = String::new();
        for i in 0..=MAX_DELIVERED_HISTORY {
            let id = start();
            if i == 0 {
                oldest = id.clone();
                tasks.append_log_chunk(&id, b"old");
            }
            tasks.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
            tasks.mark_delivered(&id);
        }
        assert_eq!(tasks.known_ids().len(), MAX_DELIVERED_HISTORY + 2);
        assert!(tasks.record_snapshot(&oldest).is_none());
        for bash in [false, true] {
            let message = tasks.not_found_message("wrong", bash);
            assert!(
                message.len() < 512 && message.contains("250 more"),
                "{message}"
            );
        }
        store.sync_meta().await.unwrap();
        assert!(!store.log_path_for(&oldest).unwrap().exists());
        store.quiesce_for_delete().await;
        let restored = TaskLogStore::new_persistent(&path, TaskLogConfig::default()).unwrap();
        assert_eq!(restored.record_snapshots().len(), MAX_DELIVERED_HISTORY + 2);
        for id in [live, pending] {
            assert!(restored.record_snapshot(&id).unwrap().needs_model_delivery);
        }
        restored.quiesce_for_delete().await;
    }

    #[tokio::test]
    async fn pruned_memory_record_remains_queryable_from_log_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            TaskLogStore::new_persistent(
                dir.path().join("session.jsonl"),
                crate::task_logs::TaskLogConfig::default(),
            )
            .unwrap(),
        );
        let tasks = TaskRegistry::new().with_log_store(store.clone());
        let mut oldest = String::new();
        for n in 0..=MAX_COMPLETED_TASKS {
            let id = tasks.insert_test_task(
                "done",
                Arc::new(Mutex::new(String::new())),
                TaskStatus::Running,
            );
            if n == 0 {
                oldest = id.clone();
                tasks.append_log_chunk(&id, b"old output");
            }
            tasks.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
            tasks.mark_delivered(&id);
        }
        assert!(!tasks.inner.lock().unwrap().tasks.contains_key(&oldest));
        store.flush().await.unwrap();
        assert_eq!(
            tasks.read_task_log_page(&oldest, 0, 100).unwrap().content,
            "old output"
        );
        assert_eq!(
            tasks.record_snapshot(&oldest).unwrap().termination,
            Some(TerminationReason::Exited(0))
        );
        store.quiesce_for_delete().await;
    }

    fn completed_task(seq: u64) -> BackgroundTask {
        let (terminal_tx, terminal_rx) = watch::channel(None);
        BackgroundTask {
            registration: TaskRegistration::background(false),
            command: format!("command-{seq}"),
            handle: Some(idle_handle()),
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
            inner.tasks["task-1"]
                .active_waiters
                .store(1, Ordering::Release);
            prune_completed_locked(&mut inner);
            assert_eq!(inner.tasks.len(), MAX_COMPLETED_TASKS + 1);
            assert!(inner.tasks.contains_key("task-1"));
            assert!(inner
                .tasks
                .contains_key(&format!("task-{}", MAX_COMPLETED_TASKS + 5)));

            inner.tasks["task-1"]
                .active_waiters
                .store(0, Ordering::Release);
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
        assert!(tasks.has_active_tasks());
        let id = tasks.register_reserved(
            reservation,
            "test-cmd".into(),
            1,
            Arc::new(Mutex::new(String::new())),
            None,
        );

        let ok = tasks.transition_to_draining(&id, TerminationReason::Exited(0));
        assert!(ok);
        assert!(tasks.has_active_tasks());

        let snapshot = tasks
            .commit_terminal(&id, TerminationReason::Exited(0), false, false, None)
            .expect("terminal snapshot");
        assert_eq!(snapshot.termination, Some(TerminationReason::Exited(0)));
        assert!(!tasks.has_active_tasks());
        assert_eq!(tasks.undelivered_count(), 1);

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
    async fn completion_is_queued_before_waking_shutdown_waiters() {
        use std::future::Future;
        use std::task::{Context, Wake, Waker};

        // Observe the event channel synchronously at wakeup, without a scheduler race.
        struct DrainOnWake(Mutex<tokio::sync::mpsc::UnboundedReceiver<TaskLifecycleEvent>>);
        impl Wake for DrainOnWake {
            fn wake(self: Arc<Self>) {
                assert!(matches!(
                    self.0.lock().unwrap().try_recv(),
                    Ok(TaskLifecycleEvent::Completed(_))
                ));
            }
        }

        let (sink, mut events) = TaskEventSink::channel();
        let tasks = TaskRegistry::with_event_sink(sink);
        let id = tasks.register_reserved(
            tasks.reserve_capacity().unwrap(),
            "test".into(),
            1,
            Arc::new(Mutex::new(String::new())),
            None,
        );
        assert!(matches!(
            events.try_recv(),
            Ok(TaskLifecycleEvent::Started(_))
        ));
        let mut terminal = tasks.inner.lock().unwrap().tasks[&id].terminal_rx.clone();
        let waker = Waker::from(Arc::new(DrainOnWake(Mutex::new(events))));
        let mut changed = std::pin::pin!(terminal.changed());
        assert!(changed
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        tasks.commit_terminal(&id, TerminationReason::SessionClosed, false, false, None);
        changed.await.unwrap();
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
                st.stop_notify(&id).unwrap().notified().await;
                // The owner, not the registry, sends the signal.
                unsafe {
                    libc::kill(-guard.pgid(), libc::SIGKILL);
                }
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
                        assert!(!started.contains(&ev.id), "duplicate Started for {}", ev.id);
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
                    tasks.commit_terminal(&id, TerminationReason::Exited(0), false, false, None);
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
        assert_eq!(outcome, KillOutcome::Unconfirmed);
        assert_ne!(
            tasks.record_snapshot(&id).unwrap().phase,
            TaskPhase::Terminal
        );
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
