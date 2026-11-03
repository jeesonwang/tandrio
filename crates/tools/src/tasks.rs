use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::backends::{CommandCompletion, CommandHandle};
use crate::presentation::ToolDisplayStatus;

const REAP_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_COMPLETED_TASKS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

struct KillTarget {
    handle: Arc<dyn CommandHandle>,
    status: Arc<Mutex<TaskStatus>>,
    output: Arc<Mutex<String>>,
    completed_seq: Arc<AtomicU64>,
    notify: Arc<Notify>,
    has_waiter: bool,
    cleanup: Option<TaskStatus>,
}

struct KillTargets {
    running: bool,
    handles: Vec<KillTarget>,
    pumps: Vec<JoinHandle<()>>,
    notifies: Vec<Arc<Notify>>,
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

fn completion_cleanup(completion: &CommandCompletion) -> TaskStatus {
    TaskStatus::CleanupUnconfirmed {
        code: completion.exit.code,
        signal: completion.exit.signal,
        timed_out: completion.exit.timed_out,
        cancelled: completion.exit.cancelled,
        output_failed: completion.output_failed,
    }
}

async fn wait_for_settled(target: &KillTarget, deadline: tokio::time::Instant) -> bool {
    tokio::time::timeout_at(deadline, async {
        loop {
            let notified = target.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let status = *target.status.lock().expect("task status");
            if !matches!(
                status,
                TaskStatus::Running | TaskStatus::Terminating | TaskStatus::CleanupPending { .. }
            ) {
                break;
            }
            notified.await;
        }
    })
    .await
    .is_ok()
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

/// Live background command, without status or output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningTaskSnapshot {
    pub id: String,
    pub command: String,
}

pub struct BackgroundTask {
    pub command: String,
    pub handle: Arc<dyn CommandHandle>,
    pub output: Arc<Mutex<String>>,
    pub status: Arc<Mutex<TaskStatus>>,
    pub notify: Arc<Notify>,
    pub waiter: Mutex<Option<JoinHandle<()>>>,
    pub pump: Mutex<Option<JoinHandle<()>>>,
    pub completed_seq: Arc<AtomicU64>,
    pub active_waiters: Arc<AtomicUsize>,
}

#[derive(Clone, Default)]
pub struct TaskRegistry {
    inner: Arc<Mutex<HashMap<String, BackgroundTask>>>,
    completion_counter: Arc<AtomicU64>,
}

impl TaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn completed_limit(&self) -> usize {
        MAX_COMPLETED_TASKS
    }

    pub fn insert(&self, task: BackgroundTask) -> String {
        let id = format!("b-{}", uuid::Uuid::now_v7());
        let mut inner = self.inner.lock().expect("task registry");
        inner.insert(id.clone(), task);
        prune_completed(&mut inner);
        id
    }

    pub fn mark_completed(&self, completed_seq: &AtomicU64) {
        let seq = self.completion_counter.fetch_add(1, Ordering::AcqRel) + 1;
        completed_seq.store(seq, Ordering::Release);
        prune_completed(&mut self.inner.lock().expect("task registry"));
    }

    pub fn attach_pump(&self, id: &str, pump: JoinHandle<()>) {
        let inner = self.inner.lock().expect("task registry");
        if let Some(task) = inner.get(id) {
            *task.pump.lock().expect("task pump") = Some(pump);
        }
    }

    pub fn known_ids(&self) -> Vec<String> {
        let inner = self.inner.lock().expect("task registry");
        let mut ids: Vec<String> = inner.keys().cloned().collect();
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
        for (id, task) in inner.iter() {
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
        let task = inner.get(id)?;
        let status = *task.status.lock().expect("task status");
        let output = task.output.lock().expect("task output").clone();
        Some(TaskSnapshot {
            id: id.to_string(),
            command: task.command.clone(),
            status,
            output,
        })
    }

    pub async fn wait(&self, id: &str, timeout_ms: u64) -> Option<TaskSnapshot> {
        let (notify, active_waiters) = {
            let inner = self.inner.lock().expect("task registry");
            let task = inner.get(id)?;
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
        let Some(targets) = self.take_for_kill(Some(id)) else {
            return KillOutcome::NotFound;
        };
        let running = targets.running;
        let confirmed = terminate_groups(targets, self).await;
        if !confirmed {
            KillOutcome::Unconfirmed
        } else if running {
            KillOutcome::Killed
        } else {
            KillOutcome::AlreadyExited
        }
    }

    pub async fn kill_all(&self) {
        let Some(targets) = self.take_for_kill(None) else {
            return;
        };
        let _ = terminate_groups(targets, self).await;
    }

    fn take_for_kill(&self, id: Option<&str>) -> Option<KillTargets> {
        let inner = self.inner.lock().expect("task registry");
        if let Some(id) = id {
            if !inner.contains_key(id) {
                return None;
            }
        }
        let mut command_handles = Vec::new();
        let mut pumps = Vec::new();
        let mut notifies = Vec::new();
        let mut running = false;
        let tasks = match id {
            Some(id) => inner.get(id).into_iter().collect::<Vec<_>>(),
            None => inner.values().collect(),
        };
        for task in tasks {
            {
                let mut status = task.status.lock().expect("task status");
                if status.is_running() {
                    let cleanup = matches!(
                        *status,
                        TaskStatus::CleanupPending { .. } | TaskStatus::CleanupUnconfirmed { .. }
                    )
                    .then_some(*status);
                    if cleanup.is_none() {
                        *status = TaskStatus::Terminating;
                        running = true;
                    }
                    command_handles.push(KillTarget {
                        handle: Arc::clone(&task.handle),
                        status: Arc::clone(&task.status),
                        output: Arc::clone(&task.output),
                        completed_seq: Arc::clone(&task.completed_seq),
                        notify: Arc::clone(&task.notify),
                        has_waiter: task.waiter.lock().expect("task waiter").is_some(),
                        cleanup,
                    });
                }
            }
            notifies.push(task.notify.clone());
            if let Some(handle) = task.pump.lock().expect("task pump").take() {
                pumps.push(handle);
            }
        }
        Some(KillTargets {
            running,
            handles: command_handles,
            pumps,
            notifies,
        })
    }
}

async fn terminate_groups(targets: KillTargets, registry: &TaskRegistry) -> bool {
    let KillTargets {
        handles,
        pumps,
        notifies,
        ..
    } = targets;
    // Cancel every kill token before joining waits so SIGTERM grace periods overlap.
    for target in &handles {
        if target.cleanup.is_none() {
            target.handle.request_kill();
        }
    }
    let mut exits = Vec::with_capacity(handles.len());
    for target in &handles {
        exits.push(if target.cleanup.is_some() {
            Ok(None)
        } else {
            target.handle.wait_completion().await.map(Some)
        });
    }
    let deadline = tokio::time::Instant::now() + REAP_TIMEOUT;
    let mut settled = Vec::with_capacity(handles.len());
    for target in &handles {
        let done = if target.has_waiter {
            wait_for_settled(target, deadline).await
        } else {
            true
        };
        settled.push(done);
    }
    let pumps_joined = if !pumps.is_empty() {
        tokio::time::timeout(REAP_TIMEOUT, async {
            for handle in pumps {
                let _ = handle.await;
            }
        })
        .await
        .is_ok()
    } else {
        true
    };
    let mut confirmed = true;
    for ((target, exit), waiter_settled) in handles.iter().zip(exits).zip(settled) {
        let current = *target.status.lock().expect("task status");
        let pending = current.is_running();
        if !pending {
            continue;
        }
        let cleanup = match current {
            TaskStatus::CleanupPending { .. } | TaskStatus::CleanupUnconfirmed { .. } => {
                Some(current)
            }
            _ => target.cleanup,
        }
        .or_else(|| {
            exit.as_ref()
                .ok()
                .and_then(|completion| completion.as_ref())
                .map(completion_cleanup)
        });
        if cleanup.is_none() || !waiter_settled || !pumps_joined {
            if cleanup.is_none() {
                let mut status = target.status.lock().expect("task status");
                if matches!(
                    *status,
                    TaskStatus::Running | TaskStatus::Terminating | TaskStatus::Unconfirmed
                ) {
                    *status = TaskStatus::Unconfirmed;
                }
            }
            confirmed = false;
            continue;
        }
        let (pending_cleanup, unconfirmed_cleanup, resolved) =
            cleanup_states(cleanup.unwrap()).unwrap();
        let owner = {
            let mut status = target.status.lock().expect("task status");
            if matches!(*status, TaskStatus::CleanupPending { .. }) || !status.is_running() {
                false
            } else {
                *status = pending_cleanup;
                true
            }
        };
        if !owner {
            if !wait_for_settled(target, deadline).await
                || target.status.lock().expect("task status").is_running()
            {
                confirmed = false;
            }
            continue;
        }
        let mut attempt = CleanupAttempt {
            status: target.status.clone(),
            notify: target.notify.clone(),
            pending: pending_cleanup,
            unconfirmed: unconfirmed_cleanup,
            armed: true,
        };
        if target.handle.release().await.is_ok() {
            let mut output = target.output.lock().expect("task output");
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str("command cleanup confirmed");
            drop(output);
            *target.status.lock().expect("task status") = resolved;
            attempt.armed = false;
            target.notify.notify_waiters();
            registry.mark_completed(&target.completed_seq);
        } else {
            confirmed = false;
        }
    }
    // Notify after reap so blocked waiters do not return during SIGTERM grace.
    for notify in notifies {
        notify.notify_waiters();
    }
    confirmed
}

struct ActiveWaiter {
    active_waiters: Arc<AtomicUsize>,
    tasks: TaskRegistry,
}

impl Drop for ActiveWaiter {
    fn drop(&mut self) {
        self.active_waiters.fetch_sub(1, Ordering::AcqRel);
        prune_completed(&mut self.tasks.inner.lock().expect("task registry"));
    }
}

fn prune_completed(tasks: &mut HashMap<String, BackgroundTask>) {
    let mut completed = tasks
        .iter()
        .filter_map(|(id, task)| {
            let seq = task.completed_seq.load(Ordering::Acquire);
            (seq > 0 && task.active_waiters.load(Ordering::Acquire) == 0).then(|| (id.clone(), seq))
        })
        .collect::<Vec<_>>();
    if completed.len() <= MAX_COMPLETED_TASKS {
        return;
    }
    completed.sort_unstable_by_key(|(_, seq)| *seq);
    let remove = completed.len() - MAX_COMPLETED_TASKS;
    for (id, _) in completed.into_iter().take(remove) {
        tasks.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IdleCommandHandle;

    fn idle_handle() -> Arc<dyn CommandHandle> {
        Arc::new(IdleCommandHandle)
    }

    fn completed_task(seq: u64) -> BackgroundTask {
        BackgroundTask {
            command: format!("command-{seq}"),
            handle: idle_handle(),
            output: Arc::new(Mutex::new(String::new())),
            status: Arc::new(Mutex::new(TaskStatus::Exited(0))),
            notify: Arc::new(Notify::new()),
            waiter: Mutex::new(None),
            pump: Mutex::new(None),
            completed_seq: Arc::new(AtomicU64::new(seq)),
            active_waiters: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[test]
    fn completed_task_retention_is_bounded() {
        let mut tasks = HashMap::new();
        for seq in 1..=(MAX_COMPLETED_TASKS as u64 + 5) {
            tasks.insert(format!("task-{seq}"), completed_task(seq));
        }
        tasks["task-1"].active_waiters.store(1, Ordering::Release);
        prune_completed(&mut tasks);
        assert_eq!(tasks.len(), MAX_COMPLETED_TASKS + 1);
        assert!(tasks.contains_key("task-1"));
        assert!(tasks.contains_key(&format!("task-{}", MAX_COMPLETED_TASKS + 5)));

        tasks["task-1"].active_waiters.store(0, Ordering::Release);
        prune_completed(&mut tasks);
        assert_eq!(tasks.len(), MAX_COMPLETED_TASKS);
        assert!(!tasks.contains_key("task-1"));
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
        BackgroundTask {
            command: command.to_string(),
            handle: idle_handle(),
            output,
            status: Arc::new(Mutex::new(status)),
            notify: Arc::new(Notify::new()),
            waiter: Mutex::new(None),
            pump: Mutex::new(None),
            completed_seq: Arc::new(AtomicU64::new(0)),
            active_waiters: Arc::new(AtomicUsize::new(0)),
        }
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
}
