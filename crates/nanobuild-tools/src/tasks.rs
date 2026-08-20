use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;

const SIGTERM_GRACE: Duration = Duration::from_millis(200);
const REAP_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_COMPLETED_TASKS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Running,
    Exited(i32),
    Signaled(i32),
    Killed,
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

#[derive(Debug, Clone)]
pub struct TaskSnapshot {
    pub id: String,
    pub command: String,
    pub status: TaskStatus,
    pub output: String,
}

pub struct BackgroundTask {
    pub command: String,
    pub pgid: i32,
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

    pub async fn kill_all(&self) {
        let (pgids, handles, pumps) = {
            let inner = self.inner.lock().expect("task registry");
            let mut pgids = Vec::new();
            let mut handles = Vec::new();
            let mut pumps = Vec::new();
            for task in inner.values() {
                {
                    let mut status = task.status.lock().expect("task status");
                    if status.is_running() {
                        *status = TaskStatus::Killed;
                        pgids.push(task.pgid);
                    }
                }
                task.notify.notify_waiters();
                if let Some(handle) = task.waiter.lock().expect("task waiter").take() {
                    handles.push(handle);
                }
                if let Some(handle) = task.pump.lock().expect("task pump").take() {
                    pumps.push(handle);
                }
            }
            (pgids, handles, pumps)
        };
        for pgid in &pgids {
            kill_pgid(*pgid, libc::SIGTERM);
        }
        if !pgids.is_empty() {
            tokio::time::sleep(SIGTERM_GRACE).await;
        }
        for pgid in &pgids {
            kill_pgid(*pgid, libc::SIGKILL);
        }
        if handles.is_empty() && pumps.is_empty() {
            return;
        }
        let _ = tokio::time::timeout(REAP_TIMEOUT, async {
            for handle in handles {
                let _ = handle.await;
            }
            for handle in pumps {
                let _ = handle.await;
            }
        })
        .await;
    }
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

pub(crate) fn kill_pgid(pgid: i32, sig: i32) {
    // Safety: `pgid` is the process group created for a bash child via
    // `process_group(0)`. Negating it addresses the group, not a single PID.
    let _ = unsafe { libc::kill(-pgid, sig) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completed_task(seq: u64) -> BackgroundTask {
        BackgroundTask {
            command: format!("command-{seq}"),
            pgid: 1,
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
}
