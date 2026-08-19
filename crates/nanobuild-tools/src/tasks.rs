use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;

const SIGTERM_GRACE: Duration = Duration::from_millis(200);
const REAP_TIMEOUT: Duration = Duration::from_millis(500);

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
}

#[derive(Clone, Default)]
pub struct TaskRegistry {
    inner: Arc<Mutex<HashMap<String, BackgroundTask>>>,
}

impl TaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, task: BackgroundTask) -> String {
        let id = format!("b-{}", uuid::Uuid::now_v7());
        self.inner
            .lock()
            .expect("task registry")
            .insert(id.clone(), task);
        id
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
        let notify = {
            let inner = self.inner.lock().expect("task registry");
            inner.get(id)?.notify.clone()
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

pub(crate) fn kill_pgid(pgid: i32, sig: i32) {
    // Safety: `pgid` is the process group created for a bash child via
    // `process_group(0)`. Negating it addresses the group, not a single PID.
    let _ = unsafe { libc::kill(-pgid, sig) };
}
