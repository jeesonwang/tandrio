use std::cmp::Ordering as CmpOrdering;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use protocol::AgentTurnStatus;
use sha2::{Digest, Sha256};
use tokio::sync::{watch, OwnedRwLockReadGuard, RwLock};
use tokio_util::sync::CancellationToken;
use tokio_util::task::task_tracker::TaskTrackerToken;
use tokio_util::task::TaskTracker;
use tools::{
    AgentInterruptResult, AgentListRow, AgentMessageMode, AgentPath, AgentSendResult,
    AgentSnapshot, AgentSpawnResult, AgentStatus, ForkTurns, PathError, SubagentError,
};

use super::config::{PersistedChildConfig, ReloadConfigError};
use super::inbox::{AgentEnvelope, NodeActivityLog, NodeInbox};
use super::store::AgentRecord;
use crate::session::turn::RootSampleText;
use crate::session::{NextAgentTurn, TurnOutcome};

pub(crate) fn task_line_from(message: &str) -> Option<String> {
    let line = message.lines().next()?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Two-phase path index entry; uncommitted placeholders stay invisible to target resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathEntry {
    ReservedPlaceholder,
    Committed(String),
}

/// Controls admission of new spawns, follow-up turns, and residency loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AdmissionMode {
    #[default]
    Open,
    Barrier,
    Closed,
}

#[derive(Debug)]
struct ActiveTool {
    call_id: String,
    name: String,
    summary: String,
}

/// Logical identity and persistent in-memory state of one node in the agent tree.
#[derive(Debug)]
pub struct TreeNode {
    pub root_session_id: String,
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub canonical_path: String,
    pub task_name: String,
    pub role_name: String,
    pub fork_turns: ForkTurns,
    pub status: AgentStatus,
    pub resumable: bool,
    pub history_only: bool,
    pub reload_failure: Option<ReloadConfigError>,
    pub creation_config: Option<PersistedChildConfig>,
    pub session_path: Option<String>,
    pub last_turn_id: Option<String>,
    pub last_turn_message: Option<String>,
    pub last_turn_truncated: bool,
    pub last_turn_full_message: Option<String>,
    // A successor may advance last_turn_id before the prior event arrives.
    pub last_turn_background_report: Option<(String, protocol::BackgroundTaskReport)>,
    pub last_turn_full_truncated: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_used_seq: u64,
    pub persist_seq: u64,
    pub uninitialized_tombstone: bool,
    pub inbox: NodeInbox,
    pub activity_log: NodeActivityLog,
    pub in_flight_delivery_count: usize,
    pub in_flight_message_ids: HashSet<String>,
    pub sampled_before_push: HashSet<String>,
    pub pending_task_cache_key: Option<chat::PendingTaskCacheKey>,
    pub reload_lock: Arc<tokio::sync::Mutex<()>>,
    pub drain_lock: Arc<tokio::sync::Mutex<()>>,
    pub undelivered_result_reason: Option<String>,
    pub task_line: Option<String>,
    active_tools: Vec<ActiveTool>,
    pub segment_started_at: Option<String>,
    segment_timer: Option<(String, std::time::Instant)>,
    segment_elapsed_ms: Option<u64>,
}

impl TreeNode {
    pub(super) fn current_background_report(&self) -> Option<&protocol::BackgroundTaskReport> {
        let (turn, report) = self.last_turn_background_report.as_ref()?;
        (self.last_turn_id.as_ref() == Some(turn) && report.owner_agent_path == self.canonical_path)
            .then_some(report)
    }

    pub fn root(root_session_id: impl Into<String>) -> Self {
        let root_id = root_session_id.into();
        Self {
            root_session_id: root_id.clone(),
            session_id: root_id,
            parent_session_id: None,
            canonical_path: AgentPath::ROOT_STR.to_string(),
            task_name: "root".to_string(),
            role_name: "default".to_string(),
            fork_turns: ForkTurns::All,
            status: AgentStatus::Completed,
            resumable: true,
            history_only: false,
            reload_failure: None,
            creation_config: None,
            session_path: None,
            last_turn_id: None,
            last_turn_message: None,
            last_turn_truncated: false,
            last_turn_full_message: None,
            last_turn_background_report: None,
            last_turn_full_truncated: false,
            created_at: String::new(),
            updated_at: String::new(),
            last_used_seq: 0,
            persist_seq: 0,
            uninitialized_tombstone: false,
            inbox: NodeInbox::new(),
            activity_log: NodeActivityLog::new(),
            in_flight_delivery_count: 0,
            in_flight_message_ids: HashSet::new(),
            sampled_before_push: HashSet::new(),
            pending_task_cache_key: None,
            reload_lock: Arc::new(tokio::sync::Mutex::new(())),
            drain_lock: Arc::new(tokio::sync::Mutex::new(())),
            undelivered_result_reason: None,
            task_line: None,
            active_tools: Vec::new(),
            segment_started_at: None,
            segment_timer: None,
            segment_elapsed_ms: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_child(
        root_session_id: String,
        session_id: String,
        parent_session_id: String,
        canonical_path: String,
        task_name: String,
        role_name: String,
        fork_turns: ForkTurns,
    ) -> Self {
        Self {
            root_session_id,
            session_id,
            parent_session_id: Some(parent_session_id),
            canonical_path,
            task_name,
            role_name,
            fork_turns,
            status: AgentStatus::PendingInit,
            resumable: false,
            history_only: false,
            reload_failure: None,
            creation_config: None,
            session_path: None,
            last_turn_id: None,
            last_turn_message: None,
            last_turn_truncated: false,
            last_turn_full_message: None,
            last_turn_background_report: None,
            last_turn_full_truncated: false,
            created_at: String::new(),
            updated_at: String::new(),
            last_used_seq: 0,
            persist_seq: 0,
            uninitialized_tombstone: false,
            inbox: NodeInbox::new(),
            activity_log: NodeActivityLog::new(),
            in_flight_delivery_count: 0,
            in_flight_message_ids: HashSet::new(),
            sampled_before_push: HashSet::new(),
            pending_task_cache_key: None,
            reload_lock: Arc::new(tokio::sync::Mutex::new(())),
            drain_lock: Arc::new(tokio::sync::Mutex::new(())),
            undelivered_result_reason: None,
            task_line: None,
            active_tools: Vec::new(),
            segment_started_at: None,
            segment_timer: None,
            segment_elapsed_ms: None,
        }
    }

    pub fn from_record(record: &AgentRecord) -> Self {
        Self {
            root_session_id: record.root_session_id.clone(),
            session_id: record.session_id.clone(),
            parent_session_id: Some(record.parent_session_id.clone()),
            canonical_path: record.canonical_path.clone(),
            task_name: record.task_name.clone(),
            role_name: record.role_name.clone(),
            fork_turns: record.fork_turns,
            status: record.status,
            resumable: record.resumable,
            history_only: record.history_only,
            reload_failure: record.reload_failure,
            creation_config: Some(record.creation_config.clone()),
            session_path: record.snapshot.session_path.clone(),
            last_turn_id: record.last_turn_id.clone(),
            last_turn_message: record.snapshot.message.clone(),
            last_turn_truncated: record.snapshot.result_truncated,
            last_turn_full_message: record.last_turn_full_message.clone(),
            last_turn_background_report: record
                .last_turn_id
                .clone()
                .zip(record.last_turn_background_report.clone()),
            last_turn_full_truncated: record.last_turn_full_truncated,
            created_at: record.created_at.clone(),
            updated_at: record.updated_at.clone(),
            last_used_seq: record.last_used_seq,
            persist_seq: record.persist_seq,
            uninitialized_tombstone: record.uninitialized_tombstone,
            inbox: NodeInbox::new(),
            activity_log: NodeActivityLog::new(),
            in_flight_delivery_count: 0,
            in_flight_message_ids: HashSet::new(),
            sampled_before_push: HashSet::new(),
            pending_task_cache_key: None,
            reload_lock: Arc::new(tokio::sync::Mutex::new(())),
            drain_lock: Arc::new(tokio::sync::Mutex::new(())),
            undelivered_result_reason: record.undelivered_result_reason.clone(),
            task_line: record.snapshot.task_line.clone(),
            active_tools: Vec::new(),
            segment_started_at: record.snapshot.segment_started_at.clone(),
            segment_timer: None,
            segment_elapsed_ms: record.snapshot.segment_elapsed_ms,
        }
    }

    pub(super) fn start_tool(&mut self, call_id: &str, name: &str, summary: &str) {
        self.active_tools.retain(|tool| tool.call_id != call_id);
        self.active_tools.push(ActiveTool {
            call_id: call_id.into(),
            name: name.into(),
            summary: summary.into(),
        });
    }

    // Only the most recently started outstanding call is visible in the snapshot.
    pub(super) fn finish_tool(&mut self, call_id: &str) -> bool {
        let visible = self
            .active_tools
            .last()
            .is_some_and(|tool| tool.call_id == call_id);
        self.active_tools.retain(|tool| tool.call_id != call_id);
        visible
    }

    pub(super) fn clear_tool_activity(&mut self) -> bool {
        let changed = !self.active_tools.is_empty();
        self.active_tools.clear();
        changed
    }

    // AgentWake turns do not emit PromptStarted. Start the clock on admission
    // and only persist the measured duration, never a process-local Instant.
    fn start_segment(&mut self) {
        if self.is_root() {
            return;
        }
        // Leave the last finished pair intact until the wake succeeds. A
        // rollback of an unstarted turn can then simply discard this timer.
        self.segment_timer = Some((
            chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            std::time::Instant::now(),
        ));
        self.clear_tool_activity();
    }

    pub(super) fn finish_segment(&mut self) {
        if let Some((start, timer)) = self.segment_timer.take() {
            self.segment_started_at = Some(start);
            self.segment_elapsed_ms = u64::try_from(timer.elapsed().as_millis()).ok();
        }
    }

    fn has_pending_work(&self) -> bool {
        matches!(self.status, AgentStatus::PendingInit | AgentStatus::Running)
            || self.inbox.has_pending_followup()
            || self.in_flight_delivery_count > 0
    }

    pub fn is_root(&self) -> bool {
        self.parent_session_id.is_none() || self.canonical_path == AgentPath::ROOT_STR
    }

    pub fn to_snapshot(
        &self,
        resident: bool,
        active_turn_id: Option<String>,
        waiting_for_approval: bool,
    ) -> AgentSnapshot {
        AgentSnapshot {
            root_session_id: self.root_session_id.clone(),
            session_id: self.session_id.clone(),
            parent_session_id: self
                .parent_session_id
                .clone()
                .unwrap_or_else(|| self.root_session_id.clone()),
            canonical_path: self.canonical_path.clone(),
            task_name: self.task_name.clone(),
            role_name: self.role_name.clone(),
            status: self.status,
            resident,
            resumable: self.resumable,
            active_turn_id: if resident { active_turn_id } else { None },
            last_turn_id: self.last_turn_id.clone(),
            message: if self.status == AgentStatus::Running {
                None
            } else {
                self.last_turn_message.clone()
            },
            result_truncated: self.status != AgentStatus::Running && self.last_turn_truncated,
            session_path: self.session_path.clone(),
            reload_failure: self.reload_failure.map(|err| err.as_str().to_string()),
            task_line: self
                .inbox
                .task_preview()
                .filter(|_| self.status == AgentStatus::Running)
                .map_or_else(
                    || self.task_line.clone(),
                    |draft| task_line_from(&draft.body),
                ),
            activity_name: self.active_tools.last().map(|tool| tool.name.clone()),
            activity_summary: self.active_tools.last().map(|tool| tool.summary.clone()),
            segment_started_at: self
                .segment_timer
                .as_ref()
                .map(|(start, _)| start)
                .or(self.segment_started_at.as_ref())
                .cloned(),
            segment_elapsed_ms: if self.segment_timer.is_some() {
                None
            } else {
                self.segment_elapsed_ms
            },
            waiting_for_approval: resident && waiting_for_approval,
        }
    }
}

/// Live runtime attachment for a currently loaded node.
#[derive(Debug)]
pub struct ResidentRuntime {
    pub runtime_gen: u64,
    pub residency_gate: Arc<RwLock<()>>,
    pub active_turn_id: Option<String>,
    pub permission_waiting_count: Arc<AtomicUsize>,
    pub stopping: bool,
    pub stop_failed: bool,
}

impl ResidentRuntime {
    pub fn new(runtime_gen: u64) -> Self {
        Self {
            runtime_gen,
            residency_gate: Arc::new(RwLock::new(())),
            active_turn_id: None,
            permission_waiting_count: Arc::new(AtomicUsize::new(0)),
            stopping: false,
            stop_failed: false,
        }
    }

    pub fn mark_stopping(&mut self) {
        self.stopping = true;
    }

    pub fn mark_stop_failed(&mut self) {
        self.stop_failed = true;
    }

    pub fn try_pin_residency(&self) -> Option<OwnedRwLockReadGuard<()>> {
        Arc::clone(&self.residency_gate).try_read_owned().ok()
    }
}

/// Sortable candidate for 2-tier LRU eviction (tier 0: zero active Bash, tier 1: active Bash).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvictionCandidate {
    pub session_id: String,
    pub has_active_bash: bool,
    pub last_used_seq: u64,
}

impl Ord for EvictionCandidate {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.has_active_bash
            .cmp(&other.has_active_bash)
            .then_with(|| self.last_used_seq.cmp(&other.last_used_seq))
            .then_with(|| self.session_id.cmp(&other.session_id))
    }
}

impl PartialOrd for EvictionCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

/// Providers may reuse tool call IDs in later turns of the same session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IdempotencyKey {
    pub caller_session_id: String,
    pub caller_turn_id: Option<String>,
    pub tool_call_id: String,
}

impl IdempotencyKey {
    pub fn new(caller_session_id: impl Into<String>, tool_call_id: impl Into<String>) -> Self {
        Self {
            caller_session_id: caller_session_id.into(),
            caller_turn_id: None,
            tool_call_id: tool_call_id.into(),
        }
    }

    /// Callers without a turn ID retain session-scoped retries in a separate namespace.
    pub fn with_turn_id(mut self, turn_id: Option<&str>) -> Self {
        self.caller_turn_id = turn_id
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned);
        self
    }
}

/// Compact argument fingerprint bound to each [`IdempotencyKey`] to reject inconsistent reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpFingerprint {
    SpawnAgent {
        parent_session_id: String,
        task_name: String,
        message_sha256: String,
        agent_type: Option<String>,
        fork_turns: Option<ForkTurns>,
        model: Option<String>,
        reasoning_effort: Option<String>,
    },
    SendAgentMessage {
        caller_session_id: String,
        target: String,
        mode: AgentMessageMode,
        message_sha256: String,
    },
    InterruptAgent {
        caller_session_id: String,
        target: String,
    },
}

impl OpFingerprint {
    pub fn spawn(
        parent_session_id: impl Into<String>,
        task_name: impl Into<String>,
        message: &str,
        agent_type: Option<&str>,
        fork_turns: Option<ForkTurns>,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Self {
        Self::SpawnAgent {
            parent_session_id: parent_session_id.into(),
            task_name: task_name.into(),
            message_sha256: sha256_hex(message),
            agent_type: agent_type.map(ToString::to_string),
            fork_turns,
            model: model.map(ToString::to_string),
            reasoning_effort: reasoning_effort.map(ToString::to_string),
        }
    }

    pub fn send(
        caller_session_id: impl Into<String>,
        target: impl Into<String>,
        mode: AgentMessageMode,
        message: &str,
    ) -> Self {
        Self::SendAgentMessage {
            caller_session_id: caller_session_id.into(),
            target: target.into(),
            mode,
            message_sha256: sha256_hex(message),
        }
    }

    pub fn interrupt(caller_session_id: impl Into<String>, target: impl Into<String>) -> Self {
        Self::InterruptAgent {
            caller_session_id: caller_session_id.into(),
            target: target.into(),
        }
    }
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Compact accepted receipt retained for the life of the in-process tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CachedOpResult {
    Spawn(AgentSpawnResult),
    Send(AgentSendResult),
    Interrupt(AgentInterruptResult),
}

type OpWatchValue = Option<Result<CachedOpResult, SubagentError>>;

#[derive(Debug)]
enum OpEntry {
    InFlight {
        fingerprint: OpFingerprint,
        attempt_id: u64,
        tx: watch::Sender<OpWatchValue>,
    },
    Accepted {
        fingerprint: OpFingerprint,
        receipt: CachedOpResult,
    },
}

#[derive(Debug)]
pub struct OpWaiter {
    rx: watch::Receiver<OpWatchValue>,
}

impl OpWaiter {
    /// Awaits completion of the in-flight operation outside the `TreeState` mutex.
    pub async fn wait(&mut self) -> Result<CachedOpResult, SubagentError> {
        match self.rx.wait_for(|value| value.is_some()).await {
            Ok(value) => value
                .as_ref()
                .expect("wait_for guarantees Some(result)")
                .clone(),
            Err(_) => Err(SubagentError::Cancelled),
        }
    }
}

#[derive(Debug)]
pub struct OpAttemptToken {
    pub key: IdempotencyKey,
    pub attempt_id: u64,
}

impl OpAttemptToken {
    pub fn into_guard(self, tree: &Arc<Mutex<TreeState>>) -> OpGuard {
        OpGuard {
            tree: Arc::clone(tree),
            key: self.key,
            attempt_id: self.attempt_id,
            settled: false,
        }
    }
}

#[derive(Debug)]
pub enum RawOpAdmission {
    Owner(OpAttemptToken),
    Waiter(OpWaiter),
    Accepted(CachedOpResult),
}

/// RAII handle for an in-flight idempotent operation; dropping unsettled rolls back and wakes waiters.
#[derive(Debug)]
pub struct OpGuard {
    tree: Arc<Mutex<TreeState>>,
    key: IdempotencyKey,
    attempt_id: u64,
    settled: bool,
}

impl OpGuard {
    pub fn commit(mut self, result: CachedOpResult) {
        let tree = Arc::clone(&self.tree);
        let mut guard = tree.lock().unwrap_or_else(|p| p.into_inner());
        self.commit_in_lock(&mut guard, result);
    }

    pub fn commit_in_lock(&mut self, tree: &mut TreeState, result: CachedOpResult) {
        if self.settled {
            return;
        }
        self.settled = true;
        tree.commit_op(&self.key, self.attempt_id, result);
    }

    pub fn rollback(mut self, err: SubagentError) {
        let tree = Arc::clone(&self.tree);
        let mut guard = tree.lock().unwrap_or_else(|p| p.into_inner());
        self.rollback_in_lock(&mut guard, err);
    }

    pub fn rollback_in_lock(&mut self, tree: &mut TreeState, err: SubagentError) {
        if self.settled {
            return;
        }
        self.settled = true;
        tree.rollback_op(&self.key, self.attempt_id, err);
    }

    /// Wakes any concurrent `OpWaiter`s with an `Ok(result)` without persisting an `Accepted`
    /// receipt in `ops_table` (used when an operation turns out to be a side-effect-free no-op).
    pub fn finish_ephemeral_ok(mut self, result: CachedOpResult) {
        let tree = Arc::clone(&self.tree);
        let mut guard = tree.lock().unwrap_or_else(|p| p.into_inner());
        self.finish_ephemeral_ok_in_lock(&mut guard, result);
    }

    pub fn finish_ephemeral_ok_in_lock(&mut self, tree: &mut TreeState, result: CachedOpResult) {
        if self.settled {
            return;
        }
        self.settled = true;
        tree.finish_op_ephemeral_ok(&self.key, self.attempt_id, result);
    }
}

impl Drop for OpGuard {
    fn drop(&mut self) {
        if !self.settled {
            self.settled = true;
            let mut guard = self.tree.lock().unwrap_or_else(|p| p.into_inner());
            guard.rollback_op(&self.key, self.attempt_id, SubagentError::Cancelled);
        }
    }
}

#[derive(Debug)]
pub enum OpAdmission {
    Owner(OpGuard),
    Waiter(OpWaiter),
    Accepted(CachedOpResult),
}

/// RAII guard for a two-phase `ReservedPlaceholder`; dropping without commit deletes the placeholder.
#[derive(Debug)]
pub struct PathReservationGuard {
    tree: Arc<Mutex<TreeState>>,
    canonical_path: String,
    committed: bool,
}

impl PathReservationGuard {
    pub fn canonical_path(&self) -> &str {
        &self.canonical_path
    }

    #[cfg(test)]
    pub fn commit(mut self, session_id: String) -> Result<(), SubagentError> {
        let tree = Arc::clone(&self.tree);
        let mut guard = tree.lock().unwrap_or_else(|p| p.into_inner());
        self.commit_in_lock(&mut guard, session_id)
    }

    pub fn commit_in_lock(
        &mut self,
        tree: &mut TreeState,
        session_id: String,
    ) -> Result<(), SubagentError> {
        if self.committed {
            return Err(SubagentError::Runtime(
                "path reservation already committed".into(),
            ));
        }
        match tree.path_to_session.get_mut(&self.canonical_path) {
            Some(entry @ PathEntry::ReservedPlaceholder) => {
                *entry = PathEntry::Committed(session_id);
                self.committed = true;
                Ok(())
            }
            _ => Err(SubagentError::Runtime(format!(
                "missing reserved placeholder for '{}'",
                self.canonical_path
            ))),
        }
    }
}

impl Drop for PathReservationGuard {
    fn drop(&mut self) {
        if !self.committed {
            let mut guard = self.tree.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(
                guard.path_to_session.get(&self.canonical_path),
                Some(PathEntry::ReservedPlaceholder)
            ) {
                guard.path_to_session.remove(&self.canonical_path);
                if let Some((parent_path, _)) = self.canonical_path.rsplit_once('/') {
                    let parent_path = if parent_path.is_empty() {
                        "/root"
                    } else {
                        parent_path
                    };
                    let parent_sid = guard
                        .nodes_by_session
                        .values()
                        .find(|n| n.canonical_path == parent_path)
                        .map(|n| n.session_id.clone());
                    if let Some(parent_sid) = parent_sid {
                        if let Some(parent_node) = guard.nodes_by_session.get(&parent_sid) {
                            parent_node.activity_log.notify_wake();
                        }
                    }
                }
            }
        }
    }
}

/// RAII guard reserving one subagent residency slot until committed or dropped.
#[derive(Debug)]
pub struct ResidencySlotGuard {
    reserved_slots: Arc<AtomicUsize>,
    committed: bool,
}

impl ResidencySlotGuard {
    pub fn commit(
        mut self,
        tree: &mut TreeState,
        session_id: String,
        runtime: ResidentRuntime,
    ) -> Result<(), SubagentError> {
        if self.committed {
            return Err(SubagentError::Runtime(
                "residency slot already committed".into(),
            ));
        }
        if tree.runtimes_by_session.contains_key(&session_id) {
            return Err(SubagentError::Runtime(format!(
                "session '{session_id}' already has a resident runtime"
            )));
        }
        self.committed = true;
        self.reserved_slots.fetch_sub(1, Ordering::SeqCst);
        tree.runtimes_by_session.insert(session_id, runtime);
        Ok(())
    }
}

impl Drop for ResidencySlotGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.reserved_slots.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

#[derive(Debug)]
struct ExecutionPoolInner {
    active_count: usize,
    max_active_turns: usize,
    next_permit_id: u64,
    active_permits: HashSet<u64>,
    turn_permits: HashMap<(String, String), u64>,
}

#[derive(Debug)]
struct ExecutionPool {
    inner: Mutex<ExecutionPoolInner>,
}

impl ExecutionPool {
    fn new(max_active_turns: usize) -> Self {
        Self {
            inner: Mutex::new(ExecutionPoolInner {
                active_count: 0,
                max_active_turns,
                next_permit_id: 1,
                active_permits: HashSet::new(),
                turn_permits: HashMap::new(),
            }),
        }
    }

    fn acquire(self: &Arc<Self>) -> Result<ExecutionPermit, SubagentError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.active_count >= inner.max_active_turns {
            return Err(SubagentError::CapacityExceeded);
        }
        let permit_id = inner.next_permit_id;
        inner.next_permit_id = inner.next_permit_id.saturating_add(1);
        inner.active_count += 1;
        inner.active_permits.insert(permit_id);
        Ok(ExecutionPermit {
            pool: Arc::clone(self),
            permit_id,
        })
    }

    fn bind_turn(&self, session_id: &str, turn_id: &str, permit_id: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.active_permits.contains(&permit_id) {
            inner
                .turn_permits
                .insert((session_id.to_string(), turn_id.to_string()), permit_id);
        }
    }

    fn release_turn(&self, session_id: &str, turn_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(permit_id) = inner
            .turn_permits
            .remove(&(session_id.to_string(), turn_id.to_string()))
        {
            if inner.active_permits.remove(&permit_id) {
                inner.active_count = inner.active_count.saturating_sub(1);
            }
        }
    }

    /// Atomically swaps `finished_turn_id`'s permit slot into a fresh permit for `next_turn_id`
    /// without creating a capacity gap or exceeding `max_active_turns`.
    fn handoff_or_acquire(
        self: &Arc<Self>,
        session_id: &str,
        finished_turn_id: &str,
        next_turn_id: &str,
    ) -> Result<ExecutionPermit, SubagentError> {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let old_released = inner
            .turn_permits
            .remove(&(session_id.to_string(), finished_turn_id.to_string()))
            .is_some_and(|old_id| inner.active_permits.remove(&old_id));
        if old_released {
            inner.active_count = inner.active_count.saturating_sub(1);
        }
        if inner.active_count >= inner.max_active_turns {
            return Err(SubagentError::CapacityExceeded);
        }
        let permit_id = inner.next_permit_id;
        inner.next_permit_id = inner.next_permit_id.saturating_add(1);
        inner.active_count += 1;
        inner.active_permits.insert(permit_id);
        inner.turn_permits.insert(
            (session_id.to_string(), next_turn_id.to_string()),
            permit_id,
        );
        Ok(ExecutionPermit {
            pool: Arc::clone(self),
            permit_id,
        })
    }

    #[cfg(test)]
    fn active_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active_count
    }
}

/// RAII permit bounding concurrent active turns across the tree (`<= 1 + max_resident_subagents`).
#[derive(Debug)]
pub struct ExecutionPermit {
    pool: Arc<ExecutionPool>,
    permit_id: u64,
}

impl ExecutionPermit {
    pub fn permit_id(&self) -> u64 {
        self.permit_id
    }
}

impl Drop for ExecutionPermit {
    fn drop(&mut self) {
        let mut inner = self.pool.inner.lock().unwrap_or_else(|p| p.into_inner());
        if inner.active_permits.remove(&self.permit_id) {
            inner.active_count = inner.active_count.saturating_sub(1);
        }
        inner
            .turn_permits
            .retain(|_, &mut mapped_id| mapped_id != self.permit_id);
    }
}

#[derive(Debug)]
struct FenceState {
    barriers: usize,
    permanently_closed: bool,
    barrier_cancel: CancellationToken,
    prior_barrier_cancels: Vec<CancellationToken>,
}

impl Default for FenceState {
    fn default() -> Self {
        Self {
            barriers: 0,
            permanently_closed: false,
            barrier_cancel: CancellationToken::new(),
            prior_barrier_cancels: Vec::new(),
        }
    }
}

/// RAII guard for a reversible admission barrier on [`TreeAdmissionFence`].
#[derive(Debug)]
pub struct FenceBarrierGuard {
    fence: Option<Arc<TreeAdmissionFence>>,
}

impl Drop for FenceBarrierGuard {
    fn drop(&mut self) {
        if let Some(fence) = self.fence.take() {
            fence.exit_barrier();
        }
    }
}

/// Terminal disposition recorded for an RAII teardown guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeardownGuardState {
    Active,
    Completed,
    GuardAbandoned,
}

pub type AbandonedTeardownCollector = Arc<Mutex<Vec<(String, String)>>>;

/// RAII guard for detached teardown tasks holding a [`TaskTrackerToken`].
/// Dropping before [`Self::complete`] logs `GuardAbandoned`, records `(agent_path, reason)`
/// into `collector` (when attached), and then releases the token so shutdown fences
/// cannot hang on cancelled or panicked tasks while callers still observe the failure.
#[derive(Debug)]
pub struct TeardownGuard {
    token: Option<TaskTrackerToken>,
    label: &'static str,
    agent_path: String,
    collector: Option<AbandonedTeardownCollector>,
    state: TeardownGuardState,
}

impl TeardownGuard {
    #[cfg(test)]
    pub fn new(token: TaskTrackerToken, label: &'static str) -> Self {
        Self {
            token: Some(token),
            label,
            agent_path: "/root".to_string(),
            collector: None,
            state: TeardownGuardState::Active,
        }
    }

    pub fn with_collector(
        token: TaskTrackerToken,
        label: &'static str,
        agent_path: String,
        collector: AbandonedTeardownCollector,
    ) -> Self {
        Self {
            token: Some(token),
            label,
            agent_path,
            collector: Some(collector),
            state: TeardownGuardState::Active,
        }
    }

    #[cfg(test)]
    pub fn state(&self) -> TeardownGuardState {
        self.state
    }

    pub fn complete(mut self) -> TeardownGuardState {
        self.state = TeardownGuardState::Completed;
        let _ = self.token.take();
        self.state
    }
}

impl Drop for TeardownGuard {
    fn drop(&mut self) {
        if self.state == TeardownGuardState::Active {
            self.state = TeardownGuardState::GuardAbandoned;
            let detail = format!(
                "teardown guard '{}' abandoned without completion (GuardAbandoned)",
                self.label
            );
            tracing::warn!(guard = self.label, path = %self.agent_path, "{detail}");
            if let Some(ref collector) = self.collector {
                collector
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push((self.agent_path.clone(), detail));
            }
            let _ = self.token.take();
        }
    }
}

/// Check-mint-recheck admission fence around background and admission tasks.
#[derive(Debug, Default)]
pub struct TreeAdmissionFence {
    tracker: TaskTracker,
    state: Mutex<FenceState>,
}

impl TreeAdmissionFence {
    pub fn new() -> Self {
        Self {
            tracker: TaskTracker::new(),
            state: Mutex::new(FenceState::default()),
        }
    }

    /// Double-checks `is_closed()` before and after minting `TaskTrackerToken`.
    pub fn admit_start(&self) -> Result<TaskTrackerToken, SubagentError> {
        self.admit_start_with_barrier().map(|(token, _)| token)
    }

    /// Mints an extra fence token for async rollback/cleanup detached by an admitted caller.
    pub fn mint_cleanup_token(&self, _owner: &TaskTrackerToken) -> TaskTrackerToken {
        self.tracker.token()
    }

    /// Atomically checks open state, mints `TaskTrackerToken`, and clones the scoped barrier
    /// cancellation token under `self.state` so concurrent `enter_barrier`/`exit_barrier`
    /// transitions cannot orphan tokens.
    pub fn admit_start_with_barrier(
        &self,
    ) -> Result<(TaskTrackerToken, CancellationToken), SubagentError> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.permanently_closed || guard.barriers > 0 || self.tracker.is_closed() {
            return Err(SubagentError::ShuttingDown);
        }
        let token = self.tracker.token();
        if self.tracker.is_closed() {
            drop(token);
            return Err(SubagentError::ShuttingDown);
        }
        Ok((token, guard.barrier_cancel.clone()))
    }

    /// Atomically verifies the fence is open and returns the active barrier cancellation token
    /// for callers that do not hold a `TaskTrackerToken` (e.g. `wait_agent`).
    pub fn check_open_and_barrier_token(&self) -> Result<CancellationToken, SubagentError> {
        let guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.permanently_closed || guard.barriers > 0 || self.tracker.is_closed() {
            return Err(SubagentError::ShuttingDown);
        }
        Ok(guard.barrier_cancel.clone())
    }

    /// Enters a reversible admission barrier, closing new starts until all active
    /// guards drop (unless permanently closed via [`Self::close`]).
    pub fn enter_barrier(self: &Arc<Self>) -> FenceBarrierGuard {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.barriers = guard.barriers.saturating_add(1);
        self.tracker.close();
        FenceBarrierGuard {
            fence: Some(Arc::clone(self)),
        }
    }

    /// Cancels all operations holding the active or any retained prior barrier tokens.
    pub fn cancel_barriers(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.barrier_cancel.cancel();
        for tok in &guard.prior_barrier_cancels {
            tok.cancel();
        }
        if self.tracker.is_empty() {
            guard.prior_barrier_cancels.clear();
        }
    }

    fn exit_barrier(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.barriers = guard.barriers.saturating_sub(1);
        if guard.barriers == 0 && !guard.permanently_closed {
            if self.tracker.is_empty() {
                guard
                    .prior_barrier_cancels
                    .retain(|tok| !tok.is_cancelled());
            }
            // Only rotate barrier_cancel when it was actually cancelled during this barrier.
            // If a barrier exited early before cancel_barriers(), keep the active token so
            // any pre-barrier admitted operations or waiters are never orphaned.
            if guard.barrier_cancel.is_cancelled() {
                if !self.tracker.is_empty() {
                    let prev =
                        std::mem::replace(&mut guard.barrier_cancel, CancellationToken::new());
                    guard.prior_barrier_cancels.push(prev);
                } else {
                    guard.barrier_cancel = CancellationToken::new();
                }
            }
            self.tracker.reopen();
        }
    }

    /// Permanently closes the fence for tree teardown. Never reopens.
    pub fn close(&self) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.permanently_closed = true;
        guard.barrier_cancel.cancel();
        for tok in guard.prior_barrier_cancels.drain(..) {
            tok.cancel();
        }
        self.tracker.close()
    }

    pub fn is_closed(&self) -> bool {
        self.tracker.is_closed()
    }

    pub fn is_permanently_closed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .permanently_closed
    }

    pub async fn wait(&self) {
        self.tracker.wait().await;
    }
}

/// Outcome of recording a turn's terminal event against admitted turn ownership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalDisposition {
    Deliver {
        parent_session_id: Option<String>,
        initiator_session_id: Option<String>,
        agent_status: AgentStatus,
        superseded_or_retired: bool,
    },
    Duplicate,
    StaleGeneration,
    UnknownTurn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnAdmission {
    /// The actor has not yet acknowledged a send to an idle agent.
    Reserved,
    Accepted,
    Interrupted,
    /// An accepted wake cancelled before its original message was delivered.
    DroppedFollowup,
}

#[derive(Debug, Clone)]
struct AdmittedTurn {
    runtime_gen: u64,
    initiator_session_id: Option<String>,
    origin_message_id: Option<String>,
    terminal_status: Option<AgentStatus>,
    claim_next_handled: bool,
    admission: TurnAdmission,
    /// Status to restore if an admitted wake never consumes its origin message.
    previous_status: AgentStatus,
    result_delivered: bool,
    committed_assistant_message: Option<(String, bool)>,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingInitialTurn {
    pub runtime_gen: u64,
    pub turn_id: String,
    pub early_terminal: Option<(TurnOutcome, bool, bool)>,
    pub committed_assistant_message: Option<(String, bool)>,
}

pub(super) type ClaimedWake = (
    String,
    u64,
    AgentStatus,
    Option<String>,
    OwnedRwLockReadGuard<()>,
    NextAgentTurn,
);

// The actor and the event stream can both observe the same terminal turn.
// Serialize the first durable write without holding the tree across file I/O.
#[derive(Debug)]
pub(super) struct TerminalMailSlot {
    pub mail: super::store::PendingResultMail,
    pub persisted: Mutex<bool>,
}

/// Shared in-memory state of one agent tree; mutations hold `std::sync::Mutex<TreeState>` briefly
/// and never across `.await`.
#[derive(Debug)]
pub struct TreeState {
    root_session_id: String,
    root_sample_text: Option<Arc<Mutex<RootSampleText>>>,
    max_resident_subagents: usize,
    last_used_seq: u64,
    next_runtime_gen: u64,
    next_op_attempt_id: u64,
    admission_mode: AdmissionMode,
    barrier_holders: usize,
    reserved_slots: Arc<AtomicUsize>,
    execution_pool: Arc<ExecutionPool>,
    pub nodes_by_session: HashMap<String, TreeNode>,
    pub path_to_session: HashMap<String, PathEntry>,
    pub runtimes_by_session: HashMap<String, ResidentRuntime>,
    pub(crate) pending_initial_turns: HashMap<String, PendingInitialTurn>,
    admitted_turns: HashMap<(String, String), AdmittedTurn>,
    finalized: HashMap<(String, String), Arc<crate::FinalizedTurn>>,
    terminal_mail: HashMap<(String, String), Arc<TerminalMailSlot>>,
    ops_table: HashMap<IdempotencyKey, OpEntry>,
}

impl TreeState {
    pub fn new(root_session_id: impl Into<String>, max_resident_subagents: usize) -> Self {
        let root_id = root_session_id.into();
        let mut nodes_by_session = HashMap::new();
        nodes_by_session.insert(root_id.clone(), TreeNode::root(root_id.clone()));

        let mut path_to_session = HashMap::new();
        path_to_session.insert(
            AgentPath::ROOT_STR.to_string(),
            PathEntry::Committed(root_id.clone()),
        );

        let mut runtimes_by_session = HashMap::new();
        runtimes_by_session.insert(root_id.clone(), ResidentRuntime::new(1));

        Self {
            root_session_id: root_id,
            root_sample_text: None,
            max_resident_subagents,
            last_used_seq: 0,
            next_runtime_gen: 2,
            next_op_attempt_id: 1,
            admission_mode: AdmissionMode::Open,
            barrier_holders: 0,
            reserved_slots: Arc::new(AtomicUsize::new(0)),
            execution_pool: Arc::new(ExecutionPool::new(
                1usize.saturating_add(max_resident_subagents),
            )),
            nodes_by_session,
            path_to_session,
            runtimes_by_session,
            pending_initial_turns: HashMap::new(),
            admitted_turns: HashMap::new(),
            finalized: Default::default(),
            terminal_mail: HashMap::new(),
            ops_table: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub fn new_shared(
        root_session_id: impl Into<String>,
        max_resident_subagents: usize,
    ) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::new(
            root_session_id,
            max_resident_subagents,
        )))
    }

    pub fn root_session_id(&self) -> &str {
        &self.root_session_id
    }

    pub(super) fn start_root_turn(&mut self, turn_id: &str) {
        self.root_sample_text = None;
        if let Some(node) = self.nodes_by_session.get_mut(&self.root_session_id) {
            node.status = AgentStatus::Running;
            node.last_turn_full_message = None;
            node.last_turn_full_truncated = false;
        }
        if let Some(rt) = self.runtimes_by_session.get_mut(&self.root_session_id) {
            rt.active_turn_id = Some(turn_id.to_owned());
        }
    }

    fn is_active_root_turn(&self, turn_id: &str) -> bool {
        self.runtimes_by_session
            .get(&self.root_session_id)
            .is_some_and(|rt| rt.active_turn_id.as_deref() == Some(turn_id))
    }

    pub(super) fn start_root_sample(
        &mut self,
        turn_id: &str,
    ) -> Option<Arc<Mutex<RootSampleText>>> {
        if !self.is_active_root_turn(turn_id) {
            return None;
        }
        let capture = Arc::new(Mutex::new(RootSampleText::default()));
        self.root_sample_text = Some(Arc::clone(&capture));
        Some(capture)
    }

    pub(super) fn commit_root_sample(&mut self, turn_id: &str, message: Option<(String, bool)>) {
        if self.is_active_root_turn(turn_id) {
            self.root_sample_text = None;
            if let (Some((text, truncated)), Some(node)) = (
                message,
                self.nodes_by_session.get_mut(&self.root_session_id),
            ) {
                node.last_turn_full_message = Some(text);
                node.last_turn_full_truncated = truncated;
            }
        }
    }

    /// After a veto the active stream and earlier committed text can no
    /// longer supply a fallback for a failed or interrupted root turn.
    pub(super) fn settle_root_report(&mut self, id: &str, outcome: &TurnOutcome) {
        if !self.is_active_root_turn(id) {
            return;
        }
        self.root_sample_text = None;
        if let Some(node) = self.nodes_by_session.get_mut(&self.root_session_id) {
            let (message, truncated) = match outcome {
                TurnOutcome::Completed { final_text } => {
                    let (text, truncated) = tools::cap_list_agent_message_tail(final_text);
                    (Some(text), truncated)
                }
                _ => (None, false),
            };
            node.last_turn_full_message = message;
            node.last_turn_full_truncated = truncated;
        }
    }

    pub(super) fn finish_root_turn(&mut self, turn_id: &str, status: AgentStatus) {
        let Some(rt) = self.runtimes_by_session.get_mut(&self.root_session_id) else {
            return;
        };
        if rt.active_turn_id.as_deref() != Some(turn_id) {
            return;
        }
        rt.active_turn_id = None;
        let capture = self.root_sample_text.take();
        if let Some(node) = self.nodes_by_session.get_mut(&self.root_session_id) {
            if matches!(status, AgentStatus::Interrupted | AgentStatus::Errored) {
                if let Some((text, truncated)) =
                    capture.and_then(|c| c.lock().unwrap_or_else(|p| p.into_inner()).last_message())
                {
                    node.last_turn_full_message = Some(text);
                    node.last_turn_full_truncated = truncated;
                }
            }
            node.status = status;
            node.last_turn_id = Some(turn_id.to_owned());
        }
    }

    pub fn reserved_slots(&self) -> usize {
        self.reserved_slots.load(Ordering::SeqCst)
    }

    fn node_is_open(&self, sid: &str, node: &TreeNode) -> bool {
        if node.is_root() {
            return false;
        }
        if node.status == AgentStatus::Shutdown {
            return self.runtimes_by_session.contains_key(sid) || node.in_flight_delivery_count > 0;
        }
        node.has_pending_work()
            || self
                .runtimes_by_session
                .get(sid)
                .is_some_and(|rt| rt.active_turn_id.is_some() || rt.stopping || rt.stop_failed)
    }

    pub(super) fn fork_is_busy(&self) -> bool {
        // Passive mail stays with the source session; forked agents are read-only history.
        // Only active turns, queued follow-ups, stopping runtimes, or in-flight deliveries
        // can still mutate a child transcript.
        self.has_open_agents()
            || self
                .nodes_by_session
                .values()
                .any(|node| !node.is_root() && node.in_flight_delivery_count > 0)
    }

    pub fn has_open_agents(&self) -> bool {
        if self.reserved_slots() > 0 {
            return true;
        }
        if self
            .path_to_session
            .values()
            .any(|entry| matches!(entry, PathEntry::ReservedPlaceholder))
        {
            return true;
        }
        self.nodes_by_session
            .iter()
            .any(|(sid, node)| self.node_is_open(sid, node))
    }

    /// Collects `seed_ids` and all of their `parent_session_id` ancestors upward (cycle-safe).
    pub fn collect_ancestors_and_self(&self, seed_ids: &[&str]) -> HashSet<String> {
        let mut excluded = HashSet::new();
        for &seed in seed_ids {
            let mut cursor = Some(seed.to_string());
            while let Some(sid) = cursor {
                if !excluded.insert(sid.clone()) {
                    break;
                }
                cursor = self
                    .nodes_by_session
                    .get(&sid)
                    .and_then(|node| node.parent_session_id.clone());
            }
        }
        excluded
    }

    pub fn resident_subagent_count(&self) -> usize {
        self.runtimes_by_session
            .keys()
            .filter(|sid| *sid != &self.root_session_id)
            .count()
    }

    #[cfg(test)]
    pub fn active_turn_count(&self) -> usize {
        self.execution_pool.active_count()
    }

    pub fn admission_mode(&self) -> AdmissionMode {
        self.admission_mode
    }

    pub fn enter_admission_barrier(&mut self) -> bool {
        if self.admission_mode == AdmissionMode::Closed {
            return false;
        }
        self.barrier_holders = self.barrier_holders.saturating_add(1);
        self.admission_mode = AdmissionMode::Barrier;
        true
    }

    pub fn exit_admission_barrier(&mut self) {
        self.barrier_holders = self.barrier_holders.saturating_sub(1);
        if self.barrier_holders == 0 && self.admission_mode == AdmissionMode::Barrier {
            self.admission_mode = AdmissionMode::Open;
        }
    }

    pub fn close_permanently(&mut self) {
        self.admission_mode = AdmissionMode::Closed;
    }

    pub fn allocate_runtime_gen(&mut self) -> u64 {
        let gen = self.next_runtime_gen;
        self.next_runtime_gen = self.next_runtime_gen.saturating_add(1);
        gen
    }

    pub fn touch_lru(&mut self, session_id: &str) {
        if let Some(node) = self.nodes_by_session.get_mut(session_id) {
            self.last_used_seq = self.last_used_seq.saturating_add(1);
            node.last_used_seq = self.last_used_seq;
        }
    }

    pub fn resolve_target(
        &self,
        caller_session_id: &str,
        raw_target: &str,
    ) -> Result<String, SubagentError> {
        let caller_node = self
            .nodes_by_session
            .get(caller_session_id)
            .ok_or(SubagentError::NotFound)?;
        let caller_path = AgentPath::parse_absolute(&caller_node.canonical_path)
            .map_err(|err| SubagentError::InvalidArguments(err.to_string()))?;
        let resolved = match caller_path.resolve(raw_target) {
            Ok(path) => path,
            Err(PathError::NonPathId) => return Err(SubagentError::NotFound),
            Err(PathError::InvalidPath(detail)) => {
                return Err(SubagentError::InvalidArguments(detail))
            }
        };
        match self.path_to_session.get(resolved.as_str()) {
            Some(PathEntry::Committed(session_id)) => Ok(session_id.clone()),
            Some(PathEntry::ReservedPlaceholder) | None => Err(SubagentError::NotFound),
        }
    }

    pub fn reserve_path(
        tree: &Arc<Mutex<Self>>,
        parent_session_id: &str,
        task_name: &str,
    ) -> Result<PathReservationGuard, SubagentError> {
        let mut state = tree.lock().unwrap_or_else(|p| p.into_inner());
        state.ensure_admitting()?;
        AgentPath::validate_task_name(task_name)
            .map_err(|err| SubagentError::InvalidArguments(err.to_string()))?;
        let parent_node = state
            .nodes_by_session
            .get(parent_session_id)
            .ok_or(SubagentError::NotFound)?;
        if parent_node.status == AgentStatus::Shutdown {
            return Err(SubagentError::ShuttingDown);
        }
        if parent_node.status == AgentStatus::PendingInit
            || parent_node.uninitialized_tombstone
            || (!parent_node.is_root()
                && !matches!(
                    state.path_to_session.get(&parent_node.canonical_path),
                    Some(PathEntry::Committed(sid)) if sid == parent_session_id
                ))
        {
            return Err(SubagentError::Runtime(
                "parent agent is not committed yet".into(),
            ));
        }
        let parent_path = AgentPath::parse_absolute(&parent_node.canonical_path)
            .map_err(|err| SubagentError::InvalidArguments(err.to_string()))?;
        let child_path = parent_path
            .child(task_name)
            .map_err(|err| SubagentError::InvalidArguments(err.to_string()))?;
        let mut canonical_path = child_path.as_str().to_string();
        if let Some(entry) = state.path_to_session.get(&canonical_path) {
            let historical = match entry {
                PathEntry::ReservedPlaceholder => false,
                PathEntry::Committed(sid) => state
                    .nodes_by_session
                    .get(sid)
                    .is_some_and(|node| node.history_only || !state.node_is_open(sid, node)),
            };
            if !historical {
                return Err(SubagentError::NameConflict(format!(
                    "an agent with path '{canonical_path}' already exists"
                )));
            }
            // Keep every persisted identity addressable. Allocate and reserve under
            // the same lock, including concurrent retries with distinct call IDs.
            for suffix in 2usize.. {
                let name = format!("{task_name}-{suffix}");
                // A numeric suffix can make an otherwise valid hex name look like an ID.
                let candidate = parent_path
                    .child(&name)
                    .or_else(|_| parent_path.child(&format!("{task_name}_{suffix}")))
                    .map_err(|err| SubagentError::InvalidArguments(err.to_string()))?;
                if !state.path_to_session.contains_key(candidate.as_str()) {
                    canonical_path = candidate.as_str().to_owned();
                    break;
                }
            }
        }
        state
            .path_to_session
            .insert(canonical_path.clone(), PathEntry::ReservedPlaceholder);
        Ok(PathReservationGuard {
            tree: Arc::clone(tree),
            canonical_path,
            committed: false,
        })
    }

    pub fn try_reserve_residency_slot(&self) -> Option<ResidencySlotGuard> {
        if self.admission_mode != AdmissionMode::Open {
            return None;
        }
        let used = self
            .resident_subagent_count()
            .saturating_add(self.reserved_slots.load(Ordering::SeqCst));
        if used >= self.max_resident_subagents {
            return None;
        }
        self.reserved_slots.fetch_add(1, Ordering::SeqCst);
        Some(ResidencySlotGuard {
            reserved_slots: Arc::clone(&self.reserved_slots),
            committed: false,
        })
    }

    pub fn acquire_execution_permit(&self) -> Result<ExecutionPermit, SubagentError> {
        self.ensure_admitting()?;
        self.execution_pool.acquire()
    }

    pub fn eviction_candidates(
        &self,
        excluded_session_ids: &HashSet<String>,
        has_active_bash: &dyn Fn(&str) -> bool,
    ) -> Vec<EvictionCandidate> {
        let mut candidates = Vec::new();
        for (session_id, runtime) in &self.runtimes_by_session {
            if session_id == &self.root_session_id || excluded_session_ids.contains(session_id) {
                continue;
            }
            let Some(node) = self.nodes_by_session.get(session_id) else {
                continue;
            };
            if node.is_root() {
                continue;
            }
            if node.has_pending_work()
                || runtime.active_turn_id.is_some()
                || runtime.stopping
                || runtime.stop_failed
                || runtime.permission_waiting_count.load(Ordering::SeqCst) > 0
            {
                continue;
            }
            candidates.push(EvictionCandidate {
                session_id: session_id.clone(),
                has_active_bash: has_active_bash(session_id),
                last_used_seq: node.last_used_seq,
            });
        }
        candidates.sort();
        candidates
    }

    #[cfg(test)]
    pub fn pick_eviction_victim(
        &self,
        excluded_session_ids: &HashSet<String>,
        has_active_bash: &dyn Fn(&str) -> bool,
    ) -> Option<String> {
        self.eviction_candidates(excluded_session_ids, has_active_bash)
            .into_iter()
            .next()
            .map(|candidate| candidate.session_id)
    }

    /// The actor can settle a child before its terminal router publishes to
    /// the parent. Keep the existing coalescing window open across that gap.
    /// The router retires the slot and publishes activity under this same lock.
    pub(super) fn has_coalescing_child(&self, caller_session_id: &str) -> bool {
        self.has_running_direct_child(caller_session_id)
            || self.terminal_mail.iter().any(|(key, slot)| {
                slot.mail.original.recipient_session_id == caller_session_id
                    && self.admitted_turns.get(key).is_some_and(|turn| {
                        !turn.result_delivered
                            && self
                                .runtimes_by_session
                                .get(&key.0)
                                .is_some_and(|runtime| runtime.runtime_gen == turn.runtime_gen)
                    })
            })
    }

    /// Returns true if `caller_session_id` has any direct child currently initializing (`PendingInit`)
    /// or `Running` (either as a node in `nodes_by_session` or a `ReservedPlaceholder` under caller's path).
    pub fn has_running_direct_child(&self, caller_session_id: &str) -> bool {
        let has_node = self.nodes_by_session.values().any(|node| {
            !node.is_root()
                && node.parent_session_id.as_deref() == Some(caller_session_id)
                && matches!(node.status, AgentStatus::Running | AgentStatus::PendingInit)
                && matches!(
                    self.path_to_session.get(&node.canonical_path),
                    Some(PathEntry::Committed(sid)) if sid == &node.session_id
                )
        });
        if has_node {
            return true;
        }
        let Some(caller_path) = self
            .nodes_by_session
            .get(caller_session_id)
            .map(|n| n.canonical_path.as_str())
        else {
            return false;
        };
        let prefix = format!("{caller_path}/");
        self.path_to_session.iter().any(|(path, entry)| {
            matches!(entry, PathEntry::ReservedPlaceholder)
                && path
                    .strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
        })
    }

    /// Returns true if `canonical_path` resolves to a direct child of `caller_session_id`.
    pub fn is_direct_child_path(&self, caller_session_id: &str, canonical_path: &str) -> bool {
        self.nodes_by_session.values().any(|node| {
            !node.is_root()
                && node.canonical_path == canonical_path
                && node.parent_session_id.as_deref() == Some(caller_session_id)
        })
    }

    /// Lists currently resident agents (excluding uncommitted placeholders) without touching LRU.
    pub fn list_resident_agents(
        &self,
        caller_session_id: &str,
        path_prefix: Option<&str>,
    ) -> Result<Vec<AgentListRow>, SubagentError> {
        let caller_node = self
            .nodes_by_session
            .get(caller_session_id)
            .ok_or(SubagentError::NotFound)?;
        if caller_node.status == AgentStatus::Shutdown {
            return Err(SubagentError::ShuttingDown);
        }
        if caller_node.status == AgentStatus::PendingInit
            || caller_node.uninitialized_tombstone
            || (!caller_node.is_root()
                && !matches!(
                    self.path_to_session.get(&caller_node.canonical_path),
                    Some(PathEntry::Committed(sid)) if sid == caller_session_id
                ))
        {
            return Err(SubagentError::Runtime(
                "caller agent is not committed yet".into(),
            ));
        }
        let filter_prefix = match path_prefix {
            Some(raw) => {
                let caller_path = AgentPath::parse_absolute(&caller_node.canonical_path)
                    .map_err(|err| SubagentError::InvalidArguments(err.to_string()))?;
                Some(caller_path.resolve(raw).map_err(|err| match err {
                    PathError::NonPathId => SubagentError::NotFound,
                    PathError::InvalidPath(msg) => SubagentError::InvalidArguments(msg),
                })?)
            }
            None => None,
        };

        let mut rows = Vec::new();
        for session_id in self.runtimes_by_session.keys() {
            let Some(node) = self.nodes_by_session.get(session_id) else {
                continue;
            };
            if let Some(ref prefix) = filter_prefix {
                let Ok(node_path) = AgentPath::parse_absolute(&node.canonical_path) else {
                    continue;
                };
                if !node_path.matches_prefix(prefix) {
                    continue;
                }
            }
            let (last_turn_id, last_message, truncated) = match node.status {
                AgentStatus::PendingInit | AgentStatus::Running => (None, None, None),
                AgentStatus::Completed
                | AgentStatus::Errored
                | AgentStatus::Interrupted
                | AgentStatus::Shutdown => match node.last_turn_id.as_ref() {
                    Some(turn_id) => {
                        let full_msg = node
                            .last_turn_full_message
                            .as_ref()
                            .filter(|msg| !msg.is_empty())
                            .cloned();
                        let truncated = full_msg.as_ref().map(|_| node.last_turn_full_truncated);
                        (Some(turn_id.clone()), full_msg, truncated)
                    }
                    None => (None, None, None),
                },
            };
            rows.push(AgentListRow {
                agent_name: node.canonical_path.clone(),
                agent_status: node.status,
                last_turn_id,
                last_message,
                truncated,
            });
        }
        rows.sort_by(|a, b| a.agent_name.cmp(&b.agent_name));
        Ok(rows)
    }

    pub fn record_turn_started(
        &mut self,
        session_id: &str,
        runtime_gen: u64,
        turn_id: impl Into<String>,
        initiator_session_id: Option<String>,
        permit: Option<&ExecutionPermit>,
        origin_message_id: Option<String>,
    ) -> Result<(), SubagentError> {
        let turn_id = turn_id.into();
        let runtime = self
            .runtimes_by_session
            .get_mut(session_id)
            .ok_or(SubagentError::NotFound)?;
        if runtime.runtime_gen != runtime_gen {
            return Err(SubagentError::Runtime("stale runtime generation".into()));
        }
        if runtime.stopping {
            return Err(SubagentError::ShuttingDown);
        }
        let node = self
            .nodes_by_session
            .get_mut(session_id)
            .ok_or(SubagentError::NotFound)?;
        runtime.active_turn_id = Some(turn_id.clone());
        let previous_status = node.status;
        node.status = AgentStatus::Running;
        node.start_segment();
        // Human starts also wait for the actor's acceptance receipt. An
        // interrupt that wins this race rejects the submission before sampling.
        let reserved = initiator_session_id.is_none()
            || origin_message_id
                .as_ref()
                .is_some_and(|id| node.in_flight_message_ids.contains(id));
        self.touch_lru(session_id);
        self.admitted_turns.insert(
            (session_id.to_string(), turn_id.clone()),
            AdmittedTurn {
                runtime_gen,
                initiator_session_id,
                origin_message_id,
                terminal_status: None,
                claim_next_handled: false,
                previous_status,
                admission: if reserved {
                    TurnAdmission::Reserved
                } else {
                    TurnAdmission::Accepted
                },
                result_delivered: false,
                committed_assistant_message: None,
            },
        );
        if let Some(permit) = permit {
            self.execution_pool
                .bind_turn(session_id, &turn_id, permit.permit_id());
        }
        Ok(())
    }

    /// The first worker may finish before the spawn transaction installs
    /// ResidentRuntime. Its reserved identity is authoritative until then.
    pub(super) fn can_finish_turn(&self, sid: &str, generation: u64, turn: &str) -> bool {
        if let Some(initial) = self.pending_initial_turns.get(sid) {
            return initial.runtime_gen == generation
                && initial.turn_id == turn
                && initial.early_terminal.is_none();
        }
        self.runtimes_by_session
            .get(sid)
            .is_some_and(|rt| rt.runtime_gen == generation)
            && self
                .admitted_turns
                .get(&(sid.into(), turn.into()))
                .is_some_and(|t| t.runtime_gen == generation && !t.claim_next_handled)
    }

    pub(super) fn turn_pending(&self, sid: &str, generation: u64, turn: &str) -> bool {
        self.admitted_turns
            .get(&(sid.into(), turn.into()))
            .is_some_and(|t| t.runtime_gen == generation && !t.result_delivered)
            || self
                .pending_initial_turns
                .get(sid)
                .is_some_and(|t| t.runtime_gen == generation && t.turn_id == turn)
    }

    pub(super) fn finalized_turn(
        &self,
        sid: &str,
        generation: u64,
        turn: &str,
    ) -> Option<Arc<crate::FinalizedTurn>> {
        let key = (sid.into(), turn.into());
        if self
            .admitted_turns
            .get(&key)
            .is_some_and(|t| t.runtime_gen == generation)
            || self.turn_pending(sid, generation, turn)
        {
            return self.finalized.get(&key).cloned();
        }
        None
    }

    pub(super) fn stage_finalized(
        &mut self,
        sid: &str,
        generation: u64,
        result: Arc<crate::FinalizedTurn>,
    ) -> Arc<crate::FinalizedTurn> {
        let turn = &result.frozen.key.prompt_id;
        if !self.turn_pending(sid, generation, turn) {
            return result;
        }
        let key = (sid.into(), turn.clone());
        if result.frozen.vetoed_through.is_some()
            || result.role_output.is_some() && matches!(result.outcome, TurnOutcome::Error { .. })
        {
            if let Some(entry) = self.admitted_turns.get_mut(&key) {
                entry.committed_assistant_message = None;
            }
            if let Some(entry) = self.pending_initial_turns.get_mut(sid) {
                entry.committed_assistant_message = None;
            }
        }
        self.finalized.entry(key).or_insert(result).clone()
    }

    pub(super) fn terminal_mail_slot(
        &mut self,
        sid: &str,
        generation: u64,
        turn: &str,
        draft: protocol::AgentMessageDraft,
        role_json: bool,
    ) -> Option<Arc<TerminalMailSlot>> {
        let key = (sid.to_owned(), turn.to_owned());
        let eligible = match self.admitted_turns.get(&key) {
            Some(entry) => {
                entry.runtime_gen == generation
                    && !entry.result_delivered
                    && entry.initiator_session_id.is_some()
            }
            // A newly spawned child can finish before its acceptance is committed.
            None => self
                .pending_initial_turns
                .get(sid)
                .is_some_and(|entry| entry.runtime_gen == generation && entry.turn_id == turn),
        };
        if !eligible {
            return None;
        }
        if let Some(slot) = self.terminal_mail.get(&key) {
            return Some(slot.clone());
        }
        let seq = self
            .nodes_by_session
            .get_mut(&draft.recipient_session_id)?
            .inbox
            .reserve_seq();
        let mail =
            super::store::PendingResultMail::new(uuid::Uuid::now_v7(), seq, draft, role_json);
        let slot = Arc::new(TerminalMailSlot {
            mail,
            persisted: Default::default(),
        });
        self.terminal_mail.insert(key, slot.clone());
        Some(slot)
    }

    pub(super) fn settled_status(&self, sid: &str, turn_id: &str) -> Option<AgentStatus> {
        self.admitted_turns
            .get(&(sid.into(), turn_id.into()))?
            .terminal_status
    }

    pub(super) fn dropped_wake_settled(&self, sid: &str, turn_id: &str) -> bool {
        self.admitted_turns
            .get(&(sid.into(), turn_id.into()))
            .is_some_and(|turn| {
                turn.admission == TurnAdmission::DroppedFollowup && turn.claim_next_handled
            })
    }

    pub(super) fn is_reserved(&self, sid: &str, turn_id: &str) -> bool {
        self.admitted_turns
            .get(&(sid.into(), turn_id.into()))
            .is_some_and(|turn| turn.admission == TurnAdmission::Reserved)
    }

    pub(super) fn is_pending_wake(&self, sid: &str, id: &str) -> bool {
        let Some(turn) = self.admitted_turns.get(&(sid.into(), id.into())) else {
            return false;
        };
        turn.admission == TurnAdmission::DroppedFollowup
            || turn.origin_message_id.as_ref().is_some_and(|origin| {
                self.nodes_by_session
                    .get(sid)
                    .is_some_and(|node| node.inbox.contains_queued_followup(origin))
            })
    }

    /// Caller holds the node's drain lock and the tree lock. A claimed wake still
    /// owns its normal terminal result even while its envelope is in the inbox.
    pub(super) fn interrupt_followups(
        &mut self,
        sid: &str,
        turn_id: Option<&str>,
    ) -> (usize, Vec<AgentEnvelope>) {
        let Some(node) = self.nodes_by_session.get_mut(sid) else {
            return (0, Vec::new());
        };
        let mut dropped = node.inbox.take_pending_followups();
        node.activity_log.retire_followups(&dropped);
        let mut count = dropped.len();
        if let Some(turn) =
            turn_id.and_then(|id| self.admitted_turns.get_mut(&(sid.into(), id.into())))
        {
            if let Some(index) = dropped
                .iter()
                .position(|env| Some(&env.draft.message_id) == turn.origin_message_id.as_ref())
            {
                let origin = dropped.remove(index);
                if origin.is_initial_task() || turn.admission == TurnAdmission::Reserved {
                    // Spawn owns its own terminal. An unaccepted reservation
                    // is rejected at admission. Neither is a queued task.
                    count -= 1;
                    turn.admission = TurnAdmission::Interrupted;
                } else {
                    turn.admission = TurnAdmission::DroppedFollowup;
                }
            } else if turn.admission != TurnAdmission::DroppedFollowup {
                turn.admission = TurnAdmission::Interrupted;
            }
        }
        (count, dropped)
    }

    /// Serialize the actor's acceptance receipt with interrupt_followups.
    pub(super) fn accept_agent_turn(
        &mut self,
        sid: &str,
        turn_id: &str,
        accept: tokio::sync::oneshot::Sender<Result<String, String>>,
    ) -> bool {
        let turn = self.admitted_turns.get_mut(&(sid.into(), turn_id.into()));
        if let Some(reason) = turn.as_ref().and_then(|t| match t.admission {
            TurnAdmission::Interrupted => Some("cancelled"),
            TurnAdmission::DroppedFollowup => Some("follow-up retired"),
            _ => None,
        }) {
            let _ = accept.send(Err(reason.into()));
            return false;
        }
        if accept.send(Ok(turn_id.to_owned())).is_err() {
            return false;
        }
        if let Some(turn) = turn {
            if turn.admission == TurnAdmission::Reserved {
                turn.admission = TurnAdmission::Accepted;
            }
        }
        true
    }

    pub(super) fn interrupt_requested(&self, sid: &str, turn_id: &str) -> bool {
        self.admitted_turns
            .get(&(sid.into(), turn_id.into()))
            .is_some_and(|turn| {
                matches!(
                    turn.admission,
                    TurnAdmission::Interrupted | TurnAdmission::DroppedFollowup
                )
            })
    }

    pub(super) fn dropped_origin(&self, sid: &str, turn_id: &str) -> Option<&str> {
        self.admitted_turns
            .get(&(sid.into(), turn_id.into()))
            .filter(|turn| turn.admission == TurnAdmission::DroppedFollowup)
            .and_then(|turn| turn.origin_message_id.as_deref())
    }

    pub(super) fn invalidate_report(&mut self, sid: &str, generation: u64, turn: &str) -> bool {
        if sid == self.root_session_id {
            self.settle_root_report(turn, &crate::TurnOutcome::Empty);
            return false;
        }
        if !self.turn_pending(sid, generation, turn)
            || self.finalized_turn(sid, generation, turn).is_some()
        {
            return false;
        }
        if let Some(entry) = self.admitted_turns.get_mut(&(sid.into(), turn.into())) {
            entry.committed_assistant_message = None;
        }
        if let Some(entry) = self
            .pending_initial_turns
            .get_mut(sid)
            .filter(|t| t.turn_id == turn)
        {
            entry.committed_assistant_message = None;
        }
        true
    }

    pub fn record_committed_assistant_message(
        &mut self,
        session_id: &str,
        runtime_gen: u64,
        turn_id: &str,
        message: (String, bool),
    ) {
        if self
            .finalized
            .contains_key(&(session_id.into(), turn_id.into()))
        {
            return;
        }
        if session_id == self.root_session_id {
            self.commit_root_sample(turn_id, Some(message));
        } else if let Some(turn) = self
            .admitted_turns
            .get_mut(&(session_id.into(), turn_id.into()))
        {
            if turn.runtime_gen == runtime_gen && !turn.result_delivered {
                turn.committed_assistant_message = Some(message);
            }
        } else if let Some(turn) = self.pending_initial_turns.get_mut(session_id) {
            if turn.runtime_gen == runtime_gen && turn.turn_id == turn_id {
                turn.committed_assistant_message = Some(message);
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "The terminal recorder takes both the notice preview and the full list result"
    )]
    pub fn record_turn_terminal(
        &mut self,
        session_id: &str,
        runtime_gen: u64,
        turn_id: &str,
        status: AgentTurnStatus,
        message: Option<String>,
        truncated: bool,
        last_assistant_message: Option<String>,
    ) -> TerminalDisposition {
        let key = (session_id.to_string(), turn_id.to_string());
        let Some(admitted) = self.admitted_turns.get_mut(&key) else {
            return TerminalDisposition::UnknownTurn;
        };
        if admitted.runtime_gen != runtime_gen {
            return TerminalDisposition::StaleGeneration;
        }
        if admitted.result_delivered {
            return TerminalDisposition::Duplicate;
        }
        admitted.result_delivered = true;
        if admitted.claim_next_handled {
            self.finalized.remove(&key);
        }
        self.terminal_mail.remove(&key);
        let initiator_session_id = admitted.initiator_session_id.clone();
        let agent_status = agent_status_from_turn_status(status);
        let committed = admitted.committed_assistant_message.take();
        let (full_message, full_truncated) = last_assistant_message
            .as_deref()
            .filter(|text| !text.is_empty())
            .map(tools::cap_list_agent_message_tail)
            .or(committed)
            .map_or((None, false), |(text, truncated)| (Some(text), truncated));

        // An unstarted wake owns a terminal notice but never owns the last
        // sampled turn's result. Its actor settlement restores the prior status.
        let dropped_wake = admitted.admission == TurnAdmission::DroppedFollowup;
        let is_active_on_current_runtime = !dropped_wake
            && self.runtimes_by_session.get(session_id).is_some_and(|rt| {
                rt.runtime_gen == runtime_gen && rt.active_turn_id.as_deref() == Some(turn_id)
            });
        let runtime = self.runtimes_by_session.get(session_id);
        // A successor may already own the slot when the preceding turn's
        // stream finishes. Backfill history without changing the live turn.
        let latest_history = !dropped_wake
            && runtime.is_none_or(|rt| rt.runtime_gen == runtime_gen)
            && self.nodes_by_session.get(session_id).is_some_and(|node| {
                node.last_turn_id.as_deref() == Some(turn_id)
                    && node.status != AgentStatus::Shutdown
            });
        let is_finished_latest_on_same_runtime =
            latest_history && runtime.is_none_or(|rt| rt.active_turn_id.is_none());

        let superseded_or_retired =
            !(is_active_on_current_runtime || is_finished_latest_on_same_runtime);

        if admitted.terminal_status.replace(agent_status).is_none() {
            self.execution_pool.release_turn(session_id, turn_id);
        }

        if is_active_on_current_runtime {
            if let Some(rt) = self.runtimes_by_session.get_mut(session_id) {
                rt.active_turn_id = None;
            }
            if let Some(node) = self.nodes_by_session.get_mut(session_id) {
                if node.status != AgentStatus::Shutdown {
                    node.status = agent_status;
                }
                node.finish_segment();
                node.last_turn_id = Some(turn_id.to_string());
                node.last_turn_message = message;
                node.last_turn_truncated = truncated;
                node.last_turn_full_message = full_message;
                node.last_turn_full_truncated = full_truncated;
            }
            self.touch_lru(session_id);
        } else if latest_history {
            if let Some(node) = self.nodes_by_session.get_mut(session_id) {
                if is_finished_latest_on_same_runtime {
                    node.status = agent_status;
                }
                node.last_turn_message = message;
                node.last_turn_truncated = truncated;
                node.last_turn_full_message = full_message;
                node.last_turn_full_truncated = full_truncated;
            }
        }

        let parent_session_id = self
            .nodes_by_session
            .get(session_id)
            .and_then(|node| node.parent_session_id.clone());

        TerminalDisposition::Deliver {
            parent_session_id,
            initiator_session_id,
            agent_status,
            superseded_or_retired,
        }
    }

    #[cfg(test)]
    pub fn finish_turn_and_claim_next(
        &mut self,
        session_id: &str,
        finished_turn_id: &str,
        outcome: &TurnOutcome,
        allow_chain: bool,
    ) -> Option<NextAgentTurn> {
        self.finish_turn_and_claim_next_with_terminal(
            session_id,
            finished_turn_id,
            outcome,
            None,
            allow_chain,
            false,
        )
    }

    // A successor may be published and persisted before terminal routing.
    // Bind the same evidence as the first terminal producer while the tree
    // is locked, before handing off the slot or clearing the frozen turn.
    fn retain_turn_report(&mut self, key: &(String, String)) {
        let Some(node) = self.nodes_by_session.get_mut(&key.0) else {
            return;
        };
        let report = match self.terminal_mail.get(key) {
            Some(slot) => slot.mail.original.background_tasks.clone(),
            None => self
                .finalized
                .get(key)
                .and_then(|result| result.frozen.report.as_deref())
                .cloned()
                .and_then(|r| r.for_owner(&node.canonical_path)),
        };
        node.last_turn_background_report = report.map(|r| (key.1.clone(), r));
    }

    pub fn finish_turn_and_claim_next_with_terminal(
        &mut self,
        session_id: &str,
        finished_turn_id: &str,
        outcome: &TurnOutcome,
        resolved_terminal: Option<(AgentTurnStatus, Option<String>, bool)>,
        allow_chain: bool,
        drop_followups: bool,
    ) -> Option<NextAgentTurn> {
        let (runtime_gen, stopping, active_turn_id) = {
            let rt = self.runtimes_by_session.get(session_id)?;
            (rt.runtime_gen, rt.stopping, rt.active_turn_id.clone())
        };

        let is_active_turn = active_turn_id.as_deref() == Some(finished_turn_id);
        let turn_key = (session_id.to_string(), finished_turn_id.to_string());
        let already_terminal_on_same_runtime = active_turn_id.is_none()
            && self.admitted_turns.get(&turn_key).is_some_and(|admitted| {
                admitted.runtime_gen == runtime_gen && admitted.result_delivered
            })
            && self.nodes_by_session.get(session_id).is_some_and(|node| {
                node.last_turn_id.as_deref() == Some(finished_turn_id)
                    && node.status != AgentStatus::Shutdown
            });

        if !is_active_turn && !already_terminal_on_same_runtime {
            return None;
        }

        let settled_status = resolved_terminal.as_ref().map_or_else(
            || agent_status_from_turn_outcome(outcome),
            |(status, ..)| agent_status_from_turn_status(*status),
        );
        let (was_result_delivered, admitted_origin_message_id, committed_assistant_message) = {
            let admitted = self.admitted_turns.get_mut(&turn_key)?;
            if admitted.runtime_gen != runtime_gen || admitted.claim_next_handled {
                return None;
            }
            admitted.claim_next_handled = true;
            if admitted.result_delivered {
                self.finalized.remove(&turn_key);
            }
            admitted.terminal_status.get_or_insert(settled_status);
            if admitted.admission == TurnAdmission::DroppedFollowup {
                self.execution_pool
                    .release_turn(session_id, finished_turn_id);
                if let Some(rt) = self.runtimes_by_session.get_mut(session_id) {
                    rt.active_turn_id = None;
                }
                if let Some(node) = self.nodes_by_session.get_mut(session_id) {
                    node.segment_timer = None;
                    if node.status != AgentStatus::Shutdown {
                        node.status = admitted.previous_status;
                    }
                }
                return None;
            }
            // An interrupted sample may have emitted text after the last commit.
            // Leave its message to terminal routing, which also sees that stream.
            let committed = match outcome {
                TurnOutcome::Completed { .. } | TurnOutcome::Empty => {
                    admitted.committed_assistant_message.clone()
                }
                _ => None,
            };
            (
                admitted.result_delivered,
                admitted.origin_message_id.clone(),
                committed,
            )
        };

        if !was_result_delivered {
            self.retain_turn_report(&turn_key);
        }
        let (full_message, full_truncated) = committed_assistant_message
            .map_or((None, false), |(text, truncated)| (Some(text), truncated));
        if let Some(node) = self.nodes_by_session.get_mut(session_id) {
            if drop_followups {
                node.inbox.clear_pending_followups();
            } else if matches!(outcome, TurnOutcome::Cancelled | TurnOutcome::Error { .. }) {
                if let Some(origin) = admitted_origin_message_id.as_deref() {
                    node.inbox.discard_followup(origin);
                }
            }
        }
        let followup_meta = self.nodes_by_session.get(session_id).and_then(|node| {
            node.inbox.first_pending_followup().map(|env| {
                (
                    env.draft.message_id.clone(),
                    env.draft.sender_session_id.clone(),
                    env.seq,
                )
            })
        });
        let is_shutdown = self
            .nodes_by_session
            .get(session_id)
            .is_some_and(|node| node.status == AgentStatus::Shutdown);
        let can_chain = self.admission_mode == AdmissionMode::Open
            && !stopping
            && !is_shutdown
            && allow_chain
            && followup_meta.is_some();

        if can_chain {
            let (origin_message_id, initiator_session_id, task_seq) =
                followup_meta.expect("checked Some");
            let next_turn_id = uuid::Uuid::now_v7().to_string();
            if let Ok(new_permit) =
                self.execution_pool
                    .handoff_or_acquire(session_id, finished_turn_id, &next_turn_id)
            {
                if let Some(rt) = self.runtimes_by_session.get_mut(session_id) {
                    rt.active_turn_id = Some(next_turn_id.clone());
                }
                if let Some(node) = self.nodes_by_session.get_mut(session_id) {
                    node.finish_segment();
                    node.status = AgentStatus::Running;
                    node.start_segment();
                    if !was_result_delivered
                        && node.last_turn_id.as_deref() != Some(finished_turn_id)
                    {
                        node.last_turn_message = None;
                        node.last_turn_truncated = false;
                        node.last_turn_full_message = full_message;
                        node.last_turn_full_truncated = full_truncated;
                    }
                    node.last_turn_id = Some(finished_turn_id.to_string());
                    if !node.is_root() {
                        node.inbox.preview_task(task_seq);
                    }
                }
                self.touch_lru(session_id);
                self.admitted_turns.insert(
                    (session_id.to_string(), next_turn_id.clone()),
                    AdmittedTurn {
                        runtime_gen,
                        initiator_session_id: Some(initiator_session_id),
                        origin_message_id: Some(origin_message_id.clone()),
                        terminal_status: None,
                        claim_next_handled: false,
                        previous_status: settled_status,
                        admission: TurnAdmission::Accepted,
                        result_delivered: false,
                        committed_assistant_message: None,
                    },
                );
                return Some(NextAgentTurn {
                    turn_id: next_turn_id,
                    origin_message_id: Some(origin_message_id),
                    execution_permit: Some(Arc::new(new_permit)),
                });
            }
        }

        self.execution_pool
            .release_turn(session_id, finished_turn_id);
        if let Some(rt) = self.runtimes_by_session.get_mut(session_id) {
            rt.active_turn_id = None;
        }
        if let Some(node) = self.nodes_by_session.get_mut(session_id) {
            node.finish_segment();
            if !was_result_delivered {
                if let Some((turn_status, message, truncated)) = resolved_terminal {
                    if node.status != AgentStatus::Shutdown {
                        node.status = agent_status_from_turn_status(turn_status);
                    }
                    node.last_turn_message = message;
                    node.last_turn_truncated = truncated;
                } else {
                    if node.status != AgentStatus::Shutdown {
                        node.status = agent_status_from_turn_outcome(outcome);
                    }
                    if node.last_turn_id.as_deref() != Some(finished_turn_id) {
                        node.last_turn_message = None;
                        node.last_turn_truncated = false;
                    }
                }
                node.last_turn_full_message = full_message;
                node.last_turn_full_truncated = full_truncated;
            }
            node.last_turn_id = Some(finished_turn_id.to_string());
        }
        if is_active_turn {
            self.touch_lru(session_id);
        }
        None
    }

    /// Atomically hands off a `PermissionDenied` child turn that received user guidance (`c`)
    /// to a fresh `NextAgentTurn` on the same `ExecutionPool` slot, keeping the child `Running`
    /// and preserving `initiator_session_id` / `origin_message_id` for terminal reporting when
    /// the guided turn eventually finishes.
    pub fn handoff_denied_turn_for_guidance(
        &mut self,
        session_id: &str,
        finished_turn_id: &str,
        expected_runtime_gen: u64,
    ) -> Option<NextAgentTurn> {
        if self.admission_mode != AdmissionMode::Open {
            return None;
        }
        if self.pending_initial_turns.contains_key(session_id) {
            return None;
        }
        let (runtime_gen, stopping, active_turn_id) = {
            let rt = self.runtimes_by_session.get(session_id)?;
            (rt.runtime_gen, rt.stopping, rt.active_turn_id.clone())
        };
        if stopping
            || runtime_gen != expected_runtime_gen
            || active_turn_id.as_deref() != Some(finished_turn_id)
        {
            return None;
        }
        {
            let node = self.nodes_by_session.get(session_id)?;
            if node.is_root() || node.status == AgentStatus::Shutdown {
                return None;
            }
        }
        let turn_key = (session_id.to_string(), finished_turn_id.to_string());
        let (initiator_session_id, origin_message_id) = {
            let admitted = self.admitted_turns.get(&turn_key)?;
            if admitted.runtime_gen != runtime_gen
                || admitted.claim_next_handled
                || admitted.result_delivered
            {
                return None;
            }
            (
                admitted.initiator_session_id.clone(),
                admitted.origin_message_id.clone(),
            )
        };

        let next_turn_id = uuid::Uuid::now_v7().to_string();
        let new_permit = self
            .execution_pool
            .handoff_or_acquire(session_id, finished_turn_id, &next_turn_id)
            .ok()?;

        self.retain_turn_report(&turn_key);
        if let Some(admitted) = self.admitted_turns.get_mut(&turn_key) {
            admitted.claim_next_handled = true;
            admitted.terminal_status = Some(AgentStatus::Interrupted);
            admitted.result_delivered = true;
            self.finalized.remove(&turn_key);
        }
        if let Some(rt) = self.runtimes_by_session.get_mut(session_id) {
            rt.active_turn_id = Some(next_turn_id.clone());
        }
        if let Some(node) = self.nodes_by_session.get_mut(session_id) {
            node.finish_segment();
            node.status = AgentStatus::Running;
            node.start_segment();
            node.last_turn_message = None;
            node.last_turn_truncated = false;
            node.last_turn_full_message = None;
            node.last_turn_full_truncated = false;
            node.last_turn_id = Some(finished_turn_id.to_string());
        }
        self.touch_lru(session_id);
        self.admitted_turns.insert(
            (session_id.to_string(), next_turn_id.clone()),
            AdmittedTurn {
                runtime_gen,
                initiator_session_id,
                origin_message_id: origin_message_id.clone(),
                terminal_status: None,
                claim_next_handled: false,
                previous_status: AgentStatus::Interrupted,
                admission: TurnAdmission::Accepted,
                result_delivered: false,
                committed_assistant_message: None,
            },
        );
        Some(NextAgentTurn {
            turn_id: next_turn_id,
            origin_message_id,
            execution_permit: Some(Arc::new(new_permit)),
        })
    }

    pub fn rollback_unstarted_turn(
        &mut self,
        session_id: &str,
        runtime_gen: u64,
        turn_id: &str,
        prev_status: AgentStatus,
        prev_task_line: Option<String>,
    ) {
        let mut matched_active = false;
        if let Some(rt) = self.runtimes_by_session.get_mut(session_id) {
            if rt.runtime_gen == runtime_gen && rt.active_turn_id.as_deref() == Some(turn_id) {
                rt.active_turn_id = None;
                matched_active = true;
            }
        }
        self.admitted_turns
            .remove(&(session_id.to_string(), turn_id.to_string()));
        self.execution_pool.release_turn(session_id, turn_id);
        if matched_active {
            if let Some(node) = self.nodes_by_session.get_mut(session_id) {
                if node.status == AgentStatus::Running {
                    node.status = prev_status;
                    node.segment_timer = None;
                    if !node.is_root() {
                        node.task_line = prev_task_line;
                    }
                }
            }
        }
    }

    /// Rolls back an unstarted idle-wake turn (`turn_id`), or—when `allow_handoff` is true,
    /// admission is open, the runtime generation matches without stopping, and another accepted
    /// `Followup` already waits in `node.inbox`—atomically hands off the active slot and execution
    /// permit to a freshly minted replacement `NextAgentTurn`.
    pub fn rollback_or_handoff_unstarted_turn(
        &mut self,
        session_id: &str,
        runtime_gen: u64,
        turn_id: &str,
        prev_status: AgentStatus,
        prev_task_line: Option<String>,
        allow_handoff: bool,
    ) -> Option<NextAgentTurn> {
        let rt_matches = self.runtimes_by_session.get(session_id).is_some_and(|rt| {
            rt.runtime_gen == runtime_gen
                && !rt.stopping
                && rt.active_turn_id.as_deref() == Some(turn_id)
        });
        let followup_meta =
            if allow_handoff && self.admission_mode == AdmissionMode::Open && rt_matches {
                self.nodes_by_session.get(session_id).and_then(|node| {
                    node.inbox.first_pending_followup().map(|env| {
                        (
                            env.draft.message_id.clone(),
                            env.draft.sender_session_id.clone(),
                            env.seq,
                        )
                    })
                })
            } else {
                None
            };

        if let Some((origin_message_id, initiator_session_id, task_seq)) = followup_meta {
            let next_turn_id = uuid::Uuid::now_v7().to_string();
            if let Ok(new_permit) =
                self.execution_pool
                    .handoff_or_acquire(session_id, turn_id, &next_turn_id)
            {
                self.admitted_turns
                    .remove(&(session_id.to_string(), turn_id.to_string()));
                if let Some(rt) = self.runtimes_by_session.get_mut(session_id) {
                    rt.active_turn_id = Some(next_turn_id.clone());
                }
                if let Some(node) = self.nodes_by_session.get_mut(session_id) {
                    node.status = AgentStatus::Running;
                    node.start_segment();
                    if !node.is_root() {
                        node.task_line = prev_task_line;
                        node.inbox.preview_task(task_seq);
                    }
                }
                self.touch_lru(session_id);
                self.admitted_turns.insert(
                    (session_id.to_string(), next_turn_id.clone()),
                    AdmittedTurn {
                        runtime_gen,
                        initiator_session_id: Some(initiator_session_id),
                        origin_message_id: Some(origin_message_id.clone()),
                        terminal_status: None,
                        claim_next_handled: false,
                        previous_status: prev_status,
                        admission: TurnAdmission::Accepted,
                        result_delivered: false,
                        committed_assistant_message: None,
                    },
                );
                return Some(NextAgentTurn {
                    turn_id: next_turn_id,
                    origin_message_id: Some(origin_message_id),
                    execution_permit: Some(Arc::new(new_permit)),
                });
            }
        }

        self.rollback_unstarted_turn(
            session_id,
            runtime_gen,
            turn_id,
            prev_status,
            prev_task_line,
        );
        None
    }

    pub(super) fn claim_stranded_followup_wakes(&mut self, only: Option<&str>) -> Vec<ClaimedWake> {
        if self.admission_mode != AdmissionMode::Open {
            return Vec::new();
        }
        let mut candidate_sids: Vec<String> = self
            .runtimes_by_session
            .iter()
            .filter(|(sid, rt)| {
                only.is_none_or(|target| target == sid.as_str())
                    && sid.as_str() != self.root_session_id
                    && !rt.stopping
                    && rt.active_turn_id.is_none()
                    && self.nodes_by_session.get(*sid).is_some_and(|node| {
                        !node.is_root()
                            && node.status != AgentStatus::Shutdown
                            && node.status != AgentStatus::Running
                            && node.inbox.first_pending_followup().is_some()
                    })
            })
            .map(|(sid, _)| sid.clone())
            .collect();
        candidate_sids.sort();

        let mut wakes = Vec::new();
        for sid in candidate_sids {
            let (runtime_gen, pin) = {
                let Some(rt) = self.runtimes_by_session.get(&sid) else {
                    continue;
                };
                if rt.stopping || rt.active_turn_id.is_some() {
                    continue;
                }
                let Some(pin) = rt.try_pin_residency() else {
                    continue;
                };
                (rt.runtime_gen, pin)
            };
            let Some((prev_status, prev_task_line, origin_msg_id, initiator_sid, task_seq)) =
                self.nodes_by_session.get(&sid).and_then(|node| {
                    if node.is_root() || node.status == AgentStatus::Shutdown {
                        return None;
                    }
                    let env = node.inbox.first_pending_followup()?;
                    Some((
                        node.status,
                        node.task_line.clone(),
                        env.draft.message_id.clone(),
                        env.draft.sender_session_id.clone(),
                        env.seq,
                    ))
                })
            else {
                continue;
            };
            let Ok(permit) = self.acquire_execution_permit() else {
                break;
            };
            let permit = Arc::new(permit);
            let next_turn_id = uuid::Uuid::now_v7().to_string();
            if self
                .record_turn_started(
                    &sid,
                    runtime_gen,
                    &next_turn_id,
                    Some(initiator_sid),
                    Some(permit.as_ref()),
                    Some(origin_msg_id.clone()),
                )
                .is_err()
            {
                continue;
            }
            if let Some(node) = self.nodes_by_session.get_mut(&sid) {
                if !node.is_root() {
                    node.inbox.preview_task(task_seq);
                }
            }
            self.touch_lru(&sid);
            wakes.push((
                sid,
                runtime_gen,
                prev_status,
                prev_task_line,
                pin,
                NextAgentTurn {
                    turn_id: next_turn_id,
                    origin_message_id: Some(origin_msg_id),
                    execution_permit: Some(permit),
                },
            ));
        }
        wakes
    }

    pub fn unload_runtime(&mut self, session_id: &str) -> Option<ResidentRuntime> {
        if let Some(node) = self.nodes_by_session.get_mut(session_id) {
            if node.in_flight_delivery_count == 0 {
                node.sampled_before_push.clear();
            }
        }
        self.runtimes_by_session.remove(session_id)
    }

    pub fn has_admitted_turn(&self, session_id: &str, turn_id: &str) -> bool {
        self.admitted_turns
            .contains_key(&(session_id.to_string(), turn_id.to_string()))
    }

    pub fn check_accepted_op(
        tree: &Arc<Mutex<Self>>,
        key: &IdempotencyKey,
        fingerprint: &OpFingerprint,
    ) -> Result<Option<CachedOpResult>, SubagentError> {
        let state = tree.lock().unwrap_or_else(|p| p.into_inner());
        match state.ops_table.get(key) {
            Some(OpEntry::Accepted {
                fingerprint: existing_fp,
                receipt,
            }) => {
                if existing_fp != fingerprint {
                    return Err(SubagentError::InvalidArguments(
                        "idempotency key reused with mismatched operation arguments".into(),
                    ));
                }
                Ok(Some(receipt.clone()))
            }
            _ => Ok(None),
        }
    }

    pub fn begin_op(
        tree: &Arc<Mutex<Self>>,
        key: IdempotencyKey,
        fingerprint: OpFingerprint,
    ) -> Result<OpAdmission, SubagentError> {
        let mut state = tree.lock().unwrap_or_else(|p| p.into_inner());
        match state.begin_op_in_lock(key, fingerprint)? {
            RawOpAdmission::Owner(token) => Ok(OpAdmission::Owner(token.into_guard(tree))),
            RawOpAdmission::Waiter(waiter) => Ok(OpAdmission::Waiter(waiter)),
            RawOpAdmission::Accepted(receipt) => Ok(OpAdmission::Accepted(receipt)),
        }
    }

    pub fn begin_op_in_lock(
        &mut self,
        key: IdempotencyKey,
        fingerprint: OpFingerprint,
    ) -> Result<RawOpAdmission, SubagentError> {
        if let Some(existing) = self.ops_table.get(&key) {
            return match existing {
                OpEntry::InFlight {
                    fingerprint: existing_fp,
                    tx,
                    ..
                } => {
                    if existing_fp != &fingerprint {
                        return Err(SubagentError::InvalidArguments(
                            "idempotency key reused with mismatched operation arguments".into(),
                        ));
                    }
                    Ok(RawOpAdmission::Waiter(OpWaiter { rx: tx.subscribe() }))
                }
                OpEntry::Accepted {
                    fingerprint: existing_fp,
                    receipt,
                } => {
                    if existing_fp != &fingerprint {
                        return Err(SubagentError::InvalidArguments(
                            "idempotency key reused with mismatched operation arguments".into(),
                        ));
                    }
                    Ok(RawOpAdmission::Accepted(receipt.clone()))
                }
            };
        }

        let attempt_id = self.next_op_attempt_id;
        self.next_op_attempt_id = self.next_op_attempt_id.saturating_add(1);
        let (tx, _rx) = watch::channel(None);
        self.ops_table.insert(
            key.clone(),
            OpEntry::InFlight {
                fingerprint,
                attempt_id,
                tx,
            },
        );
        Ok(RawOpAdmission::Owner(OpAttemptToken { key, attempt_id }))
    }

    pub fn commit_op(
        &mut self,
        key: &IdempotencyKey,
        attempt_id: u64,
        result: CachedOpResult,
    ) -> bool {
        let matches = matches!(
            self.ops_table.get(key),
            Some(OpEntry::InFlight {
                attempt_id: current_id,
                ..
            }) if *current_id == attempt_id
        );
        if !matches {
            return false;
        }
        let Some(OpEntry::InFlight {
            fingerprint, tx, ..
        }) = self.ops_table.remove(key)
        else {
            return false;
        };
        let _ = tx.send(Some(Ok(result.clone())));
        self.ops_table.insert(
            key.clone(),
            OpEntry::Accepted {
                fingerprint,
                receipt: result,
            },
        );
        true
    }

    pub fn rollback_op(
        &mut self,
        key: &IdempotencyKey,
        attempt_id: u64,
        err: SubagentError,
    ) -> bool {
        self.resolve_in_flight_op(key, attempt_id, Err(err))
    }

    /// Resolves any waiting `OpWaiter`s with `Ok(result)` while removing the transient
    /// `ops_table` entry so side-effect-free no-ops leave no `Accepted` receipt behind.
    pub fn finish_op_ephemeral_ok(
        &mut self,
        key: &IdempotencyKey,
        attempt_id: u64,
        result: CachedOpResult,
    ) -> bool {
        self.resolve_in_flight_op(key, attempt_id, Ok(result))
    }

    fn resolve_in_flight_op(
        &mut self,
        key: &IdempotencyKey,
        attempt_id: u64,
        outcome: Result<CachedOpResult, SubagentError>,
    ) -> bool {
        let matches = matches!(
            self.ops_table.get(key),
            Some(OpEntry::InFlight {
                attempt_id: current_id,
                ..
            }) if *current_id == attempt_id
        );
        if !matches {
            return false;
        }
        let Some(OpEntry::InFlight { tx, .. }) = self.ops_table.remove(key) else {
            return false;
        };
        let _ = tx.send(Some(outcome));
        true
    }

    fn ensure_admitting(&self) -> Result<(), SubagentError> {
        match self.admission_mode {
            AdmissionMode::Open => Ok(()),
            AdmissionMode::Barrier | AdmissionMode::Closed => Err(SubagentError::ShuttingDown),
        }
    }

    /// Observe an existing attempt without admitting a new one if it already settled.
    /// A test probe omitting the turn may observe only an unambiguous in-flight call.
    #[cfg(test)]
    pub(super) fn in_flight_op_for_test(&self, key: &IdempotencyKey) -> Option<OpWaiter> {
        let mut attempts = self.ops_table.iter().filter_map(|(candidate, entry)| {
            let OpEntry::InFlight { tx, .. } = entry else {
                return None;
            };
            (candidate.caller_session_id == key.caller_session_id
                && candidate.tool_call_id == key.tool_call_id
                && (key.caller_turn_id.is_none() || candidate.caller_turn_id == key.caller_turn_id))
                .then_some(tx)
        });
        let tx = attempts.next()?;
        attempts
            .next()
            .is_none()
            .then(|| OpWaiter { rx: tx.subscribe() })
    }

    #[cfg(test)]
    pub fn active_turn_initiator_for_test(
        &self,
        session_id: &str,
    ) -> Option<(String, Option<String>)> {
        let turn_id = self
            .runtimes_by_session
            .get(session_id)?
            .active_turn_id
            .clone()?;
        let init = self
            .admitted_turns
            .get(&(session_id.to_string(), turn_id.clone()))
            .and_then(|t| t.initiator_session_id.clone());
        Some((turn_id, init))
    }
}

pub fn agent_status_from_turn_status(status: AgentTurnStatus) -> AgentStatus {
    match status {
        AgentTurnStatus::Completed => AgentStatus::Completed,
        AgentTurnStatus::Errored => AgentStatus::Errored,
        AgentTurnStatus::Interrupted => AgentStatus::Interrupted,
    }
}

pub fn agent_status_from_turn_outcome(outcome: &TurnOutcome) -> AgentStatus {
    match outcome {
        TurnOutcome::Completed { .. } | TurnOutcome::Empty => AgentStatus::Completed,
        TurnOutcome::Cancelled => AgentStatus::Interrupted,
        TurnOutcome::Error { .. }
        | TurnOutcome::MaxTurnsReached { .. }
        | TurnOutcome::StationarityEnded
        | TurnOutcome::Steered { .. } => AgentStatus::Errored,
        TurnOutcome::PermissionDenied
        | TurnOutcome::WaitingUser { .. }
        | TurnOutcome::RejectedInteraction { .. } => AgentStatus::Interrupted,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use protocol::{AgentMessageDraft, AgentMessageKind, AgentTurnStatus};
    use tools::{AgentMessageMode, AgentSpawnResult, AgentStatus, ForkTurns, SubagentError};

    use super::{
        CachedOpResult, IdempotencyKey, OpAdmission, OpFingerprint, PathEntry, ResidentRuntime,
        TerminalDisposition, TreeAdmissionFence, TreeNode, TreeState,
    };
    use crate::session::TurnOutcome;
    use crate::subagents::inbox::DeliveryTiming;

    fn msg_draft(id: &str, kind: AgentMessageKind, recipient: &str) -> AgentMessageDraft {
        AgentMessageDraft {
            message_id: id.to_string(),
            sender_session_id: "root-1".to_string(),
            sender_path: "/root".to_string(),
            recipient_session_id: recipient.to_string(),
            recipient_path: format!("/root/{recipient}"),
            kind,
            turn_id: None,
            status: None,
            body: format!("body-{id}"),
            background_tasks: None,
            truncated: false,
        }
    }

    fn seed_resident_child(
        tree: &mut TreeState,
        sid: &str,
        task_name: &str,
        status: AgentStatus,
        lru_seq: u64,
    ) {
        let path = format!("/root/{task_name}");
        let mut node = TreeNode::new_child(
            tree.root_session_id().to_string(),
            sid.to_string(),
            "root-1".to_string(),
            path.clone(),
            task_name.to_string(),
            "default".to_string(),
            ForkTurns::All,
        );
        node.status = status;
        node.last_used_seq = lru_seq;
        let gen = tree.allocate_runtime_gen();
        let mut rt = ResidentRuntime::new(gen);
        if status == AgentStatus::Running {
            rt.active_turn_id = Some(format!("turn-{sid}"));
        }
        tree.path_to_session
            .insert(path, PathEntry::Committed(sid.to_string()));
        tree.nodes_by_session.insert(sid.to_string(), node);
        tree.runtimes_by_session.insert(sid.to_string(), rt);
    }

    #[test]
    fn lru_eviction_prefers_zero_bash_idle_then_falls_back_to_bash_idle_and_respects_all_guards() {
        let mut tree = TreeState::new("root-1", 4);
        seed_resident_child(&mut tree, "a", "a", AgentStatus::Running, 0);
        seed_resident_child(&mut tree, "b", "b", AgentStatus::Completed, 0);
        seed_resident_child(&mut tree, "c", "c", AgentStatus::Completed, 1);
        seed_resident_child(&mut tree, "d", "d", AgentStatus::Interrupted, 5);
        seed_resident_child(&mut tree, "e", "e", AgentStatus::Completed, 2);
        seed_resident_child(&mut tree, "f", "f", AgentStatus::Completed, 0);
        seed_resident_child(&mut tree, "g", "g", AgentStatus::Completed, 0);

        // b has pending Followup -> must NOT be evicted.
        tree.nodes_by_session.get_mut("b").unwrap().inbox.enqueue(
            msg_draft("follow-b", AgentMessageKind::Followup, "b"),
            DeliveryTiming::Queue,
        );

        // e has only Note/Message backlog -> note backlog does NOT block eviction.
        tree.nodes_by_session.get_mut("e").unwrap().inbox.enqueue(
            msg_draft("note-e", AgentMessageKind::Message, "e"),
            DeliveryTiming::Note,
        );

        // f has permission_waiting_count = 1 -> must NOT be evicted.
        tree.runtimes_by_session
            .get("f")
            .unwrap()
            .permission_waiting_count
            .store(1, Ordering::SeqCst);

        let mut excluded = HashSet::new();
        excluded.insert("g".to_string());

        let has_active_bash = |sid: &str| sid == "c";

        // list_resident_agents must NOT update LRU sequences, and /root is never eligible.
        let before_lrus: Vec<(&str, u64)> = ["a", "b", "c", "d", "e", "f", "g"]
            .into_iter()
            .map(|sid| (sid, tree.nodes_by_session[sid].last_used_seq))
            .collect();
        let listed = tree.list_resident_agents("root-1", None).unwrap();
        assert!(listed.iter().any(|r| r.agent_name == "/root"));
        for (sid, seq) in before_lrus {
            assert_eq!(tree.nodes_by_session[sid].last_used_seq, seq);
        }

        // First pick -> e (0 bash beats c even though c has lru=1 < e lru=2; f & g excluded).
        assert_eq!(
            tree.pick_eviction_victim(&excluded, &has_active_bash)
                .as_deref(),
            Some("e")
        );
        tree.unload_runtime("e");

        // Second pick -> d (0 bash idle beats bash-active c).
        assert_eq!(
            tree.pick_eviction_victim(&excluded, &has_active_bash)
                .as_deref(),
            Some("d")
        );
        tree.unload_runtime("d");

        // Third pick -> c (fallback to bash-active idle).
        assert_eq!(
            tree.pick_eviction_victim(&excluded, &has_active_bash)
                .as_deref(),
            Some("c")
        );
        tree.unload_runtime("c");

        // Fourth pick -> None (a=Running, b=has pending followup, f=awaiting_permission, g=excluded, /root ineligible).
        assert_eq!(tree.pick_eviction_victim(&excluded, &has_active_bash), None);

        // Also verify in_flight_delivery_count, stopping, stop_failed, and PendingInit guards.
        seed_resident_child(&mut tree, "h", "h", AgentStatus::Completed, 1);
        tree.nodes_by_session
            .get_mut("h")
            .unwrap()
            .in_flight_delivery_count = 1;
        assert_eq!(tree.pick_eviction_victim(&excluded, &has_active_bash), None);
        tree.nodes_by_session
            .get_mut("h")
            .unwrap()
            .in_flight_delivery_count = 0;
        tree.runtimes_by_session
            .get_mut("h")
            .unwrap()
            .mark_stopping();
        assert_eq!(tree.pick_eviction_victim(&excluded, &has_active_bash), None);
        tree.runtimes_by_session.get_mut("h").unwrap().stopping = false;
        tree.runtimes_by_session
            .get_mut("h")
            .unwrap()
            .mark_stop_failed();
        assert_eq!(tree.pick_eviction_victim(&excluded, &has_active_bash), None);

        seed_resident_child(&mut tree, "p", "p", AgentStatus::PendingInit, 0);
        assert_eq!(tree.pick_eviction_victim(&excluded, &has_active_bash), None);
    }

    #[test]
    fn subagent_tool_activity_tracks_overlapping_calls_and_clears_on_wake() {
        let mut tree = TreeState::new("root-1", 2);
        seed_resident_child(&mut tree, "child", "worker", AgentStatus::Running, 0);
        let node = tree.nodes_by_session.get_mut("child").unwrap();
        node.start_tool("a", "read_file", "a.rs");
        node.start_tool("b", "bash", "Run tests");
        node.start_tool("c", "bash", "Run tests");
        assert!(!node.finish_tool("b"));
        assert!(!node.finish_tool("unknown"));
        assert_eq!(
            node.to_snapshot(true, None, false)
                .activity_summary
                .as_deref(),
            Some("Run tests")
        );
        assert!(node.finish_tool("c"));
        assert_eq!(
            node.to_snapshot(true, None, false)
                .activity_summary
                .as_deref(),
            Some("a.rs")
        );
        assert!(node.finish_tool("a"));
        let idle = node.to_snapshot(true, None, false);
        assert!(idle.activity_name.is_none() && idle.activity_summary.is_none());
        node.start_tool("a", "bash", "Run tests");
        node.start_segment();
        assert!(node.to_snapshot(true, None, false).activity_name.is_none());
    }

    #[test]
    fn subagent_segment_clock_survives_late_results_and_rolled_back_wakes() {
        let mut tree = TreeState::new("root-1", 2);
        seed_resident_child(
            &mut tree,
            "child",
            "reviewer-tests",
            AgentStatus::Completed,
            0,
        );
        let gen = tree.runtimes_by_session["child"].runtime_gen;
        tree.record_turn_started("child", gen, "a", None, None, None)
            .unwrap();
        let node = tree.nodes_by_session.get_mut("child").unwrap();
        node.segment_timer.as_mut().unwrap().1 -= std::time::Duration::from_secs(446);
        tree.finish_turn_and_claim_next(
            "child",
            "a",
            &TurnOutcome::Completed {
                final_text: "done".into(),
            },
            false,
        );
        let done = tree.nodes_by_session["child"].to_snapshot(true, None, false);
        assert!(done.segment_elapsed_ms.unwrap() >= 446_000);
        tree.record_turn_started("child", gen, "b", None, None, None)
            .unwrap();
        tree.record_turn_terminal(
            "child",
            gen,
            "a",
            AgentTurnStatus::Completed,
            Some("done".into()),
            false,
            None,
        );
        let running = tree.nodes_by_session["child"].to_snapshot(true, None, false);
        assert_eq!(running.segment_elapsed_ms, None);
        tree.rollback_unstarted_turn("child", gen, "b", AgentStatus::Completed, None);
        let restored = tree.nodes_by_session["child"].to_snapshot(true, None, false);
        assert_eq!(restored.segment_elapsed_ms, done.segment_elapsed_ms);
        assert_eq!(restored.segment_started_at, done.segment_started_at);
    }

    #[test]
    fn subagent_segment_clock_preserves_finished_turn_when_chained_turn_rolls_back() {
        let mut tree = TreeState::new("root-1", 2);
        seed_resident_child(
            &mut tree,
            "child",
            "reviewer-tests",
            AgentStatus::Completed,
            0,
        );
        let gen = tree.runtimes_by_session["child"].runtime_gen;
        tree.record_turn_started("child", gen, "a", None, None, None)
            .unwrap();
        let node = tree.nodes_by_session.get_mut("child").unwrap();
        node.segment_timer.as_mut().unwrap().1 -= std::time::Duration::from_secs(120);
        let started_a = node
            .segment_timer
            .as_ref()
            .map(|(start, _)| start.clone())
            .unwrap();
        node.inbox.enqueue(
            msg_draft("follow-b", AgentMessageKind::Followup, "child"),
            DeliveryTiming::Queue,
        );
        let next = tree
            .finish_turn_and_claim_next(
                "child",
                "a",
                &TurnOutcome::Completed {
                    final_text: "done".into(),
                },
                true,
            )
            .expect("chained turn");
        let running =
            tree.nodes_by_session["child"].to_snapshot(true, Some(next.turn_id.clone()), false);
        assert_eq!(running.segment_elapsed_ms, None);
        tree.rollback_unstarted_turn("child", gen, &next.turn_id, AgentStatus::Completed, None);
        let restored = tree.nodes_by_session["child"].to_snapshot(true, None, false);
        assert!(restored.segment_elapsed_ms.unwrap() >= 120_000);
        assert_eq!(
            restored.segment_started_at.as_deref(),
            Some(started_a.as_str())
        );
    }

    #[test]
    fn late_terminal_delivers_once_without_releasing_new_turn() {
        let mut tree = TreeState::new("root-1", 1);
        let slot = tree.try_reserve_residency_slot().unwrap();
        let gen1 = tree.allocate_runtime_gen();
        let mut node = TreeNode::new_child(
            "root-1".to_string(),
            "child-1".to_string(),
            "root-1".to_string(),
            "/root/build".to_string(),
            "build".to_string(),
            "default".to_string(),
            ForkTurns::All,
        );
        node.status = AgentStatus::PendingInit;
        tree.path_to_session.insert(
            "/root/build".to_string(),
            PathEntry::Committed("child-1".to_string()),
        );
        tree.nodes_by_session.insert("child-1".to_string(), node);
        slot.commit(&mut tree, "child-1".to_string(), ResidentRuntime::new(gen1))
            .unwrap();

        // Hold an execution permit for root so child-1 uses the last execution slot (2 / 2).
        let _root_permit = tree.acquire_execution_permit().unwrap();
        let permit_a = tree.acquire_execution_permit().unwrap();
        assert_eq!(tree.active_turn_count(), 2);

        tree.record_turn_started(
            "child-1",
            gen1,
            "turn-a",
            Some("root-1".to_string()),
            Some(&permit_a),
            None,
        )
        .unwrap();

        // Queue a followup for turn B and atomically chain from turn A -> turn B at full capacity!
        tree.nodes_by_session
            .get_mut("child-1")
            .unwrap()
            .inbox
            .enqueue(
                msg_draft("m-b", AgentMessageKind::Followup, "child-1"),
                DeliveryTiming::Queue,
            );
        let next = tree
            .finish_turn_and_claim_next(
                "child-1",
                "turn-a",
                &TurnOutcome::Completed {
                    final_text: "a done".to_string(),
                },
                true,
            )
            .expect("must chain turn B atomically");
        let turn_b_id = next.turn_id.clone();
        assert_eq!(next.origin_message_id.as_deref(), Some("m-b"));
        // Dropping old permit A after handoff must NOT release turn B's execution slot!
        drop(permit_a);
        assert_eq!(tree.active_turn_count(), 2);
        assert_eq!(
            tree.runtimes_by_session["child-1"]
                .active_turn_id
                .as_deref(),
            Some(turn_b_id.as_str())
        );

        // Release held terminal notification for turn A TWICE while turn B is running on same runtime.
        let disp1 = tree.record_turn_terminal(
            "child-1",
            gen1,
            "turn-a",
            AgentTurnStatus::Completed,
            Some("result A".to_string()),
            false,
            Some("result A".to_string()),
        );
        assert!(matches!(
            disp1,
            TerminalDisposition::Deliver {
                superseded_or_retired: true,
                ..
            }
        ));
        let disp2 = tree.record_turn_terminal(
            "child-1",
            gen1,
            "turn-a",
            AgentTurnStatus::Completed,
            Some("result A".to_string()),
            false,
            Some("result A".to_string()),
        );
        assert_eq!(disp2, TerminalDisposition::Duplicate);

        // Turn B is STILL running with its execution slot intact and NOT LRU eligible!
        assert_eq!(
            tree.nodes_by_session["child-1"].status,
            AgentStatus::Running
        );
        assert_eq!(
            tree.runtimes_by_session["child-1"]
                .active_turn_id
                .as_deref(),
            Some(turn_b_id.as_str())
        );
        assert_eq!(tree.active_turn_count(), 2);
        assert_eq!(tree.pick_eviction_victim(&HashSet::new(), &|_| false), None);

        // Finish turn B -> goes idle, releases turn B's execution slot cleanly.
        assert!(tree
            .finish_turn_and_claim_next(
                "child-1",
                &turn_b_id,
                &TurnOutcome::Completed {
                    final_text: "b done".to_string(),
                },
                false,
            )
            .is_none());
        drop(next.execution_permit);
        assert_eq!(tree.active_turn_count(), 1);
        assert!(matches!(
            tree.record_turn_terminal(
                "child-1",
                gen1,
                &turn_b_id,
                AgentTurnStatus::Completed,
                Some("result B".to_string()),
                false,
                Some("result B".to_string()),
            ),
            TerminalDisposition::Deliver {
                superseded_or_retired: false,
                ..
            }
        ));

        // Repeat with a duplicate event from retired runtime gen1 after eviction + reload as gen2.
        tree.unload_runtime("child-1");
        let slot2 = tree.try_reserve_residency_slot().unwrap();
        let gen2 = tree.allocate_runtime_gen();
        slot2
            .commit(&mut tree, "child-1".to_string(), ResidentRuntime::new(gen2))
            .unwrap();
        let permit_c = tree.acquire_execution_permit().unwrap();
        tree.record_turn_started(
            "child-1",
            gen2,
            "turn-c",
            Some("root-1".to_string()),
            Some(&permit_c),
            None,
        )
        .unwrap();

        // Duplicate from retired gen1 must NOT deliver or disturb turn C on gen2.
        assert_eq!(
            tree.record_turn_terminal(
                "child-1",
                gen1,
                "turn-a",
                AgentTurnStatus::Completed,
                Some("result A".to_string()),
                false,
                Some("result A".to_string()),
            ),
            TerminalDisposition::Duplicate
        );
        // Stale runtime_gen on an active/new turn is rejected as StaleGeneration.
        assert_eq!(
            tree.record_turn_terminal(
                "child-1",
                gen1,
                "turn-c",
                AgentTurnStatus::Completed,
                Some("bogus".to_string()),
                false,
                Some("bogus".to_string()),
            ),
            TerminalDisposition::StaleGeneration
        );
        assert_eq!(
            tree.nodes_by_session["child-1"].status,
            AgentStatus::Running
        );
        assert_eq!(
            tree.runtimes_by_session["child-1"]
                .active_turn_id
                .as_deref(),
            Some("turn-c")
        );
        assert_eq!(tree.active_turn_count(), 2);
    }

    #[tokio::test]
    async fn historical_names_get_unique_paths_and_reservations_roll_back() {
        let tree = TreeState::new_shared("root-1", 4);
        {
            let mut state = tree.lock().unwrap();
            seed_resident_child(&mut state, "a", "reviewer", AgentStatus::Completed, 0);
            seed_resident_child(&mut state, "b", "reviewer-2", AgentStatus::Running, 1);
            seed_resident_child(&mut state, "c", "agent-abc", AgentStatus::Errored, 2);
            state.nodes_by_session.get_mut("a").unwrap().history_only = true;
            state.runtimes_by_session.remove("a");
        }
        let reserve = |name: &str| TreeState::reserve_path(&tree, "root-1", name);
        assert!(matches!(
            reserve("reviewer-2"),
            Err(SubagentError::NameConflict(_))
        ));
        let first = reserve("reviewer").unwrap();
        assert_eq!(first.canonical_path(), "/root/reviewer-3");
        let second = reserve("reviewer").unwrap();
        assert_eq!(second.canonical_path(), "/root/reviewer-4");
        drop(first);
        assert_eq!(
            reserve("reviewer").unwrap().canonical_path(),
            "/root/reviewer-3"
        );
        assert_eq!(
            reserve("agent-abc").unwrap().canonical_path(),
            "/root/agent-abc_2"
        );
        assert_eq!(
            tree.lock()
                .unwrap()
                .resolve_target("root-1", "reviewer")
                .unwrap(),
            "a"
        );
        {
            let mut state = tree.lock().unwrap();
            seed_resident_child(&mut state, "d", "stopping-child", AgentStatus::Completed, 3);
            state
                .runtimes_by_session
                .get_mut("d")
                .unwrap()
                .mark_stopping();
            seed_resident_child(&mut state, "e", "failed-stop", AgentStatus::Shutdown, 4);
            state
                .runtimes_by_session
                .get_mut("e")
                .unwrap()
                .mark_stop_failed();
        }
        assert!(matches!(
            reserve("stopping-child"),
            Err(SubagentError::NameConflict(_))
        ));
        assert!(matches!(
            reserve("failed-stop"),
            Err(SubagentError::NameConflict(_))
        ));
    }

    #[tokio::test]
    async fn two_phase_path_reservation_raii_guards_and_admission_fence() {
        let tree = TreeState::new_shared("root-1", 1);

        // 1. Two-phase path reservation: ReservedPlaceholder blocks duplicate reserve_path with NameConflict,
        //    returns NotFound to resolve_target, and is omitted from list_resident_agents.
        let path_guard = TreeState::reserve_path(&tree, "root-1", "build").unwrap();
        assert_eq!(path_guard.canonical_path(), "/root/build");
        let conflict = TreeState::reserve_path(&tree, "root-1", "build");
        assert!(matches!(conflict, Err(SubagentError::NameConflict(_))));
        {
            let st = tree.lock().unwrap();
            assert_eq!(
                st.resolve_target("root-1", "build"),
                Err(SubagentError::NotFound)
            );
            assert_eq!(
                st.resolve_target("root-1", "0193a2b4-1234-7000-8000-000000000099"),
                Err(SubagentError::NotFound)
            );
            let listed = st.list_resident_agents("root-1", None).unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].agent_name, "/root");
        }

        // Dropping PathReservationGuard without commit automatically releases ReservedPlaceholder.
        drop(path_guard);
        let path_guard2 = TreeState::reserve_path(&tree, "root-1", "build").unwrap();
        path_guard2.commit("child-build".to_string()).unwrap();
        assert_eq!(
            tree.lock()
                .unwrap()
                .resolve_target("root-1", "build")
                .unwrap(),
            "child-build"
        );

        // 2. ResidencySlotGuard and ExecutionPermit auto-release on Drop without commit.
        {
            let st = tree.lock().unwrap();
            let slot_guard = st.try_reserve_residency_slot().unwrap();
            assert_eq!(st.reserved_slots(), 1);
            assert!(st.try_reserve_residency_slot().is_none());
            drop(slot_guard);
            assert_eq!(st.reserved_slots(), 0);
            assert!(st.try_reserve_residency_slot().is_some());

            let p1 = st.acquire_execution_permit().unwrap();
            let p2 = st.acquire_execution_permit().unwrap();
            assert_eq!(st.active_turn_count(), 2);
            assert!(matches!(
                st.acquire_execution_permit(),
                Err(SubagentError::CapacityExceeded)
            ));
            drop(p1);
            drop(p2);
            assert_eq!(st.active_turn_count(), 0);
        }

        // 3. max_resident_subagents = 0 allows 1 execution turn (/root) and 0 subagent residency slots;
        //    no hardcoded depth limit exists when capacity allows deeper chains.
        let zero_tree = TreeState::new("root-z", 0);
        assert!(zero_tree.try_reserve_residency_slot().is_none());
        let p_root = zero_tree.acquire_execution_permit().unwrap();
        assert!(matches!(
            zero_tree.acquire_execution_permit(),
            Err(SubagentError::CapacityExceeded)
        ));
        drop(p_root);

        let mut deep_tree = TreeState::new("root-d", 6);
        let mut parent_sid = "root-d".to_string();
        let mut parent_path = "/root".to_string();
        for depth in 1..=6 {
            let sid = format!("child-{depth}");
            let name = format!("lvl_{depth}");
            let cpath = format!("{parent_path}/{name}");
            let mut n = TreeNode::new_child(
                "root-d".to_string(),
                sid.clone(),
                parent_sid.clone(),
                cpath.clone(),
                name,
                "default".to_string(),
                ForkTurns::All,
            );
            n.status = AgentStatus::Completed;
            deep_tree
                .path_to_session
                .insert(cpath.clone(), PathEntry::Committed(sid.clone()));
            deep_tree.nodes_by_session.insert(sid.clone(), n);
            parent_sid = sid;
            parent_path = cpath;
        }
        assert_eq!(
            deep_tree
                .resolve_target("root-d", "/root/lvl_1/lvl_2/lvl_3/lvl_4/lvl_5/lvl_6")
                .unwrap(),
            "child-6"
        );

        // 4. TreeAdmissionFence check-mint-recheck joins every admitted token cleanly.
        let fence = Arc::new(TreeAdmissionFence::new());
        let token = fence.admit_start().unwrap();
        fence.close();
        assert!(matches!(
            fence.admit_start(),
            Err(SubagentError::ShuttingDown)
        ));

        let waiter = tokio::spawn({
            let fence = Arc::clone(&fence);
            async move {
                fence.wait().await;
            }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        drop(token);
        waiter.await.unwrap();
    }

    #[tokio::test]
    async fn barrier_early_drop_retains_admitted_token_until_settled_and_cancels_on_subsequent_barrier(
    ) {
        let fence = Arc::new(TreeAdmissionFence::new());
        let (tok1, cancel1) = fence.admit_start_with_barrier().unwrap();
        let wait_token = fence.check_open_and_barrier_token().unwrap();

        // Early barrier exit (before cancel_barriers(), simulating rewind refusal after hooks.close)
        // must NOT orphan tok1/cancel1 or wait_token.
        let early_barrier = fence.enter_barrier();
        assert!(matches!(
            fence.admit_start_with_barrier(),
            Err(SubagentError::ShuttingDown)
        ));
        assert!(matches!(
            fence.check_open_and_barrier_token(),
            Err(SubagentError::ShuttingDown)
        ));
        drop(early_barrier);

        let (tok2, cancel2) = fence.admit_start_with_barrier().unwrap();
        assert!(!cancel1.is_cancelled());
        assert!(!cancel2.is_cancelled());
        assert!(!wait_token.is_cancelled());

        // Subsequent barrier cancelling operations must cancel both prior and new tokens.
        let second_barrier = fence.enter_barrier();
        fence.cancel_barriers();
        assert!(cancel1.is_cancelled());
        assert!(cancel2.is_cancelled());
        assert!(wait_token.is_cancelled());

        // Even if the barrier drops before tok1 finishes releasing, once another barrier runs
        // later and cancels, any newly admitted token is also cancelled and prior tokens stay
        // cancelled.
        drop(second_barrier);
        let (tok3, cancel3) = fence.admit_start_with_barrier().unwrap();
        assert!(!cancel3.is_cancelled());
        let third_barrier = fence.enter_barrier();
        fence.cancel_barriers();
        assert!(cancel3.is_cancelled());
        drop(tok1);
        drop(tok2);
        drop(tok3);
        fence.wait().await;
        drop(third_barrier);
    }

    #[tokio::test]
    async fn operation_table_scopes_retries_to_the_caller_turn_and_preserves_turnless_calls() {
        let tree = TreeState::new_shared("root-1", 4);
        let key = |turn| IdempotencyKey::new("root-1", "call-1").with_turn_id(turn);
        let fp = OpFingerprint::spawn("root-1", "review", "review", None, None, None, None);
        let first = key(Some("turn-1"));
        let second = key(Some("turn-2"));
        let owner = match TreeState::begin_op(&tree, first.clone(), fp.clone()).unwrap() {
            OpAdmission::Owner(owner) => owner,
            other => panic!("expected first owner, got {other:?}"),
        };
        let mut retry = match TreeState::begin_op(&tree, first.clone(), fp.clone()).unwrap() {
            OpAdmission::Waiter(waiter) => waiter,
            other => panic!("expected same-turn waiter, got {other:?}"),
        };
        let other_owner = match TreeState::begin_op(&tree, second.clone(), fp.clone()).unwrap() {
            OpAdmission::Owner(owner) => owner,
            other => panic!("expected independent second owner, got {other:?}"),
        };
        let legacy = IdempotencyKey::new("root-1", "call-1");
        {
            let state = tree.lock().unwrap();
            assert!(state.in_flight_op_for_test(&first).is_some());
            assert!(state.in_flight_op_for_test(&legacy).is_none());
        }
        let receipt = CachedOpResult::Spawn(AgentSpawnResult {
            task_name: "/root/review".into(),
        });
        owner.commit(receipt.clone());
        assert_eq!(retry.wait().await.unwrap(), receipt);
        assert_eq!(
            TreeState::check_accepted_op(&tree, &second, &fp).unwrap(),
            None
        );
        drop(other_owner);
        assert_eq!(
            TreeState::check_accepted_op(&tree, &first, &fp).unwrap(),
            Some(receipt)
        );
        assert_eq!(key(None), legacy);
        assert_eq!(key(Some(" ")), legacy);
        assert!(matches!(
            TreeState::begin_op(&tree, legacy, fp).unwrap(),
            OpAdmission::Owner(_)
        ));
    }

    #[tokio::test]
    async fn operation_table_joins_inflight_validates_fingerprint_retains_receipt_and_allows_retry_after_rollback(
    ) {
        let tree = TreeState::new_shared("root-1", 4);
        let key = IdempotencyKey::new("root-1", "call-1");
        let fp1 = OpFingerprint::spawn(
            "root-1",
            "build",
            "build the project",
            None,
            Some(ForkTurns::All),
            None,
            None,
        );
        let fp_other = OpFingerprint::send("root-1", "/root/build", AgentMessageMode::Note, "hi");

        // Owner admits first.
        let mut owner = match TreeState::begin_op(&tree, key.clone(), fp1.clone()).unwrap() {
            OpAdmission::Owner(owner) => owner,
            _ => panic!("expected owner admission"),
        };

        // Inconsistent reuse while InFlight must fail with InvalidArguments.
        assert!(matches!(
            TreeState::begin_op(&tree, key.clone(), fp_other.clone()),
            Err(SubagentError::InvalidArguments(_))
        ));

        // Equivalent retry joins in-flight completion outside TreeState mutex.
        let mut waiter = match TreeState::begin_op(&tree, key.clone(), fp1.clone()).unwrap() {
            OpAdmission::Waiter(waiter) => waiter,
            _ => panic!("expected waiter admission"),
        };

        let waiter_task = tokio::spawn(async move { waiter.wait().await });
        tokio::task::yield_now().await;
        assert!(!waiter_task.is_finished());

        // Commit accepted receipt under TreeState lock.
        let expected = CachedOpResult::Spawn(AgentSpawnResult {
            task_name: "/root/build".to_string(),
        });
        {
            let mut st = tree.lock().unwrap();
            owner.commit_in_lock(&mut st, expected.clone());
        }
        assert_eq!(waiter_task.await.unwrap().unwrap(), expected);

        // Receipt stays retained even after runtime unload & replacement.
        {
            let mut st = tree.lock().unwrap();
            seed_resident_child(&mut st, "child-1", "build", AgentStatus::Completed, 1);
            st.unload_runtime("child-1");
            let gen2 = st.allocate_runtime_gen();
            st.runtimes_by_session
                .insert("child-1".to_string(), ResidentRuntime::new(gen2));
            st.unload_runtime("root-1");
            let root_gen2 = st.allocate_runtime_gen();
            st.runtimes_by_session
                .insert("root-1".to_string(), ResidentRuntime::new(root_gen2));
        }

        match TreeState::begin_op(&tree, key.clone(), fp1.clone()).unwrap() {
            OpAdmission::Accepted(receipt) => assert_eq!(receipt, expected),
            _ => panic!("expected retained accepted receipt"),
        }
        // Inconsistent reuse after Accepted still rejects.
        assert!(matches!(
            TreeState::begin_op(&tree, key.clone(), fp_other),
            Err(SubagentError::InvalidArguments(_))
        ));

        // Rollback wakes waiters and allows a fresh attempt with the same key.
        let key2 = IdempotencyKey::new("root-1", "call-2");
        let fp2 = OpFingerprint::interrupt("root-1", "/root/build");
        let owner2 = match TreeState::begin_op(&tree, key2.clone(), fp2.clone()).unwrap() {
            OpAdmission::Owner(owner) => owner,
            _ => panic!("expected owner2"),
        };
        let mut waiter2 = match TreeState::begin_op(&tree, key2.clone(), fp2.clone()).unwrap() {
            OpAdmission::Waiter(waiter) => waiter,
            _ => panic!("expected waiter2"),
        };
        let w2_task = tokio::spawn(async move { waiter2.wait().await });
        owner2.rollback(SubagentError::CapacityExceeded);
        assert_eq!(w2_task.await.unwrap(), Err(SubagentError::CapacityExceeded));

        // After confirmed rollback, same key can be re-attempted as a new Owner;
        // dropping OpGuard without commit/rollback also wakes waiters and clears InFlight.
        let owner3 = match TreeState::begin_op(&tree, key2.clone(), fp2.clone()).unwrap() {
            OpAdmission::Owner(owner) => owner,
            _ => panic!("expected owner3 after rollback"),
        };
        let mut waiter3 = match TreeState::begin_op(&tree, key2.clone(), fp2.clone()).unwrap() {
            OpAdmission::Waiter(waiter) => waiter,
            _ => panic!("expected waiter3"),
        };
        let w3_task = tokio::spawn(async move { waiter3.wait().await });
        drop(owner3);
        assert_eq!(w3_task.await.unwrap(), Err(SubagentError::Cancelled));

        assert!(matches!(
            TreeState::begin_op(&tree, key2, fp2).unwrap(),
            OpAdmission::Owner(_)
        ));
    }

    #[test]
    fn early_record_turn_terminal_does_not_block_queue_chaining() {
        let mut tree = TreeState::new("root-1", 1);
        let slot = tree.try_reserve_residency_slot().unwrap();
        let gen1 = tree.allocate_runtime_gen();
        let mut node = TreeNode::new_child(
            "root-1".to_string(),
            "child-1".to_string(),
            "root-1".to_string(),
            "/root/build".to_string(),
            "build".to_string(),
            "default".to_string(),
            ForkTurns::All,
        );
        node.status = AgentStatus::PendingInit;
        tree.path_to_session.insert(
            "/root/build".to_string(),
            PathEntry::Committed("child-1".to_string()),
        );
        tree.nodes_by_session.insert("child-1".to_string(), node);
        slot.commit(&mut tree, "child-1".to_string(), ResidentRuntime::new(gen1))
            .unwrap();

        let permit_a = tree.acquire_execution_permit().unwrap();
        tree.record_turn_started(
            "child-1",
            gen1,
            "turn-a",
            Some("root-1".to_string()),
            Some(&permit_a),
            None,
        )
        .unwrap();

        // Enqueue a Queue followup while turn A is running.
        tree.nodes_by_session
            .get_mut("child-1")
            .unwrap()
            .inbox
            .enqueue(
                msg_draft("m-queue", AgentMessageKind::Followup, "child-1"),
                DeliveryTiming::Queue,
            );

        // Observer reacts to TurnEnded and calls record_turn_terminal BEFORE finish_turn_and_claim_next.
        let disp = tree.record_turn_terminal(
            "child-1",
            gen1,
            "turn-a",
            AgentTurnStatus::Completed,
            Some("result A".to_string()),
            false,
            Some("result A".to_string()),
        );
        assert!(matches!(
            disp,
            TerminalDisposition::Deliver {
                superseded_or_retired: false,
                ..
            }
        ));

        // Now SessionActor calls finish_turn_and_claim_next for turn-a: MUST still claim NextAgentTurn once!
        let next = tree
            .finish_turn_and_claim_next(
                "child-1",
                "turn-a",
                &TurnOutcome::Completed {
                    final_text: "a done".to_string(),
                },
                true,
            )
            .expect("must still chain queued followup after early record_turn_terminal");
        assert_eq!(next.origin_message_id.as_deref(), Some("m-queue"));
        assert_eq!(
            tree.runtimes_by_session["child-1"]
                .active_turn_id
                .as_deref(),
            Some(next.turn_id.as_str())
        );
        assert_eq!(
            tree.nodes_by_session["child-1"].status,
            AgentStatus::Running
        );
        assert_eq!(tree.active_turn_count(), 1);
        drop(permit_a);
        assert_eq!(tree.active_turn_count(), 1);

        // A duplicate finish_turn_and_claim_next for turn-a MUST be rejected.
        assert!(tree
            .finish_turn_and_claim_next(
                "child-1",
                "turn-a",
                &TurnOutcome::Completed {
                    final_text: "a done".to_string(),
                },
                true,
            )
            .is_none());
        assert_eq!(
            tree.runtimes_by_session["child-1"]
                .active_turn_id
                .as_deref(),
            Some(next.turn_id.as_str())
        );
        assert_eq!(tree.active_turn_count(), 1);
    }

    #[test]
    fn list_resident_agents_maps_non_path_id_to_not_found() {
        let tree = TreeState::new("root-1", 2);
        let err = tree
            .list_resident_agents("root-1", Some("01960f80-0000-7000-8000-000000000001"))
            .expect_err("non-path UUID must fail");
        assert_eq!(err, SubagentError::NotFound);

        let bad_path = tree
            .list_resident_agents("root-1", Some("/other/foo"))
            .expect_err("non-/root absolute path must fail");
        assert!(matches!(bad_path, SubagentError::InvalidArguments(_)));
    }

    #[test]
    fn stop_race_preserves_completed_terminal_before_claim_is_cancelled() {
        check_terminal_before_cancel(
            TurnOutcome::Completed {
                final_text: "answer".into(),
            },
            AgentTurnStatus::Completed,
            "answer",
        );
    }

    #[test]
    fn stop_race_preserves_partial_error_before_claim_is_cancelled() {
        check_terminal_before_cancel(
            TurnOutcome::Error {
                message: "stream failed".into(),
            },
            AgentTurnStatus::Errored,
            "partial text",
        );
    }

    fn check_terminal_before_cancel(outcome: TurnOutcome, status: AgentTurnStatus, text: &str) {
        let mut tree = TreeState::new("root-1", 2);
        seed_resident_child(&mut tree, "a", "a", AgentStatus::Completed, 0);
        let generation = tree.runtimes_by_session["a"].runtime_gen;
        let permit = tree.acquire_execution_permit().unwrap();
        tree.record_turn_started(
            "a",
            generation,
            "first",
            Some("root-1".into()),
            Some(&permit),
            None,
        )
        .unwrap();
        if status == AgentTurnStatus::Completed {
            tree.record_committed_assistant_message("a", generation, "first", (text.into(), false));
        }
        tree.nodes_by_session.get_mut("a").unwrap().inbox.enqueue(
            msg_draft("next", AgentMessageKind::Followup, "a"),
            DeliveryTiming::Queue,
        );
        let next = tree
            .finish_turn_and_claim_next("a", "first", &outcome, true)
            .unwrap();
        // T1's event reaches the manager after claim, but before ReleaseTurn(T1).
        let streamed = (status == AgentTurnStatus::Errored).then(|| text.to_owned());
        assert!(matches!(
            tree.record_turn_terminal(
                "a",
                generation,
                "first",
                status,
                Some("preview".into()),
                true,
                streamed
            ),
            TerminalDisposition::Deliver {
                superseded_or_retired: true,
                ..
            }
        ));
        assert_eq!(tree.nodes_by_session["a"].status, AgentStatus::Running);
        assert_eq!(tree.interrupt_followups("a", Some(&next.turn_id)).0, 1);
        tree.finish_turn_and_claim_next("a", &next.turn_id, &TurnOutcome::Cancelled, false);
        let node = &tree.nodes_by_session["a"];
        assert_eq!(node.status, super::agent_status_from_turn_status(status));
        assert_eq!(node.last_turn_id.as_deref(), Some("first"));
        assert_eq!(node.last_turn_full_message.as_deref(), Some(text));
        assert_eq!(node.last_turn_message.as_deref(), Some("preview"));
        assert!(node.last_turn_truncated);
        assert!(!node.last_turn_full_truncated);
        assert!(!tree.has_open_agents());
    }

    #[test]
    fn interrupt_before_initial_drain_settles_spawn_as_a_turn() {
        let mut tree = TreeState::new("root-1", 2);
        seed_resident_child(&mut tree, "a", "a", AgentStatus::Running, 0);
        let generation = tree.runtimes_by_session["a"].runtime_gen;
        let mut initial = msg_draft("initial", AgentMessageKind::Followup, "a");
        initial.turn_id = Some("spawn".into());
        let inbox = &mut tree.nodes_by_session.get_mut("a").unwrap().inbox;
        inbox.enqueue(initial, DeliveryTiming::Queue);
        inbox.enqueue(
            msg_draft("next", AgentMessageKind::Followup, "a"),
            DeliveryTiming::Queue,
        );
        let permit = tree.acquire_execution_permit().unwrap();
        tree.record_turn_started(
            "a",
            generation,
            "spawn",
            Some("root-1".into()),
            Some(&permit),
            Some("initial".into()),
        )
        .unwrap();

        assert!(!tree.is_pending_wake("a", "spawn"));
        let (count, notices) = tree.interrupt_followups("a", Some("spawn"));
        assert_eq!(count, 1);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].draft.message_id, "next");
        assert!(tree.interrupt_requested("a", "spawn"));
        assert_eq!(tree.dropped_origin("a", "spawn"), None);
        assert!(tree
            .finish_turn_and_claim_next("a", "spawn", &TurnOutcome::Cancelled, true)
            .is_none());
        assert_eq!(tree.nodes_by_session["a"].status, AgentStatus::Interrupted);
        assert_eq!(
            tree.nodes_by_session["a"].last_turn_id.as_deref(),
            Some("spawn")
        );
        assert!(!tree.has_open_agents());
        assert_eq!(tree.active_turn_count(), 0);
    }

    #[test]
    fn finish_turn_error_before_consuming_origin_message_id_does_not_rechain() {
        check_retired_followup(
            TurnOutcome::Error {
                message: "before drain".into(),
            },
            true,
            false,
            AgentStatus::Errored,
        );
    }

    #[test]
    fn failed_origin_does_not_discard_later_work_or_notes() {
        let mut tree = TreeState::new("root-1", 2);
        seed_resident_child(&mut tree, "a", "a", AgentStatus::Completed, 0);
        let node = tree.nodes_by_session.get_mut("a").unwrap();
        for (id, kind, timing) in [
            ("bad", AgentMessageKind::Followup, DeliveryTiming::Steer),
            ("note", AgentMessageKind::Message, DeliveryTiming::Note),
            ("next", AgentMessageKind::Followup, DeliveryTiming::Queue),
        ] {
            node.inbox.enqueue(msg_draft(id, kind, "a"), timing);
        }
        let permit = tree.execution_pool.acquire().unwrap();
        let generation = tree.runtimes_by_session["a"].runtime_gen;
        tree.record_turn_started(
            "a",
            generation,
            "first",
            Some("root-1".into()),
            Some(&permit),
            Some("bad".into()),
        )
        .unwrap();
        let next = tree
            .finish_turn_and_claim_next(
                "a",
                "first",
                &TurnOutcome::Error {
                    message: "before drain".into(),
                },
                true,
            )
            .unwrap();
        assert_eq!(next.origin_message_id.as_deref(), Some("next"));
        let pending = tree.nodes_by_session["a"].inbox.pending_envelopes();
        assert_eq!(
            pending
                .iter()
                .map(|env| env.draft.message_id.as_str())
                .collect::<Vec<_>>(),
            ["note", "next"]
        );
    }

    #[test]
    fn passive_mail_only_blocks_fork_while_resident_or_delivering() {
        let mut tree = TreeState::new("root-1", 2);
        seed_resident_child(&mut tree, "a", "a", AgentStatus::Completed, 1);
        for kind in [AgentMessageKind::Message, AgentMessageKind::TurnResult] {
            tree.nodes_by_session
                .get_mut("a")
                .unwrap()
                .inbox
                .enqueue(msg_draft("passive", kind, "a"), DeliveryTiming::Note);
        }
        assert!(!tree.fork_is_busy());
        tree.runtimes_by_session.remove("a");
        assert!(!tree.fork_is_busy());
        let node = tree.nodes_by_session.get_mut("a").unwrap();
        assert!(node.inbox.has_any_pending());
        node.status = AgentStatus::Shutdown;
        assert!(!tree.fork_is_busy());
        tree.nodes_by_session
            .get_mut("a")
            .unwrap()
            .in_flight_delivery_count = 1;
        assert!(tree.fork_is_busy());
        tree.nodes_by_session
            .get_mut("a")
            .unwrap()
            .in_flight_delivery_count = 0;
        assert!(!tree.fork_is_busy());
        tree.nodes_by_session.get_mut("a").unwrap().status = AgentStatus::Completed;
        tree.nodes_by_session.get_mut("a").unwrap().inbox.enqueue(
            msg_draft("followup", AgentMessageKind::Followup, "a"),
            DeliveryTiming::Queue,
        );
        assert!(tree.fork_is_busy());
    }

    #[test]
    fn interrupted_queue_does_not_wake_after_fork() {
        check_retired_followup(
            TurnOutcome::Cancelled,
            false,
            true,
            AgentStatus::Interrupted,
        );
    }

    #[test]
    fn cancelled_without_drop_followups_preserves_later_queued_work() {
        let mut tree = TreeState::new("root-1", 2);
        seed_resident_child(&mut tree, "a", "a", AgentStatus::Completed, 0);
        let node = tree.nodes_by_session.get_mut("a").unwrap();
        for (id, kind, timing) in [
            ("orig", AgentMessageKind::Followup, DeliveryTiming::Steer),
            ("note", AgentMessageKind::Message, DeliveryTiming::Note),
            ("next", AgentMessageKind::Followup, DeliveryTiming::Queue),
        ] {
            node.inbox.enqueue(msg_draft(id, kind, "a"), timing);
        }
        let permit = tree.execution_pool.acquire().unwrap();
        let generation = tree.runtimes_by_session["a"].runtime_gen;
        tree.record_turn_started(
            "a",
            generation,
            "first",
            Some("root-1".into()),
            Some(&permit),
            Some("orig".into()),
        )
        .unwrap();
        let next = tree.finish_turn_and_claim_next_with_terminal(
            "a",
            "first",
            &TurnOutcome::Cancelled,
            None,
            false,
            false,
        );
        assert!(next.is_none());
        let pending = tree.nodes_by_session["a"].inbox.pending_envelopes();
        assert_eq!(
            pending
                .iter()
                .map(|env| env.draft.message_id.as_str())
                .collect::<Vec<_>>(),
            ["note", "next"]
        );
    }

    fn check_retired_followup(
        outcome: TurnOutcome,
        allow_chain: bool,
        drop_followups: bool,
        expected: AgentStatus,
    ) {
        let mut tree = TreeState::new("root-1", 2);
        let mut child = TreeNode::new_child(
            "root-1".into(),
            "child-1".into(),
            "root-1".into(),
            "/root/c1".into(),
            "c1".into(),
            "worker".into(),
            ForkTurns::None,
        );
        child.status = AgentStatus::Running;
        let msg_id = "m-unconsumed".to_string();
        child.inbox.enqueue(
            protocol::AgentMessageDraft {
                message_id: msg_id.clone(),
                sender_session_id: "root-1".into(),
                sender_path: "/root".into(),
                recipient_session_id: "child-1".into(),
                recipient_path: "/root/c1".into(),
                kind: protocol::AgentMessageKind::Followup,
                turn_id: None,
                status: None,
                body: "follow up".into(),
                background_tasks: None,
                truncated: false,
            },
            super::super::inbox::DeliveryTiming::Queue,
        );
        tree.nodes_by_session.insert("child-1".into(), child);
        tree.path_to_session
            .insert("/root/c1".into(), PathEntry::Committed("child-1".into()));
        tree.runtimes_by_session
            .insert("child-1".into(), ResidentRuntime::new(1));
        let permit = tree.execution_pool.acquire().unwrap();
        tree.record_turn_started(
            "child-1",
            1,
            "turn-err",
            Some("root-1".into()),
            Some(&permit),
            allow_chain.then_some(msg_id),
        )
        .unwrap();
        let next = tree.finish_turn_and_claim_next_with_terminal(
            "child-1",
            "turn-err",
            &outcome,
            None,
            allow_chain,
            drop_followups,
        );
        assert!(next.is_none());
        assert_eq!(tree.nodes_by_session["child-1"].status, expected);
        drop(permit);
        assert!(!tree.has_open_agents());
        assert!(!tree.fork_is_busy());
        assert!(tree.claim_stranded_followup_wakes(None).is_empty());
        assert_eq!(
            tree.eviction_candidates(&HashSet::new(), &|_| false).len(),
            1
        );
    }
}
