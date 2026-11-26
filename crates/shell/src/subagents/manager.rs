use std::io::{BufRead, Read};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use protocol::ConversationItem;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tools::SubagentError;

use super::factory::SpawnTestGate;
use crate::session::SessionEvent;

const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_NOTICE_BYTES: usize = 8 * 1024;
const CANCELLED_BODY: &str = "The turn was cancelled.";

#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;

/// Test gates for `wait`. `SpawnTestGate::pause_at` is ignored.
#[derive(Clone, Default)]
pub struct WaitTestHooks {
    pub timeout_fire: Option<Arc<Notify>>,
    pub before_claim: Option<SpawnTestGate>,
    pub after_subscribe_before_recheck: Option<SpawnTestGate>,
    /// After a miss and before parking on the futures registered above it.
    pub after_recheck_before_park: Option<SpawnTestGate>,
    /// `notify_one` when `wait` is about to park.
    pub parked: Option<Arc<Notify>>,
    pub on_timeout_before_recheck: Option<SpawnTestGate>,
}
fn utc_now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

async fn park_wait_gate(
    gate: &SpawnTestGate,
    cancel: &CancellationToken,
    lifetime: &CancellationToken,
) -> Result<(), SubagentError> {
    let release = gate.release.notified();
    tokio::pin!(release);
    release.as_mut().enable();
    gate.entered_count.fetch_add(1, Ordering::SeqCst);
    gate.entered.notify_waiters();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SubagentError::Cancelled),
        _ = lifetime.cancelled() => Err(SubagentError::ShuttingDown),
        _ = &mut release => Ok(()),
    }
}

fn cap_notice(text: &str) -> (String, bool) {
    if text.len() <= MAX_NOTICE_BYTES {
        return (text.to_string(), false);
    }
    let mut end = MAX_NOTICE_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}
fn mirrored_child_event(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::PromptStarted { .. }
            | SessionEvent::TextDelta { .. }
            | SessionEvent::ReasoningDelta { .. }
            | SessionEvent::ToolCallPrepared { .. }
            | SessionEvent::ToolStarted { .. }
            | SessionEvent::ToolFinished { .. }
            | SessionEvent::TaskStarted { .. }
            | SessionEvent::TaskCompleted { .. }
            | SessionEvent::TurnEnded { .. }
    )
}

fn transcript_unavailable() -> SubagentError {
    SubagentError::Persistence("transcript unavailable".into())
}

const TRANSCRIPT_LINE_MAX: usize = 16 * 1024 * 1024;

fn read_transcript_file(store: &Path, path: &Path) -> Result<Vec<ConversationItem>, SubagentError> {
    let checked = super::store::checked_transcript_path_in_store(store, path)?;
    #[cfg(unix)]
    let file = match tools::open_snapshot_nofollow(store, &checked) {
        Ok(tools::SnapshotOpen::File(file)) => file,
        _ => return Err(transcript_unavailable()),
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(&checked).map_err(|_| transcript_unavailable())?;
    let mut reader = std::io::BufReader::new(file);
    let mut buf = Vec::new();
    let mut items = Vec::new();
    let mut saw_content = false;
    let mut header_pending = true;
    loop {
        buf.clear();
        let mut limited = reader.by_ref().take((TRANSCRIPT_LINE_MAX + 2) as u64);
        let n = limited
            .read_until(b'\n', &mut buf)
            .map_err(|_| transcript_unavailable())?;
        if n == 0 {
            break;
        }
        let has_newline = buf.last() == Some(&b'\n');
        if !has_newline || buf.len() > TRANSCRIPT_LINE_MAX + 2 {
            return Err(transcript_unavailable());
        }
        let mut end = buf.len() - 1;
        if end > 0 && buf[end - 1] == b'\r' {
            end -= 1;
        }
        if end > TRANSCRIPT_LINE_MAX {
            return Err(transcript_unavailable());
        }
        let text = std::str::from_utf8(&buf[..end]).map_err(|_| transcript_unavailable())?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_content = true;
        if header_pending {
            header_pending = false;
            if let Some(version) = schema_header_version(trimmed) {
                if version > chat::JSONL_SCHEMA_VERSION {
                    return Err(transcript_unavailable());
                }
                continue;
            }
        }
        let item = serde_json::from_str::<ConversationItem>(trimmed)
            .map_err(|_| transcript_unavailable())?;
        items.push(item);
    }
    if !saw_content {
        return Err(transcript_unavailable());
    }
    Ok(items)
}

fn schema_header_version(trimmed: &str) -> Option<u32> {
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let obj = value.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let version = obj.get("schema_version")?.as_u64()?;
    u32::try_from(version).ok()
}

#[allow(dead_code)]
fn format_transcript_line(item: &ConversationItem) -> Option<String> {
    let line = match item {
        ConversationItem::User(u) => format!("[user] {}", u.content),
        ConversationItem::Assistant(a) if !a.content.trim().is_empty() => {
            format!("[assistant] {}", a.content)
        }
        ConversationItem::ToolResult(tr) => format!("[tool:{}] {}", tr.tool_call_id, tr.content),
        ConversationItem::AgentMessage(m) => {
            format!("[message from {}] {}", m.sender_path, m.body)
        }
        ConversationItem::TurnAborted(t) => format!("[aborted] {}", t.reason),
        _ => return None,
    };
    Some(cap_notice(&line).0)
}

pub use v2::{AgentInboxDrainerSlot, AgentTreeManager, AgentTreeManagerConfig, PendingSpawnGuard};

#[allow(dead_code)]
mod v2 {
    use std::any::Any;
    use std::collections::{HashMap, HashSet};
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, Weak};
    use std::time::Duration;

    use agent::RoleCatalog;
    use async_trait::async_trait;
    use protocol::{
        AgentMessageDraft, AgentMessageKind, AgentTurnStatus, ConversationItem, ThinkingLevel,
    };
    use tokio::sync::{oneshot, Notify, OwnedRwLockReadGuard};
    use tokio::task::{JoinHandle, JoinSet};
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::task_tracker::TaskTrackerToken;
    use tokio_util::task::TaskTracker;
    use tools::{
        task_dir_for, AgentControl, AgentInterruptResult, AgentListResult, AgentMessageMode,
        AgentPath, AgentSendResult, AgentSnapshotV2, AgentSpawnResult, AgentStatus,
        AgentWaitResult, ForkTurns, KillOutcome, PathError, SessionPolicy, SubagentError,
        TaskLogConfig, TaskLogPage, TaskLogStore, TaskPhase, TaskRecordSnapshot,
        TreeCleanupReport, WaitBounds, MAX_DISPLAY_BYTES,
    };

    use super::super::boot::SubagentBootV2;
    use super::super::config::{
        ChildConfigResolver, ReloadConfigError, SubagentOrigins, DEFAULT_MAX_RESIDENT_SUBAGENTS,
    };
    use super::super::control_slot::AgentControlSlot;
    use super::super::control_view::{self, AgentControlView};
    use super::super::factory::{
        remove_staged_artifacts_sync, ChildSessionFactory, SpawnPause, SpawnTestGate,
        StagedChildArtifacts, V2ReloadRequest, V2SpawnRequest,
    };
    use super::super::fork;
    use super::super::inbox::{ActivityEvent, DeliveryTiming};
    use super::super::store::{AgentRecordV2, SubagentStore, AGENT_RECORD_V2_VERSION};
    use super::super::taint::{
        CallerTaintCoordinator, CallerTaintSession, CallerTurnOrigin, ProvisionalTaintGuard,
        SessionCheckpointTaint, TurnEffectKind,
    };
    use super::super::tree::{
        agent_status_from_turn_outcome, task_line_from, AdmissionMode, CachedOpResult,
        ExecutionPermit, FenceBarrierGuard, IdempotencyKey, OpAdmission, OpFingerprint, OpGuard,
        PathEntry, PathReservationGuard, ResidencySlotGuard, ResidentRuntime, TerminalDisposition,
        TreeAdmissionFence, TreeNode, TreeState,
    };
    use super::{
        cap_notice, mirrored_child_event, read_transcript_file, transcript_unavailable, utc_now,
        WaitTestHooks, MAX_MESSAGE_BYTES,
    };
    use crate::session::rewind_state::RewindAdmission;
    use crate::session::{
        AgentEventCorrelation, AgentInboxDrainer, NextAgentTurn, SessionCommand, SessionEvent,
        SessionEventReceiver, SessionHandle, SessionRef, TurnOutcome, SHUTDOWN_TURN_ERROR,
    };

    const ACCEPT_RECEIPT_TIMEOUT: Duration = Duration::from_secs(5);
    const CANCELLED_EVENT_FLUSH_WAIT: Duration = Duration::from_millis(50);

    #[derive(Clone, Default)]
    pub struct AgentInboxDrainerSlot {
        inner: Arc<Mutex<Option<Arc<dyn AgentInboxDrainer>>>>,
    }

    impl AgentInboxDrainerSlot {
        pub fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        pub fn bind(&self, drainer: Arc<dyn AgentInboxDrainer>) {
            *self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(drainer);
        }

        fn bound(&self) -> Option<Arc<dyn AgentInboxDrainer>> {
            self.inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl AgentInboxDrainer for AgentInboxDrainerSlot {
        async fn drain_ready(
            &self,
            for_running_turn: bool,
            close_if_empty: bool,
            turn_id: &str,
        ) -> Result<usize, String> {
            match self.bound() {
                Some(drainer) => {
                    drainer
                        .drain_ready(for_running_turn, close_if_empty, turn_id)
                        .await
                }
                None => Ok(0),
            }
        }

        fn on_sampling_submitted(&self, message_ids: &[String]) {
            if let Some(drainer) = self.bound() {
                drainer.on_sampling_submitted(message_ids);
            }
        }

        fn on_messages_compacted(&self, message_ids: &[String]) {
            if let Some(drainer) = self.bound() {
                drainer.on_messages_compacted(message_ids);
            }
        }

        fn on_turn_finished_and_claim_next(
            &self,
            finished_turn_id: &str,
            outcome: &TurnOutcome,
            allow_chain: bool,
        ) -> Option<NextAgentTurn> {
            self.bound().and_then(|drainer| {
                drainer.on_turn_finished_and_claim_next(finished_turn_id, outcome, allow_chain)
            })
        }
    }

    #[derive(Clone, Debug)]
    pub struct AgentTreeManagerConfig {
        pub role_catalog: RoleCatalog,
        pub default_thinking_level: ThinkingLevel,
        pub max_resident_subagents: usize,
        pub wait_bounds: WaitBounds,
        pub origins: SubagentOrigins,
    }

    impl Default for AgentTreeManagerConfig {
        fn default() -> Self {
            Self {
                role_catalog: RoleCatalog::builtin(),
                default_thinking_level: ThinkingLevel::Medium,
                max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
                wait_bounds: WaitBounds::default(),
                origins: SubagentOrigins::default(),
            }
        }
    }

    #[derive(Default)]
    struct EventTurnState {
        stream_partial: String,
        ended_turns: HashMap<String, String>,
        stream_closed: bool,
    }

    struct LiveHandle {
        runtime_gen: u64,
        session_ref: SessionRef,
        handle: Option<SessionHandle>,
        drain_lock: Arc<tokio::sync::Mutex<()>>,
        caller_taint: Option<Arc<CallerTaintSession>>,
        partial_text: Arc<Mutex<EventTurnState>>,
        event_stop: CancellationToken,
        event_done: Arc<Notify>,
        event_task: Option<JoinHandle<()>>,
    }

    struct PendingInitialTurn {
        runtime_gen: u64,
        turn_id: String,
        early_terminal: Option<(TurnOutcome, bool)>,
    }

    type ChildControlFactory = Arc<dyn Fn(&str) -> Arc<dyn AgentControl> + Send + Sync>;

    struct SharedTree {
        root_session_id: String,
        root_ref: SessionRef,
        tree: Arc<Mutex<TreeState>>,
        fence: Arc<TreeAdmissionFence>,
        shutdown_cancel: CancellationToken,
        terminal_tasks: TaskTracker,
        turn_settled: Arc<Notify>,
        store: SubagentStore,
        factory: ChildSessionFactory,
        config_resolver: Arc<dyn ChildConfigResolver>,
        role_catalog: RoleCatalog,
        default_thinking_level: ThinkingLevel,
        wait_bounds: WaitBounds,
        origins: SubagentOrigins,
        taint_coordinator: CallerTaintCoordinator,
        live_handles: Mutex<HashMap<String, LiveHandle>>,
        pending_initial_turns: Mutex<HashMap<String, PendingInitialTurn>>,
        live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
        child_control_factory: Mutex<Option<ChildControlFactory>>,
        test_gate: Mutex<Option<SpawnTestGate>>,
        drain_gate: Mutex<Option<SpawnTestGate>>,
        terminal_route_gate: Mutex<Option<SpawnTestGate>>,
        #[cfg(test)]
        pending_check_gate: Mutex<Option<SpawnTestGate>>,
        #[cfg(test)]
        rollback_taint_gate: Mutex<Option<SpawnTestGate>>,
        #[cfg(test)]
        interrupt_gate: Mutex<Option<SpawnTestGate>>,
        #[cfg(test)]
        inject_note_drain_error: Mutex<Option<String>>,
        wait_hooks: Mutex<WaitTestHooks>,
    }

    #[derive(Clone)]
    pub struct AgentTreeManager {
        shared: Arc<SharedTree>,
    }

    #[derive(Clone)]
    struct AcceptedSpawnContext {
        child_session_id: String,
        runtime_gen: u64,
        turn_id: String,
        initial_msg_id: String,
        caller_session_id: String,
        waiting_counter: Arc<AtomicUsize>,
        canonical_path: String,
    }

    /// RAII guard for uncommitted child spawns; dropping without `disarm()` either finishes
    /// committing an already-accepted spawn or detaches a `TaskTrackerToken`-held task to shut
    /// down any provisional actor, delete staged disk artifacts, roll back provisional taint, and
    /// release reservations.
    pub struct PendingSpawnGuard {
        fence_token: Option<TaskTrackerToken>,
        shared: Weak<SharedTree>,
        op_guard: Option<OpGuard>,
        path_guard: Option<PathReservationGuard>,
        slot_guard: Option<ResidencySlotGuard>,
        exec_permit: Option<Arc<ExecutionPermit>>,
        taint_guard: Option<ProvisionalTaintGuard>,
        child_handle_slot: Arc<Mutex<Option<SessionHandle>>>,
        staged_slot: Arc<Mutex<Option<StagedChildArtifacts>>>,
        owned_handle: Option<SessionHandle>,
        inserted_node_sid: Option<String>,
        accept_state: AcceptRxState,
        accepted_ctx: Option<AcceptedSpawnContext>,
        accepted_before_commit: bool,
        disarmed: bool,
    }

    impl PendingSpawnGuard {
        #[allow(clippy::too_many_arguments)]
        fn new(
            fence_token: TaskTrackerToken,
            shared: &Arc<SharedTree>,
            op_guard: OpGuard,
            path_guard: PathReservationGuard,
            slot_guard: ResidencySlotGuard,
            exec_permit: Arc<ExecutionPermit>,
            taint_guard: ProvisionalTaintGuard,
            child_handle_slot: Arc<Mutex<Option<SessionHandle>>>,
            staged_slot: Arc<Mutex<Option<StagedChildArtifacts>>>,
        ) -> Self {
            Self {
                fence_token: Some(fence_token),
                shared: Arc::downgrade(shared),
                op_guard: Some(op_guard),
                path_guard: Some(path_guard),
                slot_guard: Some(slot_guard),
                exec_permit: Some(exec_permit),
                taint_guard: Some(taint_guard),
                child_handle_slot,
                staged_slot,
                owned_handle: None,
                inserted_node_sid: None,
                accept_state: AcceptRxState::NotSent,
                accepted_ctx: None,
                accepted_before_commit: false,
                disarmed: false,
            }
        }

        fn set_accept_pending(
            &mut self,
            rx: oneshot::Receiver<Result<String, String>>,
            ctx: AcceptedSpawnContext,
        ) {
            self.accept_state = AcceptRxState::Pending(rx);
            self.accepted_ctx = Some(ctx);
        }

        fn accept_rx_mut(&mut self) -> Option<&mut oneshot::Receiver<Result<String, String>>> {
            match &mut self.accept_state {
                AcceptRxState::Pending(rx) => Some(rx),
                _ => None,
            }
        }

        fn probe_accept(&mut self, close_means_dead: bool) -> AcceptProbeVerdict {
            match std::mem::replace(&mut self.accept_state, AcceptRxState::CheckPendingOnly) {
                AcceptRxState::Pending(rx) => {
                    let (next_state, verdict) = probe_pending_accept_rx(rx, close_means_dead);
                    self.accept_state = next_state;
                    verdict
                }
                AcceptRxState::ConsumedAccepted => {
                    self.accept_state = AcceptRxState::ConsumedAccepted;
                    AcceptProbeVerdict::Accepted
                }
                AcceptRxState::ConsumedRejected { err, actor_closed } => {
                    self.accept_state = AcceptRxState::ConsumedRejected {
                        err: err.clone(),
                        actor_closed,
                    };
                    AcceptProbeVerdict::Rejected { err, actor_closed }
                }
                AcceptRxState::NotSent => {
                    self.accept_state = AcceptRxState::NotSent;
                    AcceptProbeVerdict::CheckPendingOnly
                }
                AcceptRxState::CheckPendingOnly => AcceptProbeVerdict::CheckPendingOnly,
            }
        }

        fn take_parts(&mut self) -> PendingSpawnCleanup {
            PendingSpawnCleanup {
                fence_token: self.fence_token.take(),
                shared: self.shared.upgrade(),
                op_guard: self.op_guard.take(),
                path_guard: self.path_guard.take(),
                slot_guard: self.slot_guard.take(),
                exec_permit: self.exec_permit.take(),
                taint_guard: self.taint_guard.take(),
                child_handle_slot: Arc::clone(&self.child_handle_slot),
                staged_slot: Arc::clone(&self.staged_slot),
                owned_handle: self.owned_handle.take(),
                inserted_node_sid: self.inserted_node_sid.take(),
            }
        }

        async fn rollback_now(mut self, err: SubagentError) {
            self.disarmed = true;
            self.accepted_ctx = None;
            self.take_parts().run(err).await;
        }

        fn disarm(&mut self) {
            self.disarmed = true;
            self.fence_token = None;
            self.exec_permit = None;
            self.accepted_ctx = None;
        }
    }

    impl Drop for PendingSpawnGuard {
        fn drop(&mut self) {
            if self.disarmed {
                return;
            }
            self.disarmed = true;
            let accepted = self.accepted_before_commit
                || matches!(self.probe_accept(true), AcceptProbeVerdict::Accepted);
            let ctx = self.accepted_ctx.take();
            let parts = self.take_parts();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                if accepted {
                    if let (Some(shared), Some(ctx)) = (parts.shared.clone(), ctx) {
                        rt.spawn(async move {
                            let _ = commit_accepted_spawn_parts(shared, parts, ctx).await;
                        });
                        return;
                    }
                }
                rt.spawn(async move {
                    parts.run(SubagentError::Cancelled).await;
                });
            }
        }
    }

    struct PendingSpawnCleanup {
        fence_token: Option<TaskTrackerToken>,
        shared: Option<Arc<SharedTree>>,
        op_guard: Option<OpGuard>,
        path_guard: Option<PathReservationGuard>,
        slot_guard: Option<ResidencySlotGuard>,
        exec_permit: Option<Arc<ExecutionPermit>>,
        taint_guard: Option<ProvisionalTaintGuard>,
        child_handle_slot: Arc<Mutex<Option<SessionHandle>>>,
        staged_slot: Arc<Mutex<Option<StagedChildArtifacts>>>,
        owned_handle: Option<SessionHandle>,
        inserted_node_sid: Option<String>,
    }

    impl PendingSpawnCleanup {
        async fn run(mut self, err: SubagentError) {
            let _token = self.fence_token.take();
            if let Some(ref shared) = self.shared {
                if let Some(ref sid) = self.inserted_node_sid {
                    shared
                        .pending_initial_turns
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(sid);
                    if let Some(live) = shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(sid)
                    {
                        live.event_stop.cancel();
                        if let Some(task) = live.event_task {
                            task.abort();
                        }
                        if self.owned_handle.is_none() {
                            self.owned_handle = live.handle;
                        }
                    }
                }
            }

            let handle = self.owned_handle.take().or_else(|| {
                self.child_handle_slot
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
            });
            if let Some(handle) = handle {
                let _ = handle.shutdown().await;
            }

            let artifacts = self
                .staged_slot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if let Some(ref shared) = self.shared {
                if let Some(ref artifacts) = artifacts {
                    let _ = shared.store.remove_record(&artifacts.session_id);
                    remove_staged_artifacts_sync(&artifacts.session_path, &artifacts.images_dir);
                }
                let sid_to_remove = self
                    .inserted_node_sid
                    .take()
                    .or_else(|| artifacts.as_ref().map(|a| a.session_id.clone()));
                if let Some(sid) = sid_to_remove {
                    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    state.nodes_by_session.remove(&sid);
                    state.runtimes_by_session.remove(&sid);
                }
            } else if let Some(ref artifacts) = artifacts {
                remove_staged_artifacts_sync(&artifacts.session_path, &artifacts.images_dir);
            }

            if let Some(taint) = self.taint_guard.take() {
                let _ = taint.rollback_pre_accept().await;
            }

            drop(self.exec_permit.take());
            drop(self.slot_guard.take());
            drop(self.path_guard.take());
            if let Some(op_guard) = self.op_guard.take() {
                op_guard.rollback(err);
            }
        }
    }

    /// RAII guard for an uncommitted child reload past residency-slot reservation; dropping
    /// without `disarm()` strips any provisional `live_handles` entry synchronously and detaches
    /// a `TaskTrackerToken`-held task to shut down the uncommitted child actor before releasing
    /// the residency slot.
    struct PendingReloadGuard {
        fence_token: Option<TaskTrackerToken>,
        shared: Weak<SharedTree>,
        slot_guard: Option<ResidencySlotGuard>,
        target_sid: String,
        runtime_gen: u64,
        owned_handle: Option<SessionHandle>,
        inserted_live_handle: bool,
        disarmed: bool,
    }

    impl PendingReloadGuard {
        fn new(
            fence_token: TaskTrackerToken,
            shared: &Arc<SharedTree>,
            slot_guard: ResidencySlotGuard,
            target_sid: String,
            runtime_gen: u64,
        ) -> Self {
            Self {
                fence_token: Some(fence_token),
                shared: Arc::downgrade(shared),
                slot_guard: Some(slot_guard),
                target_sid,
                runtime_gen,
                owned_handle: None,
                inserted_live_handle: false,
                disarmed: false,
            }
        }

        fn take_slot_for_commit(&mut self) -> Option<ResidencySlotGuard> {
            self.slot_guard.take()
        }

        fn take_parts(&mut self) -> PendingReloadCleanup {
            let shared = self.shared.upgrade();
            let mut handle = self.owned_handle.take();
            if self.inserted_live_handle {
                if let Some(ref shared) = shared {
                    let mut handles = shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if handles
                        .get(&self.target_sid)
                        .is_some_and(|live| live.runtime_gen == self.runtime_gen)
                    {
                        if let Some(live) = handles.remove(&self.target_sid) {
                            live.event_stop.cancel();
                            if let Some(task) = live.event_task {
                                task.abort();
                            }
                            if handle.is_none() {
                                handle = live.handle;
                            }
                        }
                    }
                }
                self.inserted_live_handle = false;
            }
            PendingReloadCleanup {
                fence_token: self.fence_token.take(),
                slot_guard: self.slot_guard.take(),
                handle,
            }
        }

        async fn rollback_now(mut self) {
            self.disarmed = true;
            self.take_parts().run().await;
        }

        fn disarm(&mut self) {
            self.disarmed = true;
            self.fence_token = None;
            self.owned_handle = None;
            self.inserted_live_handle = false;
        }
    }

    impl Drop for PendingReloadGuard {
        fn drop(&mut self) {
            if self.disarmed {
                return;
            }
            self.disarmed = true;
            let parts = self.take_parts();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    parts.run().await;
                });
            }
        }
    }

    struct PendingReloadCleanup {
        fence_token: Option<TaskTrackerToken>,
        slot_guard: Option<ResidencySlotGuard>,
        handle: Option<SessionHandle>,
    }

    impl PendingReloadCleanup {
        async fn run(mut self) {
            let _token = self.fence_token.take();
            if let Some(handle) = self.handle.take() {
                let _ = handle.shutdown().await;
            }
            drop(self.slot_guard.take());
        }
    }

    enum AcceptRxState {
        NotSent,
        Pending(oneshot::Receiver<Result<String, String>>),
        ConsumedAccepted,
        ConsumedRejected {
            err: SubagentError,
            actor_closed: bool,
        },
        CheckPendingOnly,
    }

    #[derive(Clone)]
    enum AcceptProbeVerdict {
        Accepted,
        Rejected {
            err: SubagentError,
            actor_closed: bool,
        },
        CheckPendingOnly,
    }

    fn probe_pending_accept_rx(
        mut rx: oneshot::Receiver<Result<String, String>>,
        close_means_dead: bool,
    ) -> (AcceptRxState, AcceptProbeVerdict) {
        // Probe BEFORE rx.close() to distinguish an already-dropped sender (dead actor)
        // from a live sender that simply hasn't answered yet (close() forces Empty -> Closed).
        let before_close = rx.try_recv();
        let was_closed_before_close =
            matches!(before_close, Err(oneshot::error::TryRecvError::Closed));
        rx.close();
        let after_close = match before_close {
            Ok(val) => Ok(val),
            Err(_) => rx.try_recv(),
        };
        match after_close {
            Ok(Ok(_)) => (AcceptRxState::ConsumedAccepted, AcceptProbeVerdict::Accepted),
            Ok(Err(msg)) => {
                let actor_closed = close_means_dead
                    && (msg.contains("session actor closed") || msg.contains("shut down"));
                let err = SubagentError::Runtime(msg);
                (
                    AcceptRxState::ConsumedRejected {
                        err: err.clone(),
                        actor_closed,
                    },
                    AcceptProbeVerdict::Rejected { err, actor_closed },
                )
            }
            Err(_) if was_closed_before_close => {
                let err = SubagentError::Runtime("session actor closed".into());
                (
                    AcceptRxState::ConsumedRejected {
                        err: err.clone(),
                        actor_closed: close_means_dead,
                    },
                    AcceptProbeVerdict::Rejected {
                        err,
                        actor_closed: close_means_dead,
                    },
                )
            }
            Err(_) => (
                AcceptRxState::CheckPendingOnly,
                AcceptProbeVerdict::CheckPendingOnly,
            ),
        }
    }

    enum SendPhase {
        PreAcceptWakeIdle {
            target_sid: String,
            runtime_gen: u64,
            turn_id: String,
            prev_status: AgentStatus,
            prev_task_line: Option<String>,
            inbox_seq: u64,
            message_id: String,
            sender_path: String,
            mode: AgentMessageMode,
            accept_state: AcceptRxState,
        },
        PreAcceptIdleNote {
            target_sid: String,
            resident_gen: Option<u64>,
            is_target_root: bool,
            inbox_seq: u64,
            message_id: String,
            sender_path: String,
            accept_state: AcceptRxState,
        },
        AcceptedBeforeCommit {
            target_sid: String,
            message_id: String,
            sender_path: String,
            inbox_seq: u64,
            kind: AgentMessageKind,
            turn_id: Option<String>,
            summary: &'static str,
            activity_recorded: bool,
            pending_task_line_update: Option<Option<String>>,
            persist_and_emit_update: bool,
            result: AgentSendResult,
        },
    }

    /// RAII guard for send operations past reservation/mutation; dropping without `disarm()` or
    /// `commit_now()`/`rollback_now()` detaches a `TaskTrackerToken`-held task to settle
    /// `in_flight_delivery_count`, `NodeInbox`, `NodeActivityLog`, taint, and `ops_table`.
    struct PendingSendGuard {
        fence_token: Option<TaskTrackerToken>,
        shared: Weak<SharedTree>,
        op_guard: Option<OpGuard>,
        pin: Option<OwnedRwLockReadGuard<()>>,
        exec_permit: Option<Arc<ExecutionPermit>>,
        taint_guard: Option<ProvisionalTaintGuard>,
        phase: Option<SendPhase>,
        disarmed: bool,
    }

    impl PendingSendGuard {
        fn new(
            fence_token: TaskTrackerToken,
            shared: &Arc<SharedTree>,
            op_guard: OpGuard,
            pin: Option<OwnedRwLockReadGuard<()>>,
            exec_permit: Option<Arc<ExecutionPermit>>,
            taint_guard: ProvisionalTaintGuard,
            phase: SendPhase,
        ) -> Self {
            Self {
                fence_token: Some(fence_token),
                shared: Arc::downgrade(shared),
                op_guard: Some(op_guard),
                pin,
                exec_permit,
                taint_guard: Some(taint_guard),
                phase: Some(phase),
                disarmed: false,
            }
        }

        fn set_accept_rx(&mut self, rx: oneshot::Receiver<Result<String, String>>) {
            self.set_accept_state(AcceptRxState::Pending(rx));
        }

        fn set_accept_state(&mut self, next: AcceptRxState) {
            match self.phase.as_mut() {
                Some(SendPhase::PreAcceptWakeIdle { accept_state, .. })
                | Some(SendPhase::PreAcceptIdleNote { accept_state, .. }) => {
                    *accept_state = next;
                }
                _ => {}
            }
        }

        fn accept_rx_mut(&mut self) -> Option<&mut oneshot::Receiver<Result<String, String>>> {
            match self.phase.as_mut() {
                Some(SendPhase::PreAcceptWakeIdle {
                    accept_state: AcceptRxState::Pending(rx),
                    ..
                })
                | Some(SendPhase::PreAcceptIdleNote {
                    accept_state: AcceptRxState::Pending(rx),
                    ..
                }) => Some(rx),
                _ => None,
            }
        }

        fn probe_and_mark_accept(&mut self, close_means_dead: bool) -> AcceptProbeVerdict {
            let slot = match self.phase.as_mut() {
                Some(SendPhase::PreAcceptWakeIdle { accept_state, .. })
                | Some(SendPhase::PreAcceptIdleNote { accept_state, .. }) => accept_state,
                _ => return AcceptProbeVerdict::CheckPendingOnly,
            };
            match std::mem::replace(slot, AcceptRxState::CheckPendingOnly) {
                AcceptRxState::Pending(rx) => {
                    let (next_state, verdict) = probe_pending_accept_rx(rx, close_means_dead);
                    *slot = next_state;
                    verdict
                }
                AcceptRxState::ConsumedAccepted => {
                    *slot = AcceptRxState::ConsumedAccepted;
                    AcceptProbeVerdict::Accepted
                }
                AcceptRxState::ConsumedRejected { err, actor_closed } => {
                    *slot = AcceptRxState::ConsumedRejected {
                        err: err.clone(),
                        actor_closed,
                    };
                    AcceptProbeVerdict::Rejected { err, actor_closed }
                }
                AcceptRxState::NotSent => {
                    *slot = AcceptRxState::NotSent;
                    AcceptProbeVerdict::CheckPendingOnly
                }
                AcceptRxState::CheckPendingOnly => AcceptProbeVerdict::CheckPendingOnly,
            }
        }

        fn set_accepted_before_commit(
            &mut self,
            activity_recorded: bool,
            result: AgentSendResult,
        ) {
            let phase = self.phase.take();
            match phase {
                Some(SendPhase::PreAcceptWakeIdle {
                    target_sid,
                    turn_id,
                    inbox_seq,
                    message_id,
                    sender_path,
                    mode,
                    ..
                }) => {
                    self.phase = Some(SendPhase::AcceptedBeforeCommit {
                        target_sid,
                        message_id,
                        sender_path,
                        inbox_seq,
                        kind: AgentMessageKind::Followup,
                        turn_id: Some(turn_id),
                        summary: if mode == AgentMessageMode::Steer {
                            "steer followup"
                        } else {
                            "queued followup"
                        },
                        activity_recorded,
                        pending_task_line_update: None,
                        persist_and_emit_update: true,
                        result,
                    });
                }
                Some(SendPhase::PreAcceptIdleNote {
                    target_sid,
                    inbox_seq,
                    message_id,
                    sender_path,
                    ..
                }) => {
                    self.phase = Some(SendPhase::AcceptedBeforeCommit {
                        target_sid,
                        message_id,
                        sender_path,
                        inbox_seq,
                        kind: AgentMessageKind::Message,
                        turn_id: None,
                        summary: "note received",
                        activity_recorded,
                        pending_task_line_update: None,
                        persist_and_emit_update: false,
                        result,
                    });
                }
                other => {
                    self.phase = other;
                }
            }
        }

        fn take_parts(&mut self) -> PendingSendCleanup {
            PendingSendCleanup {
                fence_token: self.fence_token.take(),
                shared: self.shared.upgrade(),
                op_guard: self.op_guard.take(),
                pin: self.pin.take(),
                exec_permit: self.exec_permit.take(),
                taint_guard: self.taint_guard.take(),
                phase: self.phase.take(),
            }
        }

        async fn commit_now(mut self) -> AgentSendResult {
            if let Some(taint) = self.taint_guard.take() {
                let _ = taint.finalize().await;
            }
            let result = match self.phase.take() {
                Some(SendPhase::AcceptedBeforeCommit {
                    target_sid,
                    message_id,
                    sender_path,
                    inbox_seq,
                    kind,
                    turn_id,
                    summary,
                    activity_recorded,
                    pending_task_line_update,
                    persist_and_emit_update,
                    result,
                }) => {
                    if let Some(shared) = self.shared.upgrade() {
                        if !activity_recorded {
                            record_accepted_send_activity(
                                &shared,
                                &target_sid,
                                inbox_seq,
                                &message_id,
                                &sender_path,
                                kind,
                                turn_id,
                                summary,
                            );
                        }
                        commit_send_snapshot_and_emit(
                            &shared,
                            &target_sid,
                            pending_task_line_update,
                            persist_and_emit_update,
                        );
                    }
                    result
                }
                _ => unreachable!("commit_now requires AcceptedBeforeCommit phase"),
            };
            if let Some(op_guard) = self.op_guard.take() {
                op_guard.commit(CachedOpResult::Send(result.clone()));
            }
            self.disarm();
            result
        }

        async fn rollback_now(mut self, err: SubagentError, purge_dead: bool) {
            self.disarmed = true;
            self.take_parts().finish_rejected(err, purge_dead).await;
        }

        fn disarm(&mut self) {
            self.disarmed = true;
            self.fence_token = None;
            self.exec_permit = None;
            self.pin = None;
        }
    }

    impl Drop for PendingSendGuard {
        fn drop(&mut self) {
            if self.disarmed {
                return;
            }
            self.disarmed = true;
            match self.phase.as_mut() {
                Some(SendPhase::PreAcceptWakeIdle { accept_state, .. })
                    if matches!(accept_state, AcceptRxState::Pending(_)) =>
                {
                    if let AcceptRxState::Pending(rx) =
                        std::mem::replace(accept_state, AcceptRxState::CheckPendingOnly)
                    {
                        let (next_state, _) = probe_pending_accept_rx(rx, true);
                        *accept_state = next_state;
                    }
                }
                Some(SendPhase::PreAcceptIdleNote {
                    is_target_root,
                    accept_state,
                    ..
                }) if matches!(accept_state, AcceptRxState::Pending(_)) => {
                    let close_means_dead = !*is_target_root;
                    if let AcceptRxState::Pending(rx) =
                        std::mem::replace(accept_state, AcceptRxState::CheckPendingOnly)
                    {
                        let (next_state, _) = probe_pending_accept_rx(rx, close_means_dead);
                        *accept_state = next_state;
                    }
                }
                _ => {}
            }
            let parts = self.take_parts();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    parts.finish_on_drop().await;
                });
            }
        }
    }

    struct PendingSendCleanup {
        fence_token: Option<TaskTrackerToken>,
        shared: Option<Arc<SharedTree>>,
        op_guard: Option<OpGuard>,
        pin: Option<OwnedRwLockReadGuard<()>>,
        exec_permit: Option<Arc<ExecutionPermit>>,
        taint_guard: Option<ProvisionalTaintGuard>,
        phase: Option<SendPhase>,
    }

    impl PendingSendCleanup {
        async fn finish_rejected(mut self, err: SubagentError, purge_dead: bool) {
            let _token = self.fence_token.take();
            if let Some(ref shared) = self.shared {
                match self.phase.take() {
                    Some(SendPhase::PreAcceptWakeIdle {
                        target_sid,
                        runtime_gen,
                        turn_id,
                        prev_status,
                        prev_task_line,
                        inbox_seq,
                        message_id,
                        ..
                    }) => {
                        let next_turn = rollback_or_handoff_idle_send(
                            shared,
                            &target_sid,
                            runtime_gen,
                            &turn_id,
                            prev_status,
                            prev_task_line.clone(),
                            inbox_seq,
                            &message_id,
                            !purge_dead,
                        );
                        let pin = self.pin.take();
                        drop(self.exec_permit.take());
                        if purge_dead {
                            drop(pin);
                            purge_dead_child_runtime(shared, &target_sid, runtime_gen);
                        } else if let Some(next_turn) = next_turn {
                            // Spawn `dispatch_handoff_wake` synchronously BEFORE any `.await`
                            // (e.g. `taint.rollback_pre_accept().await`) so dropping the caller
                            // Future mid-rollback can never strand `next_turn` in `Running`.
                            match (
                                shared.fence.admit_start_with_barrier(),
                                tokio::runtime::Handle::try_current(),
                            ) {
                                (Ok((wake_fence_tok, wake_barrier_cancel)), Ok(rt)) => {
                                    let shared_wake = Arc::clone(shared);
                                    rt.spawn(async move {
                                        dispatch_handoff_wake(
                                            shared_wake,
                                            wake_fence_tok,
                                            wake_barrier_cancel,
                                            pin,
                                            target_sid,
                                            runtime_gen,
                                            prev_status,
                                            prev_task_line,
                                            next_turn,
                                        )
                                        .await;
                                    });
                                }
                                _ => {
                                    drop(pin);
                                    drop(next_turn.execution_permit);
                                    rollback_handoff_turn(
                                        shared,
                                        &target_sid,
                                        runtime_gen,
                                        &next_turn.turn_id,
                                        prev_status,
                                        prev_task_line,
                                    );
                                }
                            }
                        } else {
                            drop(pin);
                        }
                    }
                    Some(SendPhase::PreAcceptIdleNote {
                        target_sid,
                        resident_gen,
                        is_target_root,
                        inbox_seq,
                        message_id,
                        ..
                    }) => {
                        rollback_uncommitted_idle_note(shared, &target_sid, inbox_seq, &message_id);
                        drop(self.pin.take());
                        if purge_dead && !is_target_root {
                            if let Some(gen) = resident_gen {
                                purge_dead_child_runtime(shared, &target_sid, gen);
                            }
                        }
                    }
                    _ => {
                        drop(self.pin.take());
                        drop(self.exec_permit.take());
                    }
                }
            } else {
                drop(self.pin.take());
                drop(self.exec_permit.take());
            }
            if let Some(taint) = self.taint_guard.take() {
                #[cfg(test)]
                if let Some(ref shared) = self.shared {
                    park_optional_gate(&shared.rollback_taint_gate).await;
                }
                let _ = taint.rollback_pre_accept().await;
            }
            if let Some(op_guard) = self.op_guard.take() {
                op_guard.rollback(err);
            }
        }

        #[allow(clippy::too_many_arguments)]
        async fn finish_accepted(
            mut self,
            target_sid: &str,
            inbox_seq: u64,
            message_id: &str,
            sender_path: &str,
            kind: AgentMessageKind,
            turn_id: Option<String>,
            summary: &'static str,
            activity_recorded: bool,
            pending_task_line_update: Option<Option<String>>,
            persist_and_emit_update: bool,
        ) {
            let _token = self.fence_token.take();
            if let Some(ref shared) = self.shared {
                if !activity_recorded {
                    record_accepted_send_activity(
                        shared,
                        target_sid,
                        inbox_seq,
                        message_id,
                        sender_path,
                        kind,
                        turn_id,
                        summary,
                    );
                }
                commit_send_snapshot_and_emit(
                    shared,
                    target_sid,
                    pending_task_line_update,
                    persist_and_emit_update,
                );
            }
            if let Some(taint) = self.taint_guard.take() {
                let _ = taint.finalize().await;
            }
            if let Some(op_guard) = self.op_guard.take() {
                op_guard.commit(CachedOpResult::Send(AgentSendResult {
                    accepted: true,
                    message_id: message_id.to_string(),
                }));
            }
            drop(self.pin.take());
            drop(self.exec_permit.take());
        }

        #[allow(clippy::too_many_arguments)]
        async fn resolve_idle_note_pending(
            mut self,
            target_sid: String,
            resident_gen: Option<u64>,
            is_target_root: bool,
            inbox_seq: u64,
            message_id: String,
            sender_path: String,
            err_if_pending: SubagentError,
        ) {
            let delivered = if let Some(ref shared) = self.shared {
                !is_inbox_seq_still_pending(shared, &target_sid, resident_gen, inbox_seq).await
            } else {
                false
            };
            if delivered {
                self.finish_accepted(
                    &target_sid,
                    inbox_seq,
                    &message_id,
                    &sender_path,
                    AgentMessageKind::Message,
                    None,
                    "note received",
                    false,
                    None,
                    false,
                )
                .await;
            } else {
                self.phase = Some(SendPhase::PreAcceptIdleNote {
                    target_sid,
                    resident_gen,
                    is_target_root,
                    inbox_seq,
                    message_id,
                    sender_path,
                    accept_state: AcceptRxState::NotSent,
                });
                self.finish_rejected(err_if_pending, false).await;
            }
        }

        async fn finish_on_drop(mut self) {
            match self.phase.take() {
                Some(SendPhase::AcceptedBeforeCommit {
                    target_sid,
                    message_id,
                    sender_path,
                    inbox_seq,
                    kind,
                    turn_id,
                    summary,
                    activity_recorded,
                    pending_task_line_update,
                    persist_and_emit_update,
                    ..
                }) => {
                    self.finish_accepted(
                        &target_sid,
                        inbox_seq,
                        &message_id,
                        &sender_path,
                        kind,
                        turn_id,
                        summary,
                        activity_recorded,
                        pending_task_line_update,
                        persist_and_emit_update,
                    )
                    .await;
                }
                Some(SendPhase::PreAcceptWakeIdle {
                    target_sid,
                    runtime_gen,
                    turn_id,
                    prev_status,
                    prev_task_line,
                    inbox_seq,
                    message_id,
                    sender_path,
                    mode,
                    accept_state,
                }) => match accept_state {
                    AcceptRxState::ConsumedAccepted => {
                        let summary = if mode == AgentMessageMode::Steer {
                            "steer followup"
                        } else {
                            "queued followup"
                        };
                        self.finish_accepted(
                            &target_sid,
                            inbox_seq,
                            &message_id,
                            &sender_path,
                            AgentMessageKind::Followup,
                            Some(turn_id),
                            summary,
                            false,
                            None,
                            true,
                        )
                        .await;
                    }
                    AcceptRxState::ConsumedRejected { err, actor_closed } => {
                        self.phase = Some(SendPhase::PreAcceptWakeIdle {
                            target_sid,
                            runtime_gen,
                            turn_id,
                            prev_status,
                            prev_task_line,
                            inbox_seq,
                            message_id,
                            sender_path,
                            mode,
                            accept_state: AcceptRxState::NotSent,
                        });
                        self.finish_rejected(err, actor_closed).await;
                    }
                    AcceptRxState::NotSent
                    | AcceptRxState::CheckPendingOnly
                    | AcceptRxState::Pending(_) => {
                        self.phase = Some(SendPhase::PreAcceptWakeIdle {
                            target_sid,
                            runtime_gen,
                            turn_id,
                            prev_status,
                            prev_task_line,
                            inbox_seq,
                            message_id,
                            sender_path,
                            mode,
                            accept_state: AcceptRxState::NotSent,
                        });
                        self.finish_rejected(SubagentError::Cancelled, false).await;
                    }
                },
                Some(SendPhase::PreAcceptIdleNote {
                    target_sid,
                    resident_gen,
                    is_target_root,
                    inbox_seq,
                    message_id,
                    sender_path,
                    accept_state,
                }) => match accept_state {
                    AcceptRxState::ConsumedAccepted => {
                        self.finish_accepted(
                            &target_sid,
                            inbox_seq,
                            &message_id,
                            &sender_path,
                            AgentMessageKind::Message,
                            None,
                            "note received",
                            false,
                            None,
                            false,
                        )
                        .await;
                    }
                    AcceptRxState::ConsumedRejected {
                        err,
                        actor_closed: true,
                    } => {
                        self.phase = Some(SendPhase::PreAcceptIdleNote {
                            target_sid,
                            resident_gen,
                            is_target_root,
                            inbox_seq,
                            message_id,
                            sender_path,
                            accept_state: AcceptRxState::NotSent,
                        });
                        self.finish_rejected(err, !is_target_root).await;
                    }
                    AcceptRxState::ConsumedRejected {
                        err,
                        actor_closed: false,
                    } => {
                        self.resolve_idle_note_pending(
                            target_sid,
                            resident_gen,
                            is_target_root,
                            inbox_seq,
                            message_id,
                            sender_path,
                            err,
                        )
                        .await;
                    }
                    AcceptRxState::CheckPendingOnly | AcceptRxState::Pending(_) => {
                        self.resolve_idle_note_pending(
                            target_sid,
                            resident_gen,
                            is_target_root,
                            inbox_seq,
                            message_id,
                            sender_path,
                            SubagentError::Cancelled,
                        )
                        .await;
                    }
                    AcceptRxState::NotSent => {
                        self.phase = Some(SendPhase::PreAcceptIdleNote {
                            target_sid,
                            resident_gen,
                            is_target_root,
                            inbox_seq,
                            message_id,
                            sender_path,
                            accept_state: AcceptRxState::NotSent,
                        });
                        self.finish_rejected(SubagentError::Cancelled, false).await;
                    }
                },
                None => {
                    drop(self.pin.take());
                    drop(self.exec_permit.take());
                    if let Some(taint) = self.taint_guard.take() {
                        let _ = taint.rollback_pre_accept().await;
                    }
                    if let Some(op_guard) = self.op_guard.take() {
                        op_guard.rollback(SubagentError::Cancelled);
                    }
                }
            }
        }
    }

    struct NodeInboxDrainer {
        shared: Weak<SharedTree>,
        session_id: Option<String>,
        staged_slot: Option<Arc<Mutex<Option<StagedChildArtifacts>>>>,
        runtime_gen: u64,
    }

    impl NodeInboxDrainer {
        fn for_session(shared: &Arc<SharedTree>, session_id: String, runtime_gen: u64) -> Arc<Self> {
            Arc::new(Self {
                shared: Arc::downgrade(shared),
                session_id: Some(session_id),
                staged_slot: None,
                runtime_gen,
            })
        }

        fn for_staged(
            shared: &Arc<SharedTree>,
            staged_slot: Arc<Mutex<Option<StagedChildArtifacts>>>,
            runtime_gen: u64,
        ) -> Arc<Self> {
            Arc::new(Self {
                shared: Arc::downgrade(shared),
                session_id: None,
                staged_slot: Some(staged_slot),
                runtime_gen,
            })
        }

        fn resolve_session_id(&self) -> Option<String> {
            if let Some(ref sid) = self.session_id {
                return Some(sid.clone());
            }
            self.staged_slot
                .as_ref()
                .and_then(|slot| slot.lock().unwrap_or_else(|p| p.into_inner()).clone())
                .map(|a| a.session_id)
        }

        fn record_observed_messages(&self, message_ids: &[String]) {
            if message_ids.is_empty() {
                return;
            }
            let Some(shared) = self.shared.upgrade() else {
                return;
            };
            let Some(session_id) = self.resolve_session_id() else {
                return;
            };
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(node) = state.nodes_by_session.get_mut(&session_id) {
                if node.in_flight_delivery_count > 0 {
                    for id in message_ids {
                        if node.in_flight_message_ids.contains(id) {
                            node.sampled_before_push.insert(id.clone());
                        }
                    }
                }
                node.activity_log.mark_delivered_seen_for_messages(message_ids);
            }
        }
    }

    #[async_trait]
    impl AgentInboxDrainer for NodeInboxDrainer {
        async fn drain_ready(
            &self,
            for_running_turn: bool,
            close_if_empty: bool,
            turn_id: &str,
        ) -> Result<usize, String> {
            let Some(shared) = self.shared.upgrade() else {
                return Err("agent tree manager closed".into());
            };
            let Some(session_id) = self.resolve_session_id() else {
                return Err("staged child session id unavailable".into());
            };
            let (session_ref, drain_lock) = {
                let handles = shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let Some(live) = handles.get(&session_id) else {
                    return Err("session runtime unavailable".into());
                };
                if live.runtime_gen != self.runtime_gen && session_id != shared.root_session_id {
                    return Err("stale session runtime".into());
                }
                (live.session_ref.clone(), Arc::clone(&live.drain_lock))
            };
            let _drain_guard = drain_lock.lock().await;
            park_optional_gate(&shared.drain_gate).await;

            #[cfg(test)]
            if !for_running_turn {
                if let Some(err) = shared
                    .inject_note_drain_error
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
                {
                    return Err(err);
                }
            }

            let envelopes = {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let Some(node) = state.nodes_by_session.get(&session_id) else {
                    return Err("agent node not found".into());
                };
                let pending = if !for_running_turn && turn_id.is_empty() {
                    node.inbox.pending_for_idle_non_wake_drain()
                } else {
                    node.inbox.pending_for_drain(for_running_turn, close_if_empty)
                };
                if pending.is_empty() {
                    return Ok(0);
                }
                if !for_running_turn {
                    state.touch_lru(&session_id);
                }
                pending
            };

            let mut committed_seqs = Vec::with_capacity(envelopes.len());
            for env in envelopes {
                match session_ref.append_agent_message(env.draft).await {
                    Ok(_) => committed_seqs.push(env.seq),
                    Err(err) => {
                        if !committed_seqs.is_empty() {
                            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                            if let Some(node) = state.nodes_by_session.get_mut(&session_id) {
                                node.inbox.commit_delivered(&committed_seqs);
                            }
                        }
                        return Err(err);
                    }
                }
            }

            let count = committed_seqs.len();
            {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(node) = state.nodes_by_session.get_mut(&session_id) {
                    node.inbox.commit_delivered(&committed_seqs);
                }
            }
            Ok(count)
        }

        fn on_sampling_submitted(&self, message_ids: &[String]) {
            self.record_observed_messages(message_ids);
        }

        fn on_messages_compacted(&self, message_ids: &[String]) {
            self.record_observed_messages(message_ids);
        }

        fn on_turn_finished_and_claim_next(
            &self,
            finished_turn_id: &str,
            outcome: &TurnOutcome,
            allow_chain: bool,
        ) -> Option<NextAgentTurn> {
            let shared = self.shared.upgrade()?;
            let session_id = self.resolve_session_id()?;

            if session_id == shared.root_session_id {
                let shutting_down = shared.fence.is_permanently_closed();
                let root_status = match outcome {
                    TurnOutcome::Error { message }
                        if message == SHUTDOWN_TURN_ERROR && shutting_down =>
                    {
                        AgentStatus::Interrupted
                    }
                    other => agent_status_from_turn_outcome(other),
                };
                let (should_flush, root_pin) = {
                    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(rt) = state.runtimes_by_session.get_mut(&session_id) {
                        rt.active_turn_id = None;
                    }
                    let has_pending = state
                        .nodes_by_session
                        .get_mut(&session_id)
                        .map(|node| {
                            node.status = root_status;
                            node.last_turn_id = Some(finished_turn_id.to_string());
                            node.inbox.has_any_pending()
                        })
                        .unwrap_or(false);
                    let open = state.admission_mode() == AdmissionMode::Open;
                    let pin = state
                        .runtimes_by_session
                        .get(&session_id)
                        .and_then(|rt| rt.try_pin_residency());
                    (!shutting_down && open && has_pending && pin.is_some(), pin)
                };
                if should_flush {
                    let shared_flush = Arc::clone(&shared);
                    shared.terminal_tasks.spawn(async move {
                        let _pin = root_pin;
                        let _ = shared_flush
                            .root_ref
                            .drain_agent_inbox(false, None, None, None)
                            .await;
                    });
                }
                return None;
            }

            let (partial_text, event_done) = {
                let handles = shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .get(&session_id)
                    .filter(|live| live.runtime_gen == self.runtime_gen)
                    .map(|live| (Arc::clone(&live.partial_text), Arc::clone(&live.event_done)))
                    .unwrap_or_else(|| {
                        (
                            Arc::new(Mutex::new(EventTurnState {
                                stream_closed: true,
                                ..Default::default()
                            })),
                            Arc::new(Notify::new()),
                        )
                    })
            };

            let (next, stopping_or_closed, claimed_record, should_emit_claim) = {
                let mut pending_initial = shared
                    .pending_initial_turns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if let Some(entry) = pending_initial.get_mut(&session_id) {
                    if entry.runtime_gen == self.runtime_gen && entry.turn_id == finished_turn_id {
                        entry.early_terminal = Some((outcome.clone(), allow_chain));
                        return None;
                    }
                }
                drop(pending_initial);

                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let next = state.finish_turn_and_claim_next(
                    &session_id,
                    finished_turn_id,
                    outcome,
                    allow_chain,
                );
                let mut should_emit_claim = false;
                let claimed_record = if next.is_some() {
                    state.nodes_by_session.get_mut(&session_id).and_then(|node| {
                        if !node.is_root() && node.status != AgentStatus::Shutdown {
                            node.updated_at = utc_now();
                            should_emit_claim = true;
                            node_to_record_v2(node, true).ok()
                        } else {
                            None
                        }
                    })
                } else {
                    if let Some(node) = state.nodes_by_session.get_mut(&session_id) {
                        node.resumable = node.session_path.is_some()
                            && node.status != AgentStatus::Shutdown
                            && node.reload_failure.is_none()
                            && !node.uninitialized_tombstone;
                    }
                    None
                };
                let stopping_or_closed = state.admission_mode() != AdmissionMode::Open
                    || shared.fence.is_closed()
                    || state
                        .runtimes_by_session
                        .get(&session_id)
                        .is_some_and(|rt| rt.stopping);
                (next, stopping_or_closed, claimed_record, should_emit_claim)
            };
            shared.turn_settled.notify_waiters();
            if let Some(rec) = claimed_record {
                let _ = shared.store.write_record_v2(&rec);
            }
            if should_emit_claim {
                emit_v2_subagent_updated(&shared, &session_id);
            }

            let shared_term = Arc::clone(&shared);
            let sid = session_id;
            let gen = self.runtime_gen;
            let turn_id = finished_turn_id.to_string();
            let outcome_owned = outcome.clone();
            shared.terminal_tasks.spawn(async move {
                if matches!(outcome_owned, TurnOutcome::Cancelled) {
                    let deadline = tokio::time::Instant::now() + CANCELLED_EVENT_FLUSH_WAIT;
                    loop {
                        let notified = event_done.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        let ready = {
                            let st = partial_text.lock().unwrap_or_else(|p| p.into_inner());
                            st.ended_turns.contains_key(&turn_id) || st.stream_closed
                        };
                        if ready {
                            break;
                        }
                        if tokio::time::timeout_at(deadline, notified).await.is_err() {
                            break;
                        }
                    }
                }
                let partial = {
                    let mut st = partial_text.lock().unwrap_or_else(|p| p.into_inner());
                    st.ended_turns
                        .remove(&turn_id)
                        .unwrap_or_else(|| st.stream_partial.clone())
                };
                let (turn_status, raw_body) =
                    turn_status_and_body_from_outcome(&outcome_owned, &partial, stopping_or_closed);
                route_turn_terminal_shared(
                    &shared_term,
                    &sid,
                    gen,
                    &turn_id,
                    turn_status,
                    raw_body,
                    false,
                )
                .await;
            });

            next
        }
    }

    impl AgentTreeManager {
        pub fn new(
            root: &SessionHandle,
            factory: ChildSessionFactory,
            boot: SubagentBootV2,
            config_resolver: Arc<dyn ChildConfigResolver>,
            config: AgentTreeManagerConfig,
        ) -> Self {
            let root_ref = root.session_ref();
            let root_session_id = root_ref.session_id().to_string();
            let mut tree_state =
                TreeState::new(root_session_id.clone(), config.max_resident_subagents);
            if let Some(root_node) = tree_state.nodes_by_session.get_mut(&root_session_id) {
                root_node.session_path = Some(root_ref.session_path().display().to_string());
            }
            for record in &boot.records {
                tree_state.nodes_by_session.insert(
                    record.session_id.clone(),
                    TreeNode::from_record_v2(record),
                );
                tree_state.path_to_session.insert(
                    record.canonical_path.clone(),
                    PathEntry::Committed(record.session_id.clone()),
                );
            }

            let root_taint = root_ref
                .caller_taint()
                .unwrap_or_else(|| Arc::new(CallerTaintSession::new(root_session_id.clone())));
            let mut live_handles = HashMap::new();
            live_handles.insert(
                root_session_id.clone(),
                LiveHandle {
                    runtime_gen: 1,
                    session_ref: root_ref.clone(),
                    handle: None,
                    drain_lock: Arc::new(tokio::sync::Mutex::new(())),
                    caller_taint: Some(root_taint),
                    partial_text: Arc::new(Mutex::new(EventTurnState::default())),
                    event_stop: CancellationToken::new(),
                    event_done: Arc::new(Notify::new()),
                    event_task: None,
                },
            );

            let user_checkpoint = Arc::new(SessionCheckpointTaint::new(root_ref.command_sender()));
            let taint_coordinator = CallerTaintCoordinator::new(
                Some(user_checkpoint),
                Arc::new(boot.store.clone()),
            );

            let live_root_policy = root_ref.live_root_policy();

            let shared = Arc::new(SharedTree {
                root_session_id,
                root_ref,
                tree: Arc::new(Mutex::new(tree_state)),
                fence: Arc::new(TreeAdmissionFence::new()),
                shutdown_cancel: CancellationToken::new(),
                terminal_tasks: TaskTracker::new(),
                turn_settled: Arc::new(Notify::new()),
                store: boot.store,
                factory,
                config_resolver,
                role_catalog: config.role_catalog,
                default_thinking_level: config.default_thinking_level,
                wait_bounds: config.wait_bounds,
                origins: config.origins,
                taint_coordinator,
                live_handles: Mutex::new(live_handles),
                pending_initial_turns: Mutex::new(HashMap::new()),
                live_root_policy,
                child_control_factory: Mutex::new(None),
                test_gate: Mutex::new(None),
                drain_gate: Mutex::new(None),
                terminal_route_gate: Mutex::new(None),
                #[cfg(test)]
                pending_check_gate: Mutex::new(None),
                #[cfg(test)]
                rollback_taint_gate: Mutex::new(None),
                #[cfg(test)]
                interrupt_gate: Mutex::new(None),
                #[cfg(test)]
                inject_note_drain_error: Mutex::new(None),
                wait_hooks: Mutex::new(WaitTestHooks::default()),
            });

            let weak_shared = Arc::downgrade(&shared);
            *root
                .hub()
                .prompt_started
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(move |prompt_id: &str| {
                if let Some(shared) = weak_shared.upgrade() {
                    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    let root_id = state.root_session_id().to_string();
                    if let Some(node) = state.nodes_by_session.get_mut(&root_id) {
                        node.status = AgentStatus::Running;
                    }
                    if let Some(rt) = state.runtimes_by_session.get_mut(&root_id) {
                        rt.active_turn_id = Some(prompt_id.to_string());
                    }
                }
            }));

            let weak_end = Arc::downgrade(&shared);
            *root
                .hub()
                .turn_ended
                .lock()
                .unwrap_or_else(|p| p.into_inner()) =
                Some(Arc::new(move |turn_id: &str, outcome: &TurnOutcome| {
                    if let Some(shared) = weak_end.upgrade() {
                        update_root_status_on_turn_end(&shared, turn_id, outcome);
                    }
                }));

            if let Some(rewind) = root.rewind_state() {
                let probe_shared = Arc::downgrade(&shared);
                rewind.set_open_agents_probe(Arc::new(move || {
                    probe_shared.upgrade().is_some_and(|s| {
                        s.tree
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .has_open_agents()
                    })
                }));
                let close_shared = Arc::downgrade(&shared);
                let cancel_shared = Arc::downgrade(&shared);
                let rewind_scope = Arc::new(Mutex::new(None::<TreeBarrierScope>));
                let close_scope = Arc::clone(&rewind_scope);
                let restore_scope = Arc::clone(&rewind_scope);
                rewind.set_admission(Some(RewindAdmission {
                    close: Arc::new(move || {
                        if let Some(s) = close_shared.upgrade() {
                            let mut slot = close_scope.lock().unwrap_or_else(|p| p.into_inner());
                            if slot.is_none() {
                                *slot = Some(TreeBarrierScope::enter(&s));
                            }
                        }
                    }),
                    restore: Arc::new(move || {
                        let _ = restore_scope
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take();
                    }),
                    cancel_uncommitted: Arc::new(move || {
                        let s = cancel_shared.upgrade();
                        Box::pin(async move {
                            let Some(s) = s else {
                                return Ok(());
                            };
                            // Actively wake and cancel any uncommitted in-flight ops holding a barrier/fence token.
                            s.fence.cancel_barriers();
                            let settled = tokio::time::timeout(Duration::from_secs(5), async {
                                s.fence.wait().await;
                                loop {
                                    let uncommitted = {
                                        let state =
                                            s.tree.lock().unwrap_or_else(|p| p.into_inner());
                                        state.reserved_slots() > 0
                                            || state
                                                .path_to_session
                                                .values()
                                                .any(|e| matches!(e, PathEntry::ReservedPlaceholder))
                                    };
                                    if !uncommitted {
                                        return;
                                    }
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                            })
                            .await;
                            match settled {
                                Ok(()) => Ok(()),
                                Err(_) => Err("in-flight subagent attempt did not finish".into()),
                            }
                        })
                    }),
                }));
            }

            let manager = Self { shared };
            root.cleanup_coordinator().bind_manager(manager.clone());
            manager
        }

        pub fn with_child_control_factory<F>(self, factory: F) -> Self
        where
            F: Fn(&str) -> Arc<dyn AgentControl> + Send + Sync + 'static,
        {
            *self
                .shared
                .child_control_factory
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(factory));
            self
        }

        pub fn drainer_for_session(&self, session_id: &str) -> Arc<dyn AgentInboxDrainer> {
            let runtime_gen = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .runtimes_by_session
                    .get(session_id)
                    .map(|rt| rt.runtime_gen)
                    .unwrap_or(1)
            };
            NodeInboxDrainer::for_session(&self.shared, session_id.to_string(), runtime_gen)
        }

        pub fn caller_taint_for_session(&self, session_id: &str) -> Option<Arc<CallerTaintSession>> {
            self.shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(session_id)
                .and_then(|live| live.caller_taint.clone())
        }

        pub fn set_test_gate(&self, gate: Option<SpawnTestGate>) {
            *self
                .shared
                .test_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = gate;
        }

        pub fn set_drain_gate(&self, gate: Option<SpawnTestGate>) {
            *self
                .shared
                .drain_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = gate;
        }

        pub fn set_terminal_route_gate(&self, gate: Option<SpawnTestGate>) {
            *self
                .shared
                .terminal_route_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = gate;
        }

        #[cfg(test)]
        pub fn set_pending_check_gate(&self, gate: Option<SpawnTestGate>) {
            *self
                .shared
                .pending_check_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = gate;
        }

        #[cfg(test)]
        pub fn set_rollback_taint_gate(&self, gate: Option<SpawnTestGate>) {
            *self
                .shared
                .rollback_taint_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = gate;
        }

        #[cfg(test)]
        pub fn set_interrupt_test_gate(&self, gate: Option<SpawnTestGate>) {
            *self
                .shared
                .interrupt_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = gate;
        }

        #[cfg(test)]
        pub fn set_inject_note_drain_error(&self, err: Option<String>) {
            *self
                .shared
                .inject_note_drain_error
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = err;
        }

        #[cfg(test)]
        pub fn sampled_before_push_len(&self, session_id: &str) -> usize {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .nodes_by_session
                .get(session_id)
                .map(|node| node.sampled_before_push.len())
                .unwrap_or(0)
        }

        #[cfg(test)]
        pub fn in_flight_delivery_count(&self, session_id: &str) -> usize {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .nodes_by_session
                .get(session_id)
                .map(|node| node.in_flight_delivery_count)
                .unwrap_or(0)
        }

        #[cfg(test)]
        pub fn has_pending_early_terminal(&self, session_id: &str) -> bool {
            self.shared
                .pending_initial_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(session_id)
                .is_some_and(|entry| entry.early_terminal.is_some())
        }

        pub fn set_wait_hooks(&self, hooks: WaitTestHooks) {
            *self
                .shared
                .wait_hooks
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = hooks;
        }

        pub fn store(&self) -> &SubagentStore {
            &self.shared.store
        }

        pub fn store_directory(&self) -> &std::path::Path {
            self.shared.store.directory()
        }

        pub fn root_session_id(&self) -> &str {
            &self.shared.root_session_id
        }

        pub fn root_control(&self) -> Arc<AgentControlView> {
            control_view::root_control(self)
        }

        pub fn child_control_for(
            &self,
            caller_session_id: impl Into<String>,
            caller_path: AgentPath,
        ) -> Arc<AgentControlView> {
            control_view::child_control_for(self, caller_session_id, caller_path)
        }

        pub fn control_for_session(
            &self,
            caller_session_id: &str,
        ) -> Result<Arc<AgentControlView>, SubagentError> {
            let path_str = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .nodes_by_session
                    .get(caller_session_id)
                    .map(|n| n.canonical_path.clone())
                    .ok_or(SubagentError::NotFound)?
            };
            let parsed = AgentPath::parse_absolute(&path_str)
                .map_err(|err| SubagentError::InvalidArguments(err.to_string()))?;
            Ok(self.child_control_for(caller_session_id, parsed))
        }

        pub fn has_open_agents(&self) -> bool {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .has_open_agents()
        }

        #[cfg(test)]
        pub fn set_child_shutdown_test_hold(
            &self,
            session_id: &str,
            hold: Option<crate::session::ShutdownTestHold>,
        ) {
            let handles = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(live) = handles.get(session_id) {
                if let Some(ref handle) = live.handle {
                    handle.set_shutdown_test_hold(hold);
                }
            }
        }

        #[cfg(test)]
        pub fn set_child_taint_test_hold(
            &self,
            session_id: &str,
            hold: Option<crate::session::SubagentTaintTestHold>,
        ) {
            let handles = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(live) = handles.get(session_id) {
                if let Some(ref handle) = live.handle {
                    handle.set_subagent_taint_test_hold(hold);
                }
            }
        }

        #[cfg(test)]
        pub fn mark_node_shutdown_for_test(&self, session_id: &str) {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(node) = state.nodes_by_session.get_mut(session_id) {
                node.status = AgentStatus::Shutdown;
            }
        }

        #[cfg(test)]
        pub fn pending_initial_turns_empty_for_test(&self) -> bool {
            self.shared
                .pending_initial_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty()
        }

        #[cfg(test)]
        pub fn live_handle_sids_for_test(&self) -> Vec<String> {
            self.shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .keys()
                .cloned()
                .collect()
        }

        #[cfg(test)]
        pub fn first_early_terminal_sid_for_test(&self) -> Option<String> {
            self.shared
                .pending_initial_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .find(|(_, e)| e.early_terminal.is_some())
                .map(|(sid, _)| sid.clone())
        }

        #[cfg(test)]
        pub fn enqueue_followup_raw_for_test(&self, sid: &str, draft: protocol::AgentMessageDraft) {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(node) = state.nodes_by_session.get_mut(sid) {
                node.inbox
                    .enqueue(draft, super::super::inbox::DeliveryTiming::Queue);
            }
        }

        #[cfg(test)]
        pub fn last_turn_message_for_test(&self, sid: &str) -> Option<String> {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .nodes_by_session
                .get(sid)
                .and_then(|n| n.last_turn_message.clone())
        }

        #[cfg(test)]
        pub fn set_undelivered_reason_and_persist_for_test(
            &self,
            sid: &str,
            reason: Option<String>,
        ) {
            let rec = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let node = state
                    .nodes_by_session
                    .get_mut(sid)
                    .expect("target node exists");
                node.undelivered_result_reason = reason;
                node_to_record_v2(node, true).expect("serialize v2 record")
            };
            self.shared
                .store
                .write_record_v2(&rec)
                .expect("persist v2 record");
        }

        #[cfg(test)]
        pub async fn reload_boot_and_node_for_test(
            &self,
            sid: &str,
        ) -> (Option<String>, Option<String>) {
            let root_path = self.shared.root_ref.session_path().to_path_buf();
            let boot = SubagentBootV2::load(root_path, self.shared.config_resolver.as_ref())
                .await
                .expect("boot load");
            let loaded_rec = boot
                .records
                .iter()
                .find(|r| r.session_id == sid)
                .expect("reloaded worker record");
            let rec_reason = loaded_rec.undelivered_result_reason.clone();
            let restored = TreeNode::from_record_v2(loaded_rec);
            (rec_reason, restored.undelivered_result_reason)
        }

        pub fn set_child_inject_test_pause(
            &self,
            session_id: &str,
            pause: Option<crate::session::InjectTestPause>,
        ) {
            let handles = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(live) = handles.get(session_id) {
                if let Some(ref handle) = live.handle {
                    handle.set_inject_test_pause(pause);
                }
            }
        }

        #[cfg(test)]
        pub fn pin_residency_for_test(&self, session_id: &str) -> Option<OwnedRwLockReadGuard<()>> {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state
                .runtimes_by_session
                .get(session_id)
                .and_then(|rt| rt.try_pin_residency())
        }

        #[cfg(test)]
        pub fn last_used_seq_for_test(&self, session_id: &str) -> Option<u64> {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .nodes_by_session
                .get(session_id)
                .map(|n| n.last_used_seq)
        }

        #[cfg(test)]
        pub fn set_session_path_for_test(&self, session_id: &str, path: Option<String>) {
            if let Some(node) = self
                .shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .nodes_by_session
                .get_mut(session_id)
            {
                node.session_path = path;
            }
        }

        #[cfg(test)]
        pub fn insert_fake_resident_for_list_test(&self, sid: String, path: String, task_name: String, gen: u64) {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let mut node = TreeNode::new_child(
                self.shared.root_session_id.clone(),
                sid.clone(),
                self.shared.root_session_id.clone(),
                path.clone(),
                task_name,
                "default".to_string(),
                ForkTurns::None,
                tools::ToolScope::All,
            );
            node.status = AgentStatus::Completed;
            state.nodes_by_session.insert(sid.clone(), node);
            state.path_to_session.insert(path, PathEntry::Committed(sid.clone()));
            state.runtimes_by_session.insert(sid, ResidentRuntime::new(gen));
        }

        #[cfg(test)]
        pub fn remove_fake_resident_for_list_test(&self, sid: &str, path: &str) {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state.nodes_by_session.remove(sid);
            state.path_to_session.remove(path);
            state.runtimes_by_session.remove(sid);
        }

        #[cfg(test)]
        pub fn purge_dead_child_runtime_for_test(&self, session_id: &str, expected_gen: u64) {
            purge_dead_child_runtime(&self.shared, session_id, expected_gen);
        }

        #[cfg(test)]
        pub fn runtime_gen_for_test(&self, session_id: &str) -> Option<u64> {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .runtimes_by_session
                .get(session_id)
                .map(|rt| rt.runtime_gen)
        }

        #[cfg(test)]
        pub fn turn_settled_notify_for_test(&self) -> Arc<Notify> {
            Arc::clone(&self.shared.turn_settled)
        }

        #[cfg(test)]
        pub fn child_event_done_for_test(&self, session_id: &str) -> Option<Arc<Notify>> {
            self.shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(session_id)
                .map(|live| Arc::clone(&live.event_done))
        }

        #[cfg(test)]
        pub fn simulate_sampling_submitted_for_test(
            &self,
            session_id: &str,
            message_ids: &[String],
        ) {
            let runtime_gen = self.runtime_gen_for_test(session_id).unwrap_or(0);
            let drainer = NodeInboxDrainer {
                shared: Arc::downgrade(&self.shared),
                session_id: Some(session_id.to_string()),
                staged_slot: None,
                runtime_gen,
            };
            drainer.on_sampling_submitted(message_ids);
        }

        #[cfg(test)]
        pub fn simulate_messages_compacted_for_test(
            &self,
            session_id: &str,
            message_ids: &[String],
        ) {
            let runtime_gen = self.runtime_gen_for_test(session_id).unwrap_or(0);
            let drainer = NodeInboxDrainer {
                shared: Arc::downgrade(&self.shared),
                session_id: Some(session_id.to_string()),
                staged_slot: None,
                runtime_gen,
            };
            drainer.on_messages_compacted(message_ids);
        }

        #[cfg(test)]
        pub fn set_active_turn_id_for_test(&self, session_id: &str, turn_id: Option<String>) {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(rt) = state.runtimes_by_session.get_mut(session_id) {
                rt.active_turn_id = turn_id.clone();
            }
            if let Some(node) = state.nodes_by_session.get_mut(session_id) {
                if turn_id.is_some() {
                    node.status = AgentStatus::Running;
                }
            }
        }

        #[cfg(test)]
        pub fn has_live_handle_for_test(&self, session_id: &str) -> bool {
            self.shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(session_id)
        }

        #[cfg(test)]
        pub fn remove_live_handle_for_test(&self, session_id: &str) -> Option<SessionHandle> {
            let mut handles = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            handles.remove(session_id).and_then(|live| {
                live.event_stop.cancel();
                if let Some(task) = live.event_task {
                    task.abort();
                }
                live.handle
            })
        }

        #[cfg(test)]
        pub async fn ensure_resident_and_pinned_for_test(
            &self,
            target_sid: &str,
            cancel: &CancellationToken,
        ) -> Result<(OwnedRwLockReadGuard<()>, u64), SubagentError> {
            let (fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;
            let reload_lock = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .nodes_by_session
                    .get(target_sid)
                    .map(|n| Arc::clone(&n.reload_lock))
                    .ok_or(SubagentError::NotFound)?
            };
            self.ensure_resident_and_pinned(
                None,
                target_sid,
                &reload_lock,
                &fence_token,
                cancel,
                &barrier_cancel,
            )
            .await
        }

        pub fn resident_subagent_count(&self) -> usize {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .resident_subagent_count()
        }

        pub fn reserved_slots(&self) -> usize {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .reserved_slots()
        }

        pub fn resolve_target(
            &self,
            caller_session_id: &str,
            raw_target: &str,
        ) -> Result<String, SubagentError> {
            self.shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .resolve_target(caller_session_id, raw_target)
        }

        pub fn snapshot(&self, session_id: &str) -> Option<AgentSnapshotV2> {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let node = state.nodes_by_session.get(session_id)?;
            let resident = state.runtimes_by_session.contains_key(session_id);
            Some(node.to_snapshot_v2(resident))
        }

        pub fn pending_inbox_len(&self, session_id: &str) -> usize {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state
                .nodes_by_session
                .get(session_id)
                .map(|node| node.inbox.pending_envelopes().len())
                .unwrap_or(0)
        }

        #[cfg(test)]
        pub fn mark_node_unresumable_for_test(
            &self,
            session_id: &str,
            status: AgentStatus,
            failure: Option<ReloadConfigError>,
        ) {
            let record = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.unload_runtime(session_id);
                let Some(node) = state.nodes_by_session.get_mut(session_id) else {
                    return;
                };
                node.status = status;
                node.resumable = false;
                node.reload_failure = failure;
                node.updated_at = utc_now();
                node_to_record_v2(node, false).ok()
            };
            self.shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(session_id);
            if let Some(rec) = record {
                let _ = self.shared.store.write_record_v2(&rec);
            }
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn spawn_agent(
            &self,
            caller_session_id: &str,
            task_name: &str,
            message: String,
            agent_type: Option<&str>,
            fork_turns: ForkTurns,
            model: Option<&str>,
            reasoning_effort: Option<&str>,
            caller_turn_id: Option<&str>,
            caller_call_id: &str,
            cancel: &CancellationToken,
        ) -> Result<AgentSpawnResult, SubagentError> {
            AgentPath::validate_task_name(task_name)
                .map_err(|err| SubagentError::InvalidArguments(err.to_string()))?;
            validate_message_text(&message)?;
            validate_call_id(caller_call_id)?;
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }

            let (fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;
            let op_key = IdempotencyKey::new(caller_session_id, caller_call_id);
            let op_fp = OpFingerprint::spawn(
                caller_session_id,
                task_name,
                &message,
                agent_type,
                fork_turns,
                model,
                reasoning_effort,
            );
            let op_guard = match TreeState::begin_op(&self.shared.tree, op_key, op_fp)? {
                OpAdmission::Accepted(CachedOpResult::Spawn(res)) => return Ok(res),
                OpAdmission::Accepted(_) => {
                    return Err(SubagentError::InvalidArguments(
                        "idempotency key reused with mismatched operation kind".into(),
                    ))
                }
                OpAdmission::Waiter(mut waiter) => {
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                        _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                        _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                        res = waiter.wait() => res?,
                    };
                    return match result {
                        CachedOpResult::Spawn(res) => Ok(res),
                        _ => Err(SubagentError::InvalidArguments(
                            "idempotency key reused with mismatched operation kind".into(),
                        )),
                    };
                }
                OpAdmission::Owner(guard) => guard,
            };

            let role = match fork::resolve_role(&self.shared.role_catalog, agent_type) {
                Ok(role) => role,
                Err(err) => {
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let caller_res: Result<(SessionRef, String, Option<Arc<CallerTaintSession>>), SubagentError> = (|| {
                let caller_path = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    ensure_open(&state)?;
                    let caller_node = state
                        .nodes_by_session
                        .get(caller_session_id)
                        .ok_or(SubagentError::NotFound)?;
                    if caller_node.status == AgentStatus::Shutdown {
                        return Err(SubagentError::ShuttingDown);
                    }
                    if !caller_node.is_root()
                        && caller_node
                            .creation_config
                            .as_ref()
                            .is_some_and(|cfg| !cfg.can_delegate)
                    {
                        return Err(SubagentError::InvalidArguments(
                            "caller agent role is not permitted to spawn subagents".into(),
                        ));
                    }
                    caller_node.canonical_path.clone()
                };

                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let live = handles.get(caller_session_id).ok_or_else(|| {
                    SubagentError::Runtime("caller session is not resident".into())
                })?;
                Ok((
                    live.session_ref.clone(),
                    caller_path,
                    live.caller_taint.clone(),
                ))
            })();

            let (caller_ref, caller_path, caller_taint_session) = match caller_res {
                Ok(v) => v,
                Err(err) => {
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let path_guard =
                match TreeState::reserve_path(&self.shared.tree, caller_session_id, task_name) {
                    Ok(guard) => guard,
                    Err(err) => {
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                };
            let canonical_path = path_guard.canonical_path().to_string();

            let fork_snap = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    drop(path_guard);
                    op_guard.rollback(SubagentError::Cancelled);
                    return Err(SubagentError::Cancelled);
                }
                _ = barrier_cancel.cancelled() => {
                    drop(path_guard);
                    op_guard.rollback(SubagentError::ShuttingDown);
                    return Err(SubagentError::ShuttingDown);
                }
                _ = self.shared.shutdown_cancel.cancelled() => {
                    drop(path_guard);
                    op_guard.rollback(SubagentError::ShuttingDown);
                    return Err(SubagentError::ShuttingDown);
                }
                res = caller_ref.snapshot_for_fork() => match res {
                    Ok(snap) => snap,
                    Err(msg) => {
                        let err = SubagentError::Runtime(msg);
                        drop(path_guard);
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                }
            };

            if let Err(err) = fork::resolve_child_route_and_effort(
                &fork_snap.child_config.route,
                fork_snap.child_config.thinking_level,
                &fork_snap.child_config.routes,
                &role,
                fork_turns,
                model,
                reasoning_effort,
                self.shared.default_thinking_level,
            ) {
                drop(path_guard);
                op_guard.rollback(err.clone());
                return Err(err);
            }

            let spawn_excluded = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.collect_ancestors_and_self(&[caller_session_id])
            };
            let slot_guard = match reserve_residency_slot_with_eviction(
                &self.shared,
                &spawn_excluded,
                cancel,
                &barrier_cancel,
            )
            .await
            {
                Ok(slot) => slot,
                Err(err) => {
                    drop(path_guard);
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let exec_permit = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                match state.acquire_execution_permit() {
                    Ok(permit) => Arc::new(permit),
                    Err(err) => {
                        drop(state);
                        drop(slot_guard);
                        drop(path_guard);
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                }
            };

            if let Err(err) = self
                .pause_gate(SpawnPause::BeforeTaint, cancel, &barrier_cancel)
                .await
            {
                drop(exec_permit);
                drop(slot_guard);
                drop(path_guard);
                op_guard.rollback(err.clone());
                return Err(err);
            }

            let origin = resolve_caller_origin(
                &self.shared,
                caller_session_id,
                caller_turn_id,
                caller_call_id,
                caller_taint_session.as_ref(),
            );
            let taint_guard = match self
                .shared
                .taint_coordinator
                .begin_effect(&origin, TurnEffectKind::SpawnAgent)
                .await
            {
                Ok(guard) => guard,
                Err(msg) => {
                    let err = SubagentError::Runtime(msg);
                    drop(exec_permit);
                    drop(slot_guard);
                    drop(path_guard);
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let child_handle_slot = Arc::new(Mutex::new(None));
            let staged_slot = Arc::new(Mutex::new(None));
            let mut pending = PendingSpawnGuard::new(
                fence_token,
                &self.shared,
                op_guard,
                path_guard,
                slot_guard,
                Arc::clone(&exec_permit),
                taint_guard,
                Arc::clone(&child_handle_slot),
                Arc::clone(&staged_slot),
            );

            let runtime_gen = self
                .shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .allocate_runtime_gen();
            let waiting_counter = Arc::new(AtomicUsize::new(0));
            let node_drainer =
                NodeInboxDrainer::for_staged(&self.shared, Arc::clone(&staged_slot), runtime_gen);
            let live_root_policy = self
                .shared
                .live_root_policy
                .clone()
                .or_else(|| self.shared.root_ref.live_root_policy());
            let custom_control = self
                .shared
                .child_control_factory
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .map(|mk| mk(&canonical_path));
            let default_control_slot = if custom_control.is_none() {
                Some(AgentControlSlot::new())
            } else {
                None
            };
            let child_control_slot = custom_control.or_else(|| {
                default_control_slot
                    .as_ref()
                    .map(|slot| Arc::clone(slot) as Arc<dyn AgentControl>)
            });

            let req = V2SpawnRequest {
                parent_config: fork_snap.child_config,
                parent_origins: fork_snap.origins,
                parent_items: fork_snap.items,
                parent_is_mid_turn: fork_snap.is_mid_turn,
                parent_session_path: fork_snap.session_path,
                parent_session_id: caller_session_id.to_string(),
                parent_path: caller_path.clone(),
                root_session_id: self.shared.root_session_id.clone(),
                agent_path: canonical_path.clone(),
                initial_task: message.clone(),
                agent_type: agent_type.map(ToString::to_string),
                fork_turns,
                model: model.map(ToString::to_string),
                reasoning_effort: reasoning_effort.map(ToString::to_string),
                role_catalog: self.shared.role_catalog.clone(),
                default_thinking_level: self.shared.default_thinking_level,
                live_root_policy,
                caller_taint: None,
                inbox_drainer: Some(node_drainer),
                waiting_counter: Some(Arc::clone(&waiting_counter)),
                child_control_slot,
            };

            let created = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                res = self.shared.factory.create_tracked_v2(
                    req,
                    Arc::clone(&child_handle_slot),
                    Some(Arc::clone(&staged_slot)),
                ) => res,
            };
            let spawned = match created {
                Ok(spawned) => spawned,
                Err(err) => {
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
            };

            let child_handle = child_handle_slot
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            let Some(child_handle) = child_handle else {
                let err = SubagentError::Runtime("child session handle missing".into());
                pending.rollback_now(err.clone()).await;
                return Err(err);
            };
            let child_session_id = spawned.artifacts.session_id.clone();
            if let Some(ref slot) = default_control_slot {
                let bind_res: Result<(), SubagentError> = AgentPath::parse_absolute(&canonical_path)
                    .map_err(|err| SubagentError::InvalidArguments(err.to_string()))
                    .and_then(|parsed_path| {
                        slot.bind(control_view::child_control_for(
                            self,
                            child_session_id.clone(),
                            parsed_path,
                        ))
                    });
                if let Err(err) = bind_res {
                    pending.owned_handle = Some(child_handle);
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
            }
            let child_ref = child_handle.session_ref();
            let child_cmd_tx = child_handle.command_sender();
            let child_taint = child_handle.caller_taint();
            let child_events = match child_handle.subscribe() {
                Ok(rx) => rx,
                Err(_) => {
                    pending.owned_handle = Some(child_handle);
                    let err = SubagentError::Runtime("child events unavailable".into());
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
            };

            let now = utc_now();
            let mut node = TreeNode::new_child(
                self.shared.root_session_id.clone(),
                child_session_id.clone(),
                caller_session_id.to_string(),
                canonical_path.clone(),
                task_name.to_string(),
                spawned.config.role.name.clone(),
                fork_turns,
                spawned.config.effective_tool_scope.clone(),
            );
            node.creation_config = Some(spawned.config.reload_spec.clone());
            node.session_path = Some(spawned.artifacts.session_path.display().to_string());
            node.task_line = task_line_from(&message);
            node.created_at = now.clone();
            node.updated_at = now;

            let initial_msg_id = uuid::Uuid::now_v7().to_string();
            let turn_id = uuid::Uuid::now_v7().to_string();
            let initial_draft = AgentMessageDraft {
                message_id: initial_msg_id.clone(),
                sender_session_id: caller_session_id.to_string(),
                sender_path: caller_path.clone(),
                recipient_session_id: child_session_id.clone(),
                recipient_path: canonical_path.clone(),
                kind: AgentMessageKind::Followup,
                turn_id: Some(turn_id.clone()),
                status: None,
                body: message,
                truncated: false,
            };
            let inbox_seq = node.inbox.enqueue(initial_draft, DeliveryTiming::Queue);
            node.activity_log.push(
                Some(inbox_seq),
                Some(initial_msg_id.clone()),
                caller_path,
                AgentMessageKind::Followup,
                Some(turn_id.clone()),
                "initial task",
            );
            let pending_record = match node_to_record_v2(&mut node, false) {
                Ok(rec) => rec,
                Err(err) => {
                    pending.owned_handle = Some(child_handle);
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
            };
            if let Err(err) = self.shared.store.write_record_v2(&pending_record) {
                pending.owned_handle = Some(child_handle);
                pending.rollback_now(err.clone()).await;
                return Err(err);
            }

            let partial_text = Arc::new(Mutex::new(EventTurnState::default()));
            let event_stop = CancellationToken::new();
            let event_done = Arc::new(Notify::new());
            let event_task = spawn_child_event_task(
                Arc::clone(&self.shared),
                child_session_id.clone(),
                runtime_gen,
                child_events,
                Arc::clone(&partial_text),
                event_stop.clone(),
                Arc::clone(&event_done),
            );

            pending.inserted_node_sid = Some(child_session_id.clone());
            {
                let mut live = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                live.insert(
                    child_session_id.clone(),
                    LiveHandle {
                        runtime_gen,
                        session_ref: child_ref,
                        handle: Some(child_handle),
                        drain_lock: Arc::new(tokio::sync::Mutex::new(())),
                        caller_taint: child_taint,
                        partial_text,
                        event_stop,
                        event_done,
                        event_task: Some(event_task),
                    },
                );
            }
            {
                let mut pending_init = self
                    .shared
                    .pending_initial_turns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                pending_init.insert(
                    child_session_id.clone(),
                    PendingInitialTurn {
                        runtime_gen,
                        turn_id: turn_id.clone(),
                        early_terminal: None,
                    },
                );
            }
            let caller_shutting_down = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let shutting_down = state.admission_mode() != AdmissionMode::Open
                    || state
                        .nodes_by_session
                        .get(caller_session_id)
                        .is_some_and(|n| n.status == AgentStatus::Shutdown);
                if !shutting_down {
                    state.nodes_by_session.insert(child_session_id.clone(), node);
                }
                shutting_down
            };
            if caller_shutting_down {
                pending.rollback_now(SubagentError::ShuttingDown).await;
                return Err(SubagentError::ShuttingDown);
            }

            let (accept_tx, accept_rx) = oneshot::channel();
            if child_cmd_tx
                .send(SessionCommand::DrainAgentInbox {
                    wake_if_idle: true,
                    turn_id: Some(turn_id.clone()),
                    origin_message_id: Some(initial_msg_id.clone()),
                    execution_permit: Some(Arc::clone(&exec_permit) as Arc<dyn Any + Send + Sync>),
                    accept: accept_tx,
                })
                .is_err()
            {
                let err = SubagentError::Runtime("session actor closed".into());
                pending.rollback_now(err.clone()).await;
                return Err(err);
            }
            let ctx = AcceptedSpawnContext {
                child_session_id: child_session_id.clone(),
                runtime_gen,
                turn_id: turn_id.clone(),
                initial_msg_id,
                caller_session_id: caller_session_id.to_string(),
                waiting_counter,
                canonical_path,
            };
            pending.set_accept_pending(accept_rx, ctx.clone());

            if let Err(err) = self
                .pause_gate(SpawnPause::BeforeAcceptObserve, cancel, &barrier_cancel)
                .await
            {
                if matches!(pending.probe_accept(true), AcceptProbeVerdict::Accepted) {
                    return self
                        .finalize_spawn_commit(pending, ctx, Some(err))
                        .await;
                }
                pending.rollback_now(err.clone()).await;
                return Err(err);
            }

            let accept_outcome = {
                let Some(rx) = pending.accept_rx_mut() else {
                    unreachable!("accept receiver staged in PendingSpawnGuard");
                };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                    _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                    _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                    res = tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, rx) => Ok(res),
                }
            };
            let post_accept_err = match accept_outcome {
                Ok(Ok(Ok(Ok(_admitted)))) => {
                    pending.accept_state = AcceptRxState::ConsumedAccepted;
                    None
                }
                Ok(Ok(Ok(Err(msg)))) => {
                    let err = SubagentError::Runtime(msg);
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
                Ok(Ok(Err(_))) => {
                    let err = SubagentError::Runtime("session actor closed".into());
                    pending.rollback_now(err.clone()).await;
                    return Err(err);
                }
                Ok(Err(_)) => {
                    let err = SubagentError::Runtime("timed out waiting for child accept".into());
                    if matches!(pending.probe_accept(true), AcceptProbeVerdict::Accepted) {
                        Some(err)
                    } else {
                        pending.rollback_now(err.clone()).await;
                        return Err(err);
                    }
                }
                Err(cancel_err) => {
                    if matches!(pending.probe_accept(true), AcceptProbeVerdict::Accepted) {
                        Some(cancel_err)
                    } else {
                        pending.rollback_now(cancel_err.clone()).await;
                        return Err(cancel_err);
                    }
                }
            };

            self.finalize_spawn_commit(pending, ctx, post_accept_err)
                .await
        }

        async fn finalize_spawn_commit(
            &self,
            mut pending: PendingSpawnGuard,
            ctx: AcceptedSpawnContext,
            post_accept_err: Option<SubagentError>,
        ) -> Result<AgentSpawnResult, SubagentError> {
            pending.accepted_before_commit = true;
            self.park_gate_uninterruptible(SpawnPause::AfterAcceptBeforeCommit)
                .await;

            let pre_commit_shutting_down = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.admission_mode() == AdmissionMode::Closed
                    || state
                        .nodes_by_session
                        .get(&ctx.caller_session_id)
                        .is_some_and(|n| n.status == AgentStatus::Shutdown)
            };
            if pre_commit_shutting_down {
                pending.rollback_now(SubagentError::ShuttingDown).await;
                return Err(SubagentError::ShuttingDown);
            }

            let parts = pending.take_parts();
            pending.disarm();
            let shared = Arc::clone(&self.shared);
            let commit_handle = tokio::spawn(async move {
                commit_accepted_spawn_parts(shared, parts, ctx).await
            });
            let result = match commit_handle.await {
                Ok(res) => res?,
                Err(err) => {
                    return Err(SubagentError::Runtime(format!(
                        "spawn commit task failed: {err}"
                    )));
                }
            };

            match post_accept_err {
                Some(err) => Err(err),
                None => Ok(result),
            }
        }

        #[allow(clippy::too_many_arguments)]
        pub async fn send_agent_message(
            &self,
            caller_session_id: &str,
            target: &str,
            mode: AgentMessageMode,
            message: String,
            caller_turn_id: Option<&str>,
            caller_call_id: &str,
            cancel: &CancellationToken,
        ) -> Result<AgentSendResult, SubagentError> {
            match AgentPath::root().resolve(target) {
                Ok(_) => {}
                Err(PathError::NonPathId) => return Err(SubagentError::NotFound),
                Err(PathError::InvalidPath(detail)) => {
                    return Err(SubagentError::InvalidArguments(detail))
                }
            }
            validate_message_text(&message)?;
            validate_call_id(caller_call_id)?;
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }

            let (fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;
            let op_key = IdempotencyKey::new(caller_session_id, caller_call_id);
            let op_fp = OpFingerprint::send(caller_session_id, target, mode, &message);
            let op_guard = match TreeState::begin_op(&self.shared.tree, op_key, op_fp)? {
                OpAdmission::Accepted(CachedOpResult::Send(res)) => return Ok(res),
                OpAdmission::Accepted(_) => {
                    return Err(SubagentError::InvalidArguments(
                        "idempotency key reused with mismatched operation kind".into(),
                    ))
                }
                OpAdmission::Waiter(mut waiter) => {
                    let result = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                        _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                        _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                        res = waiter.wait() => res?,
                    };
                    return match result {
                        CachedOpResult::Send(res) => Ok(res),
                        _ => Err(SubagentError::InvalidArguments(
                            "idempotency key reused with mismatched operation kind".into(),
                        )),
                    };
                }
                OpAdmission::Owner(guard) => guard,
            };

            let target_res: Result<(String, String, String, bool, Arc<tokio::sync::Mutex<()>>), SubagentError> = (|| {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let sender_path = state
                    .nodes_by_session
                    .get(caller_session_id)
                    .ok_or(SubagentError::NotFound)?
                    .canonical_path
                    .clone();
                let target_sid = state.resolve_target(caller_session_id, target)?;
                let target_node = state
                    .nodes_by_session
                    .get(&target_sid)
                    .ok_or(SubagentError::NotFound)?;
                let is_root = target_node.is_root();
                if is_root && mode != AgentMessageMode::Note {
                    return Err(SubagentError::InvalidArguments(
                        "follow-up tasks cannot target /root; only mode='note' is allowed".into(),
                    ));
                }
                if !is_root {
                    validate_non_root_send_eligible(&state, target_node)?;
                }
                Ok((
                    target_sid,
                    sender_path,
                    target_node.canonical_path.clone(),
                    is_root,
                    Arc::clone(&target_node.reload_lock),
                ))
            })();

            let (target_sid, sender_path, recipient_path, is_target_root, reload_lock) =
                match target_res {
                    Ok(v) => v,
                    Err(err) => {
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                };

            let caller_taint_session = self.caller_taint_for_session(caller_session_id);
            let origin = resolve_caller_origin(
                &self.shared,
                caller_session_id,
                caller_turn_id,
                caller_call_id,
                caller_taint_session.as_ref(),
            );
            let message_id = uuid::Uuid::now_v7().to_string();
            let next_task_line = task_line_from(&message);
            let draft = AgentMessageDraft {
                message_id: message_id.clone(),
                sender_session_id: caller_session_id.to_string(),
                sender_path: sender_path.clone(),
                recipient_session_id: target_sid.clone(),
                recipient_path,
                kind: match mode {
                    AgentMessageMode::Note => AgentMessageKind::Message,
                    AgentMessageMode::Steer | AgentMessageMode::Queue => AgentMessageKind::Followup,
                },
                turn_id: None,
                status: None,
                body: message,
                truncated: false,
            };

            if mode == AgentMessageMode::Note {
                return self
                    .send_note_inner(
                        fence_token,
                        op_guard,
                        &origin,
                        &target_sid,
                        is_target_root,
                        &sender_path,
                        draft,
                        cancel,
                        &barrier_cancel,
                    )
                    .await;
            }

            // Steer / Queue: ensure target is resident & pinned (reloading with double-check if unloaded).
            let (pin, runtime_gen) = match self
                .ensure_resident_and_pinned(
                    Some(caller_session_id),
                    &target_sid,
                    &reload_lock,
                    &fence_token,
                    cancel,
                    &barrier_cancel,
                )
                .await
            {
                Ok(pinned) => pinned,
                Err(err) => {
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            // Check whether child channel is already closed before side effects.
            let target_handle_ref = {
                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .get(&target_sid)
                    .filter(|live| live.runtime_gen == runtime_gen)
                    .map(|live| live.session_ref.clone())
            };
            let Some(target_ref) = target_handle_ref else {
                drop(pin);
                let err = SubagentError::Runtime("session actor closed".into());
                op_guard.rollback(err.clone());
                return Err(err);
            };
            if target_ref.command_sender().is_closed() {
                drop(pin);
                purge_dead_child_runtime(&self.shared, &target_sid, runtime_gen);
                let err = SubagentError::Runtime("session actor closed".into());
                op_guard.rollback(err.clone());
                return Err(err);
            }

            // Begin provisional taint before mutating inbox / starting turn.
            let taint_guard = match self
                .shared
                .taint_coordinator
                .begin_effect(&origin, TurnEffectKind::SendAgentMessage)
                .await
            {
                Ok(guard) => guard,
                Err(msg) => {
                    drop(pin);
                    let err = SubagentError::Runtime(msg);
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            enum SendPlan {
                Running {
                    inbox_seq: u64,
                },
                WakeIdle {
                    turn_id: String,
                    prev_status: AgentStatus,
                    prev_task_line: Option<String>,
                    inbox_seq: u64,
                    exec_permit: Arc<ExecutionPermit>,
                },
            }

            let plan_res: Result<SendPlan, SubagentError> = (|| {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let rt_ok = state
                    .runtimes_by_session
                    .get(&target_sid)
                    .is_some_and(|rt| rt.runtime_gen == runtime_gen && !rt.stopping);
                if !rt_ok {
                    return Err(SubagentError::Runtime(
                        "target runtime no longer resident".into(),
                    ));
                }
                let is_running = state
                    .runtimes_by_session
                    .get(&target_sid)
                    .is_some_and(|rt| rt.active_turn_id.is_some())
                    || state
                        .nodes_by_session
                        .get(&target_sid)
                        .is_some_and(|n| n.status == AgentStatus::Running);

                if is_running {
                    let node = state
                        .nodes_by_session
                        .get_mut(&target_sid)
                        .ok_or(SubagentError::NotFound)?;
                    let seq = node.inbox.enqueue(draft, DeliveryTiming::from(mode));
                    node.activity_log.push(
                        Some(seq),
                        Some(message_id.clone()),
                        sender_path.clone(),
                        AgentMessageKind::Followup,
                        None,
                        if mode == AgentMessageMode::Steer {
                            "steer followup"
                        } else {
                            "queued followup"
                        },
                    );
                    state.touch_lru(&target_sid);
                    Ok(SendPlan::Running { inbox_seq: seq })
                } else {
                    let exec_permit = Arc::new(state.acquire_execution_permit()?);
                    let turn_id = uuid::Uuid::now_v7().to_string();
                    let (seq, prev_status, prev_task_line) = {
                        let node = state
                            .nodes_by_session
                            .get_mut(&target_sid)
                            .ok_or(SubagentError::NotFound)?;
                        let prev_status = node.status;
                        let prev_task_line = node.task_line.clone();
                        if !node.is_root() {
                            node.task_line = next_task_line.clone();
                        }
                        let seq = node.inbox.enqueue(draft, DeliveryTiming::from(mode));
                        node.in_flight_delivery_count += 1;
                        node.in_flight_message_ids.insert(message_id.clone());
                        (seq, prev_status, prev_task_line)
                    };
                    if let Err(err) = state.record_turn_started(
                        &target_sid,
                        runtime_gen,
                        &turn_id,
                        Some(caller_session_id.to_string()),
                        Some(exec_permit.as_ref()),
                        Some(message_id.clone()),
                    ) {
                        if let Some(node) = state.nodes_by_session.get_mut(&target_sid) {
                            node.in_flight_delivery_count =
                                node.in_flight_delivery_count.saturating_sub(1);
                            node.in_flight_message_ids.remove(&message_id);
                            node.inbox.commit_delivered(&[seq]);
                            if !node.is_root() {
                                node.task_line = prev_task_line;
                            }
                        }
                        return Err(err);
                    }
                    Ok(SendPlan::WakeIdle {
                        turn_id,
                        prev_status,
                        prev_task_line,
                        inbox_seq: seq,
                        exec_permit,
                    })
                }
            })();

            let plan = match plan_res {
                Ok(plan) => plan,
                Err(err) => {
                    drop(pin);
                    let _ = taint_guard.rollback_pre_accept().await;
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let send_result = AgentSendResult {
                accepted: true,
                message_id: message_id.clone(),
            };

            match plan {
                SendPlan::Running { inbox_seq } => {
                    let is_steer_child = mode == AgentMessageMode::Steer && !is_target_root;
                    let pending = PendingSendGuard::new(
                        fence_token,
                        &self.shared,
                        op_guard,
                        Some(pin),
                        None,
                        taint_guard,
                        SendPhase::AcceptedBeforeCommit {
                            target_sid,
                            message_id,
                            sender_path,
                            inbox_seq,
                            kind: AgentMessageKind::Followup,
                            turn_id: None,
                            summary: if mode == AgentMessageMode::Steer {
                                "steer followup"
                            } else {
                                "queued followup"
                            },
                            activity_recorded: true,
                            pending_task_line_update: if is_steer_child {
                                Some(next_task_line)
                            } else {
                                None
                            },
                            persist_and_emit_update: is_steer_child,
                            result: send_result.clone(),
                        },
                    );
                    self.park_gate_uninterruptible(SpawnPause::AfterAcceptBeforeCommit)
                        .await;
                    Ok(pending.commit_now().await)
                }
                SendPlan::WakeIdle {
                    turn_id,
                    prev_status,
                    prev_task_line,
                    inbox_seq,
                    exec_permit,
                } => {
                    let summary = if mode == AgentMessageMode::Steer {
                        "steer followup"
                    } else {
                        "queued followup"
                    };
                    let mut pending = PendingSendGuard::new(
                        fence_token,
                        &self.shared,
                        op_guard,
                        Some(pin),
                        Some(Arc::clone(&exec_permit)),
                        taint_guard,
                        SendPhase::PreAcceptWakeIdle {
                            target_sid: target_sid.clone(),
                            runtime_gen,
                            turn_id: turn_id.clone(),
                            prev_status,
                            prev_task_line,
                            inbox_seq,
                            message_id: message_id.clone(),
                            sender_path: sender_path.clone(),
                            mode,
                            accept_state: AcceptRxState::NotSent,
                        },
                    );

                    if let Err(err) = self
                        .pause_gate(SpawnPause::BeforeInitialSubmit, cancel, &barrier_cancel)
                        .await
                    {
                        pending.rollback_now(err.clone(), false).await;
                        return Err(err);
                    }

                    let (accept_tx, accept_rx) = oneshot::channel();
                    if target_ref
                        .command_sender()
                        .send(SessionCommand::DrainAgentInbox {
                            wake_if_idle: true,
                            turn_id: Some(turn_id.clone()),
                            origin_message_id: Some(message_id.clone()),
                            execution_permit: Some(
                                Arc::clone(&exec_permit) as Arc<dyn Any + Send + Sync>
                            ),
                            accept: accept_tx,
                        })
                        .is_err()
                    {
                        let err = SubagentError::Runtime("session actor closed".into());
                        pending.rollback_now(err.clone(), true).await;
                        return Err(err);
                    }
                    pending.set_accept_rx(accept_rx);

                    if let Err(err) = self
                        .pause_gate(SpawnPause::BeforeAcceptObserve, cancel, &barrier_cancel)
                        .await
                    {
                        match pending.probe_and_mark_accept(true) {
                            AcceptProbeVerdict::Accepted => {
                                record_accepted_send_activity(
                                    &self.shared,
                                    &target_sid,
                                    inbox_seq,
                                    &message_id,
                                    &sender_path,
                                    AgentMessageKind::Followup,
                                    Some(turn_id),
                                    summary,
                                );
                                pending.set_accepted_before_commit(true, send_result);
                                let _ = pending.commit_now().await;
                                return Err(err);
                            }
                            AcceptProbeVerdict::Rejected { actor_closed, .. } => {
                                pending.rollback_now(err.clone(), actor_closed).await;
                                return Err(err);
                            }
                            AcceptProbeVerdict::CheckPendingOnly => {
                                pending.rollback_now(err.clone(), false).await;
                                return Err(err);
                            }
                        }
                    }

                    enum WakeAcceptOutcome {
                        Accepted { cancelled_after_accept: bool },
                        Rejected { err: SubagentError, purge_dead: bool },
                    }

                    let wake_outcome = {
                        let accept_res = {
                            let rx = pending.accept_rx_mut().expect("rx set");
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                                _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                                _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                                res = tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, rx) => Ok(res),
                            }
                        };
                        match accept_res {
                            Ok(Ok(Ok(Ok(_)))) => {
                                pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                                WakeAcceptOutcome::Accepted {
                                    cancelled_after_accept: false,
                                }
                            }
                            Ok(Ok(Ok(Err(msg)))) => {
                                let is_closed = msg.contains("session actor closed")
                                    || msg.contains("shut down");
                                let actor_closed =
                                    is_closed && target_sid != self.shared.root_session_id;
                                let err = SubagentError::Runtime(msg);
                                pending.set_accept_state(AcceptRxState::ConsumedRejected {
                                    err: err.clone(),
                                    actor_closed,
                                });
                                WakeAcceptOutcome::Rejected {
                                    err,
                                    purge_dead: actor_closed,
                                }
                            }
                            Ok(Ok(Err(_))) => {
                                let err = SubagentError::Runtime("session actor closed".into());
                                pending.set_accept_state(AcceptRxState::ConsumedRejected {
                                    err: err.clone(),
                                    actor_closed: true,
                                });
                                WakeAcceptOutcome::Rejected {
                                    err,
                                    purge_dead: true,
                                }
                            }
                            Ok(Err(_)) => match pending.probe_and_mark_accept(true) {
                                AcceptProbeVerdict::Accepted => WakeAcceptOutcome::Accepted {
                                    cancelled_after_accept: false,
                                },
                                AcceptProbeVerdict::Rejected { err, actor_closed } => {
                                    WakeAcceptOutcome::Rejected {
                                        err,
                                        purge_dead: actor_closed,
                                    }
                                }
                                AcceptProbeVerdict::CheckPendingOnly => {
                                    WakeAcceptOutcome::Rejected {
                                        err: SubagentError::Runtime(
                                            "timed out waiting for target accept".into(),
                                        ),
                                        purge_dead: false,
                                    }
                                }
                            },
                            Err(cancel_err) => match pending.probe_and_mark_accept(true) {
                                AcceptProbeVerdict::Accepted => WakeAcceptOutcome::Accepted {
                                    cancelled_after_accept: true,
                                },
                                AcceptProbeVerdict::Rejected { actor_closed, .. } => {
                                    WakeAcceptOutcome::Rejected {
                                        err: cancel_err,
                                        purge_dead: actor_closed,
                                    }
                                }
                                AcceptProbeVerdict::CheckPendingOnly => {
                                    WakeAcceptOutcome::Rejected {
                                        err: cancel_err,
                                        purge_dead: false,
                                    }
                                }
                            },
                        }
                    };

                    let cancelled_after_accept = match wake_outcome {
                        WakeAcceptOutcome::Accepted {
                            cancelled_after_accept,
                        } => cancelled_after_accept,
                        WakeAcceptOutcome::Rejected { err, purge_dead } => {
                            pending.rollback_now(err.clone(), purge_dead).await;
                            return Err(err);
                        }
                    };

                    record_accepted_send_activity(
                        &self.shared,
                        &target_sid,
                        inbox_seq,
                        &message_id,
                        &sender_path,
                        AgentMessageKind::Followup,
                        Some(turn_id),
                        summary,
                    );
                    pending.set_accepted_before_commit(true, send_result.clone());

                    self.park_gate_uninterruptible(SpawnPause::AfterAcceptBeforeCommit)
                        .await;
                    let committed = pending.commit_now().await;
                    if cancelled_after_accept {
                        Err(SubagentError::Cancelled)
                    } else {
                        Ok(committed)
                    }
                }
            }
        }

        #[allow(clippy::too_many_arguments)]
        async fn send_note_inner(
            &self,
            fence_token: TaskTrackerToken,
            op_guard: OpGuard,
            origin: &CallerTurnOrigin,
            target_sid: &str,
            is_target_root: bool,
            sender_path: &str,
            draft: AgentMessageDraft,
            cancel: &CancellationToken,
            barrier_cancel: &CancellationToken,
        ) -> Result<AgentSendResult, SubagentError> {
            let message_id = draft.message_id.clone();

            // Pin runtime if currently resident (without reloading if unloaded).
            let pin_res: Result<(Option<OwnedRwLockReadGuard<()>>, Option<u64>), SubagentError> = (|| {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let node = state
                    .nodes_by_session
                    .get(target_sid)
                    .ok_or(SubagentError::NotFound)?;
                if !is_target_root {
                    validate_non_root_send_eligible(&state, node)?;
                }
                if let Some(rt) = state.runtimes_by_session.get(target_sid) {
                    Ok((rt.try_pin_residency(), Some(rt.runtime_gen)))
                } else {
                    Ok((None, None))
                }
            })();

            let (pin, resident_gen) = match pin_res {
                Ok(v) => v,
                Err(err) => {
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let target_ref_if_resident = if pin.is_some() {
                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .get(target_sid)
                    .filter(|live| Some(live.runtime_gen) == resident_gen)
                    .map(|live| live.session_ref.clone())
            } else {
                None
            };

            if !is_target_root {
                if let Some(ref tref) = target_ref_if_resident {
                    if tref.command_sender().is_closed() {
                        drop(pin);
                        if let Some(gen) = resident_gen {
                            purge_dead_child_runtime(&self.shared, target_sid, gen);
                        }
                        let err = SubagentError::Runtime("session actor closed".into());
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                }
            }

            let taint_guard = match self
                .shared
                .taint_coordinator
                .begin_effect(origin, TurnEffectKind::SendAgentMessage)
                .await
            {
                Ok(guard) => guard,
                Err(msg) => {
                    drop(pin);
                    let err = SubagentError::Runtime(msg);
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let enqueue_res: Result<(u64, Option<SessionRef>), SubagentError> = (|| {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let still_resident_same_gen = resident_gen.is_some()
                    && state
                        .runtimes_by_session
                        .get(target_sid)
                        .is_some_and(|rt| Some(rt.runtime_gen) == resident_gen);
                let is_idle_resident = still_resident_same_gen
                    && pin.is_some()
                    && state.runtimes_by_session.get(target_sid).is_some_and(|rt| {
                        rt.active_turn_id.is_none() && !rt.stopping
                    })
                    && state
                        .nodes_by_session
                        .get(target_sid)
                        .is_some_and(|n| n.status != AgentStatus::Running);

                // Re-validate eligibility under the same lock right before enqueuing.
                let node = state
                    .nodes_by_session
                    .get(target_sid)
                    .ok_or(SubagentError::NotFound)?;
                if !is_target_root {
                    validate_non_root_send_eligible(&state, node)?;
                }

                let node = state.nodes_by_session.get_mut(target_sid).expect("checked");
                let seq = node.inbox.enqueue(draft, DeliveryTiming::Note);
                if is_idle_resident {
                    node.in_flight_delivery_count += 1;
                    node.in_flight_message_ids.insert(message_id.clone());
                } else {
                    // For running/unloaded targets, record activity atomically with inbox enqueue
                    // so mid-turn drain_ready/on_sampling_submitted never precedes activity_log.
                    node.activity_log.push(
                        Some(seq),
                        Some(message_id.clone()),
                        sender_path,
                        AgentMessageKind::Message,
                        None,
                        "note received",
                    );
                }
                state.touch_lru(target_sid);
                Ok((
                    seq,
                    if is_idle_resident {
                        target_ref_if_resident
                    } else {
                        None
                    },
                ))
            })();

            let (inbox_seq, idle_flush_ref) = match enqueue_res {
                Ok(v) => v,
                Err(err) => {
                    drop(pin);
                    let _ = taint_guard.rollback_pre_accept().await;
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            let send_result = AgentSendResult {
                accepted: true,
                message_id: message_id.clone(),
            };

            let pending = if let Some(tref) = idle_flush_ref {
                let mut pending = PendingSendGuard::new(
                    fence_token,
                    &self.shared,
                    op_guard,
                    pin,
                    None,
                    taint_guard,
                    SendPhase::PreAcceptIdleNote {
                        target_sid: target_sid.to_string(),
                        resident_gen,
                        is_target_root,
                        inbox_seq,
                        message_id: message_id.clone(),
                        sender_path: sender_path.to_string(),
                        accept_state: AcceptRxState::NotSent,
                    },
                );

                if let Err(err) = self
                    .pause_gate(SpawnPause::BeforeInitialSubmit, cancel, barrier_cancel)
                    .await
                {
                    pending.rollback_now(err.clone(), false).await;
                    return Err(err);
                }

                let (accept_tx, accept_rx) = oneshot::channel();
                if tref
                    .command_sender()
                    .send(SessionCommand::DrainAgentInbox {
                        wake_if_idle: false,
                        turn_id: None,
                        origin_message_id: None,
                        execution_permit: None,
                        accept: accept_tx,
                    })
                    .is_err()
                {
                    let err = SubagentError::Runtime("session actor closed".into());
                    pending.rollback_now(err.clone(), !is_target_root).await;
                    return Err(err);
                }
                pending.set_accept_rx(accept_rx);

                if let Err(err) = self
                    .pause_gate(SpawnPause::BeforeAcceptObserve, cancel, barrier_cancel)
                    .await
                {
                    let accepted = match pending.probe_and_mark_accept(!is_target_root) {
                        AcceptProbeVerdict::Accepted => true,
                        AcceptProbeVerdict::Rejected {
                            err: probe_err,
                            actor_closed: true,
                        } => {
                            pending.rollback_now(probe_err, !is_target_root).await;
                            return Err(err);
                        }
                        AcceptProbeVerdict::Rejected {
                            actor_closed: false,
                            ..
                        }
                        | AcceptProbeVerdict::CheckPendingOnly => {
                            // `accept_state` is updated BEFORE this `.await` so Future drops here
                            // still run `is_inbox_seq_still_pending` without killing live actors.
                            !is_inbox_seq_still_pending(
                                &self.shared,
                                target_sid,
                                resident_gen,
                                inbox_seq,
                            )
                            .await
                        }
                    };
                    if accepted {
                        record_accepted_send_activity(
                            &self.shared,
                            target_sid,
                            inbox_seq,
                            &message_id,
                            sender_path,
                            AgentMessageKind::Message,
                            None,
                            "note received",
                        );
                        pending.set_accepted_before_commit(true, send_result);
                        let _ = pending.commit_now().await;
                        return Err(err);
                    }
                    pending.rollback_now(err.clone(), false).await;
                    return Err(err);
                }

                enum NoteOutcome {
                    Accepted { cancelled_after_accept: bool },
                    Rejected { err: SubagentError, purge_dead: bool },
                }

                let outcome = {
                    let res = {
                        let rx = pending.accept_rx_mut().expect("rx set");
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                            _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                            _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                            res = tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, rx) => Ok(res),
                        }
                    };
                    match res {
                        Ok(Ok(Ok(Ok(_)))) => {
                            pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                            NoteOutcome::Accepted {
                                cancelled_after_accept: false,
                            }
                        }
                        Ok(Ok(Ok(Err(msg)))) => {
                            let is_closed =
                                msg.contains("session actor closed") || msg.contains("shut down");
                            let actor_closed = is_closed && !is_target_root;
                            let runtime_err = SubagentError::Runtime(msg);
                            pending.set_accept_state(AcceptRxState::ConsumedRejected {
                                err: runtime_err.clone(),
                                actor_closed,
                            });
                            if is_closed {
                                NoteOutcome::Rejected {
                                    err: runtime_err,
                                    purge_dead: !is_target_root,
                                }
                            } else {
                                // `accept_rx` is already consumed and `accept_state` is now
                                // `ConsumedRejected { actor_closed: false }` BEFORE `.await`:
                                // dropping here checks `is_inbox_seq_still_pending` and never
                                // re-probes `oneshot` or purges a healthy child runtime.
                                let delivered = !is_inbox_seq_still_pending(
                                    &self.shared,
                                    target_sid,
                                    resident_gen,
                                    inbox_seq,
                                )
                                .await;
                                if delivered {
                                    pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                                    NoteOutcome::Accepted {
                                        cancelled_after_accept: false,
                                    }
                                } else {
                                    NoteOutcome::Rejected {
                                        err: runtime_err,
                                        purge_dead: false,
                                    }
                                }
                            }
                        }
                        Ok(Ok(Err(_))) => {
                            let err = SubagentError::Runtime("session actor closed".into());
                            pending.set_accept_state(AcceptRxState::ConsumedRejected {
                                err: err.clone(),
                                actor_closed: !is_target_root,
                            });
                            NoteOutcome::Rejected {
                                err,
                                purge_dead: !is_target_root,
                            }
                        }
                        Ok(Err(_)) => match pending.probe_and_mark_accept(!is_target_root) {
                            AcceptProbeVerdict::Accepted => NoteOutcome::Accepted {
                                cancelled_after_accept: false,
                            },
                            AcceptProbeVerdict::Rejected {
                                err,
                                actor_closed: true,
                            } => NoteOutcome::Rejected {
                                err,
                                purge_dead: !is_target_root,
                            },
                            AcceptProbeVerdict::Rejected {
                                err,
                                actor_closed: false,
                            } => {
                                let delivered = !is_inbox_seq_still_pending(
                                    &self.shared,
                                    target_sid,
                                    resident_gen,
                                    inbox_seq,
                                )
                                .await;
                                if delivered {
                                    pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                                    NoteOutcome::Accepted {
                                        cancelled_after_accept: false,
                                    }
                                } else {
                                    NoteOutcome::Rejected {
                                        err,
                                        purge_dead: false,
                                    }
                                }
                            }
                            AcceptProbeVerdict::CheckPendingOnly => {
                                let delivered = !is_inbox_seq_still_pending(
                                    &self.shared,
                                    target_sid,
                                    resident_gen,
                                    inbox_seq,
                                )
                                .await;
                                if delivered {
                                    pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                                    NoteOutcome::Accepted {
                                        cancelled_after_accept: false,
                                    }
                                } else {
                                    NoteOutcome::Rejected {
                                        err: SubagentError::Runtime(
                                            "timed out waiting for idle note flush".into(),
                                        ),
                                        purge_dead: false,
                                    }
                                }
                            }
                        },
                        Err(cancel_err) => match pending.probe_and_mark_accept(!is_target_root) {
                            AcceptProbeVerdict::Accepted => NoteOutcome::Accepted {
                                cancelled_after_accept: true,
                            },
                            AcceptProbeVerdict::Rejected {
                                actor_closed: true,
                                ..
                            } => NoteOutcome::Rejected {
                                err: cancel_err,
                                purge_dead: !is_target_root,
                            },
                            AcceptProbeVerdict::Rejected {
                                actor_closed: false,
                                ..
                            }
                            | AcceptProbeVerdict::CheckPendingOnly => {
                                let delivered = !is_inbox_seq_still_pending(
                                    &self.shared,
                                    target_sid,
                                    resident_gen,
                                    inbox_seq,
                                )
                                .await;
                                if delivered {
                                    pending.set_accept_state(AcceptRxState::ConsumedAccepted);
                                    NoteOutcome::Accepted {
                                        cancelled_after_accept: true,
                                    }
                                } else {
                                    NoteOutcome::Rejected {
                                        err: cancel_err,
                                        purge_dead: false,
                                    }
                                }
                            }
                        },
                    }
                };

                match outcome {
                    NoteOutcome::Accepted {
                        cancelled_after_accept,
                    } => {
                        record_accepted_send_activity(
                            &self.shared,
                            target_sid,
                            inbox_seq,
                            &message_id,
                            sender_path,
                            AgentMessageKind::Message,
                            None,
                            "note received",
                        );
                        pending.set_accepted_before_commit(true, send_result.clone());
                        if cancelled_after_accept {
                            let _ = pending.commit_now().await;
                            return Err(SubagentError::Cancelled);
                        }
                        pending
                    }
                    NoteOutcome::Rejected { err, purge_dead } => {
                        pending.rollback_now(err.clone(), purge_dead).await;
                        return Err(err);
                    }
                }
            } else {
                PendingSendGuard::new(
                    fence_token,
                    &self.shared,
                    op_guard,
                    pin,
                    None,
                    taint_guard,
                    SendPhase::AcceptedBeforeCommit {
                        target_sid: target_sid.to_string(),
                        message_id: message_id.clone(),
                        sender_path: sender_path.to_string(),
                        inbox_seq,
                        kind: AgentMessageKind::Message,
                        turn_id: None,
                        summary: "note received",
                        activity_recorded: true,
                        pending_task_line_update: None,
                        persist_and_emit_update: false,
                        result: send_result.clone(),
                    },
                )
            };

            self.park_gate_uninterruptible(SpawnPause::AfterAcceptBeforeCommit)
                .await;
            Ok(pending.commit_now().await)
        }

        async fn ensure_resident_and_pinned(
            &self,
            caller_session_id: Option<&str>,
            target_sid: &str,
            reload_lock: &Arc<tokio::sync::Mutex<()>>,
            fence_token: &TaskTrackerToken,
            cancel: &CancellationToken,
            barrier_cancel: &CancellationToken,
        ) -> Result<(OwnedRwLockReadGuard<()>, u64), SubagentError> {
            loop {
                let fast = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    ensure_open_non_root_send_eligible(&state, target_sid)?;
                    if let Some(rt) = state.runtimes_by_session.get(target_sid) {
                        if rt.stopping {
                            None
                        } else {
                            rt.try_pin_residency().map(|pin| (pin, rt.runtime_gen))
                        }
                    } else {
                        None
                    }
                };
                if let Some(pinned) = fast {
                    return Ok(pinned);
                }

                let _reload_guard = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                    _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    guard = reload_lock.lock() => guard,
                };

                // Double-check after acquiring per-node reload_lock: a concurrent caller
                // may have finished reloading this node while we waited.
                let double_checked = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    ensure_open_non_root_send_eligible(&state, target_sid)?;
                    if let Some(rt) = state.runtimes_by_session.get(target_sid) {
                        if rt.stopping {
                            return Err(SubagentError::ShuttingDown);
                        }
                        rt.try_pin_residency().map(|pin| (pin, rt.runtime_gen))
                    } else {
                        None
                    }
                };
                if let Some(pinned) = double_checked {
                    return Ok(pinned);
                }

                // Validate and resolve the saved child configuration before evicting
                // any healthy resident child or reserving a residency slot.
                let (saved_cfg, session_path, canonical_path, parent_session_id, reload_excluded) = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    let node = ensure_open_non_root_send_eligible(&state, target_sid)?;
                    let Some(cfg) = node.creation_config.clone() else {
                        return Err(SubagentError::NotResumable(
                            "missing creation configuration".into(),
                        ));
                    };
                    let Some(path) = node.session_path.clone() else {
                        return Err(SubagentError::NotResumable(
                            "missing session transcript path".into(),
                        ));
                    };
                    let Some(parent_sid) = node.parent_session_id.clone() else {
                        return Err(SubagentError::InvalidArguments(
                            "cannot reload /root".into(),
                        ));
                    };
                    let excluded = match caller_session_id {
                        Some(caller_sid) => {
                            state.collect_ancestors_and_self(&[caller_sid, target_sid])
                        }
                        None => state.collect_ancestors_and_self(&[target_sid]),
                    };
                    (
                        cfg,
                        PathBuf::from(path),
                        node.canonical_path.clone(),
                        parent_sid,
                        excluded,
                    )
                };

                let resolved = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                    _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    res = self.shared.config_resolver.resolve(&saved_cfg) => res,
                };
                let config = match resolved {
                    Ok(cfg) => match self.shared.config_resolver.preflight_runtime(&cfg) {
                        Ok(()) => cfg,
                        Err(reload_err) => {
                            mark_reload_failed(&self.shared, target_sid, reload_err);
                            return Err(SubagentError::NotResumable(
                                reload_err.as_str().to_string(),
                            ));
                        }
                    },
                    Err(reload_err) => {
                        mark_reload_failed(&self.shared, target_sid, reload_err);
                        return Err(SubagentError::NotResumable(reload_err.as_str().to_string()));
                    }
                };

                let slot_guard = reserve_residency_slot_with_eviction(
                    &self.shared,
                    &reload_excluded,
                    cancel,
                    barrier_cancel,
                )
                .await?;

                {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    ensure_open_non_root_send_eligible(&state, target_sid)?;
                }

                let runtime_gen = self
                    .shared
                    .tree
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .allocate_runtime_gen();
                let cleanup_token = self.shared.fence.mint_cleanup_token(fence_token);
                let mut reload_guard = PendingReloadGuard::new(
                    cleanup_token,
                    &self.shared,
                    slot_guard,
                    target_sid.to_string(),
                    runtime_gen,
                );
                let runtime = ResidentRuntime::new(runtime_gen);
                let waiting_counter = Arc::clone(&runtime.permission_waiting_count);
                let pin = runtime
                    .try_pin_residency()
                    .expect("brand-new runtime must be pinnable");

                let node_drainer = NodeInboxDrainer::for_session(
                    &self.shared,
                    target_sid.to_string(),
                    runtime_gen,
                );
                let caller_taint = Arc::new(CallerTaintSession::new(target_sid.to_string()));
                let live_root_policy = self
                    .shared
                    .live_root_policy
                    .clone()
                    .or_else(|| self.shared.root_ref.live_root_policy());
                let child_control_slot = self
                    .shared
                    .child_control_factory
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .map(|mk| mk(&canonical_path))
                    .or_else(|| {
                        AgentPath::parse_absolute(&canonical_path).ok().map(|path| {
                            control_view::child_control_for(self, target_sid, path)
                                as Arc<dyn AgentControl>
                        })
                    });

                let reload_req = V2ReloadRequest {
                    config,
                    origins: self.shared.origins.clone(),
                    session_path,
                    root_session_id: self.shared.root_session_id.clone(),
                    parent_session_id,
                    session_id: target_sid.to_string(),
                    agent_path: canonical_path,
                    role_catalog: self.shared.role_catalog.clone(),
                    live_root_policy,
                    caller_taint: Some(Arc::clone(&caller_taint)),
                    inbox_drainer: Some(node_drainer),
                    waiting_counter: Some(waiting_counter),
                    child_control_slot,
                };

                let reload_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                    _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                    _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                    res = self.shared.factory.reload_v2(reload_req) => res,
                };
                let handle = match reload_res {
                    Ok(handle) => handle,
                    Err(err) => {
                        reload_guard.rollback_now().await;
                        return Err(err);
                    }
                };
                reload_guard.owned_handle = Some(handle);

                let (child_ref, child_events) = {
                    let handle_ref = reload_guard.owned_handle.as_ref().expect("handle set");
                    let events = match handle_ref.subscribe() {
                        Ok(events) => events,
                        Err(_) => {
                            reload_guard.rollback_now().await;
                            return Err(SubagentError::Runtime(
                                "reloaded child events unavailable".into(),
                            ));
                        }
                    };
                    (handle_ref.session_ref(), events)
                };
                let partial_text = Arc::new(Mutex::new(EventTurnState::default()));
                let event_stop = CancellationToken::new();
                let event_done = Arc::new(Notify::new());
                let event_task = spawn_child_event_task(
                    Arc::clone(&self.shared),
                    target_sid.to_string(),
                    runtime_gen,
                    child_events,
                    Arc::clone(&partial_text),
                    event_stop.clone(),
                    Arc::clone(&event_done),
                );

                {
                    let handle = reload_guard.owned_handle.take();
                    let mut handles = self
                        .shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    handles.insert(
                        target_sid.to_string(),
                        LiveHandle {
                            runtime_gen,
                            session_ref: child_ref,
                            handle,
                            drain_lock: Arc::new(tokio::sync::Mutex::new(())),
                            caller_taint: Some(caller_taint),
                            partial_text,
                            event_stop,
                            event_done,
                            event_task: Some(event_task),
                        },
                    );
                    reload_guard.inserted_live_handle = true;
                }

                if let Err(err) = self
                    .pause_gate(SpawnPause::AfterActorCreated, cancel, barrier_cancel)
                    .await
                {
                    reload_guard.rollback_now().await;
                    return Err(err);
                }

                let rec_res: Result<Option<AgentRecordV2>, SubagentError> = {
                    let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    (|| {
                        ensure_open_non_root_send_eligible(&state, target_sid)?;
                        let slot_guard = reload_guard
                            .take_slot_for_commit()
                            .expect("slot guard present before commit");
                        slot_guard.commit(&mut state, target_sid.to_string(), runtime)?;
                        reload_guard.disarm();
                        state.touch_lru(target_sid);
                        Ok(state
                            .nodes_by_session
                            .get_mut(target_sid)
                            .and_then(|node| {
                                node.reload_failure = None;
                                node.resumable = true;
                                node.updated_at = utc_now();
                                node_to_record_v2(node, true).ok()
                            }))
                    })()
                };
                let rec = match rec_res {
                    Ok(rec) => rec,
                    Err(err) => {
                        reload_guard.rollback_now().await;
                        return Err(err);
                    }
                };
                if let Some(rec) = rec {
                    let _ = self.shared.store.write_record_v2(&rec);
                }
                emit_v2_subagent_updated(&self.shared, target_sid);
                return Ok((pin, runtime_gen));
            }
        }

        pub async fn wait_agent(
            &self,
            caller_session_id: &str,
            timeout_ms: Option<u64>,
            cancel: &CancellationToken,
        ) -> Result<AgentWaitResult, SubagentError> {
            let (effective_ms, clamped) = match timeout_ms {
                None => (self.shared.wait_bounds.default_ms, false),
                Some(ms) if ms > self.shared.wait_bounds.max_ms => {
                    return Err(SubagentError::InvalidArguments(format!(
                        "timeout_ms must be between 0 and {} ms.",
                        self.shared.wait_bounds.max_ms
                    )));
                }
                Some(ms) if ms < self.shared.wait_bounds.min_ms => {
                    (self.shared.wait_bounds.min_ms, true)
                }
                Some(ms) => (ms, false),
            };
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }
            let barrier_cancel = self.shared.fence.check_open_and_barrier_token()?;

            let (activity_notify, is_root) = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let Some(node) = state.nodes_by_session.get(caller_session_id) else {
                    return Err(SubagentError::NotFound);
                };
                (node.activity_log.notify(), node.is_root())
            };
            let parent_input = self.shared.root_ref.parent_input();
            let deadline = tokio::time::Instant::now() + Duration::from_millis(effective_ms);

            loop {
                // Subscribe to notifiers BEFORE checking pending input or NodeActivityLog!
                let activity_notified = activity_notify.notified();
                tokio::pin!(activity_notified);
                activity_notified.as_mut().enable();

                let parent_notified = parent_input.notify().notified();
                tokio::pin!(parent_notified);
                if is_root {
                    parent_notified.as_mut().enable();
                }

                let hooks = self
                    .shared
                    .wait_hooks
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if let Some(ref gate) = hooks.after_subscribe_before_recheck {
                    super::park_wait_gate(gate, cancel, &barrier_cancel).await?;
                }

                if is_root && parent_input.is_pending() {
                    return Ok(AgentWaitResult {
                        message: format_wait_message(
                            clamped,
                            effective_ms,
                            "Wait interrupted by new input.".to_string(),
                        ),
                        timed_out: false,
                    });
                }

                let claimed = claim_wait_activity(
                    &self.shared,
                    caller_session_id,
                    hooks.before_claim.as_ref(),
                    cancel,
                    &barrier_cancel,
                )
                .await?;
                if !claimed.is_empty() {
                    let summary = format_activity_summary(&claimed);
                    return Ok(AgentWaitResult {
                        message: format_wait_message(clamped, effective_ms, summary),
                        timed_out: false,
                    });
                }

                if tokio::time::Instant::now() >= deadline {
                    return Ok(AgentWaitResult {
                        message: format_wait_message(
                            clamped,
                            effective_ms,
                            format!(
                                "Timed out after {effective_ms} ms with no new agent activity."
                            ),
                        ),
                        timed_out: true,
                    });
                }

                if let Some(ref gate) = hooks.after_recheck_before_park {
                    super::park_wait_gate(gate, cancel, &barrier_cancel).await?;
                }
                if let Some(ref parked) = hooks.parked {
                    parked.notify_one();
                }

                let timeout_fut = async {
                    match hooks.timeout_fire {
                        Some(ref fire) => fire.notified().await,
                        None => tokio::time::sleep_until(deadline).await,
                    }
                };

                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                    _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    _ = &mut parent_notified, if is_root => {
                        if parent_input.is_pending() {
                            return Ok(AgentWaitResult {
                                message: format_wait_message(
                                    clamped,
                                    effective_ms,
                                    "Wait interrupted by new input.".to_string(),
                                ),
                                timed_out: false,
                            });
                        }
                    }
                    _ = &mut activity_notified => {}
                    _ = timeout_fut => {
                        if let Some(ref gate) = hooks.on_timeout_before_recheck {
                            super::park_wait_gate(gate, cancel, &barrier_cancel).await?;
                        }
                        if is_root && parent_input.is_pending() {
                            return Ok(AgentWaitResult {
                                message: format_wait_message(
                                    clamped,
                                    effective_ms,
                                    "Wait interrupted by new input.".to_string(),
                                ),
                                timed_out: false,
                            });
                        }
                        let claimed = claim_wait_activity(
                            &self.shared,
                            caller_session_id,
                            hooks.before_claim.as_ref(),
                            cancel,
                            &barrier_cancel,
                        )
                        .await?;
                        if !claimed.is_empty() {
                            let summary = format_activity_summary(&claimed);
                            return Ok(AgentWaitResult {
                                message: format_wait_message(clamped, effective_ms, summary),
                                timed_out: false,
                            });
                        }
                        return Ok(AgentWaitResult {
                            message: format_wait_message(
                                clamped,
                                effective_ms,
                                format!("Timed out after {effective_ms} ms with no new agent activity."),
                            ),
                            timed_out: true,
                        });
                    }
                }
            }
        }

        pub async fn interrupt_agent(
            &self,
            caller_session_id: &str,
            target: &str,
            caller_turn_id: Option<&str>,
            caller_call_id: &str,
            cancel: &CancellationToken,
        ) -> Result<AgentInterruptResult, SubagentError> {
            validate_call_id(caller_call_id)?;
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }
            let (_fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;

            let op_key = IdempotencyKey::new(caller_session_id, caller_call_id);
            let op_fp = OpFingerprint::interrupt(caller_session_id, target);

            enum InterruptSetup {
                Accepted(AgentInterruptResult),
                Waiter(super::super::tree::OpWaiter),
                NoOp(AgentInterruptResult),
                Active {
                    op_guard: OpGuard,
                    target_sid: String,
                    runtime_gen: u64,
                    active_turn_id: Option<String>,
                    pin: OwnedRwLockReadGuard<()>,
                },
            }

            let setup = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                match state.begin_op_in_lock(op_key.clone(), op_fp)? {
                    super::super::tree::RawOpAdmission::Accepted(CachedOpResult::Interrupt(res)) => {
                        InterruptSetup::Accepted(res)
                    }
                    super::super::tree::RawOpAdmission::Accepted(_) => {
                        return Err(SubagentError::InvalidArguments(
                            "idempotency key reused with mismatched operation kind".into(),
                        ));
                    }
                    super::super::tree::RawOpAdmission::Waiter(waiter) => {
                        InterruptSetup::Waiter(waiter)
                    }
                    super::super::tree::RawOpAdmission::Owner(token) => {
                        enum ActiveOrNoOp {
                            NoOp(AgentInterruptResult),
                            Active {
                                target_sid: String,
                                runtime_gen: u64,
                                active_turn_id: Option<String>,
                                pin: OwnedRwLockReadGuard<()>,
                            },
                        }
                        let check_res: Result<ActiveOrNoOp, SubagentError> = (|| {
                            ensure_open(&state)?;
                            let target_sid = state.resolve_target(caller_session_id, target)?;
                            if target_sid == self.shared.root_session_id {
                                return Err(SubagentError::InvalidArguments(
                                    "cannot interrupt /root".into(),
                                ));
                            }
                            if target_sid == caller_session_id {
                                return Err(SubagentError::InvalidArguments(
                                    "agent cannot interrupt itself".into(),
                                ));
                            }
                            let target_node = state
                                .nodes_by_session
                                .get(&target_sid)
                                .ok_or(SubagentError::NotFound)?;
                            let previous_status = target_node.status;
                            let Some(rt) = state.runtimes_by_session.get(&target_sid) else {
                                return Ok(ActiveOrNoOp::NoOp(AgentInterruptResult {
                                    previous_status,
                                }));
                            };
                            if rt.stopping {
                                return Err(SubagentError::ShuttingDown);
                            }
                            let is_running = rt.active_turn_id.is_some()
                                || previous_status == AgentStatus::Running;
                            if !is_running {
                                return Ok(ActiveOrNoOp::NoOp(AgentInterruptResult {
                                    previous_status,
                                }));
                            }
                            let runtime_gen = rt.runtime_gen;
                            let active_turn_id = rt.active_turn_id.clone();
                            let Some(pin) = rt.try_pin_residency() else {
                                return Err(SubagentError::ShuttingDown);
                            };
                            Ok(ActiveOrNoOp::Active {
                                target_sid,
                                runtime_gen,
                                active_turn_id,
                                pin,
                            })
                        })();
                        match check_res {
                            Ok(ActiveOrNoOp::NoOp(res)) => {
                                state.finish_op_ephemeral_ok(
                                    &token.key,
                                    token.attempt_id,
                                    CachedOpResult::Interrupt(res.clone()),
                                );
                                InterruptSetup::NoOp(res)
                            }
                            Ok(ActiveOrNoOp::Active {
                                target_sid,
                                runtime_gen,
                                active_turn_id,
                                pin,
                            }) => InterruptSetup::Active {
                                op_guard: token.into_guard(&self.shared.tree),
                                target_sid,
                                runtime_gen,
                                active_turn_id,
                                pin,
                            },
                            Err(err) => {
                                state.rollback_op(&token.key, token.attempt_id, err.clone());
                                return Err(err);
                            }
                        }
                    }
                }
            };

            let (op_guard, target_sid, runtime_gen, active_turn_id, pin) = match setup {
                InterruptSetup::Accepted(res) | InterruptSetup::NoOp(res) => return Ok(res),
                InterruptSetup::Waiter(mut waiter) => {
                    let wait_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                        _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                        _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                        res = waiter.wait() => res,
                    };
                    return match wait_res? {
                        CachedOpResult::Interrupt(res) => Ok(res),
                        _ => Err(SubagentError::InvalidArguments(
                            "idempotency key reused with mismatched operation kind".into(),
                        )),
                    };
                }
                InterruptSetup::Active {
                    op_guard,
                    target_sid,
                    runtime_gen,
                    active_turn_id,
                    pin,
                    ..
                } => (op_guard, target_sid, runtime_gen, active_turn_id, pin),
            };

            let session_ref = {
                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .get(&target_sid)
                    .filter(|live| live.runtime_gen == runtime_gen)
                    .map(|live| live.session_ref.clone())
            };
            let Some(session_ref) = session_ref else {
                drop(pin);
                let err = SubagentError::Runtime("session actor closed".into());
                op_guard.rollback(err.clone());
                return Err(err);
            };
            if session_ref.command_sender().is_closed() {
                drop(pin);
                let err = SubagentError::Runtime("session actor closed".into());
                op_guard.rollback(err.clone());
                return Err(err);
            }

            let caller_taint_session = self.caller_taint_for_session(caller_session_id);
            let origin = resolve_caller_origin(
                &self.shared,
                caller_session_id,
                caller_turn_id,
                caller_call_id,
                caller_taint_session.as_ref(),
            );
            let taint_guard = match self
                .shared
                .taint_coordinator
                .begin_effect(&origin, TurnEffectKind::InterruptAgent)
                .await
            {
                Ok(guard) => guard,
                Err(msg) => {
                    drop(pin);
                    let err = SubagentError::Runtime(msg);
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };

            #[cfg(test)]
            {
                let gate = self
                    .shared
                    .interrupt_gate
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if let Some(gate) = gate {
                    if let Err(err) =
                        super::park_wait_gate(&gate, cancel, &barrier_cancel).await
                    {
                        drop(pin);
                        let _ = taint_guard.rollback_pre_accept().await;
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                }
            }

            if cancel.is_cancelled() {
                drop(pin);
                let _ = taint_guard.rollback_pre_accept().await;
                op_guard.rollback(SubagentError::Cancelled);
                return Err(SubagentError::Cancelled);
            }
            if barrier_cancel.is_cancelled() || self.shared.shutdown_cancel.is_cancelled() {
                drop(pin);
                let _ = taint_guard.rollback_pre_accept().await;
                op_guard.rollback(SubagentError::ShuttingDown);
                return Err(SubagentError::ShuttingDown);
            }

            // Re-verify target is still running on the same generation after async taint setup.
            let still_running = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let rt_ok = state.runtimes_by_session.get(&target_sid).is_some_and(|rt| {
                    rt.runtime_gen == runtime_gen
                        && !rt.stopping
                        && (rt.active_turn_id.is_some()
                            || state
                                .nodes_by_session
                                .get(&target_sid)
                                .is_some_and(|n| n.status == AgentStatus::Running))
                });
                let cur_status = state
                    .nodes_by_session
                    .get(&target_sid)
                    .map(|n| n.status)
                    .unwrap_or(AgentStatus::Interrupted);
                (rt_ok, cur_status)
            };
            if !still_running.0 {
                return finish_noop_interrupt(Some(pin), taint_guard, op_guard, still_running.1)
                    .await;
            }

            let (tx, rx) = oneshot::channel();
            if session_ref
                .command_sender()
                .send(SessionCommand::Cancel {
                    drop_queue: false,
                    quiet_drop: false,
                    respond_to: tx,
                })
                .is_err()
            {
                drop(pin);
                let _ = taint_guard.rollback_pre_accept().await;
                let err = SubagentError::Runtime("session actor closed".into());
                op_guard.rollback(err.clone());
                return Err(err);
            }
            // Release residency pin immediately after queuing Cancel so concurrent
            // terminate_agent / stop_live_resident_node can acquire residency_gate.write_owned()
            // and abort in-flight mutating tools without deadlocking against turn_settled!
            drop(pin);

            struct PostCancelInterruptGuard {
                op_guard: Option<OpGuard>,
                taint_guard: Option<ProvisionalTaintGuard>,
            }

            impl PostCancelInterruptGuard {
                fn take_both(&mut self) -> (Option<OpGuard>, Option<ProvisionalTaintGuard>) {
                    (self.op_guard.take(), self.taint_guard.take())
                }
            }

            impl Drop for PostCancelInterruptGuard {
                fn drop(&mut self) {
                    if let Some(op_guard) = self.op_guard.take() {
                        op_guard.commit(CachedOpResult::Interrupt(AgentInterruptResult {
                            previous_status: AgentStatus::Running,
                        }));
                    }
                    if let Some(taint_guard) = self.taint_guard.take() {
                        if let Ok(rt) = tokio::runtime::Handle::try_current() {
                            rt.spawn(async move {
                                let _ = taint_guard.finalize().await;
                            });
                        }
                    }
                }
            }

            let mut post_cancel_guard = PostCancelInterruptGuard {
                op_guard: Some(op_guard),
                taint_guard: Some(taint_guard),
            };

            let settle_deadline = tokio::time::Instant::now() + ACCEPT_RECEIPT_TIMEOUT;
            let mut timed_out_after_accept = false;

            enum PostSendAbort {
                CallerCancelled,
                BarrierOrShutdown,
            }

            let rx_wait = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(PostSendAbort::CallerCancelled),
                _ = barrier_cancel.cancelled() => Err(PostSendAbort::BarrierOrShutdown),
                _ = self.shared.shutdown_cancel.cancelled() => Err(PostSendAbort::BarrierOrShutdown),
                res = tokio::time::timeout_at(settle_deadline, rx) => Ok(res),
            };

            match rx_wait {
                Ok(Ok(Ok(_))) => {}
                Ok(Ok(Err(_))) => {
                    // Check if actor closed during cancel before settling turn.
                    let settled = {
                        let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                        state
                            .runtimes_by_session
                            .get(&target_sid)
                            .is_none_or(|rt| {
                                rt.runtime_gen != runtime_gen
                                    || rt.active_turn_id.as_deref() != active_turn_id.as_deref()
                            })
                    };
                    if !settled {
                        let (op_guard, taint_guard) = post_cancel_guard.take_both();
                        if let Some(taint_guard) = taint_guard {
                            let _ = taint_guard.rollback_pre_accept().await;
                        }
                        let err = SubagentError::Runtime("session actor closed".into());
                        if let Some(op_guard) = op_guard {
                            op_guard.rollback(err.clone());
                        }
                        return Err(err);
                    }
                }
                Ok(Err(_)) => {
                    timed_out_after_accept = true;
                }
                Err(PostSendAbort::CallerCancelled) => {
                    let (op_guard, taint_guard) = post_cancel_guard.take_both();
                    if let Some(taint_guard) = taint_guard {
                        let _ = taint_guard.finalize().await;
                    }
                    let result = AgentInterruptResult {
                        previous_status: AgentStatus::Running,
                    };
                    if let Some(op_guard) = op_guard {
                        op_guard.commit(CachedOpResult::Interrupt(result));
                    }
                    return Err(SubagentError::Cancelled);
                }
                Err(PostSendAbort::BarrierOrShutdown) => {
                    let (op_guard, taint_guard) = post_cancel_guard.take_both();
                    if let Some(taint_guard) = taint_guard {
                        let _ = taint_guard.finalize().await;
                    }
                    let result = AgentInterruptResult {
                        previous_status: AgentStatus::Running,
                    };
                    if let Some(op_guard) = op_guard {
                        op_guard.commit(CachedOpResult::Interrupt(result));
                    }
                    return Err(SubagentError::ShuttingDown);
                }
            }

            // Wait boundedly until `on_turn_finished_and_claim_next` settles the interrupted turn.
            while !timed_out_after_accept {
                let notified = self.shared.turn_settled.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let settled = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    let rt_settled = match state.runtimes_by_session.get(&target_sid) {
                        None => true,
                        Some(rt) => {
                            rt.runtime_gen != runtime_gen
                                || rt.active_turn_id.as_deref() != active_turn_id.as_deref()
                                || (rt.active_turn_id.is_none()
                                    && state
                                        .nodes_by_session
                                        .get(&target_sid)
                                        .is_some_and(|n| n.status != AgentStatus::Running))
                        }
                    };
                    rt_settled || session_ref.command_sender().is_closed()
                };
                if settled {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let (op_guard, taint_guard) = post_cancel_guard.take_both();
                        if let Some(taint_guard) = taint_guard {
                            let _ = taint_guard.finalize().await;
                        }
                        let result = AgentInterruptResult {
                            previous_status: AgentStatus::Running,
                        };
                        if let Some(op_guard) = op_guard {
                            op_guard.commit(CachedOpResult::Interrupt(result));
                        }
                        return Err(SubagentError::Cancelled);
                    }
                    _ = barrier_cancel.cancelled() => {
                        let (op_guard, taint_guard) = post_cancel_guard.take_both();
                        if let Some(taint_guard) = taint_guard {
                            let _ = taint_guard.finalize().await;
                        }
                        let result = AgentInterruptResult {
                            previous_status: AgentStatus::Running,
                        };
                        if let Some(op_guard) = op_guard {
                            op_guard.commit(CachedOpResult::Interrupt(result));
                        }
                        return Err(SubagentError::ShuttingDown);
                    }
                    _ = self.shared.shutdown_cancel.cancelled() => {
                        let (op_guard, taint_guard) = post_cancel_guard.take_both();
                        if let Some(taint_guard) = taint_guard {
                            let _ = taint_guard.finalize().await;
                        }
                        let result = AgentInterruptResult {
                            previous_status: AgentStatus::Running,
                        };
                        if let Some(op_guard) = op_guard {
                            op_guard.commit(CachedOpResult::Interrupt(result));
                        }
                        return Err(SubagentError::ShuttingDown);
                    }
                    res = tokio::time::timeout_at(settle_deadline, notified) => {
                        if res.is_err() {
                            timed_out_after_accept = true;
                        }
                    }
                }
            }

            if !timed_out_after_accept {
                // Distinguish whether Cancel actually interrupted the turn vs raced after normal completion.
                let (effective, observed_status) = {
                    let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    let node = state.nodes_by_session.get(&target_sid);
                    let status = node.map(|n| n.status).unwrap_or(AgentStatus::Interrupted);
                    let finished_normally_before_cancel = active_turn_id.as_deref().is_some()
                        && node.is_some_and(|n| {
                            n.last_turn_id.as_deref() == active_turn_id.as_deref()
                                && matches!(status, AgentStatus::Completed | AgentStatus::Errored)
                        })
                        && state
                            .runtimes_by_session
                            .get(&target_sid)
                            .is_some_and(|rt| rt.active_turn_id.is_none());
                    (!finished_normally_before_cancel && status != AgentStatus::Shutdown, status)
                };

                if !effective {
                    let (op_guard, taint_guard) = post_cancel_guard.take_both();
                    if let (Some(op_guard), Some(taint_guard)) = (op_guard, taint_guard) {
                        return finish_noop_interrupt(None, taint_guard, op_guard, observed_status)
                            .await;
                    }
                    return Ok(AgentInterruptResult {
                        previous_status: observed_status,
                    });
                }
            }

            let (op_guard, taint_guard) = post_cancel_guard.take_both();
            if let Some(taint_guard) = taint_guard {
                let _ = taint_guard.finalize().await;
            }
            let result = AgentInterruptResult {
                previous_status: AgentStatus::Running,
            };
            if let Some(op_guard) = op_guard {
                op_guard.commit(CachedOpResult::Interrupt(result.clone()));
            }
            Ok(result)
        }

        pub async fn list_agents(
            &self,
            caller_session_id: &str,
            path_prefix: Option<&str>,
        ) -> Result<AgentListResult, SubagentError> {
            let agents = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.list_resident_agents(caller_session_id, path_prefix)?
            };
            let result = AgentListResult { agents };
            let encoded = serde_json::to_vec(&result)
                .map_err(|err| SubagentError::Runtime(err.to_string()))?;
            if encoded.len() > MAX_DISPLAY_BYTES {
                return Err(SubagentError::ResultTooLarge(
                    "Agent list exceeds 16 KiB; retry with a narrower path_prefix.".to_string(),
                ));
            }
            Ok(result)
        }

        pub async fn terminate_agent(
            &self,
            target_path: &str,
        ) -> Result<TreeCleanupReport, SubagentError> {
            let resolved = match AgentPath::root().resolve(target_path) {
                Ok(path) => path,
                Err(PathError::NonPathId) => return Err(SubagentError::NotFound),
                Err(PathError::InvalidPath(detail)) => {
                    return Err(SubagentError::InvalidArguments(detail))
                }
            };
            if resolved.is_root() {
                return Err(SubagentError::InvalidArguments(
                    "cannot terminate /root".into(),
                ));
            }

            let _fence_token = self.shared.fence.admit_start()?;

            let mut subtree: Vec<(usize, String, String, Arc<tokio::sync::Mutex<()>>)> = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let Some(PathEntry::Committed(_)) = state.path_to_session.get(resolved.as_str())
                else {
                    return Err(SubagentError::NotFound);
                };

                let mut matched = Vec::new();
                let state = &mut *state;
                for (sid, node) in &mut state.nodes_by_session {
                    if node.is_root() {
                        continue;
                    }
                    if !matches!(
                        state.path_to_session.get(&node.canonical_path),
                        Some(PathEntry::Committed(committed_sid)) if committed_sid == sid
                    ) {
                        continue;
                    }
                    let Ok(node_path) = AgentPath::parse_absolute(&node.canonical_path) else {
                        continue;
                    };
                    if !node_path.matches_prefix(&resolved) {
                        continue;
                    }
                    node.status = AgentStatus::Shutdown;
                    node.resumable = false;
                    node.inbox.clear_pending_followups();
                    node.updated_at = utc_now();
                    matched.push((
                        node_path.depth(),
                        sid.clone(),
                        node.canonical_path.clone(),
                        Arc::clone(&node.reload_lock),
                    ));
                }
                for (_, sid, _, _) in &matched {
                    if let Some(rt) = state.runtimes_by_session.get_mut(sid) {
                        rt.mark_stopping();
                    }
                }
                matched
            };

            // Deepest descendants first (post-order).
            subtree.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.cmp(&b.2)));

            let mut report = TreeCleanupReport::default();
            for (_depth, sid, canonical_path, reload_lock) in subtree {
                let _ = stop_live_resident_node(
                    &self.shared,
                    &sid,
                    &canonical_path,
                    Some(reload_lock),
                    true,
                    &mut report,
                )
                .await;
            }

            self.shared.turn_settled.notify_waiters();
            Ok(report)
        }

        pub async fn shutdown_descendants_with_cache(
            &self,
            confirmed_paths: &mut HashSet<String>,
            permanent: bool,
        ) -> Result<TreeCleanupReport, SubagentError> {
            let _barrier_scope = if permanent {
                self.shared.fence.close();
                self.shared.shutdown_cancel.cancel();
                {
                    let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    state.enter_admission_barrier();
                }
                self.shared.fence.wait().await;
                {
                    let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    state.close_permanently();
                }
                None
            } else {
                let scope = TreeBarrierScope::enter(&self.shared);
                self.shared.fence.cancel_barriers();
                self.shared.fence.wait().await;
                Some(scope)
            };

            let top_subtrees = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                build_descendant_subtree_plans(&state, &self.shared.root_session_id, confirmed_paths)
            };

            let mut report = TreeCleanupReport::default();
            if !top_subtrees.is_empty() {
                let mut join_set = JoinSet::new();
                for plan in top_subtrees {
                    let s = Arc::clone(&self.shared);
                    join_set.spawn(shutdown_subtree_boxed(s, plan));
                }
                while let Some(res) = join_set.join_next().await {
                    match res {
                        Ok(outcome) => {
                            confirmed_paths.extend(outcome.confirmed_paths);
                            merge_report(&mut report, outcome.report);
                        }
                        Err(join_err) => {
                            report
                                .errors
                                .push(("/root".to_string(), format!("cleanup task failed: {join_err}")));
                            if !report.unconfirmed_agent_paths.contains(&"/root".to_string()) {
                                report.unconfirmed_agent_paths.push("/root".to_string());
                            }
                        }
                    }
                }
            }

            // Wait for any in-flight terminal routing (e.g. from running children stopped above).
            self.shared.terminal_tasks.close();
            self.shared.terminal_tasks.wait().await;
            if !permanent && !self.shared.fence.is_permanently_closed() {
                self.shared.terminal_tasks.reopen();
            }

            // If /root still has pending TurnResult/Note envelopes and is idle, flush best-effort.
            let should_flush_root = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .nodes_by_session
                    .get(&self.shared.root_session_id)
                    .is_some_and(|n| n.inbox.has_any_pending() && n.status != AgentStatus::Running)
            };
            if should_flush_root {
                let _ = self
                    .shared
                    .root_ref
                    .drain_agent_inbox(false, None, None, None)
                    .await;
            }

            // Persist all non-root AgentRecordV2 snapshots cleanly (marking interrupted if any were still running).
            let records_to_write: Vec<AgentRecordV2> = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let sids: Vec<String> = state
                    .nodes_by_session
                    .keys()
                    .filter(|sid| *sid != &self.shared.root_session_id)
                    .cloned()
                    .collect();
                let mut out = Vec::with_capacity(sids.len());
                for sid in sids {
                    let is_resident = state.runtimes_by_session.contains_key(&sid);
                    if let Some(node) = state.nodes_by_session.get_mut(&sid) {
                        if !is_resident {
                            node.inbox.clear_pending_followups();
                            if node.status == AgentStatus::PendingInit {
                                node.uninitialized_tombstone = true;
                                node.status = AgentStatus::Interrupted;
                            } else if node.status == AgentStatus::Running {
                                node.status = AgentStatus::Interrupted;
                            }
                        }
                        if node.status != AgentStatus::Shutdown {
                            node.resumable = node.session_path.is_some()
                                && node.reload_failure.is_none()
                                && !node.uninitialized_tombstone;
                        }
                        node.updated_at = utc_now();
                        if let Ok(rec) = node_to_record_v2(node, is_resident) {
                            out.push(rec);
                        }
                    }
                }
                out
            };
            for rec in records_to_write {
                if let Err(err) = self.shared.store.write_record_v2(&rec) {
                    confirmed_paths.remove(&rec.canonical_path);
                    if !report.unconfirmed_agent_paths.contains(&rec.canonical_path) {
                        report.unconfirmed_agent_paths.push(rec.canonical_path.clone());
                    }
                    report.errors.push((rec.canonical_path, err.to_string()));
                }
                emit_v2_subagent_updated(&self.shared, &rec.session_id);
            }

            self.shared.turn_settled.notify_waiters();
            Ok(report)
        }

        pub async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError> {
            let mut confirmed = HashSet::new();
            self.shutdown_descendants_with_cache(&mut confirmed, false)
                .await
        }

        pub async fn snapshots(&self) -> Result<Vec<AgentSnapshotV2>, SubagentError> {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let mut out: Vec<AgentSnapshotV2> = state
                .nodes_by_session
                .iter()
                .filter(|(sid, node)| {
                    node.is_root()
                        || matches!(
                            state.path_to_session.get(&node.canonical_path),
                            Some(PathEntry::Committed(committed_sid)) if committed_sid == *sid
                        )
                })
                .map(|(sid, node)| {
                    let resident = state.runtimes_by_session.contains_key(sid);
                    node.to_snapshot_v2(resident)
                })
                .collect();
            out.sort_by(|a, b| a.canonical_path.cmp(&b.canonical_path));
            Ok(out)
        }

        pub fn read_transcript(
            &self,
            target_path: &str,
        ) -> Result<Vec<ConversationItem>, SubagentError> {
            let resolved = match AgentPath::root().resolve(target_path) {
                Ok(path) => path,
                Err(PathError::NonPathId) => return Err(SubagentError::NotFound),
                Err(PathError::InvalidPath(detail)) => {
                    return Err(SubagentError::InvalidArguments(detail))
                }
            };
            if resolved.is_root() {
                return Err(SubagentError::InvalidArguments(
                    "cannot read child transcript for /root".into(),
                ));
            }
            let session_path = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let Some(PathEntry::Committed(sid)) = state.path_to_session.get(resolved.as_str())
                else {
                    return Err(SubagentError::NotFound);
                };
                state
                    .nodes_by_session
                    .get(sid)
                    .and_then(|node| node.session_path.clone())
            };
            let Some(path) = session_path else {
                return Err(transcript_unavailable());
            };
            read_transcript_file(self.shared.store.directory(), Path::new(&path))
        }

        pub async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError> {
            let node_metas: Vec<(String, String, Option<String>, bool)> = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .nodes_by_session
                    .iter()
                    .filter(|(sid, node)| {
                        node.is_root()
                            || matches!(
                                state.path_to_session.get(&node.canonical_path),
                                Some(PathEntry::Committed(committed_sid)) if committed_sid == *sid
                            )
                    })
                    .map(|(sid, node)| {
                        (
                            sid.clone(),
                            node.canonical_path.clone(),
                            node.session_path.clone(),
                            state.runtimes_by_session.contains_key(sid),
                        )
                    })
                    .collect()
            };
            let nodes: Vec<(String, String, Option<String>, Option<SessionRef>)> = {
                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                node_metas
                    .into_iter()
                    .map(|(sid, canonical_path, session_path, is_resident)| {
                        let sref = if is_resident {
                            handles.get(&sid).map(|live| live.session_ref.clone())
                        } else {
                            None
                        };
                        (sid, canonical_path, session_path, sref)
                    })
                    .collect()
            };

            let mut all_tasks = Vec::new();
            for (sid, canonical_path, session_path, live_ref) in nodes {
                let mut node_tasks: Option<Vec<TaskRecordSnapshot>> = None;
                if let Some(ref sref) = live_ref {
                    if !sref.command_sender().is_closed() {
                        let (tx, rx) = oneshot::channel();
                        if sref
                            .command_sender()
                            .send(SessionCommand::ListTasks { respond_to: tx })
                            .is_ok()
                        {
                            if let Ok(Ok(Ok(tasks))) =
                                tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, rx).await
                            {
                                node_tasks = Some(tasks);
                            }
                        }
                    }
                }
                let mut tasks = match node_tasks {
                    Some(tasks) => tasks,
                    None => match session_path {
                        Some(ref path) => {
                            let checked = checked_node_session_path(&self.shared, &sid, path)?;
                            TaskLogStore::recover_persisted_tasks(&checked)
                                .map_err(|err| SubagentError::Persistence(err.to_string()))?
                        }
                        None => Vec::new(),
                    },
                };
                for task in &mut tasks {
                    task.owner_session_id = Some(sid.clone());
                    task.owner_agent_path = Some(canonical_path.clone());
                }
                all_tasks.extend(tasks);
            }

            let phase_order = |p: TaskPhase| match p {
                TaskPhase::Starting | TaskPhase::Running => 0u8,
                TaskPhase::Draining => 1,
                TaskPhase::Terminal => 2,
            };
            all_tasks.sort_by(|a, b| {
                phase_order(a.phase)
                    .cmp(&phase_order(b.phase))
                    .then_with(|| a.started_at_ms.cmp(&b.started_at_ms))
                    .then_with(|| a.owner_agent_path.cmp(&b.owner_agent_path))
                    .then_with(|| a.id.cmp(&b.id))
            });
            Ok(all_tasks)
        }

        pub async fn read_tree_task_log_page(
            &self,
            owner_session_id: Option<&str>,
            task_id: &str,
            offset: u64,
            length: usize,
        ) -> Result<TaskLogPage, SubagentError> {
            let target_sid = owner_session_id.unwrap_or(&self.shared.root_session_id);
            let (session_path, reload_lock, live_ref) =
                lookup_committed_task_owner(&self.shared, target_sid)?;

            if let Some(ref sref) = live_ref {
                if !sref.command_sender().is_closed() {
                    let (tx, rx) = oneshot::channel();
                    if sref
                        .command_sender()
                        .send(SessionCommand::ReadTaskLogPage {
                            task_id: task_id.to_string(),
                            offset,
                            length,
                            respond_to: tx,
                        })
                        .is_ok()
                    {
                        match tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, rx).await {
                            Ok(Ok(Ok(page))) => return Ok(page),
                            Ok(Ok(Err(msg))) => {
                                if !msg.contains("session shut down") {
                                    if msg.to_ascii_lowercase().contains("not found") {
                                        return Err(SubagentError::NotFound);
                                    }
                                    return Err(SubagentError::Persistence(msg));
                                }
                            }
                            Ok(Err(_)) => {}
                            Err(_) => {
                                return Err(SubagentError::Runtime(
                                    "timed out waiting for read_task_log_page receipt".into(),
                                ));
                            }
                        }
                    }
                }
            }

            let Some(path) = session_path else {
                return Err(SubagentError::NotFound);
            };
            let _reload_guard = reload_lock.lock().await;
            let session_path = checked_node_session_path(&self.shared, target_sid, &path)?;
            let sidecar_dir = task_dir_for(&session_path);
            match std::fs::symlink_metadata(&sidecar_dir) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    return Err(SubagentError::Persistence(
                        "task sidecar directory is a symlink or not a directory".into(),
                    ));
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(SubagentError::NotFound);
                }
                Err(err) => return Err(SubagentError::Persistence(err.to_string())),
            }
            let recovered = TaskLogStore::recover_persisted_tasks(&session_path)
                .map_err(|err| SubagentError::Persistence(err.to_string()))?;
            if !recovered.iter().any(|t| t.id == task_id) {
                return Err(SubagentError::NotFound);
            }
            let store = TaskLogStore::new_persistent(&session_path, TaskLogConfig::default())
                .map_err(|err| SubagentError::Persistence(err.to_string()))?;
            let page_res = store.read_log_page(task_id, offset, length);
            store.quiesce_for_delete().await;
            match page_res {
                Ok(page) => Ok(page),
                Err(tools::TaskLogError::NotFound(_)) => Err(SubagentError::NotFound),
                Err(tools::TaskLogError::Unavailable) => {
                    Err(SubagentError::Persistence("task log unavailable".into()))
                }
                Err(tools::TaskLogError::Io(err)) => {
                    Err(SubagentError::Persistence(err.to_string()))
                }
            }
        }

        pub async fn kill_tree_task(
            &self,
            owner_session_id: Option<&str>,
            task_id: &str,
        ) -> Result<KillOutcome, SubagentError> {
            let target_sid = owner_session_id.unwrap_or(&self.shared.root_session_id);
            let (session_path, _reload_lock, live_ref) =
                lookup_committed_task_owner(&self.shared, target_sid)?;

            if let Some(ref sref) = live_ref {
                if !sref.command_sender().is_closed() {
                    let (tx, rx) = oneshot::channel();
                    if sref
                        .command_sender()
                        .send(SessionCommand::KillSessionTask {
                            task_id: task_id.to_string(),
                            respond_to: tx,
                        })
                        .is_ok()
                    {
                        match tokio::time::timeout(Duration::from_secs(15), rx).await {
                            Ok(Ok(Ok(outcome))) => return Ok(outcome),
                            Ok(Ok(Err(msg))) => {
                                if !msg.contains("session shut down") {
                                    return Err(SubagentError::Runtime(msg));
                                }
                            }
                            Ok(Err(_)) => {}
                            Err(_) => {
                                return Err(SubagentError::Runtime(
                                    "timed out waiting for kill_tree_task receipt".into(),
                                ));
                            }
                        }
                    }
                }
            }

            let Some(path) = session_path else {
                return Ok(KillOutcome::NotFound);
            };
            let checked = checked_node_session_path(&self.shared, target_sid, &path)?;
            let recovered = TaskLogStore::recover_persisted_tasks(&checked)
                .map_err(|err| SubagentError::Persistence(err.to_string()))?;
            if recovered.iter().any(|t| t.id == task_id) {
                Ok(KillOutcome::AlreadyExited)
            } else {
                Ok(KillOutcome::NotFound)
            }
        }

        pub async fn evict_lru_victim(
            &self,
            excluded_session_ids: &HashSet<String>,
            cancel: &CancellationToken,
        ) -> Result<bool, SubagentError> {
            let mut excluded = excluded_session_ids.clone();
            let (_fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;
            try_evict_one_resident(&self.shared, &mut excluded, cancel, &barrier_cancel).await
        }

        pub async fn route_turn_terminal(
            &self,
            session_id: &str,
            runtime_gen: u64,
            turn_id: &str,
            status: AgentTurnStatus,
            message: Option<String>,
            truncated: bool,
        ) {
            route_turn_terminal_shared(
                &self.shared,
                session_id,
                runtime_gen,
                turn_id,
                status,
                message,
                truncated,
            )
            .await;
        }

        pub fn record_root_status(&self, status: AgentStatus) {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let root_id = state.root_session_id().to_string();
            if let Some(node) = state.nodes_by_session.get_mut(&root_id) {
                node.status = status;
            }
            if let Some(rt) = state.runtimes_by_session.get_mut(&root_id) {
                if status == AgentStatus::Running {
                    if rt.active_turn_id.is_none() {
                        rt.active_turn_id = Some("root-active".to_string());
                    }
                } else {
                    rt.active_turn_id = None;
                }
            }
        }

        pub async fn on_host_shutdown_flush(&self) -> Result<TreeCleanupReport, SubagentError> {
            let mut confirmed = HashSet::new();
            self.shutdown_descendants_with_cache(&mut confirmed, true)
                .await
        }

        async fn pause_gate(
            &self,
            phase: SpawnPause,
            cancel: &CancellationToken,
            barrier_cancel: &CancellationToken,
        ) -> Result<(), SubagentError> {
            let gate = self
                .shared
                .test_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let Some(gate) = gate else {
                return Ok(());
            };
            if gate.pause_at != phase {
                return Ok(());
            }
            let release = gate.release.notified();
            tokio::pin!(release);
            release.as_mut().enable();
            gate.entered_count.fetch_add(1, Ordering::SeqCst);
            gate.entered.notify_waiters();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = &mut release => Ok(()),
            }
        }

        async fn park_gate_uninterruptible(&self, phase: SpawnPause) {
            let gate = self
                .shared
                .test_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let Some(gate) = gate else {
                return;
            };
            if gate.pause_at != phase {
                return;
            }
            let release = gate.release.notified();
            tokio::pin!(release);
            release.as_mut().enable();
            gate.entered_count.fetch_add(1, Ordering::SeqCst);
            gate.entered.notify_one();
            release.await;
        }
    }

    async fn park_optional_gate(slot: &Mutex<Option<SpawnTestGate>>) {
        let gate = slot.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let Some(gate) = gate else {
            return;
        };
        let release = gate.release.notified();
        tokio::pin!(release);
        release.as_mut().enable();
        gate.entered_count.fetch_add(1, Ordering::SeqCst);
        gate.entered.notify_waiters();
        release.await;
    }

    struct TreeBarrierScope {
        shared: Arc<SharedTree>,
        fence_guard: Option<FenceBarrierGuard>,
        tree_barrier_held: bool,
    }

    impl TreeBarrierScope {
        fn enter(shared: &Arc<SharedTree>) -> Self {
            let fence_guard = Some(shared.fence.enter_barrier());
            let tree_barrier_held = {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.enter_admission_barrier()
            };
            Self {
                shared: Arc::clone(shared),
                fence_guard,
                tree_barrier_held,
            }
        }
    }

    impl Drop for TreeBarrierScope {
        fn drop(&mut self) {
            let mut wakes = Vec::new();
            if self.tree_barrier_held {
                self.tree_barrier_held = false;
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.exit_admission_barrier();
                if state.admission_mode() == AdmissionMode::Open
                    && !self.shared.fence.is_permanently_closed()
                {
                    wakes = state.claim_stranded_followup_wakes();
                }
            }
            // Drop fence_guard AFTER TreeState returns to Open so newly admitted ops/wakes see Open.
            let _ = self.fence_guard.take();
            for (target_sid, runtime_gen, prev_status, prev_task_line, pin, next_turn) in wakes {
                match (
                    self.shared.fence.admit_start_with_barrier(),
                    tokio::runtime::Handle::try_current(),
                ) {
                    (Ok((wake_fence_tok, wake_barrier_cancel)), Ok(rt)) => {
                        let shared_wake = Arc::clone(&self.shared);
                        rt.spawn(async move {
                            dispatch_handoff_wake(
                                shared_wake,
                                wake_fence_tok,
                                wake_barrier_cancel,
                                Some(pin),
                                target_sid,
                                runtime_gen,
                                prev_status,
                                prev_task_line,
                                next_turn,
                            )
                            .await;
                        });
                    }
                    _ => {
                        drop(pin);
                        drop(next_turn.execution_permit);
                        rollback_handoff_turn(
                            &self.shared,
                            &target_sid,
                            runtime_gen,
                            &next_turn.turn_id,
                            prev_status,
                            prev_task_line,
                        );
                    }
                }
            }
        }
    }

    fn update_root_status_on_turn_end(
        shared: &Arc<SharedTree>,
        turn_id: &str,
        outcome: &TurnOutcome,
    ) {
        let shutting_down = shared.fence.is_permanently_closed();
        let root_status = match outcome {
            TurnOutcome::Error { message }
                if message == SHUTDOWN_TURN_ERROR && shutting_down =>
            {
                AgentStatus::Interrupted
            }
            other => agent_status_from_turn_outcome(other),
        };
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let root_id = state.root_session_id().to_string();
        if let Some(rt) = state.runtimes_by_session.get_mut(&root_id) {
            if rt.active_turn_id.as_deref() == Some(turn_id) {
                rt.active_turn_id = None;
            }
        }
        if let Some(node) = state.nodes_by_session.get_mut(&root_id) {
            node.status = root_status;
            node.last_turn_id = Some(turn_id.to_string());
        }
    }

    struct SubtreePlan {
        sid: String,
        canonical_path: String,
        reload_lock: Arc<tokio::sync::Mutex<()>>,
        already_confirmed: bool,
        children: Vec<SubtreePlan>,
    }

    struct SubtreeOutcome {
        all_confirmed: bool,
        confirmed_paths: HashSet<String>,
        report: TreeCleanupReport,
    }

    fn build_descendant_subtree_plans(
        state: &TreeState,
        root_sid: &str,
        confirmed_paths: &HashSet<String>,
    ) -> Vec<SubtreePlan> {
        let mut children_by_parent: HashMap<String, Vec<String>> = HashMap::new();
        let non_root_sids: HashSet<String> = state
            .nodes_by_session
            .keys()
            .filter(|sid| sid.as_str() != root_sid)
            .cloned()
            .collect();

        for sid in &non_root_sids {
            let parent_key = state
                .nodes_by_session
                .get(sid)
                .and_then(|n| n.parent_session_id.as_deref())
                .filter(|pid| non_root_sids.contains(*pid))
                .unwrap_or(root_sid)
                .to_string();
            children_by_parent.entry(parent_key).or_default().push(sid.clone());
        }

        fn build_node(
            state: &TreeState,
            sid: &str,
            children_by_parent: &HashMap<String, Vec<String>>,
            confirmed_paths: &HashSet<String>,
            visited: &mut HashSet<String>,
        ) -> Option<SubtreePlan> {
            if !visited.insert(sid.to_string()) {
                return None;
            }
            let (canonical_path, reload_lock) = {
                let node = state.nodes_by_session.get(sid)?;
                (node.canonical_path.clone(), Arc::clone(&node.reload_lock))
            };
            let is_resident = state.runtimes_by_session.contains_key(sid);
            let already_confirmed = confirmed_paths.contains(&canonical_path) && !is_resident;
            let mut child_sids = children_by_parent.get(sid).cloned().unwrap_or_default();
            child_sids.sort_by(|a, b| {
                let pa = state
                    .nodes_by_session
                    .get(a)
                    .map(|n| n.canonical_path.as_str())
                    .unwrap_or("");
                let pb = state
                    .nodes_by_session
                    .get(b)
                    .map(|n| n.canonical_path.as_str())
                    .unwrap_or("");
                pa.cmp(pb)
            });
            let children = child_sids
                .into_iter()
                .filter_map(|child_sid| {
                    build_node(state, &child_sid, children_by_parent, confirmed_paths, visited)
                })
                .collect();
            Some(SubtreePlan {
                sid: sid.to_string(),
                canonical_path,
                reload_lock,
                already_confirmed,
                children,
            })
        }

        let mut root_children = children_by_parent.get(root_sid).cloned().unwrap_or_default();
        root_children.sort_by(|a, b| {
            let pa = state
                .nodes_by_session
                .get(a)
                .map(|n| n.canonical_path.as_str())
                .unwrap_or("");
            let pb = state
                .nodes_by_session
                .get(b)
                .map(|n| n.canonical_path.as_str())
                .unwrap_or("");
            pa.cmp(pb)
        });
        let mut visited = HashSet::new();
        root_children
            .into_iter()
            .filter_map(|sid| build_node(state, &sid, &children_by_parent, confirmed_paths, &mut visited))
            .collect()
    }

    fn merge_report(dst: &mut TreeCleanupReport, src: TreeCleanupReport) {
        for path in src.unconfirmed_agent_paths {
            if !dst.unconfirmed_agent_paths.contains(&path) {
                dst.unconfirmed_agent_paths.push(path);
            }
        }
        for tid in src.cleanup_unconfirmed_task_ids {
            if !dst.cleanup_unconfirmed_task_ids.contains(&tid) {
                dst.cleanup_unconfirmed_task_ids.push(tid);
            }
        }
        dst.timed_out |= src.timed_out;
        dst.errors.extend(src.errors);
    }

    async fn stop_live_resident_node(
        shared: &Arc<SharedTree>,
        sid: &str,
        canonical_path: &str,
        reload_lock: Option<Arc<tokio::sync::Mutex<()>>>,
        mark_node_shutdown: bool,
        report: &mut TreeCleanupReport,
    ) -> bool {
        let _reload_guard = match reload_lock.as_ref() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let resident_gate = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(rt) = state.runtimes_by_session.get_mut(sid) {
                rt.mark_stopping();
                Some((rt.runtime_gen, Arc::clone(&rt.residency_gate)))
            } else {
                None
            }
        };
        let Some((rt_gen, gate)) = resident_gate else {
            if mark_node_shutdown {
                persist_shutdown_node(shared, sid, None, false, canonical_path, report);
            }
            return true;
        };

        let _write_guard = gate.write_owned().await;
        let live_parts = {
            let mut handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            handles
                .get_mut(sid)
                .filter(|live| live.runtime_gen == rt_gen)
                .map(|live| {
                    (
                        live.handle.take(),
                        live.event_stop.clone(),
                        live.event_task.take(),
                    )
                })
        };

        let (stop_failed, handle_for_restore, event_stop, event_task) = match live_parts {
            Some((Some(handle), event_stop, event_task)) => match handle.shutdown_with_report().await
            {
                Ok(cleanup)
                    if cleanup.cleanup_unconfirmed_task_ids.is_empty() && !cleanup.timed_out =>
                {
                    (false, None, Some(event_stop), event_task)
                }
                Ok(cleanup) => {
                    if !report.unconfirmed_agent_paths.contains(&canonical_path.to_string()) {
                        report.unconfirmed_agent_paths.push(canonical_path.to_string());
                    }
                    for tid in cleanup.cleanup_unconfirmed_task_ids {
                        if !report.cleanup_unconfirmed_task_ids.contains(&tid) {
                            report.cleanup_unconfirmed_task_ids.push(tid);
                        }
                    }
                    if cleanup.timed_out {
                        report.timed_out = true;
                    }
                    (true, Some(handle), None, event_task)
                }
                Err(err) => {
                    if !report.unconfirmed_agent_paths.contains(&canonical_path.to_string()) {
                        report.unconfirmed_agent_paths.push(canonical_path.to_string());
                    }
                    if err.contains("timed out") {
                        report.timed_out = true;
                    }
                    report.errors.push((canonical_path.to_string(), err));
                    (true, Some(handle), None, event_task)
                }
            },
            Some((None, event_stop, event_task)) => (false, None, Some(event_stop), event_task),
            None => (false, None, None, None),
        };

        if stop_failed {
            let mut handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(live) = handles.get_mut(sid) {
                if live.runtime_gen == rt_gen {
                    live.handle = handle_for_restore;
                    live.event_task = event_task;
                }
            }
            drop(handles);
            if mark_node_shutdown {
                persist_shutdown_node(shared, sid, Some((rt_gen, true)), true, canonical_path, report);
            } else {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(rt) = state.runtimes_by_session.get_mut(sid) {
                    if rt.runtime_gen == rt_gen {
                        rt.mark_stop_failed();
                    }
                }
            }
            false
        } else {
            if let Some(stop) = event_stop {
                stop.cancel();
            }
            if let Some(task) = event_task {
                let _ = task.await;
            }
            shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(sid);
            if mark_node_shutdown {
                persist_shutdown_node(shared, sid, Some((rt_gen, false)), false, canonical_path, report);
            } else {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                if state
                    .runtimes_by_session
                    .get(sid)
                    .is_some_and(|rt| rt.runtime_gen == rt_gen)
                {
                    state.unload_runtime(sid);
                }
            }
            true
        }
    }

    fn shutdown_subtree_boxed(
        shared: Arc<SharedTree>,
        plan: SubtreePlan,
    ) -> Pin<Box<dyn Future<Output = SubtreeOutcome> + Send>> {
        Box::pin(async move {
            let mut report = TreeCleanupReport::default();
            let mut newly_confirmed = HashSet::new();
            let mut all_children_confirmed = true;

            if !plan.children.is_empty() {
                let mut join_set = JoinSet::new();
                for child in plan.children {
                    let s = Arc::clone(&shared);
                    join_set.spawn(shutdown_subtree_boxed(s, child));
                }
                while let Some(res) = join_set.join_next().await {
                    match res {
                        Ok(outcome) => {
                            if !outcome.all_confirmed {
                                all_children_confirmed = false;
                            }
                            newly_confirmed.extend(outcome.confirmed_paths);
                            merge_report(&mut report, outcome.report);
                        }
                        Err(join_err) => {
                            all_children_confirmed = false;
                            report
                                .errors
                                .push((plan.canonical_path.clone(), format!("child cleanup task failed: {join_err}")));
                        }
                    }
                }
            }

            if !all_children_confirmed {
                if !report.unconfirmed_agent_paths.contains(&plan.canonical_path) {
                    report.unconfirmed_agent_paths.push(plan.canonical_path);
                }
                return SubtreeOutcome {
                    all_confirmed: false,
                    confirmed_paths: newly_confirmed,
                    report,
                };
            }

            if plan.already_confirmed {
                let has_live = shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&plan.sid)
                    .is_some_and(|live| live.handle.is_some());
                if !has_live {
                    newly_confirmed.insert(plan.canonical_path);
                    return SubtreeOutcome {
                        all_confirmed: true,
                        confirmed_paths: newly_confirmed,
                        report,
                    };
                }
            }

            let ok = stop_live_resident_node(
                &shared,
                &plan.sid,
                &plan.canonical_path,
                Some(plan.reload_lock),
                false,
                &mut report,
            )
            .await;
            if ok {
                newly_confirmed.insert(plan.canonical_path);
            }
            SubtreeOutcome {
                all_confirmed: ok,
                confirmed_paths: newly_confirmed,
                report,
            }
        })
    }

    fn persist_shutdown_node(
        shared: &Arc<SharedTree>,
        sid: &str,
        runtime_update: Option<(u64, bool)>,
        resident: bool,
        canonical_path: &str,
        report: &mut TreeCleanupReport,
    ) {
        let rec = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((rt_gen, mark_failed)) = runtime_update {
                if mark_failed {
                    if let Some(rt) = state.runtimes_by_session.get_mut(sid) {
                        if rt.runtime_gen == rt_gen {
                            rt.mark_stop_failed();
                        }
                    }
                } else if state
                    .runtimes_by_session
                    .get(sid)
                    .is_some_and(|rt| rt.runtime_gen == rt_gen)
                {
                    state.unload_runtime(sid);
                }
            }
            state.nodes_by_session.get_mut(sid).and_then(|node| {
                node.status = AgentStatus::Shutdown;
                node.resumable = false;
                node.inbox.clear_pending_followups();
                node.updated_at = utc_now();
                node_to_record_v2(node, resident).ok()
            })
        };
        if let Some(rec) = rec {
            if let Err(err) = shared.store.write_record_v2(&rec) {
                if !report
                    .unconfirmed_agent_paths
                    .iter()
                    .any(|p| p == canonical_path)
                {
                    report
                        .unconfirmed_agent_paths
                        .push(canonical_path.to_string());
                }
                report
                    .errors
                    .push((canonical_path.to_string(), err.to_string()));
            }
        }
        emit_v2_subagent_updated(shared, sid);
    }

    async fn finish_noop_interrupt(
        pin: Option<OwnedRwLockReadGuard<()>>,
        taint_guard: ProvisionalTaintGuard,
        op_guard: OpGuard,
        previous_status: AgentStatus,
    ) -> Result<AgentInterruptResult, SubagentError> {
        drop(pin);
        let _ = taint_guard.rollback_pre_accept().await;
        let result = AgentInterruptResult { previous_status };
        op_guard.finish_ephemeral_ok(CachedOpResult::Interrupt(result.clone()));
        Ok(result)
    }

    async fn reserve_residency_slot_with_eviction(
        shared: &Arc<SharedTree>,
        excluded_seed: &HashSet<String>,
        cancel: &CancellationToken,
        barrier_cancel: &CancellationToken,
    ) -> Result<ResidencySlotGuard, SubagentError> {
        let mut excluded = excluded_seed.clone();
        loop {
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }
            if barrier_cancel.is_cancelled() {
                return Err(SubagentError::ShuttingDown);
            }
            {
                let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                if let Some(slot) = state.try_reserve_residency_slot() {
                    return Ok(slot);
                }
            }
            if !try_evict_one_resident(shared, &mut excluded, cancel, barrier_cancel).await? {
                return Err(SubagentError::CapacityExceeded);
            }
        }
    }

    async fn try_evict_one_resident(
        shared: &Arc<SharedTree>,
        excluded: &mut HashSet<String>,
        cancel: &CancellationToken,
        barrier_cancel: &CancellationToken,
    ) -> Result<bool, SubagentError> {
        loop {
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }
            if barrier_cancel.is_cancelled() {
                return Err(SubagentError::ShuttingDown);
            }
            // Snapshot running-bash status before taking TreeState lock.
            let bash_active: HashSet<String> = {
                let handles = shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .iter()
                    .filter(|(_, live)| !live.session_ref.running_tasks().is_empty())
                    .map(|(sid, _)| sid.clone())
                    .collect()
            };

            let picked = {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open(&state)?;
                let candidates =
                    state.eviction_candidates(excluded, &|sid| bash_active.contains(sid));
                let mut found = None;
                for cand in candidates {
                    let Some(node) = state.nodes_by_session.get(&cand.session_id) else {
                        continue;
                    };
                    let reload_lock = Arc::clone(&node.reload_lock);
                    let Ok(reload_guard) = reload_lock.try_lock_owned() else {
                        // Busy reloading/evicting; skip without blocking.
                        continue;
                    };
                    let Some(rt) = state.runtimes_by_session.get(&cand.session_id) else {
                        continue;
                    };
                    let Ok(write_guard) = Arc::clone(&rt.residency_gate).try_write_owned() else {
                        // Runtime pinned by an active send/drain/route; skip without blocking.
                        continue;
                    };
                    let runtime_gen = rt.runtime_gen;
                    found = Some((cand.session_id, runtime_gen, reload_guard, write_guard));
                    break;
                }
                if let Some((ref victim_sid, runtime_gen, _, _)) = found {
                    if let Some(rt) = state.runtimes_by_session.get_mut(victim_sid) {
                        rt.mark_stopping();
                    }
                    let fence_token = match shared.fence.admit_start() {
                        Ok(token) => token,
                        Err(err) => {
                            if let Some(rt) = state.runtimes_by_session.get_mut(victim_sid) {
                                if rt.runtime_gen == runtime_gen {
                                    rt.stopping = false;
                                }
                            }
                            return Err(err);
                        }
                    };
                    found.map(|(sid, gen, rg, wg)| (sid, gen, rg, wg, fence_token))
                } else {
                    None
                }
            };

            let Some((victim_sid, victim_gen, reload_guard, write_guard, fence_token)) = picked
            else {
                return Ok(false);
            };

            let victim_live = {
                let mut handles = shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                handles
                    .get_mut(&victim_sid)
                    .filter(|live| live.runtime_gen == victim_gen)
                    .and_then(|live| {
                        live.handle
                            .take()
                            .map(|h| (h, live.event_stop.clone(), live.event_task.take()))
                    })
            };

            let Some((victim_handle, event_stop, event_task)) = victim_live else {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(rt) = state.runtimes_by_session.get_mut(&victim_sid) {
                    if rt.runtime_gen == victim_gen {
                        rt.stopping = false;
                    }
                }
                excluded.insert(victim_sid);
                continue;
            };

            let (tx, rx) = oneshot::channel();
            let shared_task = Arc::clone(shared);
            let victim_sid_task = victim_sid.clone();
            // Detached task holds fence_token + reload_guard + write_guard so caller cancellation
            // never leaves a half-stopped victim or allows replacement before shutdown confirms!
            tokio::spawn(async move {
                let _token = fence_token;
                let _reload_guard = reload_guard;
                let _write_guard = write_guard;

                let shutdown_res = victim_handle.shutdown_with_report().await;
                let cleanup_ok = match shutdown_res {
                    Ok(report) => {
                        if !report.cleanup_unconfirmed_task_ids.is_empty() || report.timed_out {
                            Err(format!(
                                "eviction cleanup unconfirmed for '{victim_sid_task}'"
                            ))
                        } else {
                            Ok(())
                        }
                    }
                    Err(msg) => Err(msg),
                };

                match cleanup_ok {
                    Ok(()) => {
                        event_stop.cancel();
                        if let Some(task) = event_task {
                            let _ = task.await;
                        }
                        shared_task
                            .live_handles
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&victim_sid_task);
                        let rec = {
                            let mut state =
                                shared_task.tree.lock().unwrap_or_else(|p| p.into_inner());
                            if state
                                .runtimes_by_session
                                .get(&victim_sid_task)
                                .is_some_and(|rt| rt.runtime_gen == victim_gen)
                            {
                                state.unload_runtime(&victim_sid_task);
                            }
                            if let Some(node) = state.nodes_by_session.get_mut(&victim_sid_task) {
                                if node.status != AgentStatus::Shutdown {
                                    node.resumable = node.session_path.is_some()
                                        && node.reload_failure.is_none()
                                        && !node.uninitialized_tombstone;
                                }
                                node.updated_at = utc_now();
                                node_to_record_v2(node, false).ok()
                            } else {
                                None
                            }
                        };
                        if let Some(rec) = rec {
                            let _ = shared_task.store.write_record_v2(&rec);
                        }
                        emit_v2_subagent_updated(&shared_task, &victim_sid_task);
                        shared_task.turn_settled.notify_waiters();
                        let _ = tx.send(Ok(()));
                    }
                    Err(msg) => {
                        // Retain slot and mark stop_failed so replacement cannot proceed until resolved.
                        {
                            let mut handles = shared_task
                                .live_handles
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            if let Some(live) = handles.get_mut(&victim_sid_task) {
                                if live.runtime_gen == victim_gen {
                                    live.handle = Some(victim_handle);
                                    live.event_task = event_task;
                                }
                            }
                        }
                        {
                            let mut state =
                                shared_task.tree.lock().unwrap_or_else(|p| p.into_inner());
                            if let Some(rt) = state.runtimes_by_session.get_mut(&victim_sid_task) {
                                if rt.runtime_gen == victim_gen {
                                    rt.mark_stop_failed();
                                }
                            }
                        }
                        let _ = tx.send(Err(SubagentError::Runtime(msg)));
                    }
                }
            });

            return tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                res = rx => match res {
                    Ok(Ok(())) => Ok(true),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(SubagentError::Runtime("eviction task dropped".into())),
                }
            };
        }
    }

    async fn route_turn_terminal_shared(
        shared: &Arc<SharedTree>,
        session_id: &str,
        runtime_gen: u64,
        turn_id: &str,
        status: AgentTurnStatus,
        message: Option<String>,
        truncated: bool,
    ) {
        park_optional_gate(&shared.terminal_route_gate).await;
        let raw_text = message.unwrap_or_default();
        let (bounded_body, capped) = cap_notice(&raw_text);
        let final_truncated = truncated || capped;

        let (
            sender_record,
            parent_session_id,
            parent_pin,
            parent_gen,
            parent_idle_flush,
        ) = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let disp = state.record_turn_terminal(
                session_id,
                runtime_gen,
                turn_id,
                status,
                Some(bounded_body.clone()),
                final_truncated,
            );
            let TerminalDisposition::Deliver {
                parent_session_id,
                initiator_session_id,
                agent_status,
                superseded_or_retired,
            } = disp
            else {
                return;
            };

            shared.turn_settled.notify_waiters();
            let sender_resident = state.runtimes_by_session.contains_key(session_id);
            let Some(sender_path) = state.nodes_by_session.get_mut(session_id).map(|node| {
                if !superseded_or_retired {
                    node.activity_name = None;
                    node.activity_summary = None;
                }
                node.canonical_path.clone()
            }) else {
                return;
            };

            let summary_label = format!("turn {} ({})", turn_id, status_label(agent_status));
            let mut undelivered_reason_str: Option<&'static str> = None;
            let mut parent_pin = None;
            let mut parent_gen = None;
            let mut parent_idle_flush = false;

            // Deliver TurnResult body to direct parent (if present) atomically with terminal
            // status transition so wait_agent never races snapshots().
            if let Some(ref parent_id) = parent_session_id {
                let closed = state.admission_mode() == AdmissionMode::Closed;
                let parent_resident = state.runtimes_by_session.contains_key(parent_id);
                let accept_err: Option<&'static str> = match state.nodes_by_session.get(parent_id) {
                    None => Some("parent node not found"),
                    Some(pnode) if pnode.status == AgentStatus::Shutdown => {
                        Some("parent node is shut down")
                    }
                    Some(pnode) if !pnode.is_root() && !parent_resident && !pnode.resumable => {
                        Some("parent node is not resumable")
                    }
                    Some(_) if closed => Some("agent tree is closed"),
                    Some(_) => None,
                };

                if let Some(reason) = accept_err {
                    undelivered_reason_str = Some(reason);
                } else {
                    parent_pin = state
                        .runtimes_by_session
                        .get(parent_id)
                        .and_then(|rt| rt.try_pin_residency());
                    parent_gen = state
                        .runtimes_by_session
                        .get(parent_id)
                        .map(|rt| rt.runtime_gen);
                    parent_idle_flush = parent_pin.is_some()
                        && state
                            .runtimes_by_session
                            .get(parent_id)
                            .is_some_and(|rt| rt.active_turn_id.is_none() && !rt.stopping)
                        && state
                            .nodes_by_session
                            .get(parent_id)
                            .is_some_and(|pnode| pnode.status != AgentStatus::Running);

                    let msg_id = format!("turn-result:{session_id}:{turn_id}");
                    let draft = AgentMessageDraft {
                        message_id: msg_id.clone(),
                        sender_session_id: session_id.to_string(),
                        sender_path: sender_path.clone(),
                        recipient_session_id: parent_id.clone(),
                        recipient_path: state
                            .nodes_by_session
                            .get(parent_id)
                            .map(|n| n.canonical_path.clone())
                            .unwrap_or_default(),
                        kind: AgentMessageKind::TurnResult,
                        turn_id: Some(turn_id.to_string()),
                        status: Some(status),
                        body: bounded_body,
                        truncated: final_truncated,
                    };
                    if let Some(pnode) = state.nodes_by_session.get_mut(parent_id) {
                        let inbox_seq = pnode.inbox.enqueue(draft, DeliveryTiming::Note);
                        pnode.activity_log.push(
                            Some(inbox_seq),
                            Some(msg_id),
                            sender_path.clone(),
                            AgentMessageKind::TurnResult,
                            Some(turn_id.to_string()),
                            summary_label.clone(),
                        );
                    }
                }
            }

            // Post summary-only activity to initiating sibling when distinct from direct parent.
            if let Some(init_id) = initiator_session_id {
                if Some(&init_id) != parent_session_id.as_ref() {
                    if let Some(init_node) = state.nodes_by_session.get_mut(&init_id) {
                        if init_node.status != AgentStatus::Shutdown {
                            init_node.activity_log.push(
                                None,
                                None,
                                sender_path,
                                AgentMessageKind::TurnResult,
                                Some(turn_id.to_string()),
                                summary_label,
                            );
                        }
                    }
                }
            }

            let sender_record = state.nodes_by_session.get_mut(session_id).and_then(|snode| {
                let mut should_write = false;
                if let Some(reason) = undelivered_reason_str {
                    snode.undelivered_result_reason = Some(reason.to_string());
                    should_write = true;
                }
                if !superseded_or_retired
                    && !snode.is_root()
                    && snode.status != AgentStatus::Shutdown
                {
                    snode.resumable = snode.session_path.is_some()
                        && snode.reload_failure.is_none()
                        && !snode.uninitialized_tombstone;
                    snode.updated_at = utc_now();
                    should_write = true;
                }
                if should_write && !snode.is_root() && snode.status != AgentStatus::Shutdown {
                    node_to_record_v2(snode, sender_resident).ok()
                } else {
                    None
                }
            });

            (
                sender_record,
                parent_session_id,
                parent_pin,
                parent_gen,
                parent_idle_flush,
            )
        };

        if let Some(rec) = sender_record {
            let _ = shared.store.write_record_v2(&rec);
        }
        emit_v2_subagent_updated(shared, session_id);

        if let Some(ref parent_id) = parent_session_id {
            if parent_idle_flush {
                let parent_ref = {
                    let handles = shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    handles
                        .get(parent_id)
                        .filter(|live| Some(live.runtime_gen) == parent_gen)
                        .map(|live| live.session_ref.clone())
                };
                if let Some(pref) = parent_ref {
                    if let Err(msg) = pref.drain_agent_inbox(false, None, None, None).await {
                        if msg.contains("session actor closed") && parent_id != &shared.root_session_id
                        {
                            drop(parent_pin);
                            if let Some(pgen) = parent_gen {
                                purge_dead_child_runtime(shared, parent_id, pgen);
                            }
                        }
                    }
                }
            } else {
                drop(parent_pin);
            }
        }
    }

    async fn commit_accepted_spawn_parts(
        shared: Arc<SharedTree>,
        mut parts: PendingSpawnCleanup,
        ctx: AcceptedSpawnContext,
    ) -> Result<AgentSpawnResult, SubagentError> {
        let pre_commit_shutting_down = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state.admission_mode() == AdmissionMode::Closed
                || state
                    .nodes_by_session
                    .get(&ctx.caller_session_id)
                    .is_some_and(|n| n.status == AgentStatus::Shutdown)
        };
        if pre_commit_shutting_down {
            parts.run(SubagentError::ShuttingDown).await;
            return Err(SubagentError::ShuttingDown);
        }

        if let Some(taint) = parts.taint_guard.take() {
            let _ = taint.finalize().await;
        }

        let mut runtime = ResidentRuntime::new(ctx.runtime_gen);
        runtime.permission_waiting_count = Arc::clone(&ctx.waiting_counter);

        let result = AgentSpawnResult {
            task_name: ctx.canonical_path.clone(),
        };

        let commit_outcome: Result<(Option<AgentRecordV2>, Option<(TurnOutcome, bool)>), SubagentError> = {
            let mut pending_init = shared
                .pending_initial_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let early = pending_init
                .remove(&ctx.child_session_id)
                .and_then(|e| e.early_terminal);
            drop(pending_init);

            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let caller_shutting_down = state.admission_mode() == AdmissionMode::Closed
                || state
                    .nodes_by_session
                    .get(&ctx.caller_session_id)
                    .is_some_and(|n| n.status == AgentStatus::Shutdown);
            if caller_shutting_down {
                Err(SubagentError::ShuttingDown)
            } else {
                (|| {
                    let expected_path = parts
                        .path_guard
                        .as_ref()
                        .ok_or_else(|| {
                            SubagentError::Runtime("missing path reservation guard".into())
                        })?
                        .canonical_path()
                        .to_string();
                    if !state.nodes_by_session.contains_key(&ctx.child_session_id) {
                        return Err(SubagentError::NotFound);
                    }
                    if !matches!(
                        state.path_to_session.get(&expected_path),
                        Some(PathEntry::ReservedPlaceholder)
                    ) {
                        return Err(SubagentError::Runtime(format!(
                            "missing reserved placeholder for '{expected_path}'"
                        )));
                    }
                    if state.runtimes_by_session.contains_key(&ctx.child_session_id) {
                        return Err(SubagentError::Runtime(format!(
                            "session '{}' already has a resident runtime",
                            ctx.child_session_id
                        )));
                    }
                    if state.has_admitted_turn(&ctx.child_session_id, &ctx.turn_id) {
                        return Err(SubagentError::Runtime(format!(
                            "duplicate turn_id '{}' for session '{}'",
                            ctx.turn_id, ctx.child_session_id
                        )));
                    }

                    // Pre-validation passed: commit guards cannot fail or drop uncommitted in-lock.
                    let mut path_guard = parts.path_guard.take().expect("path guard");
                    let slot_guard = parts.slot_guard.take().expect("slot guard");

                    if let Some(node) = state.nodes_by_session.get_mut(&ctx.child_session_id) {
                        node.status = AgentStatus::Running;
                        node.uninitialized_tombstone = false;
                        node.resumable = true;
                        node.updated_at = utc_now();
                    }
                    path_guard
                        .commit_in_lock(&mut state, ctx.child_session_id.clone())
                        .expect("pre-validated path placeholder");
                    slot_guard
                        .commit(&mut state, ctx.child_session_id.clone(), runtime)
                        .expect("pre-validated residency slot");
                    let exec_permit_ref = parts.exec_permit.as_deref();
                    state
                        .record_turn_started(
                            &ctx.child_session_id,
                            ctx.runtime_gen,
                            &ctx.turn_id,
                            Some(ctx.caller_session_id.clone()),
                            exec_permit_ref,
                            Some(ctx.initial_msg_id.clone()),
                        )
                        .expect("pre-validated turn start");
                    let mut early_dispatch = None;
                    if let Some((outcome, _allow_chain)) = early {
                        let _ = state.finish_turn_and_claim_next(
                            &ctx.child_session_id,
                            &ctx.turn_id,
                            &outcome,
                            false,
                        );
                        if let Some(node) = state.nodes_by_session.get_mut(&ctx.child_session_id) {
                            node.resumable = node.session_path.is_some()
                                && node.status != AgentStatus::Shutdown
                                && node.reload_failure.is_none()
                                && !node.uninitialized_tombstone;
                        }
                        let stopping_or_closed =
                            state.admission_mode() != AdmissionMode::Open || shared.fence.is_closed();
                        early_dispatch = Some((outcome, stopping_or_closed));
                    }
                    state.touch_lru(&ctx.caller_session_id);
                    let mut op_guard = parts.op_guard.take().expect("op guard");
                    op_guard.commit_in_lock(&mut state, CachedOpResult::Spawn(result.clone()));

                    let rec = state
                        .nodes_by_session
                        .get_mut(&ctx.child_session_id)
                        .and_then(|node| node_to_record_v2(node, true).ok());
                    Ok((rec, early_dispatch))
                })()
            }
        };
        let (record_to_write, early_terminal_dispatch) = match commit_outcome {
            Ok(v) => v,
            Err(err) => {
                parts.run(err.clone()).await;
                return Err(err);
            }
        };

        drop(parts.exec_permit.take());
        if let Some(rec) = record_to_write {
            let _ = shared.store.write_record_v2(&rec);
        }
        emit_v2_subagent_updated(&shared, &ctx.child_session_id);
        if let Some((outcome, stopping_or_closed)) = early_terminal_dispatch {
            shared.turn_settled.notify_waiters();
            let shared_term = Arc::clone(&shared);
            let sid = ctx.child_session_id;
            let tid = ctx.turn_id;
            let gen = ctx.runtime_gen;
            shared.terminal_tasks.spawn(async move {
                let partial = shared_term
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&sid)
                    .filter(|live| live.runtime_gen == gen)
                    .map(|live| {
                        let st = live.partial_text.lock().unwrap_or_else(|p| p.into_inner());
                        st.ended_turns
                            .get(&tid)
                            .cloned()
                            .unwrap_or_else(|| st.stream_partial.clone())
                    })
                    .unwrap_or_default();
                let (st, body) =
                    turn_status_and_body_from_outcome(&outcome, &partial, stopping_or_closed);
                route_turn_terminal_shared(&shared_term, &sid, gen, &tid, st, body, false).await;
            });
        }
        parts.fence_token = None;

        Ok(result)
    }

    fn spawn_child_event_task(
        shared: Arc<SharedTree>,
        session_id: String,
        runtime_gen: u64,
        mut events: SessionEventReceiver,
        partial_text: Arc<Mutex<EventTurnState>>,
        stop: CancellationToken,
        event_done: Arc<Notify>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => {
                        while let Ok(ev) = events.try_recv() {
                            handle_child_event(
                                &shared,
                                &session_id,
                                runtime_gen,
                                &partial_text,
                                &event_done,
                                ev,
                            )
                            .await;
                        }
                        partial_text
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .stream_closed = true;
                        event_done.notify_waiters();
                        return;
                    }
                    ev = events.recv() => match ev {
                        Some(ev) => {
                            handle_child_event(
                                &shared,
                                &session_id,
                                runtime_gen,
                                &partial_text,
                                &event_done,
                                ev,
                            )
                            .await;
                        }
                        None => {
                            partial_text
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .stream_closed = true;
                            event_done.notify_waiters();
                            return;
                        }
                    }
                }
            }
        })
    }

    fn emit_v2_subagent_updated(shared: &Arc<SharedTree>, session_id: &str) {
        if session_id == shared.root_session_id {
            return;
        }
        let Some(events) = shared.root_ref.event_sender() else {
            return;
        };
        let snapshot = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let Some(node) = state.nodes_by_session.get(session_id) else {
                return;
            };
            let is_committed = matches!(
                state.path_to_session.get(&node.canonical_path),
                Some(PathEntry::Committed(sid)) if sid == session_id
            );
            if !is_committed {
                return;
            }
            let resident = state.runtimes_by_session.contains_key(session_id);
            node.to_snapshot_v2(resident)
        };
        let _ = events.send(SessionEvent::SubagentUpdated { snapshot });
    }

    fn emit_child_transcript(shared: &Arc<SharedTree>, session_id: &str, event: SessionEvent) {
        if !mirrored_child_event(&event) {
            return;
        }
        let Some(events) = shared.root_ref.event_sender() else {
            return;
        };
        let (parent_session_id, agent_path, node_turn_id) = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let Some(node) = state.nodes_by_session.get(session_id) else {
                return;
            };
            let active_turn = state
                .runtimes_by_session
                .get(session_id)
                .and_then(|rt| rt.active_turn_id.clone());
            (
                node.parent_session_id.clone(),
                node.canonical_path.clone(),
                active_turn.or_else(|| node.last_turn_id.clone()),
            )
        };
        let turn_id = match &event {
            SessionEvent::PromptStarted { prompt_id, .. }
            | SessionEvent::TurnEnded { prompt_id, .. } => Some(prompt_id.clone()),
            _ => node_turn_id,
        };
        let tool_call_id = match &event {
            SessionEvent::ToolCallPrepared { call_id, .. }
            | SessionEvent::ToolStarted { call_id, .. }
            | SessionEvent::ToolFinished { call_id, .. } => Some(call_id.clone()),
            _ => None,
        };
        let correlation = AgentEventCorrelation {
            root_session_id: shared.root_session_id.clone(),
            parent_session_id,
            session_id: session_id.to_string(),
            agent_path,
            turn_id,
            tool_call_id,
        };
        let _ = events.send(SessionEvent::SubagentTranscript {
            correlation,
            event: Box::new(event),
        });
    }

    async fn handle_child_event(
        shared: &Arc<SharedTree>,
        session_id: &str,
        runtime_gen: u64,
        partial_text: &Arc<Mutex<EventTurnState>>,
        event_done: &Arc<Notify>,
        event: SessionEvent,
    ) {
        match event {
            SessionEvent::PromptStarted { .. } => {
                partial_text
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .stream_partial
                    .clear();
                {
                    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(node) = state.nodes_by_session.get_mut(session_id) {
                        node.segment_started_at = Some(utc_now());
                        node.activity_name = None;
                        node.activity_summary = None;
                    }
                }
                emit_v2_subagent_updated(shared, session_id);
                emit_child_transcript(shared, session_id, event);
            }
            SessionEvent::TextDelta { ref text } => {
                partial_text
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .stream_partial
                    .push_str(text);
                emit_child_transcript(shared, session_id, event);
            }
            SessionEvent::ToolStarted {
                ref name,
                ref summary,
                ..
            } => {
                {
                    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(node) = state.nodes_by_session.get_mut(session_id) {
                        node.activity_name = Some(name.clone());
                        node.activity_summary = Some(summary.clone());
                    }
                }
                emit_v2_subagent_updated(shared, session_id);
                emit_child_transcript(shared, session_id, event);
            }
            SessionEvent::ReasoningDelta { .. }
            | SessionEvent::ToolCallPrepared { .. }
            | SessionEvent::ToolFinished { .. }
            | SessionEvent::TaskStarted { .. }
            | SessionEvent::TaskCompleted { .. } => {
                emit_child_transcript(shared, session_id, event);
            }
            SessionEvent::TurnEnded { prompt_id, outcome } => {
                let transcript_ev = SessionEvent::TurnEnded {
                    prompt_id: prompt_id.clone(),
                    outcome: outcome.clone(),
                };
                let partial = {
                    let mut st = partial_text.lock().unwrap_or_else(|p| p.into_inner());
                    std::mem::take(&mut st.stream_partial)
                };
                let stopping_or_closed = {
                    let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    state.admission_mode() != AdmissionMode::Open
                        || shared.fence.is_closed()
                        || state
                            .runtimes_by_session
                            .get(session_id)
                            .is_some_and(|rt| rt.stopping)
                };
                let (turn_status, raw_body) =
                    turn_status_and_body_from_outcome(&outcome, &partial, stopping_or_closed);
                route_turn_terminal_shared(
                    shared,
                    session_id,
                    runtime_gen,
                    &prompt_id,
                    turn_status,
                    raw_body,
                    false,
                )
                .await;
                {
                    let mut st = partial_text.lock().unwrap_or_else(|p| p.into_inner());
                    if st.ended_turns.len() >= 128 {
                        st.ended_turns.clear();
                    }
                    st.ended_turns.insert(prompt_id, partial);
                }
                event_done.notify_waiters();
                emit_child_transcript(shared, session_id, transcript_ev);
            }
            _ => {}
        }
    }

    fn purge_dead_child_runtime(shared: &Arc<SharedTree>, session_id: &str, expected_gen: u64) {
        if session_id == shared.root_session_id {
            return;
        }
        {
            let mut handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if handles
                .get(session_id)
                .is_some_and(|live| live.runtime_gen == expected_gen)
            {
                if let Some(live) = handles.remove(session_id) {
                    live.event_stop.cancel();
                    if let Some(task) = live.event_task {
                        task.abort();
                    }
                }
            }
        }
        let (rec, should_emit) = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let matches_gen = state
                .runtimes_by_session
                .get(session_id)
                .is_some_and(|rt| rt.runtime_gen == expected_gen);
            if matches_gen {
                state.unload_runtime(session_id);
            }
            if let Some(node) = state.nodes_by_session.get_mut(session_id) {
                if node.status != AgentStatus::Shutdown {
                    node.status = AgentStatus::Errored;
                    if node.reload_failure.is_none() {
                        node.resumable =
                            node.session_path.is_some() && !node.uninitialized_tombstone;
                    }
                    node.updated_at = utc_now();
                    (node_to_record_v2(node, false).ok(), true)
                } else {
                    (None, false)
                }
            } else {
                (None, false)
            }
        };
        if let Some(rec) = rec {
            let _ = shared.store.write_record_v2(&rec);
        }
        if should_emit {
            emit_v2_subagent_updated(shared, session_id);
        }
        shared.turn_settled.notify_waiters();
    }

    fn mark_reload_failed(
        shared: &Arc<SharedTree>,
        session_id: &str,
        reload_err: ReloadConfigError,
    ) {
        let rec = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let resident = state.runtimes_by_session.contains_key(session_id);
            let Some(node) = state.nodes_by_session.get_mut(session_id) else {
                return;
            };
            node.resumable = false;
            node.reload_failure = Some(reload_err);
            node.updated_at = utc_now();
            node_to_record_v2(node, resident).ok()
        };
        if let Some(rec) = rec {
            let _ = shared.store.write_record_v2(&rec);
        }
        emit_v2_subagent_updated(shared, session_id);
    }

    async fn claim_wait_activity(
        shared: &Arc<SharedTree>,
        caller_session_id: &str,
        before_claim: Option<&SpawnTestGate>,
        cancel: &CancellationToken,
        barrier_cancel: &CancellationToken,
    ) -> Result<Vec<ActivityEvent>, SubagentError> {
        let has_unobserved = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let Some(node) = state.nodes_by_session.get(caller_session_id) else {
                return Err(SubagentError::NotFound);
            };
            node.activity_log.has_unobserved()
        };
        if !has_unobserved {
            return Ok(Vec::new());
        }
        if let Some(gate) = before_claim {
            super::park_wait_gate(gate, cancel, barrier_cancel).await?;
        }
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let Some(node) = state.nodes_by_session.get_mut(caller_session_id) else {
            return Err(SubagentError::NotFound);
        };
        Ok(node.activity_log.claim_new())
    }

    fn commit_send_snapshot_and_emit(
        shared: &Arc<SharedTree>,
        target_sid: &str,
        pending_task_line_update: Option<Option<String>>,
        persist_and_emit_update: bool,
    ) {
        if !persist_and_emit_update && pending_task_line_update.is_none() {
            return;
        }
        let (rec, should_emit) = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let resident = state.runtimes_by_session.contains_key(target_sid);
            let Some(node) = state.nodes_by_session.get_mut(target_sid) else {
                return;
            };
            if node.is_root() || node.status == AgentStatus::Shutdown {
                return;
            }
            if let Some(next_line) = pending_task_line_update {
                node.task_line = next_line;
            }
            node.updated_at = utc_now();
            (node_to_record_v2(node, resident).ok(), true)
        };
        if let Some(rec) = rec {
            let _ = shared.store.write_record_v2(&rec);
        }
        if should_emit {
            emit_v2_subagent_updated(shared, target_sid);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_accepted_send_activity(
        shared: &Arc<SharedTree>,
        target_sid: &str,
        inbox_seq: u64,
        message_id: &str,
        sender_path: &str,
        kind: AgentMessageKind,
        turn_id: Option<String>,
        summary: &'static str,
    ) {
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(node) = state.nodes_by_session.get_mut(target_sid) {
            node.in_flight_delivery_count = node.in_flight_delivery_count.saturating_sub(1);
            node.in_flight_message_ids.remove(message_id);
            let early_sampled = node.sampled_before_push.remove(message_id);
            node.activity_log.push(
                Some(inbox_seq),
                Some(message_id.to_string()),
                sender_path,
                kind,
                turn_id,
                summary,
            );
            if early_sampled {
                node.activity_log
                    .mark_delivered_seen_for_messages(&[message_id.to_string()]);
            }
        }
    }

    async fn is_inbox_seq_still_pending(
        shared: &Arc<SharedTree>,
        target_sid: &str,
        expected_gen: Option<u64>,
        inbox_seq: u64,
    ) -> bool {
        #[cfg(test)]
        park_optional_gate(&shared.pending_check_gate).await;

        let drain_lock = {
            let handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            handles
                .get(target_sid)
                .filter(|live| expected_gen.is_none_or(|g| live.runtime_gen == g))
                .map(|live| Arc::clone(&live.drain_lock))
        };
        let _guard = match drain_lock.as_ref() {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        state
            .nodes_by_session
            .get(target_sid)
            .is_some_and(|node| {
                node.inbox
                    .pending_envelopes()
                    .iter()
                    .any(|e| e.seq == inbox_seq)
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn rollback_or_handoff_idle_send(
        shared: &Arc<SharedTree>,
        target_sid: &str,
        runtime_gen: u64,
        turn_id: &str,
        prev_status: AgentStatus,
        prev_task_line: Option<String>,
        inbox_seq: u64,
        message_id: &str,
        allow_handoff: bool,
    ) -> Option<NextAgentTurn> {
        let next = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(node) = state.nodes_by_session.get_mut(target_sid) {
                node.in_flight_delivery_count = node.in_flight_delivery_count.saturating_sub(1);
                node.in_flight_message_ids.remove(message_id);
                node.sampled_before_push.remove(message_id);
                node.inbox.commit_delivered(&[inbox_seq]);
            }
            state.rollback_or_handoff_unstarted_turn(
                target_sid,
                runtime_gen,
                turn_id,
                prev_status,
                prev_task_line,
                allow_handoff,
            )
        };
        if next.is_none() {
            shared.turn_settled.notify_waiters();
        }
        next
    }

    fn rollback_handoff_turn(
        shared: &Arc<SharedTree>,
        target_sid: &str,
        runtime_gen: u64,
        turn_id: &str,
        prev_status: AgentStatus,
        prev_task_line: Option<String>,
    ) {
        {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state.rollback_unstarted_turn(
                target_sid,
                runtime_gen,
                turn_id,
                prev_status,
                prev_task_line,
            );
        }
        shared.turn_settled.notify_waiters();
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_handoff_wake(
        shared: Arc<SharedTree>,
        fence_token: TaskTrackerToken,
        barrier_cancel: CancellationToken,
        pin: Option<OwnedRwLockReadGuard<()>>,
        target_sid: String,
        runtime_gen: u64,
        prev_status: AgentStatus,
        prev_task_line: Option<String>,
        next_turn: NextAgentTurn,
    ) {
        let _fence = fence_token;
        let target_ref = {
            let handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            handles
                .get(&target_sid)
                .filter(|live| {
                    live.runtime_gen == runtime_gen || target_sid == shared.root_session_id
                })
                .map(|live| live.session_ref.clone())
        };
        let Some(target_ref) = target_ref else {
            rollback_handoff_turn(
                &shared,
                &target_sid,
                runtime_gen,
                &next_turn.turn_id,
                prev_status,
                prev_task_line,
            );
            drop(pin);
            drop(next_turn.execution_permit);
            emit_v2_subagent_updated(&shared, &target_sid);
            return;
        };

        let mut attempts = 0usize;
        loop {
            attempts += 1;
            let (accept_tx, mut accept_rx) = oneshot::channel();
            if target_ref
                .command_sender()
                .send(SessionCommand::DrainAgentInbox {
                    wake_if_idle: true,
                    turn_id: Some(next_turn.turn_id.clone()),
                    origin_message_id: next_turn.origin_message_id.clone(),
                    execution_permit: next_turn
                        .execution_permit
                        .as_ref()
                        .map(|p| Arc::clone(p) as Arc<dyn Any + Send + Sync>),
                    accept: accept_tx,
                })
                .is_err()
            {
                rollback_handoff_turn(
                    &shared,
                    &target_sid,
                    runtime_gen,
                    &next_turn.turn_id,
                    prev_status,
                    prev_task_line,
                );
                drop(pin);
                drop(next_turn.execution_permit);
                purge_dead_child_runtime(&shared, &target_sid, runtime_gen);
                return;
            }

            let accept_wait = tokio::select! {
                biased;
                _ = barrier_cancel.cancelled() => Err(()),
                _ = shared.shutdown_cancel.cancelled() => Err(()),
                res = tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, &mut accept_rx) => Ok(res),
            };

            match accept_wait {
                Ok(Ok(Ok(Ok(_)))) => {
                    // Target accepted the replacement wake turn; permit lives in RunningTurn/QueuedPrompt.
                    commit_send_snapshot_and_emit(&shared, &target_sid, None, true);
                    return;
                }
                Ok(Ok(Err(_))) => {
                    rollback_handoff_turn(
                        &shared,
                        &target_sid,
                        runtime_gen,
                        &next_turn.turn_id,
                        prev_status,
                        prev_task_line,
                    );
                    drop(pin);
                    drop(next_turn.execution_permit);
                    purge_dead_child_runtime(&shared, &target_sid, runtime_gen);
                    return;
                }
                Ok(Ok(Ok(Err(msg)))) => {
                    if msg.contains("shut down") || msg.contains("closed") {
                        rollback_handoff_turn(
                            &shared,
                            &target_sid,
                            runtime_gen,
                            &next_turn.turn_id,
                            prev_status,
                            prev_task_line,
                        );
                        drop(pin);
                        drop(next_turn.execution_permit);
                        purge_dead_child_runtime(&shared, &target_sid, runtime_gen);
                        return;
                    }
                    if msg.contains("cancelled") && attempts < 10 && !shared.fence.is_closed() {
                        let interrupted = tokio::select! {
                            biased;
                            _ = barrier_cancel.cancelled() => true,
                            _ = shared.shutdown_cancel.cancelled() => true,
                            _ = tokio::time::sleep(Duration::from_millis(10)) => false,
                        };
                        if !interrupted && !shared.fence.is_closed() {
                            continue;
                        }
                    }
                    rollback_handoff_turn(
                        &shared,
                        &target_sid,
                        runtime_gen,
                        &next_turn.turn_id,
                        prev_status,
                        prev_task_line,
                    );
                    drop(pin);
                    drop(next_turn.execution_permit);
                    emit_v2_subagent_updated(&shared, &target_sid);
                    return;
                }
                Ok(Err(_)) | Err(()) => {
                    if check_cancelled_accept(&mut accept_rx).is_none() {
                        rollback_handoff_turn(
                            &shared,
                            &target_sid,
                            runtime_gen,
                            &next_turn.turn_id,
                            prev_status,
                            prev_task_line,
                        );
                        drop(pin);
                        drop(next_turn.execution_permit);
                        emit_v2_subagent_updated(&shared, &target_sid);
                    } else {
                        commit_send_snapshot_and_emit(&shared, &target_sid, None, true);
                    }
                    return;
                }
            }
        }
    }

    fn rollback_uncommitted_idle_note(
        shared: &Arc<SharedTree>,
        target_sid: &str,
        inbox_seq: u64,
        message_id: &str,
    ) {
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(node) = state.nodes_by_session.get_mut(target_sid) {
            node.in_flight_delivery_count = node.in_flight_delivery_count.saturating_sub(1);
            node.in_flight_message_ids.remove(message_id);
            node.sampled_before_push.remove(message_id);
            node.inbox.commit_delivered(&[inbox_seq]);
        }
    }

    fn check_cancelled_accept(
        accept_rx: &mut oneshot::Receiver<Result<String, String>>,
    ) -> Option<String> {
        accept_rx.close();
        match accept_rx.try_recv() {
            Ok(Ok(admitted)) => Some(admitted),
            _ => None,
        }
    }

    fn ensure_open(state: &TreeState) -> Result<(), SubagentError> {
        match state.admission_mode() {
            AdmissionMode::Open => Ok(()),
            AdmissionMode::Barrier | AdmissionMode::Closed => Err(SubagentError::ShuttingDown),
        }
    }

    fn ensure_open_non_root_send_eligible<'a>(
        state: &'a TreeState,
        target_sid: &str,
    ) -> Result<&'a TreeNode, SubagentError> {
        ensure_open(state)?;
        let node = state
            .nodes_by_session
            .get(target_sid)
            .ok_or(SubagentError::NotFound)?;
        validate_non_root_send_eligible(state, node)?;
        Ok(node)
    }

    fn checked_node_session_path(
        shared: &SharedTree,
        sid: &str,
        path: &str,
    ) -> Result<PathBuf, SubagentError> {
        if sid == shared.root_session_id {
            let candidate = Path::new(path);
            if candidate != shared.root_ref.session_path() {
                return Err(transcript_unavailable());
            }
            if let Ok(meta) = std::fs::symlink_metadata(candidate) {
                if meta.file_type().is_symlink() {
                    return Err(transcript_unavailable());
                }
            }
            Ok(candidate.to_path_buf())
        } else {
            shared.store.checked_transcript_path(Path::new(path))
        }
    }

    fn lookup_committed_task_owner(
        shared: &SharedTree,
        target_sid: &str,
    ) -> Result<(Option<String>, Arc<tokio::sync::Mutex<()>>, Option<SessionRef>), SubagentError>
    {
        let (session_path, reload_lock, is_resident) = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let Some(node) = state.nodes_by_session.get(target_sid) else {
                return Err(SubagentError::NotFound);
            };
            let committed = node.is_root()
                || matches!(
                    state.path_to_session.get(&node.canonical_path),
                    Some(PathEntry::Committed(sid)) if sid == target_sid
                );
            if !committed {
                return Err(SubagentError::NotFound);
            }
            (
                node.session_path.clone(),
                Arc::clone(&node.reload_lock),
                state.runtimes_by_session.contains_key(target_sid),
            )
        };
        let live_ref = if is_resident {
            shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(target_sid)
                .map(|live| live.session_ref.clone())
        } else {
            None
        };
        Ok((session_path, reload_lock, live_ref))
    }

    fn validate_message_text(message: &str) -> Result<(), SubagentError> {
        if message.trim().is_empty() {
            return Err(SubagentError::InvalidArguments(
                "message must not be blank".into(),
            ));
        }
        if message.len() > MAX_MESSAGE_BYTES {
            return Err(SubagentError::InvalidArguments(format!(
                "message exceeds {} bytes",
                MAX_MESSAGE_BYTES
            )));
        }
        Ok(())
    }

    fn validate_call_id(call_id: &str) -> Result<(), SubagentError> {
        if call_id.trim().is_empty() {
            return Err(SubagentError::InvalidArguments(
                "missing runtime tool call_id".into(),
            ));
        }
        Ok(())
    }

    fn validate_non_root_send_eligible(
        state: &TreeState,
        node: &TreeNode,
    ) -> Result<(), SubagentError> {
        if node.status == AgentStatus::Shutdown {
            return Err(SubagentError::NotResumable(
                "agent identity has been shut down".into(),
            ));
        }
        let resident = state.runtimes_by_session.get(&node.session_id);
        match resident {
            Some(rt) => {
                if rt.stopping {
                    return Err(SubagentError::ShuttingDown);
                }
                Ok(())
            }
            None => {
                if !node.resumable {
                    let reason = node
                        .reload_failure
                        .map(|e| e.as_str().to_string())
                        .unwrap_or_else(|| "agent is not resumable".to_string());
                    return Err(SubagentError::NotResumable(reason));
                }
                Ok(())
            }
        }
    }

    fn resolve_caller_origin(
        shared: &Arc<SharedTree>,
        caller_session_id: &str,
        caller_turn_id: Option<&str>,
        caller_call_id: &str,
        taint_session: Option<&Arc<CallerTaintSession>>,
    ) -> CallerTurnOrigin {
        let fallback_is_user = caller_session_id == shared.root_session_id;
        if let Some(session) = taint_session {
            return session.origin_for_call(caller_turn_id, caller_call_id, fallback_is_user);
        }
        if fallback_is_user {
            CallerTurnOrigin::UserTurn {
                session_id: caller_session_id.to_string(),
                turn_id: caller_turn_id.unwrap_or_default().to_string(),
                tool_call_id: caller_call_id.to_string(),
            }
        } else {
            CallerTurnOrigin::AgentWake {
                session_id: caller_session_id.to_string(),
                turn_id: caller_turn_id.unwrap_or_default().to_string(),
                tool_call_id: caller_call_id.to_string(),
            }
        }
    }

    fn turn_status_and_body_from_outcome(
        outcome: &TurnOutcome,
        partial: &str,
        stopping_or_closed: bool,
    ) -> (AgentTurnStatus, Option<String>) {
        match outcome {
            TurnOutcome::Completed { final_text } => {
                (AgentTurnStatus::Completed, Some(final_text.clone()))
            }
            TurnOutcome::Empty => (AgentTurnStatus::Completed, Some(String::new())),
            TurnOutcome::Cancelled => {
                let body = if partial.is_empty() {
                    super::CANCELLED_BODY.to_string()
                } else {
                    partial.to_string()
                };
                (AgentTurnStatus::Interrupted, Some(body))
            }
            TurnOutcome::Error { message }
                if message == SHUTDOWN_TURN_ERROR && stopping_or_closed =>
            {
                (AgentTurnStatus::Interrupted, Some(message.clone()))
            }
            TurnOutcome::Error { message } => (AgentTurnStatus::Errored, Some(message.clone())),
            TurnOutcome::MaxTurnsReached { limit } => (
                AgentTurnStatus::Errored,
                Some(format!("The turn reached the maximum of {limit} steps.")),
            ),
            TurnOutcome::StationarityEnded => (
                AgentTurnStatus::Errored,
                Some("The turn ended after repeated identical steps.".to_string()),
            ),
            TurnOutcome::Steered { .. } => (AgentTurnStatus::Interrupted, None),
        }
    }

    fn status_label(status: AgentStatus) -> &'static str {
        match status {
            AgentStatus::PendingInit => "pending_init",
            AgentStatus::Running => "running",
            AgentStatus::Completed => "completed",
            AgentStatus::Errored => "errored",
            AgentStatus::Interrupted => "interrupted",
            AgentStatus::Shutdown => "shutdown",
        }
    }

    fn format_wait_message(clamped: bool, effective_ms: u64, body: String) -> String {
        if clamped {
            let prefix = format!("Wait timeout clamped to minimum {effective_ms} ms.");
            if body.trim().is_empty() {
                prefix
            } else {
                format!("{prefix} {body}")
            }
        } else {
            body
        }
    }

    fn format_activity_summary(events: &[ActivityEvent]) -> String {
        events
            .iter()
            .map(|ev| {
                let kind = match ev.kind {
                    AgentMessageKind::Message => "message",
                    AgentMessageKind::Followup => "followup",
                    AgentMessageKind::TurnResult => "turn_result",
                };
                format!("[{} {}] {}", ev.sender_path, kind, ev.summary)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn node_to_record_v2(
        node: &mut TreeNode,
        resident: bool,
    ) -> Result<AgentRecordV2, SubagentError> {
        let parent_session_id = node.parent_session_id.clone().ok_or_else(|| {
            SubagentError::Persistence("cannot persist root node as AgentRecordV2".into())
        })?;
        let creation_config = node.creation_config.clone().ok_or_else(|| {
            SubagentError::Persistence("missing creation_config on child node".into())
        })?;
        node.persist_seq = node.persist_seq.saturating_add(1);
        let snapshot = node.to_snapshot_v2(resident);
        Ok(AgentRecordV2 {
            version: AGENT_RECORD_V2_VERSION,
            root_session_id: node.root_session_id.clone(),
            session_id: node.session_id.clone(),
            parent_session_id,
            canonical_path: node.canonical_path.clone(),
            task_name: node.task_name.clone(),
            role_name: node.role_name.clone(),
            fork_turns: node.fork_turns,
            last_turn_id: node.last_turn_id.clone(),
            turn_effects: Vec::new(),
            status: node.status,
            resumable: node.resumable,
            reload_failure: node.reload_failure,
            undelivered_result_reason: node.undelivered_result_reason.clone(),
            creation_config,
            snapshot,
            created_at: node.created_at.clone(),
            updated_at: node.updated_at.clone(),
            last_used_seq: node.last_used_seq,
            persist_seq: node.persist_seq,
            uninitialized_tombstone: node.uninitialized_tombstone,
        })
    }
}
