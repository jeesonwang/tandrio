use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::io::{BufRead, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use agent::RoleCatalog;
use async_trait::async_trait;
use protocol::{
    AgentMessageDraft, AgentMessageKind, AgentTurnStatus, ConversationItem, ImageRef, ImageSpan,
    ThinkingLevel,
};
use tokio::sync::{oneshot, Notify, OwnedRwLockReadGuard};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tokio_util::task::task_tracker::TaskTrackerToken;
use tokio_util::task::TaskTracker;
use tools::{
    AgentControl, AgentInterruptResult, AgentListResult, AgentMessageMode, AgentPath,
    AgentSendResult, AgentSnapshot, AgentSpawnResult, AgentStatus, AgentWaitResult, ForkTurns,
    HostCancelOutcome, KillOutcome, PathError, SessionPolicy, SubagentError,
    SubagentUserSubmitOutcome, TaskLogPage, TaskLogStore, TaskPhase, TaskRecordSnapshot,
    TreeCleanupReport, WaitBounds, LIST_AGENTS_MAX_RESPONSE_BYTES,
};

use super::boot::SubagentBoot;
use super::config::{
    ChildConfigResolver, ReloadConfigError, SubagentOrigins, DEFAULT_MAX_RESIDENT_SUBAGENTS,
};
use super::control_slot::AgentControlSlot;
use super::control_view::{self, AgentControlView};
use super::factory::{
    remove_staged_artifacts_sync, ChildSessionFactory, ReloadRequest, SpawnRequest,
    StagedChildArtifacts,
};
#[cfg(any(test, feature = "test-support"))]
use super::factory::{SpawnPause, SpawnTestGate};
use super::fork;
use super::inbox::{ActivityEvent, DeliveryTiming};
use super::store::{
    AgentRecord, MailPhase, PendingResultMail, SubagentStore, AGENT_RECORD_VERSION,
};
use super::taint::{
    CallerTaintCoordinator, CallerTaintSession, CallerTurnOrigin, ProvisionalTaintGuard,
    SessionCheckpointTaint, TurnEffectKind,
};
use super::tree::{
    agent_status_from_turn_outcome, task_line_from, AbandonedTeardownCollector, AdmissionMode,
    CachedOpResult, ExecutionPermit, FenceBarrierGuard, IdempotencyKey, OpAdmission, OpFingerprint,
    OpGuard, PathEntry, PathReservationGuard, PendingInitialTurn, ResidencySlotGuard,
    ResidentRuntime, TeardownGuard, TerminalDisposition, TreeAdmissionFence, TreeNode, TreeState,
};
use crate::session::rewind_state::RewindAdmission;
use crate::session::turn::RootSampleText;
use crate::session::COMPLETION_NOTICE_BYTES as MAX_NOTICE_BYTES;
use crate::session::{
    AgentEventCorrelation, AgentInboxDrainer, GuidanceHandoff, NextAgentTurn, SessionCommand,
    SessionEvent, SessionEventReceiver, SessionHandle, SessionRef, TurnOutcome,
    SHUTDOWN_TURN_ERROR,
};

const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const CANCELLED_BODY: &str = "The turn was cancelled.";
pub const DEFAULT_WAIT_COALESCE_MS: u64 = 1_500;

#[cfg(test)]
#[path = "manager_tests.rs"]
mod tests;

/// Test gates for `wait`. `SpawnTestGate::pause_at` is ignored.
#[cfg(any(test, feature = "test-support"))]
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
    pub coalesce_ms: Option<u64>,
}

#[cfg(any(test, feature = "test-support"))]
type ActiveWaitHooks = WaitTestHooks;

#[cfg(not(any(test, feature = "test-support")))]
#[derive(Clone, Default)]
struct ActiveWaitHooks;

#[cfg(any(test, feature = "test-support"))]
impl WaitTestHooks {
    async fn park_after_subscribe(
        &self,
        cancel: &CancellationToken,
        barrier_cancel: &CancellationToken,
    ) -> Result<(), SubagentError> {
        if let Some(ref gate) = self.after_subscribe_before_recheck {
            park_wait_gate(gate, cancel, barrier_cancel).await?;
        }
        Ok(())
    }

    async fn park_after_recheck(
        &self,
        cancel: &CancellationToken,
        barrier_cancel: &CancellationToken,
    ) -> Result<(), SubagentError> {
        if let Some(ref gate) = self.after_recheck_before_park {
            park_wait_gate(gate, cancel, barrier_cancel).await?;
        }
        Ok(())
    }

    fn notify_parked(&self) {
        if let Some(ref parked) = self.parked {
            parked.notify_one();
        }
    }

    async fn await_timeout(&self, deadline: tokio::time::Instant) {
        match self.timeout_fire {
            Some(ref fire) => fire.notified().await,
            None => tokio::time::sleep_until(deadline).await,
        }
    }

    async fn park_on_timeout(
        &self,
        cancel: &CancellationToken,
        barrier_cancel: &CancellationToken,
    ) -> Result<(), SubagentError> {
        if let Some(ref gate) = self.on_timeout_before_recheck {
            park_wait_gate(gate, cancel, barrier_cancel).await?;
        }
        Ok(())
    }

    async fn park_before_claim(
        &self,
        cancel: &CancellationToken,
        barrier_cancel: &CancellationToken,
    ) -> Result<(), SubagentError> {
        if let Some(ref gate) = self.before_claim {
            park_wait_gate(gate, cancel, barrier_cancel).await?;
        }
        Ok(())
    }

    fn coalesce_ms(&self) -> u64 {
        self.coalesce_ms.unwrap_or(DEFAULT_WAIT_COALESCE_MS)
    }
}

#[cfg(not(any(test, feature = "test-support")))]
impl ActiveWaitHooks {
    #[inline(always)]
    async fn park_after_subscribe(
        &self,
        _cancel: &CancellationToken,
        _barrier_cancel: &CancellationToken,
    ) -> Result<(), SubagentError> {
        Ok(())
    }

    #[inline(always)]
    async fn park_after_recheck(
        &self,
        _cancel: &CancellationToken,
        _barrier_cancel: &CancellationToken,
    ) -> Result<(), SubagentError> {
        Ok(())
    }

    #[inline(always)]
    fn notify_parked(&self) {}

    #[inline(always)]
    async fn await_timeout(&self, deadline: tokio::time::Instant) {
        tokio::time::sleep_until(deadline).await;
    }

    #[inline(always)]
    async fn park_on_timeout(
        &self,
        _cancel: &CancellationToken,
        _barrier_cancel: &CancellationToken,
    ) -> Result<(), SubagentError> {
        Ok(())
    }

    #[inline(always)]
    async fn park_before_claim(
        &self,
        _cancel: &CancellationToken,
        _barrier_cancel: &CancellationToken,
    ) -> Result<(), SubagentError> {
        Ok(())
    }

    #[inline(always)]
    fn coalesce_ms(&self) -> u64 {
        DEFAULT_WAIT_COALESCE_MS
    }
}

#[cfg(any(test, feature = "test-support"))]
fn active_wait_hooks(shared: &SharedTree) -> ActiveWaitHooks {
    shared
        .wait_hooks
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn active_wait_hooks(_shared: &SharedTree) -> ActiveWaitHooks {
    ActiveWaitHooks
}

#[derive(Clone, Copy)]
enum ManagerPausePoint {
    BeforeTaint,
    AfterActorCreated,
    BeforeInitialSubmit,
    BeforeAcceptObserve,
    AfterAcceptBeforeCommit,
}

#[cfg(any(test, feature = "test-support"))]
impl ManagerPausePoint {
    fn as_spawn_pause(self) -> SpawnPause {
        match self {
            Self::BeforeTaint => SpawnPause::BeforeTaint,
            Self::AfterActorCreated => SpawnPause::AfterActorCreated,
            Self::BeforeInitialSubmit => SpawnPause::BeforeInitialSubmit,
            Self::BeforeAcceptObserve => SpawnPause::BeforeAcceptObserve,
            Self::AfterAcceptBeforeCommit => SpawnPause::AfterAcceptBeforeCommit,
        }
    }
}

fn utc_now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

#[cfg(any(test, feature = "test-support"))]
async fn park_wait_gate(
    gate: &SpawnTestGate,
    cancel: &CancellationToken,
    lifetime: &CancellationToken,
) -> Result<(), SubagentError> {
    let release = gate.release.notified();
    tokio::pin!(release);
    release.as_mut().enable();
    gate.entered_count.fetch_add(1, Ordering::SeqCst);
    gate.entered.notify_one();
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

const NOTICE_JSON_FIXED_BYTES: usize = b"{\"type\":\"subagent_notice\",\"notice_seq\":18446744073709551615,\"agent_id\":\"\",\"status\":\"cancelled\",\"submission_id\":\"\",\"message\":\"\",\"result_truncated\":false}\n".len();

fn notice_wrapper_bound(outcome: &TurnOutcome) -> usize {
    match outcome {
        TurnOutcome::WaitingUser { message, .. } => {
            ("waiting for your reply: ".len() + message.len()).min(MAX_NOTICE_BYTES + 4)
        }
        TurnOutcome::MaxTurnsReached { .. } => {
            "The turn reached the maximum of 4294967295 steps.".len()
        }
        _ => 0,
    }
}

pub(crate) fn supervisor_storage_bound(event: &SessionEvent) -> usize {
    const NOTICED_PROMPT_OVERHEAD: usize = 96;
    match event {
        SessionEvent::TextDelta { text } if !text.is_empty() => MAX_NOTICE_BYTES + 4,
        SessionEvent::TurnEnded { prompt_id, .. }
        | SessionEvent::PromptCompletedBeforeStart { prompt_id, .. } => {
            NOTICED_PROMPT_OVERHEAD.saturating_add(prompt_id.len())
        }
        _ => 0,
    }
}

pub(crate) fn supervisor_notice_bound(event: &SessionEvent, agent: &str) -> usize {
    let (prompt, outcome) = match event {
        SessionEvent::TurnEnded {
            prompt_id, outcome, ..
        }
        | SessionEvent::PromptCompletedBeforeStart {
            prompt_id, outcome, ..
        } => (prompt_id, outcome),
        _ => return 0,
    };
    notice_workspace_bound(agent.len(), prompt.len(), notice_wrapper_bound(outcome))
}

pub(crate) fn notice_workspace_bound(agent: usize, prompt: usize, wrapper: usize) -> usize {
    const NOTICE_SETTLEMENT_OVERHEAD: usize = 256;
    let draft = agent
        .saturating_add(prompt)
        .saturating_add(MAX_NOTICE_BYTES);
    wrapper
        .saturating_add(2 * draft)
        .saturating_add(agent + 2 * prompt + MAX_NOTICE_BYTES)
        .saturating_add(NOTICE_SETTLEMENT_OVERHEAD)
        .saturating_add(agent)
        .saturating_add(chat::native_history_growth_bytes())
        .saturating_add(6 * draft + NOTICE_JSON_FIXED_BYTES)
}

#[derive(Clone)]
pub(crate) struct PreparedPresentationCache {
    shared: Weak<SharedTree>,
    cache: Weak<crate::session::PresentationCache>,
    entry: Arc<crate::PresentationAssociation>,
    expected: Option<Arc<crate::PresentationAssociation>>,
}

impl PreparedPresentationCache {
    fn new(
        shared: Weak<SharedTree>,
        cache: Weak<crate::session::PresentationCache>,
        entry: Arc<crate::PresentationAssociation>,
        expected: Option<Arc<crate::PresentationAssociation>>,
    ) -> Self {
        Self {
            shared,
            cache,
            entry,
            expected,
        }
    }

    pub(crate) fn commit(&self) {
        let (Some(shared), Some(cache)) = (self.shared.upgrade(), self.cache.upgrade()) else {
            return;
        };
        let (matches_snapshot, _) = {
            let state = shared.tree.lock().unwrap_or_else(|e| e.into_inner());
            let sid = &self.entry.association.agent_id;
            let matched = state.nodes_by_session.get(sid).is_some_and(|node| {
                let runtime = state.runtimes_by_session.get(sid);
                let resident = runtime.is_some();
                let active_turn_id = runtime.and_then(|rt| rt.active_turn_id.clone());
                let waiting_for_approval = runtime
                    .is_some_and(|rt| rt.permission_waiting_count.load(Ordering::SeqCst) > 0);
                node.to_snapshot(resident, active_turn_id, waiting_for_approval)
                    == self.entry.association.snapshot
            });
            (matched, ())
        };
        if !matches_snapshot {
            return;
        }
        let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
        let unchanged = match (&*cache, &self.expected) {
            (Some(current), Some(expected)) => Arc::ptr_eq(current, expected),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            *cache = Some(self.entry.clone());
        }
    }
}

pub(crate) fn mirrored_child_event(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::DisplayStarted { .. }
            | SessionEvent::StreamStarted
            | SessionEvent::ToolOutputDelta { .. }
            | SessionEvent::ToolOutputBytes { .. }
            | SessionEvent::ToolPhaseChanged { .. }
            | SessionEvent::SubagentUpdated { .. }
            | SessionEvent::AgentMessageReceived { .. }
            | SessionEvent::SubagentStatusChanged { .. }
            | SessionEvent::SubagentTranscript { .. }
            | SessionEvent::PromptStarted { .. }
            | SessionEvent::PromptSteered { .. }
            | SessionEvent::TextDelta { .. }
            | SessionEvent::ReasoningStarted
            | SessionEvent::ReasoningDelta { .. }
            | SessionEvent::ReasoningFinished { .. }
            | SessionEvent::ToolCallPrepared { .. }
            | SessionEvent::ToolCallReconciled { .. }
            | SessionEvent::ToolStarted { .. }
            | SessionEvent::ToolTerminalAvailable { .. }
            | SessionEvent::ToolFinished { .. }
            | SessionEvent::TaskStarted { .. }
            | SessionEvent::TaskCompleted { .. }
            | SessionEvent::TurnEnded { .. }
            | SessionEvent::EffectivePermissionModeChanged { .. }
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
    read_transcript(std::io::BufReader::new(file))
}

fn read_transcript(
    mut reader: impl std::io::BufRead,
) -> Result<Vec<ConversationItem>, SubagentError> {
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
        if is_v4_metadata_record(trimmed) {
            continue;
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

fn is_v4_metadata_record(trimmed: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return false;
    };
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.get("type").is_none()
        && (obj.contains_key("identity_watermark")
            || obj.contains_key("tool_batch_identity")
            || obj.contains_key("acp_identity"))
}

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
    fn forward_quarantine_warning(&self, count: usize) -> bool {
        self.bound()
            .is_some_and(|d| d.forward_quarantine_warning(count))
    }
    fn background_owner_path(&self) -> Option<String> {
        self.bound()?.background_owner_path()
    }
    fn runtime_generation(&self) -> u64 {
        self.bound().map_or(0, |d| d.runtime_generation())
    }
    fn claim_background_wake(
        &self,
        turn_id: &str,
    ) -> Result<Option<Arc<dyn Any + Send + Sync>>, ErrorKind> {
        self.bound()
            .ok_or(ErrorKind::PermissionDenied)?
            .claim_background_wake(turn_id)
    }
    fn with_turn_input(&self, id: &str, visit: &mut dyn FnMut(crate::InboxProbe)) -> bool {
        self.bound().is_some_and(|d| d.with_turn_input(id, visit))
    }
    fn with_turn_exit(&self, id: &str, visit: &mut dyn FnMut(crate::InboxProbe)) -> bool {
        self.bound().is_some_and(|d| d.with_turn_exit(id, visit))
    }
    fn finalize_background_turn(
        &self,
        frozen: Arc<crate::FrozenTurn>,
        outcome: TurnOutcome,
    ) -> Arc<crate::FinalizedTurn> {
        if let Some(d) = self.bound() {
            d.finalize_background_turn(frozen, outcome)
        } else {
            Arc::new(crate::FinalizedTurn {
                frozen,
                outcome,
                role_output: None,
            })
        }
    }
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

    fn accept_agent_turn(
        &self,
        turn_id: &str,
        accept: oneshot::Sender<Result<String, String>>,
    ) -> bool {
        match self.bound() {
            Some(drainer) => drainer.accept_agent_turn(turn_id, accept),
            None => accept.send(Ok(turn_id.to_owned())).is_ok(),
        }
    }

    fn has_claimed_wake(&self, turn_id: &str) -> bool {
        self.bound()
            .is_some_and(|drainer| drainer.has_claimed_wake(turn_id))
    }

    async fn interrupt_followups(&self, turn_id: &str) -> Option<usize> {
        match self.bound() {
            Some(drainer) => drainer.interrupt_followups(turn_id).await,
            None => Some(0),
        }
    }

    fn interrupt_requested(&self, turn_id: &str) -> bool {
        self.bound()
            .is_some_and(|drainer| drainer.interrupt_requested(turn_id))
    }

    async fn retry_reports(&self) {
        if let Some(drainer) = self.bound() {
            drainer.retry_reports().await;
        }
    }
    fn on_sampling_submitted(&self, message_ids: &[String]) {
        if let Some(drainer) = self.bound() {
            drainer.on_sampling_submitted(message_ids);
        }
    }

    fn invalidate_background_report(&self, turn_id: &str, through: u64) {
        if let Some(d) = self.bound() {
            d.invalidate_background_report(turn_id, through);
        }
    }

    fn start_root_sample(&self, turn_id: &str) -> Option<Arc<Mutex<RootSampleText>>> {
        self.bound()?.start_root_sample(turn_id)
    }

    fn on_assistant_sample_committed(&self, turn_id: &str, message: Option<(String, bool)>) {
        if let Some(drainer) = self.bound() {
            drainer.on_assistant_sample_committed(turn_id, message);
        }
    }

    fn on_messages_compacted(&self, message_ids: &[String]) {
        if let Some(drainer) = self.bound() {
            drainer.on_messages_compacted(message_ids);
        }
    }

    fn wake_prompt_text(&self, origin_message_id: Option<&str>) -> Option<String> {
        self.bound()
            .and_then(|drainer| drainer.wake_prompt_text(origin_message_id))
    }

    fn on_turn_finished_and_claim_next(
        &self,
        finished_turn_id: &str,
        outcome: &TurnOutcome,
        allow_chain: bool,
        drop_followups: bool,
    ) -> Option<NextAgentTurn> {
        self.bound().and_then(|drainer| {
            drainer.on_turn_finished_and_claim_next(
                finished_turn_id,
                outcome,
                allow_chain,
                drop_followups,
            )
        })
    }

    fn on_turn_denied_with_guidance(&self, finished_turn_id: &str) -> GuidanceHandoff {
        self.bound().map_or(GuidanceHandoff::NotNeeded, |drainer| {
            drainer.on_turn_denied_with_guidance(finished_turn_id)
        })
    }
}

#[derive(Clone, Debug)]
pub struct AgentTreeManagerConfig {
    pub role_catalog: Arc<std::sync::RwLock<RoleCatalog>>,
    pub default_thinking_level: ThinkingLevel,
    pub max_resident_subagents: usize,
    pub wait_bounds: WaitBounds,
    pub origins: SubagentOrigins,
}

impl Default for AgentTreeManagerConfig {
    fn default() -> Self {
        Self {
            role_catalog: Arc::new(std::sync::RwLock::new(RoleCatalog::builtin())),
            default_thinking_level: ThinkingLevel::Medium,
            max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
            wait_bounds: WaitBounds::default(),
            origins: SubagentOrigins::default(),
        }
    }
}

#[derive(Default)]
struct EndedTurnCapture {
    partial: String,
    last_assistant_text: Option<String>,
}

#[derive(Default)]
struct EventTurnState {
    invalidated: Option<(String, u64)>,
    stream_partial: String,
    current_assistant_segment: String,
    last_assistant_text: Option<String>,
    ended_turns: HashMap<String, EndedTurnCapture>,
    stream_closed: bool,
}

impl EventTurnState {
    fn active_last_assistant_text(&self) -> Option<&str> {
        if !self.current_assistant_segment.is_empty() {
            Some(self.current_assistant_segment.as_str())
        } else {
            self.last_assistant_text.as_deref()
        }
    }

    fn on_prompt_started(&mut self) {
        self.stream_partial.clear();
        self.current_assistant_segment.clear();
        self.last_assistant_text = None;
    }

    fn on_stream_started(&mut self) {
        if !self.current_assistant_segment.is_empty() {
            self.last_assistant_text = Some(std::mem::take(&mut self.current_assistant_segment));
        }
    }

    fn on_text_delta(&mut self, text: &str) {
        self.stream_partial.push_str(text);
        if !text.is_empty() {
            self.current_assistant_segment.push_str(text);
        }
    }

    fn take_active_on_turn_ended(&mut self) -> (String, Option<String>) {
        let last = if !self.current_assistant_segment.is_empty() {
            self.last_assistant_text = None;
            Some(std::mem::take(&mut self.current_assistant_segment))
        } else {
            self.last_assistant_text.take()
        };
        (std::mem::take(&mut self.stream_partial), last)
    }

    fn resolve_turn_capture(&mut self, turn_id: &str, remove: bool) -> (String, Option<String>) {
        if self
            .invalidated
            .as_ref()
            .is_some_and(|(id, _)| id == turn_id)
        {
            if remove {
                self.ended_turns.remove(turn_id);
            }
            return (String::new(), None);
        }
        if remove {
            if let Some(capture) = self.ended_turns.remove(turn_id) {
                return (capture.partial, capture.last_assistant_text);
            }
        } else if let Some(capture) = self.ended_turns.get(turn_id) {
            return (capture.partial.clone(), capture.last_assistant_text.clone());
        }
        (
            self.stream_partial.clone(),
            self.active_last_assistant_text().map(str::to_string),
        )
    }
}

/// The task registry outlives individual turns. Bind access to the live runtime
/// generation, not just the path (which can be reused after an unload).
struct TreeTaskSupervisor {
    tree: Weak<SharedTree>,
    session_id: String,
    generation: u64,
}

impl TreeTaskSupervisor {
    fn bind(
        shared: &Arc<SharedTree>,
        session: &SessionRef,
        id: &str,
        generation: u64,
        parent: Option<String>,
    ) {
        if let Some(bridge) = session.bridge() {
            shared.task_directory.bind(
                tools::OwnerKey {
                    session_id: id.into(),
                    generation,
                },
                parent,
                &bridge.tasks,
            );
            bridge.tasks.set_supervisor(Arc::new(Self {
                tree: Arc::downgrade(shared),
                session_id: id.to_owned(),
                generation,
            }));
        }
    }

    fn caller_path(&self, state: &TreeState) -> Option<String> {
        let runtime = state.runtimes_by_session.get(&self.session_id)?;
        if runtime.runtime_gen != self.generation || runtime.stopping {
            return None;
        }
        validate_committed_open_caller(state, &self.session_id).ok()
    }
}

fn builtin_registration(registered: tools::RegisteredTool) -> bool {
    registered.origin == tools::ToolOrigin::Builtin
        && registered.access == tools::RegistrationAccess::Builtin
}

fn task_management_available(snapshot: &tools::ToolSnapshot) -> bool {
    let builtin = |name: &str| {
        snapshot
            .resolve_allowed(name)
            .is_ok_and(builtin_registration)
    };
    let direct: BTreeSet<_> = snapshot
        .inherited_declared_names()
        .cloned()
        .unwrap_or_else(|| {
            snapshot
                .definitions()
                .into_iter()
                .map(|spec| spec.name)
                .collect()
        });
    let bridge = ["tool_search", "tool_call"]
        .iter()
        .all(|name| direct.contains(*name) && builtin(name));
    ["kill_task", "get_task_output"].iter().all(|name| {
        builtin(name)
            && (direct.contains(*name) || (bridge && snapshot.is_deferred_and_hidden(name)))
    })
}

impl SharedTree {
    /// Called before taking the directory or registry locks. Both ends must
    /// still be the live runtimes attached to this tree, including on retry.
    fn service_pair(&self, child: &str) -> Option<(tools::OwnerKey, tools::OwnerKey)> {
        let state = self.tree.lock().unwrap_or_else(|p| p.into_inner());
        self.service_pair_locked(&state, child)
    }

    fn service_pair_locked(
        &self,
        state: &TreeState,
        child: &str,
    ) -> Option<(tools::OwnerKey, tools::OwnerKey)> {
        let (from, to, receiver) = {
            if self.fence.is_closed() || self.shutdown_cancel.is_cancelled() {
                return None;
            }
            let parent = state
                .nodes_by_session
                .get(child)?
                .parent_session_id
                .as_deref()?;
            let handles = self.live_handles.lock().unwrap_or_else(|p| p.into_inner());
            let endpoint = |id: &str| {
                validate_committed_open_caller(state, id).ok()?;
                let runtime = state.runtimes_by_session.get(id)?;
                let node = state.nodes_by_session.get(id)?;
                let live = handles.get(id)?;
                if runtime.stopping
                    || runtime.stop_failed
                    || runtime.runtime_gen != live.runtime_gen
                    || node.history_only
                    || node.root_session_id != self.root_session_id
                    || node
                        .creation_config
                        .as_ref()
                        .is_some_and(|cfg| !live.session_ref.has_cwd(&cfg.cwd))
                    || live.session_ref.session_id() != id
                    || live.event_stop.is_cancelled()
                    || live
                        .cancellation
                        .as_ref()
                        .is_some_and(|c| c.pause.is_some())
                    || !live.session_ref.can_receive_tasks()
                    || !live.session_ref.shares_workspace(&self.root_ref)
                {
                    return None;
                }
                Some(tools::OwnerKey {
                    session_id: id.into(),
                    generation: runtime.runtime_gen,
                })
            };
            (
                endpoint(child)?,
                endpoint(parent)?,
                handles.get(parent)?.session_ref.clone(),
            )
        };
        task_management_available(&receiver.bridge()?.snapshot()).then_some((from, to))
    }

    /// Called under the same tree lock as the receiver check and transfer.
    /// The tree records which turn still owns the slot, while the admission
    /// mirror distinguishes successive generations of the same prompt ID.
    fn takeover_turn_locked(
        &self,
        state: &TreeState,
        child: &str,
        parent: &tools::OwnerKey,
    ) -> Option<(String, u64)> {
        let child_turn = state
            .runtimes_by_session
            .get(child)?
            .active_turn_id
            .as_ref()?;
        let parent_turn = state
            .runtimes_by_session
            .get(&parent.session_id)?
            .active_turn_id
            .as_ref()?;
        let handles = self.live_handles.lock().unwrap_or_else(|p| p.into_inner());
        let (turn, delegation) = handles.get(child)?.active_delegation.as_ref()?;
        let receiver = handles.get(&parent.session_id)?;
        if turn != child_turn
            || &delegation.parent != parent
            || parent_turn != &delegation.key.prompt_id
            || receiver.session_ref.running_turn().as_ref() != Some(&delegation.key)
        {
            return None;
        }
        Some((parent_turn.clone(), delegation.key.generation))
    }
}

impl tools::TaskSupervisor for TreeTaskSupervisor {
    fn fallback_context(&self) -> Option<(Arc<tools::TaskDirectory>, tools::OwnerKey)> {
        let shared = self.tree.upgrade()?;
        let (from, _) = shared.service_pair(&self.session_id)?;
        (from.generation == self.generation).then(|| (shared.task_directory.clone(), from))
    }

    fn takeover_turn(&self, parent: &tools::OwnerKey) -> Option<(String, u64)> {
        let shared = self.tree.upgrade()?;
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let (from, to) = shared.service_pair_locked(&state, &self.session_id)?;
        if from.generation != self.generation || &to != parent {
            return None;
        }
        shared.takeover_turn_locked(&state, &self.session_id, parent)
    }

    fn service_context(
        &self,
        final_text: &str,
    ) -> Option<(Arc<tools::TaskDirectory>, tools::OwnerKey)> {
        let (directory, from) = self.fallback_context()?;
        let shared = self.tree.upgrade()?;
        let (result, _) = resolve_turn_output(
            &shared,
            &self.session_id,
            AgentTurnStatus::Completed,
            Some(final_text.into()),
            false,
        );
        (result.status == AgentTurnStatus::Completed).then_some((directory, from))
    }

    fn child_tasks(&self, path: &str) -> Option<Arc<tools::TaskRegistry>> {
        let shared = self.tree.upgrade()?;
        let (id, generation) = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            self.caller_path(&state)?;
            let PathEntry::Committed(id) = state.path_to_session.get(path)? else {
                return None;
            };
            let child = state.nodes_by_session.get(id)?;
            if child.parent_session_id.as_deref() != Some(self.session_id.as_str()) {
                return None;
            }
            let runtime = state.runtimes_by_session.get(id)?;
            if runtime.stopping {
                return None;
            }
            (id.clone(), runtime.runtime_gen)
        };
        let handles = shared
            .live_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let child = handles
            .get(&id)
            .filter(|live| live.runtime_gen == generation)?;
        Some(child.session_ref.bridge()?.tasks.clone())
    }
}

/// Captured from the parent's admission mirror, never from persisted mail.
struct Delegation {
    parent: tools::OwnerKey,
    key: crate::session::TurnKey,
}

impl Delegation {
    fn capture(parent: &LiveHandle, caller_turn: Option<&str>) -> Option<Self> {
        let key = parent.session_ref.running_turn()?;
        (key.prompt_id == caller_turn?).then(|| Self {
            parent: tools::OwnerKey {
                session_id: parent.session_ref.session_id().to_owned(),
                generation: parent.runtime_gen,
            },
            key,
        })
    }
}

/// One receipt per accepted host cancellation. The actor and the cleanup job
/// each retain the pause so neither can reopen admission before the other ends.
struct HostCancellation {
    turn: String,
    pause: Option<Arc<tools::CommandPause>>,
    records: tokio::sync::watch::Sender<Option<Arc<[TaskRecordSnapshot]>>>,
}

impl HostCancellation {
    fn new(turn: &str) -> Self {
        Self {
            turn: turn.to_owned(),
            pause: None,
            records: tokio::sync::watch::channel(None).0,
        }
    }

    fn accept(&mut self, shared: &SharedTree, owner: String, registry: Arc<tools::TaskRegistry>) {
        if self.pause.is_some() || self.records.borrow().is_some() {
            return;
        }
        // The registry lock is also the transfer commit and launch boundary.
        let deadline = tokio::time::Instant::now() + tools::SHUTDOWN_BUDGET;
        let pause = Arc::new(registry.pause_for_cancel());
        self.pause = Some(pause.clone());
        let records = self.records.clone();
        let events = shared.root_ref.event_sender();
        shared.terminal_tasks.spawn(async move {
            let mut items = pause.cancel_owner_until(&owner, deadline).await;
            // Keep the committed owner of each transferred task. Never signal
            // via a forwarding record or use a historical PID for cleanup.
            items.extend(registry.forwarded_records());
            items.sort_by(|a, b| a.id.cmp(&b.id));
            if let Some(events) = events {
                for item in &items {
                    let result = if let Some(current) =
                        item.owner_session_id.as_ref().filter(|id| *id != &owner)
                    {
                        format!("already transferred to {current}")
                    } else if item.cleanup_unconfirmed || item.confirmed_termination().is_none() {
                        "Unverified (host cleanup unconfirmed)".into()
                    } else {
                        match item.confirmed_termination() {
                            Some(tools::TerminationReason::Exited(code)) => {
                                format!("exited {code}")
                            }
                            Some(tools::TerminationReason::Signaled(signal)) => {
                                format!("signal {signal}")
                            }
                            Some(tools::TerminationReason::SessionClosed) => {
                                "stopped by host".into()
                            }
                            Some(tools::TerminationReason::UserStopped) => "stopped by user".into(),
                            Some(tools::TerminationReason::ModelStopped) => {
                                "stopped by owner".into()
                            }
                            Some(tools::TerminationReason::TimedOut) => "command timed out".into(),
                            _ => "Unverified (termination unknown)".into(),
                        }
                    };
                    let drain = if item.output_drain_incomplete {
                        " (output incomplete)"
                    } else {
                        ""
                    };
                    let _ = events.send(SessionEvent::Notice {
                        text: format!("Agent cancellation · {} · {result}{drain}", item.id),
                    });
                }
            }
            records.send_replace(Some(items.into()));
        });
    }
}

struct LiveHandle {
    cancellation: Option<HostCancellation>,
    pending_delegations: HashMap<u64, Delegation>,
    active_delegation: Option<(String, Delegation)>,
    runtime_gen: u64,
    session_ref: SessionRef,
    handle: Option<SessionHandle>,
    caller_taint: Option<Arc<CallerTaintSession>>,
    partial_text: Arc<Mutex<EventTurnState>>,
    presentation: Arc<crate::session::PresentationCache>,
    event_stop: CancellationToken,
    event_done: Arc<Notify>,
    event_task: Option<JoinHandle<()>>,
}

struct SharedTree {
    task_directory: Arc<tools::TaskDirectory>,
    root_session_id: String,
    root_ref: SessionRef,
    tree: Arc<Mutex<TreeState>>,
    fence: Arc<TreeAdmissionFence>,
    shutdown_cancel: CancellationToken,
    shutdown_lock: tokio::sync::Mutex<()>,
    terminal_tasks: TaskTracker,
    turn_settled: Arc<Notify>,
    store: SubagentStore,
    factory: ChildSessionFactory,
    config_resolver: Arc<dyn ChildConfigResolver>,
    role_catalog: Arc<std::sync::RwLock<RoleCatalog>>,
    default_thinking_level: ThinkingLevel,
    wait_bounds: WaitBounds,
    origins: SubagentOrigins,
    taint_coordinator: CallerTaintCoordinator,
    live_handles: Mutex<HashMap<String, LiveHandle>>,
    closing_history: Mutex<HashMap<String, tokio::sync::watch::Receiver<bool>>>,
    live_root_policy: Option<Arc<std::sync::RwLock<SessionPolicy>>>,
    child_control_factory: Mutex<Option<ChildControlFactory>>,
    #[cfg(any(test, feature = "test-support"))]
    test_gate: Mutex<Option<SpawnTestGate>>,
    #[cfg(any(test, feature = "test-support"))]
    drain_gate: Mutex<Option<(Option<String>, SpawnTestGate)>>,
    #[cfg(any(test, feature = "test-support"))]
    terminal_route_gate: Mutex<Option<SpawnTestGate>>,
    abandoned_teardowns: AbandonedTeardownCollector,
    #[cfg(test)]
    pending_check_gate: Mutex<Option<SpawnTestGate>>,
    #[cfg(test)]
    rollback_taint_gate: Mutex<Option<SpawnTestGate>>,
    #[cfg(any(test, feature = "test-support"))]
    interrupt_gate: Mutex<Option<SpawnTestGate>>,
    #[cfg(test)]
    inject_note_drain_error: Mutex<Option<String>>,
    #[cfg(test)]
    cancel_turn_timeout: Mutex<Option<Duration>>,
    #[cfg(any(test, feature = "test-support"))]
    wait_hooks: Mutex<WaitTestHooks>,
}

type ChildControlFactory = Arc<dyn Fn(&str) -> Arc<dyn AgentControl> + Send + Sync>;

#[derive(Clone)]
pub struct AgentTreeManager {
    shared: Arc<SharedTree>,
    // Host callers observe their own cancellation. Model tools must instead
    // record the durable effect once an operation has committed.
    report_committed_on_cancel: bool,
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
    role_model_fallback: Option<fork::RoleModelFallback>,
    small_fallback_notice: Option<Arc<std::sync::OnceLock<()>>>,
}

/// RAII guard for uncommitted child spawns; dropping without `disarm()` either finishes
/// committing an already-accepted spawn or detaches a `TaskTrackerToken`-held task to shut
/// down any provisional actor, delete staged disk artifacts, roll back provisional taint, and
/// release reservations.
pub struct PendingSpawnGuard {
    fence_guard: Option<TeardownGuard>,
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
        let canonical_path = path_guard.canonical_path().to_string();
        Self {
            fence_guard: Some(TeardownGuard::with_collector(
                fence_token,
                "pending_spawn_guard",
                canonical_path,
                Arc::clone(&shared.abandoned_teardowns),
            )),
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
            fence_guard: self.fence_guard.take(),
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
        let parts = self.take_parts();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let _ = rt
                .spawn(async move {
                    parts.run(err).await;
                })
                .await;
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
        if let Some(guard) = self.fence_guard.take() {
            guard.complete();
        }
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
    fence_guard: Option<TeardownGuard>,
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
        let fence_guard = self.fence_guard.take();
        if let Some(ref shared) = self.shared {
            if let Some(ref sid) = self.inserted_node_sid {
                shared
                    .tree
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .pending_initial_turns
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
            let _ = handle.shutdown_history().await;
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
                let removed = state.nodes_by_session.remove(&sid);
                state.runtimes_by_session.remove(&sid);
                if let Some(parent_sid) = removed.and_then(|node| node.parent_session_id) {
                    if let Some(parent_node) = state.nodes_by_session.get(&parent_sid) {
                        parent_node.activity_log.notify_wake();
                    }
                }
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
        if let Some(guard) = fence_guard {
            guard.complete();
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
    reload_lock: Option<tokio::sync::OwnedMutexGuard<()>>,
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
        reload_lock: Option<tokio::sync::OwnedMutexGuard<()>>,
        slot_guard: ResidencySlotGuard,
        target_sid: String,
        runtime_gen: u64,
    ) -> Self {
        Self {
            fence_token: Some(fence_token),
            shared: Arc::downgrade(shared),
            reload_lock,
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
            reload_lock: self.reload_lock.take(),
            slot_guard: self.slot_guard.take(),
            handle,
        }
    }

    async fn rollback_now(mut self) {
        self.disarmed = true;
        let parts = self.take_parts();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let _ = rt
                .spawn(async move {
                    parts.run().await;
                })
                .await;
        }
    }

    fn disarm(&mut self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.disarmed = true;
        self.fence_token = None;
        self.owned_handle = None;
        self.inserted_live_handle = false;
        self.reload_lock.take()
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
    reload_lock: Option<tokio::sync::OwnedMutexGuard<()>>,
    slot_guard: Option<ResidencySlotGuard>,
    handle: Option<SessionHandle>,
}

impl PendingReloadCleanup {
    async fn run(mut self) {
        let _token = self.fence_token.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.shutdown().await;
            let _ = handle.shutdown_history().await;
        }
        drop(self.slot_guard.take());
        drop(self.reload_lock.take());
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
    let was_closed_before_close = matches!(before_close, Err(oneshot::error::TryRecvError::Closed));
    rx.close();
    let after_close = match before_close {
        Ok(val) => Ok(val),
        Err(_) => rx.try_recv(),
    };
    match after_close {
        Ok(Ok(_)) => (
            AcceptRxState::ConsumedAccepted,
            AcceptProbeVerdict::Accepted,
        ),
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

/// Settles the provisional tree turn even when the submit future is dropped mid-receipt.
struct PendingHumanStart<'a> {
    shared: &'a Arc<SharedTree>,
    target_sid: &'a str,
    runtime_gen: u64,
    turn_id: &'a str,
    prev_status: AgentStatus,
    prev_task_line: Option<String>,
    accept_rx: oneshot::Receiver<Result<String, String>>,
    accepted: bool,
    runtime: tokio::runtime::Handle,
}

impl Drop for PendingHumanStart<'_> {
    fn drop(&mut self) {
        // Closing first orders rollback against the actor's accept.send(). A successful
        // send leaves the actor responsible for releasing the turn's execution permit.
        if !self.accepted && check_cancelled_accept(&mut self.accept_rx).is_none() {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let wake = state
                .runtimes_by_session
                .get(self.target_sid)
                .filter(|rt| rt.runtime_gen == self.runtime_gen && !rt.stopping)
                .and_then(ResidentRuntime::try_pin_residency)
                .and_then(|pin| {
                    let (token, cancel) = self.shared.fence.admit_start_with_barrier().ok()?;
                    Some((pin, token, cancel))
                });
            let next = state.rollback_or_handoff_unstarted_turn(
                self.target_sid,
                self.runtime_gen,
                self.turn_id,
                self.prev_status,
                self.prev_task_line.clone(),
                wake.is_some(),
            );
            drop(state);
            self.shared.turn_settled.notify_waiters();
            if let Some((next, (pin, token, cancel))) = next.zip(wake) {
                self.runtime.spawn(dispatch_handoff_wake(
                    Arc::clone(self.shared),
                    token,
                    cancel,
                    Some(pin),
                    self.target_sid.to_owned(),
                    self.runtime_gen,
                    self.prev_status,
                    self.prev_task_line.take(),
                    next,
                ));
            }
        }
        emit_subagent_updated(self.shared, self.target_sid);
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
        steer_preview_seq: Option<u64>,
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

    fn set_accepted_before_commit(&mut self, activity_recorded: bool, result: AgentSendResult) {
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
                    steer_preview_seq: None,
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
                    steer_preview_seq: None,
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
                steer_preview_seq,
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
                        steer_preview_seq,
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
        let parts = self.take_parts();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let _ = rt
                .spawn(async move {
                    parts.finish_rejected(err, purge_dead).await;
                })
                .await;
        } else {
            parts.finish_rejected(err, purge_dead).await;
        }
    }

    async fn resolve_idle_note_now(mut self, err: SubagentError, purge_dead: bool) -> bool {
        self.disarmed = true;
        let mut parts = self.take_parts();
        let resolve = async move {
            match parts.phase.take() {
                Some(SendPhase::PreAcceptIdleNote {
                    target_sid,
                    resident_gen,
                    is_target_root,
                    inbox_seq,
                    message_id,
                    sender_path,
                    ..
                }) => {
                    parts
                        .resolve_idle_note_pending(
                            target_sid,
                            resident_gen,
                            is_target_root,
                            inbox_seq,
                            message_id,
                            sender_path,
                            err,
                            purge_dead,
                        )
                        .await
                }
                other => {
                    parts.phase = other;
                    parts.finish_rejected(err, purge_dead).await;
                    false
                }
            }
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(resolve).await.unwrap_or(false)
        } else {
            resolve.await
        }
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
                Some(SendPhase::PreAcceptIdleNote { .. }) => {
                    drop(self.pin.take());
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
        steer_preview_seq: Option<u64>,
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
                steer_preview_seq,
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
        purge_dead_if_closed: bool,
    ) -> bool {
        let delivered = if let Some(ref shared) = self.shared {
            try_cancel_uncommitted_idle_note(
                shared,
                &target_sid,
                resident_gen,
                inbox_seq,
                &message_id,
            )
            .await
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
            true
        } else {
            self.phase = None;
            drop(self.pin.take());
            if purge_dead_if_closed && !is_target_root {
                if let (Some(ref shared), Some(gen)) = (&self.shared, resident_gen) {
                    purge_dead_child_runtime(shared, &target_sid, gen);
                }
            }
            self.finish_rejected(err_if_pending, false).await;
            false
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
                steer_preview_seq,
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
                    steer_preview_seq,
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
                AcceptRxState::ConsumedRejected { err, actor_closed } => {
                    self.resolve_idle_note_pending(
                        target_sid,
                        resident_gen,
                        is_target_root,
                        inbox_seq,
                        message_id,
                        sender_path,
                        err,
                        actor_closed && !is_target_root,
                    )
                    .await;
                }
                AcceptRxState::NotSent
                | AcceptRxState::CheckPendingOnly
                | AcceptRxState::Pending(_) => {
                    self.resolve_idle_note_pending(
                        target_sid,
                        resident_gen,
                        is_target_root,
                        inbox_seq,
                        message_id,
                        sender_path,
                        SubagentError::Cancelled,
                        false,
                    )
                    .await;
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
    fn visit_turn_input(
        &self,
        id: &str,
        exiting: bool,
        visit: &mut dyn FnMut(crate::InboxProbe),
    ) -> bool {
        let (Some(shared), Some(sid)) = (self.shared.upgrade(), self.resolve_session_id()) else {
            return false;
        };
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let Some(node) = state.nodes_by_session.get(&sid) else {
            return false;
        };
        // A reversible barrier stops new admissions. Already admitted turns
        // can still settle, but cannot claim a successor until it reopens.
        if !exiting
            && (state.admission_mode() == AdmissionMode::Closed
                || shared.fence.is_permanently_closed()
                || state.interrupt_requested(&sid, id))
            || state
                .runtimes_by_session
                .get(&sid)
                .is_some_and(|rt| rt.runtime_gen != self.runtime_gen || (!exiting && rt.stopping))
            || sid != shared.root_session_id && !state.can_finish_turn(&sid, self.runtime_gen, id)
        {
            return false;
        }
        // Re-evaluate at the actor's commit cut while holding the tree lock.
        // No directory or registry lock is held across this capability check.
        let receiver = shared
            .service_pair_locked(&state, &sid)
            .filter(|(source, _)| source.generation == self.runtime_gen)
            .map(|(_, target)| target);
        let takeover_turn = receiver.as_ref().and_then(|parent| {
            if state
                .runtimes_by_session
                .get(&sid)?
                .active_turn_id
                .as_deref()
                != Some(id)
            {
                return None;
            }
            shared.takeover_turn_locked(&state, &sid, parent)
        });
        visit(crate::InboxProbe {
            receiver,
            takeover_turn,
            generation: self.runtime_gen,
            version: node.inbox.revision,
            steer: node.inbox.has_pending_steer(),
            owner: node.canonical_path.clone(),
        });
        true
    }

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
            node.activity_log
                .mark_delivered_seen_for_messages(message_ids);
        }
    }
}

fn retire_mail(shared: &SharedTree, sid: &str, id: uuid::Uuid) {
    let failed = shared.store.acknowledge_mail(id).err();
    let mut tree = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(node) = tree.nodes_by_session.get_mut(sid) {
        if let Some(error) = failed {
            tracing::warn!(%id,%error,"pending mail deletion deferred");
            node.inbox.cleanup.insert(id);
        } else {
            node.inbox.cleanup.remove(&id);
        }
    }
}

// The recipient drain lock spans choice, journal update, actor acknowledgement
// and cleanup. A cancelled future leaves the selected version in both stores.
async fn deliver_report(
    shared: &SharedTree,
    sid: &str,
    session: &SessionRef,
    mail: &mut PendingResultMail,
    blocked: &mut Option<(Arc<protocol::ContentBudget>, protocol::BudgetSnapshot)>,
) -> Result<bool, String> {
    if mail.identity.recipient_session_id != sid || !mail.valid() {
        return Err("conflicting result identity".into());
    }
    let chat = session.result_chat().map_err(|e| e.to_string())?;
    let mut draft = mail
        .selected
        .clone()
        .unwrap_or_else(|| mail.original.clone());
    let inspection = chat
        .inspect_result(draft.clone())
        .await
        .map_err(|e| e.to_string())?;
    if inspection.inherited {
        return Err("inherited history cannot acknowledge a local result".into());
    }
    if inspection.confirmed {
        return Ok(true);
    }
    let exists = inspection.has_key;
    let usage = inspection.budget.map(|b| {
        let before = b.snapshot();
        (b, before)
    });
    if !exists && mail.phase == MailPhase::BudgetBlocked {
        draft = mail.original.clone();
    }
    loop {
        mail.phase = MailPhase::AwaitingHistory;
        mail.selected = Some(draft.clone());
        shared
            .store
            .save_mail(mail)
            .map_err(|err| err.to_string())?;
        {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let node = state
                .nodes_by_session
                .get_mut(sid)
                .ok_or("recipient unavailable")?;
            node.inbox
                .reports
                .insert(mail.identity.inbox_seq, mail.clone());
        }
        let result = if exists {
            // Reconciliation must not emit another display event.
            chat.append_agent_message(draft.clone()).await
        } else {
            session.append_agent_message(draft.clone()).await
        };
        match result {
            Ok(_) => {
                // The legacy append API only returns a sequence. Never retire a
                // carrying envelope without checking the actor's durable digest.
                if !chat
                    .inspect_result(draft)
                    .await
                    .map_err(|e| e.to_string())?
                    .confirmed
                {
                    return Err("missing durable report receipt".into());
                }
                return Ok(true);
            }
            Err(
                chat::ChatError::ContentBudgetExceeded | chat::ChatError::OversizedJsonlItem { .. },
            ) => {
                // Only a proven absent row may change transport version.
                if exists
                    || mail.role_json
                    || draft.body.is_empty()
                    || chat
                        .inspect_result(draft.clone())
                        .await
                        .map_err(|e| e.to_string())?
                        .has_key
                {
                    *blocked = usage;
                    return Ok(false);
                }
                let n = tools::floor_char_boundary(&draft.body, draft.body.len() / 2);
                draft.body = draft.body[..n].to_owned();
                draft.truncated = true;
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn defer_report(
    shared: &SharedTree,
    sid: &str,
    mut mail: PendingResultMail,
    reason: &str,
    budget: bool,
) {
    if budget {
        mail.phase = MailPhase::BudgetBlocked;
    }
    let diagnose = !mail.diagnosed;
    mail.diagnosed = true;
    if let Err(error) = shared.store.save_mail(&mail) {
        tracing::error!(%error,id=%mail.identity.uuid,"keeping undeliverable result in memory");
    }
    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(parent) = state.nodes_by_session.get_mut(sid) {
        if diagnose {
            let d = &mail.original;
            let turn = d.turn_id.as_deref().unwrap_or_default();
            let key = format!("delivery-error:{}:{turn}", d.sender_session_id);
            parent.activity_log.push(
                None,
                Some(key),
                d.sender_path.clone(),
                AgentMessageKind::Message,
                d.turn_id.clone(),
                format!("{} turn {turn}: {reason}", d.sender_path),
            );
        }
        parent.inbox.park_report(mail);
    }
}

fn watch_budget(
    shared: &Arc<SharedTree>,
    sid: &str,
    generation: u64,
    budget: Arc<protocol::ContentBudget>,
    baseline: protocol::BudgetSnapshot,
) {
    let runtime = tokio::runtime::Handle::current();
    let drainer = NodeInboxDrainer::for_session(shared, sid.to_owned(), generation);
    let callback: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let drainer = drainer.clone();
        runtime.spawn(async move {
            if let Err(error) = drainer.drain_ready(false, false, "").await {
                tracing::warn!(%error,"result budget retry deferred");
            }
        });
    });
    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(node) = state.nodes_by_session.get_mut(sid) {
        node.inbox.waiting = Some(super::inbox::BudgetWake {
            _listener: callback.clone(),
        });
    }
    drop(state);
    budget.on_relief(baseline, &callback);
}

async fn settle_result_budget_failure(
    shared: &SharedTree,
    session_id: &str,
    seq: u64,
    session_ref: &SessionRef,
) -> Result<bool, String> {
    const REASON: &str = "parent session content budget exceeded";
    const BODY: &str = "Could not deliver the complete subagent result because the parent session exceeded its content budget. The original result is in the subagent transcript.";
    let fallback = {
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let Some(draft) = state
            .nodes_by_session
            .get(session_id)
            .and_then(|node| node.inbox.pending_message(seq))
        else {
            return Ok(false);
        };
        AgentMessageDraft {
            message_id: draft.message_id.clone(),
            sender_session_id: draft.sender_session_id.clone(),
            sender_path: draft.sender_path.clone(),
            recipient_session_id: draft.recipient_session_id.clone(),
            recipient_path: draft.recipient_path.clone(),
            kind: AgentMessageKind::TurnResult,
            turn_id: draft.turn_id.clone(),
            status: Some(AgentTurnStatus::Errored),
            body: BODY.into(),
            background_tasks: draft.background_tasks.clone(),
            truncated: true,
        }
    };
    let stored = match session_ref.append_agent_message(fallback.clone()).await {
        Ok(_) => true,
        Err(chat::ChatError::ContentBudgetExceeded) => false,
        Err(error) => return Err(error.to_string()),
    };
    let sender_record = {
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(parent) = state.nodes_by_session.get_mut(session_id) {
            parent.inbox.commit_delivered(&[seq]);
            if !stored {
                // The notice could not enter history even in its bounded form.
                // Preserve a failure signal for a waiter without blocking the inbox.
                parent.activity_log.push(
                    None,
                    None,
                    fallback.sender_path,
                    AgentMessageKind::TurnResult,
                    fallback.turn_id.clone(),
                    BODY,
                );
            }
        }
        let resident = state
            .runtimes_by_session
            .contains_key(&fallback.sender_session_id);
        state
            .nodes_by_session
            .get_mut(&fallback.sender_session_id)
            .filter(|sender| sender.last_turn_id == fallback.turn_id)
            .and_then(|sender| {
                sender.undelivered_result_reason = Some(REASON.into());
                node_to_record(sender, resident).ok()
            })
    };
    if let Some(record) = sender_record {
        let _ = shared.store.write_record(&record);
    }
    Ok(stored)
}

#[async_trait]
impl AgentInboxDrainer for NodeInboxDrainer {
    fn forward_quarantine_warning(&self, count: usize) -> bool {
        let (Some(shared), Some(sid)) = (self.shared.upgrade(), self.resolve_session_id()) else {
            return false;
        };
        if sid == shared.root_session_id {
            return false;
        }
        // Recovery may precede installation of the child event pump. Resolve
        // the path from the tree, never from an untrusted tasks sidecar.
        let Some(path) = self.background_owner_path() else {
            return false;
        };
        shared.root_ref.event_sender().is_some_and(|events| {
            events
                .send(crate::session::quarantine_warning(count, &path))
                .is_ok()
        })
    }
    fn background_owner_path(&self) -> Option<String> {
        let shared = self.shared.upgrade()?;
        let sid = self.resolve_session_id()?;
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        Some(state.nodes_by_session.get(&sid)?.canonical_path.clone())
    }
    fn runtime_generation(&self) -> u64 {
        self.runtime_gen
    }

    fn claim_background_wake(
        &self,
        turn_id: &str,
    ) -> Result<Option<Arc<dyn Any + Send + Sync>>, ErrorKind> {
        let shared = self.shared.upgrade().ok_or(ErrorKind::PermissionDenied)?;
        let sid = self
            .resolve_session_id()
            .ok_or(ErrorKind::PermissionDenied)?;
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        validate_committed_open_caller(&state, &sid).map_err(|_| ErrorKind::PermissionDenied)?;
        let runtime = state
            .runtimes_by_session
            .get(&sid)
            .ok_or(ErrorKind::PermissionDenied)?;
        if shared.fence.is_closed()
            || shared.shutdown_cancel.is_cancelled()
            || runtime.stopping
            || runtime.runtime_gen != self.runtime_gen
            || runtime.active_turn_id.is_some()
        {
            return Err(ErrorKind::PermissionDenied);
        }
        if sid == shared.root_session_id {
            return Ok(None);
        }
        let node = state
            .nodes_by_session
            .get(&sid)
            .ok_or(ErrorKind::PermissionDenied)?;
        if node.history_only {
            return Err(ErrorKind::PermissionDenied);
        }
        if node.inbox.has_pending_followup() || node.status == AgentStatus::Running {
            return Err(ErrorKind::WouldBlock);
        }
        let parent = node
            .parent_session_id
            .clone()
            .ok_or(ErrorKind::PermissionDenied)?;
        let permit = Arc::new(
            state
                .acquire_execution_permit()
                .map_err(|_| ErrorKind::WouldBlock)?,
        );
        // A synthetic wake has no pending human/agent admission receipt.
        // Route the owner's result to its direct parent without creating a
        // second activity entry in the waking session's inbox.
        state
            .record_turn_started(
                &sid,
                self.runtime_gen,
                turn_id,
                Some(parent),
                Some(&permit),
                None,
            )
            .map_err(|_| ErrorKind::PermissionDenied)?;
        Ok(Some(permit))
    }

    fn with_turn_input(&self, id: &str, visit: &mut dyn FnMut(crate::InboxProbe)) -> bool {
        self.visit_turn_input(id, false, visit)
    }

    fn with_turn_exit(&self, id: &str, visit: &mut dyn FnMut(crate::InboxProbe)) -> bool {
        self.visit_turn_input(id, true, visit)
    }

    fn finalize_background_turn(
        &self,
        frozen: Arc<crate::FrozenTurn>,
        mut outcome: TurnOutcome,
    ) -> Arc<crate::FinalizedTurn> {
        let (Some(shared), Some(sid)) = (self.shared.upgrade(), self.resolve_session_id()) else {
            return Arc::new(crate::FinalizedTurn {
                frozen,
                outcome,
                role_output: None,
            });
        };
        let id = &frozen.key.prompt_id;
        {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if sid == shared.root_session_id && frozen.vetoed_through.is_some() {
                state.settle_root_report(id, &outcome);
            }
            if let Some(existing) = state.finalized_turn(&sid, self.runtime_gen, id) {
                return existing;
            }
            if sid == shared.root_session_id || !state.turn_pending(&sid, self.runtime_gen, id) {
                return Arc::new(crate::FinalizedTurn {
                    frozen,
                    outcome,
                    role_output: None,
                });
            }
        }
        let role_output = completed_turn_text(&outcome).and_then(|text| {
            let (resolved, structured) = resolve_turn_output(
                &shared,
                &sid,
                AgentTurnStatus::Completed,
                Some(text.into()),
                false,
            );
            structured.then_some((
                resolved.status,
                crate::RoleOutput {
                    preview: resolved.preview,
                    truncated: resolved.preview_truncated,
                    full: resolved.full_result,
                },
            ))
        });
        if let Some((AgentTurnStatus::Errored, role)) = &role_output {
            outcome = TurnOutcome::Error {
                message: role.full.as_ref().unwrap_or(&role.preview).clone(),
            };
        }
        let result = Arc::new(crate::FinalizedTurn {
            frozen,
            outcome,
            role_output: role_output.map(|(_, r)| r),
        });
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        state.stage_finalized(&sid, self.runtime_gen, result)
    }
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
        let check_live_runtime = || -> Result<SessionRef, String> {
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
            Ok(live.session_ref.clone())
        };
        let _ = check_live_runtime()?;
        let drain_lock = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let Some(node) = state.nodes_by_session.get(&session_id) else {
                return Err("agent node not found".into());
            };
            Arc::clone(&node.drain_lock)
        };
        let _drain_guard = drain_lock.lock().await;
        park_drain_gate(&shared, &session_id).await;
        let _ = check_live_runtime()?;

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

        // Keep the weak budget subscription alive across interrupted or cancelled
        // drains. A new watch replaces it, or the last delivery retires it.
        let cleanup = {
            let tree = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let node = tree
                .nodes_by_session
                .get(&session_id)
                .ok_or("agent node not found")?;
            node.inbox.cleanup.clone()
        };
        for id in cleanup {
            retire_mail(&shared, &session_id, id);
        }
        let envelopes = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let Some(node) = state.nodes_by_session.get(&session_id) else {
                return Err("agent node not found".into());
            };
            if !turn_id.is_empty() && state.interrupt_requested(&session_id, turn_id) {
                return Ok(0);
            }
            let mut pending = if !for_running_turn && turn_id.is_empty() {
                node.inbox.pending_for_idle_non_wake_drain()
            } else {
                node.inbox
                    .pending_for_drain(for_running_turn, close_if_empty)
            };
            node.inbox.include_retries(&mut pending);
            if pending.is_empty() {
                return Ok(0);
            }
            if !for_running_turn {
                state.touch_lru(&session_id);
            }
            pending
        };

        let first_task = envelopes
            .iter()
            .find(|env| env.draft.kind == AgentMessageKind::Followup)
            .map(|env| env.seq);
        let mut count = 0usize;
        let mut blocked = None;
        let mut drain_error = None;
        for env in envelopes {
            let session_ref = check_live_runtime()?;
            let is_result = env.draft.kind == AgentMessageKind::TurnResult;
            if is_result && env.draft.background_tasks.is_some() {
                let mut mail = {
                    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                    let node = state
                        .nodes_by_session
                        .get_mut(&session_id)
                        .ok_or("recipient unavailable")?;
                    node.inbox
                        .reports
                        .entry(env.seq)
                        .or_insert_with(|| {
                            PendingResultMail::new(
                                env.mail_id.unwrap_or_else(uuid::Uuid::now_v7),
                                env.seq,
                                env.draft.clone(),
                                false,
                            )
                        })
                        .clone()
                };
                match deliver_report(&shared, &session_id, &session_ref, &mut mail, &mut blocked)
                    .await
                {
                    Ok(true) => {
                        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                        if let Some(node) = state.nodes_by_session.get_mut(&session_id) {
                            node.inbox.commit_delivered(&[env.seq]);
                            if node.inbox.reports.is_empty() {
                                node.inbox.waiting = None;
                            }
                        }
                        drop(state);
                        retire_mail(&shared, &session_id, mail.identity.uuid);
                        count += 1;
                    }
                    Ok(false) => {
                        defer_report(
                            &shared,
                            &session_id,
                            mail,
                            "parent session content budget exceeded",
                            true,
                        );
                    }
                    Err(error) => {
                        tracing::warn!(%error,id=%mail.identity.uuid,"result delivery deferred");
                        defer_report(&shared, &session_id, mail, &error, false);
                    }
                }
                continue;
            }
            let task_line = (env.timing == DeliveryTiming::Steer || Some(env.seq) == first_task)
                .then(|| task_line_from(&env.draft.body));
            match session_ref.append_agent_message(env.draft).await {
                Ok(_) => {}
                Err(chat::ChatError::ContentBudgetExceeded) if is_result => {
                    let stored =
                        settle_result_budget_failure(&shared, &session_id, env.seq, &session_ref)
                            .await?;
                    if stored {
                        if let Some(id) = env.mail_id {
                            retire_mail(&shared, &session_id, id);
                        }
                        count += 1;
                    }
                    continue;
                }
                Err(error) => {
                    drain_error = Some(error.to_string());
                    break;
                }
            }
            if let Some(id) = env.mail_id {
                retire_mail(&shared, &session_id, id);
            }
            if !env.prohibited.is_empty() {
                let surfaces = session_ref
                    .request_surfaces
                    .upgrade()
                    .ok_or("recipient session unavailable")?;
                surfaces
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .inherited_prohibitions
                    .extend(&env.prohibited);
            }
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(node) = state.nodes_by_session.get_mut(&session_id) {
                // Only durable delivery replaces the previous task. A stop
                // before this point simply removes the pending preview.
                if !turn_id.is_empty() {
                    if let Some(live) = shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get_mut(&session_id)
                        .filter(|live| live.runtime_gen == self.runtime_gen)
                    {
                        if let Some(delegation) = live.pending_delegations.remove(&env.seq) {
                            live.active_delegation = Some((turn_id.to_owned(), delegation));
                        }
                    }
                }
                if let Some(line) = task_line {
                    node.task_line = line;
                }
                node.inbox.commit_delivered(&[env.seq]);
            }
            count += 1;
        }
        if let Some((budget, baseline)) = blocked {
            watch_budget(&shared, &session_id, self.runtime_gen, budget, baseline);
        }
        drain_error.map_or(Ok(count), Err)
    }

    fn accept_agent_turn(
        &self,
        turn_id: &str,
        accept: oneshot::Sender<Result<String, String>>,
    ) -> bool {
        let (Some(shared), Some(sid)) = (self.shared.upgrade(), self.resolve_session_id()) else {
            let _ = accept.send(Err("agent tree manager closed".into()));
            return false;
        };
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        state.accept_agent_turn(&sid, turn_id, accept)
    }

    fn has_claimed_wake(&self, turn_id: &str) -> bool {
        let (Some(shared), Some(sid)) = (self.shared.upgrade(), self.resolve_session_id()) else {
            return false;
        };
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        state.runtimes_by_session.get(&sid).is_some_and(|rt| {
            rt.runtime_gen == self.runtime_gen && rt.active_turn_id.as_deref() == Some(turn_id)
        }) && !state.is_reserved(&sid, turn_id)
            && state.is_pending_wake(&sid, turn_id)
    }

    async fn interrupt_followups(&self, turn_id: &str) -> Option<usize> {
        let shared = self.shared.upgrade()?;
        let sid = self.resolve_session_id()?;
        if sid == shared.root_session_id {
            return Some(0);
        }
        let drain_lock = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            Arc::clone(&state.nodes_by_session.get(&sid)?.drain_lock)
        };
        let _drain = drain_lock.lock().await;
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        if state.admission_mode() != AdmissionMode::Open
            || !state.runtimes_by_session.get(&sid).is_some_and(|rt| {
                rt.runtime_gen == self.runtime_gen
                    && !rt.stopping
                    && rt.active_turn_id.as_deref() == Some(turn_id)
            })
        {
            return None;
        }
        // Only the actor's checked CancelTurn reaches this path. An ordinary
        // Cancel, a cancelled wait and InterruptAgent never install this receipt.
        {
            let mut handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let live = handles
                .get_mut(&sid)
                .filter(|live| live.runtime_gen == self.runtime_gen)?;
            if let Some(cancellation) = live.cancellation.as_mut().filter(|c| c.turn == turn_id) {
                let bridge = live.session_ref.bridge()?;
                cancellation.accept(&shared, sid.clone(), bridge.tasks.clone());
            }
        }
        Some(retire_pending_followups(
            &shared,
            &mut state,
            &sid,
            Some(turn_id),
        ))
    }

    fn interrupt_requested(&self, turn_id: &str) -> bool {
        let (Some(shared), Some(sid)) = (self.shared.upgrade(), self.resolve_session_id()) else {
            return false;
        };
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        state.interrupt_requested(&sid, turn_id)
    }

    async fn retry_reports(&self) {
        let (Some(shared), Some(sid)) = (self.shared.upgrade(), self.resolve_session_id()) else {
            return;
        };
        let retry = shared
            .tree
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .nodes_by_session
            .get(&sid)
            .is_some_and(|node| !node.inbox.reports.is_empty() || !node.inbox.cleanup.is_empty());
        if retry {
            if let Err(error) = self.drain_ready(false, false, "").await {
                tracing::warn!(%error,"report retry deferred");
            }
        }
    }
    fn on_sampling_submitted(&self, message_ids: &[String]) {
        self.record_observed_messages(message_ids);
    }

    fn invalidate_background_report(&self, turn_id: &str, through: u64) {
        let (Some(shared), Some(sid)) = (self.shared.upgrade(), self.resolve_session_id()) else {
            return;
        };
        if !shared
            .tree
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .invalidate_report(&sid, self.runtime_gen, turn_id)
        {
            return;
        }
        let capture = shared
            .live_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&sid)
            .filter(|h| h.runtime_gen == self.runtime_gen)
            .map(|h| Arc::clone(&h.partial_text));
        if let Some(capture) = capture {
            let mut state = capture.lock().unwrap_or_else(|p| p.into_inner());
            state.on_prompt_started();
            state.invalidated = Some((turn_id.to_owned(), through));
        }
    }

    fn start_root_sample(&self, turn_id: &str) -> Option<Arc<Mutex<RootSampleText>>> {
        let shared = self.shared.upgrade()?;
        if self.session_id.as_deref() != Some(shared.root_session_id.as_str()) {
            return None;
        }
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        state.start_root_sample(turn_id)
    }

    fn on_assistant_sample_committed(&self, turn_id: &str, message: Option<(String, bool)>) {
        if let (Some(shared), Some(session_id)) = (self.shared.upgrade(), self.resolve_session_id())
        {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(message) = message {
                state.record_committed_assistant_message(
                    &session_id,
                    self.runtime_gen,
                    turn_id,
                    message,
                );
            } else if session_id == shared.root_session_id {
                state.commit_root_sample(turn_id, None);
            }
        }
    }

    fn on_messages_compacted(&self, message_ids: &[String]) {
        self.record_observed_messages(message_ids);
    }

    fn wake_prompt_text(&self, origin_message_id: Option<&str>) -> Option<String> {
        let shared = self.shared.upgrade()?;
        let session_id = self.resolve_session_id()?;
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        state
            .nodes_by_session
            .get(&session_id)
            .and_then(|node| node.inbox.peek_body(origin_message_id))
    }

    fn on_turn_finished_and_claim_next(
        &self,
        finished_turn_id: &str,
        outcome: &TurnOutcome,
        allow_chain: bool,
        drop_followups: bool,
    ) -> Option<NextAgentTurn> {
        let shared = self.shared.upgrade()?;
        let session_id = self.resolve_session_id()?;

        if session_id == shared.root_session_id {
            let shutting_down = shared.fence.is_permanently_closed();
            let (should_flush, root_pin) = {
                // The actor invokes the root turn-ended hook before claiming the next turn.
                let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let has_pending = state
                    .nodes_by_session
                    .get(&session_id)
                    .is_some_and(|node| node.inbox.has_any_pending());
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

        if !shared
            .tree
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .can_finish_turn(&session_id, self.runtime_gen, finished_turn_id)
        {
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

        // Persist the parent receipt before publishing the settled status,
        // handing off to a successor or deferring terminal routing. The event
        // stream can arrive first and shares this turn's journal slot.
        let partial = if matches!(outcome, TurnOutcome::Cancelled) {
            partial_text
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .resolve_turn_capture(finished_turn_id, false)
                .0
        } else {
            String::new()
        };
        let stopping = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state.admission_mode() != AdmissionMode::Open
                || shared.fence.is_closed()
                || state
                    .runtimes_by_session
                    .get(&session_id)
                    .is_some_and(|rt| rt.stopping)
        };
        let (status, body) = turn_status_and_body_from_outcome(outcome, &partial, stopping);
        let finalized = shared
            .tree
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .finalized_turn(&session_id, self.runtime_gen, finished_turn_id);
        let (output, structured) = if let Some(result) = &finalized {
            // Plain previews become visible atomically with parent inbox
            // routing. Only role validation requires an earlier preview.
            (
                settled_output(result, &partial, stopping),
                result.role_output.is_some(),
            )
        } else {
            resolve_turn_output(&shared, &session_id, status, body, false)
        };
        let _ = journal_terminal(
            &shared,
            &session_id,
            self.runtime_gen,
            finished_turn_id,
            &output,
            false,
            finalized
                .as_ref()
                .and_then(|r| r.frozen.report.as_deref().cloned()),
        );
        let resolved_terminal = structured.then_some((
            output.status,
            Some(output.preview),
            output.preview_truncated,
        ));

        let (next, stopping_or_closed, claimed_record, should_emit_claim, later_wakes) = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(live) = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_mut(&session_id)
                .filter(|live| live.runtime_gen == self.runtime_gen)
                .filter(|live| {
                    live.cancellation
                        .as_ref()
                        .is_some_and(|c| c.turn == finished_turn_id)
                })
            {
                // The worker and caller retain their own receipt endpoints.
                live.cancellation = None;
            }
            if let Some(entry) = state.pending_initial_turns.get_mut(&session_id) {
                if entry.runtime_gen == self.runtime_gen && entry.turn_id == finished_turn_id {
                    entry.early_terminal = Some((outcome.clone(), allow_chain, drop_followups));
                    return None;
                }
            }
            // The stop command and a delayed handoff rollback can both observe
            // the same cancelled claim. Only the first may schedule a successor.
            if state.dropped_wake_settled(&session_id, finished_turn_id) {
                return None;
            }
            if !state.can_finish_turn(&session_id, self.runtime_gen, finished_turn_id) {
                return None;
            }
            let next = state.finish_turn_and_claim_next_with_terminal(
                &session_id,
                finished_turn_id,
                outcome,
                resolved_terminal,
                allow_chain,
                drop_followups,
            );
            let mut should_emit_claim = false;
            let retired_wake = state
                .dropped_origin(&session_id, finished_turn_id)
                .is_some();
            // Unstarted turns (including human starts held behind ReleaseTurn)
            // cannot chain inline. Pick up mail accepted after the stop cutoff.
            let interrupted_without_chain = !allow_chain
                && !drop_followups
                && matches!(outcome, TurnOutcome::Cancelled)
                && state.interrupt_requested(&session_id, finished_turn_id);
            let later_wakes =
                if (retired_wake || interrupted_without_chain) && !shared.fence.is_closed() {
                    state.claim_stranded_followup_wakes(Some(&session_id))
                } else {
                    Vec::new()
                };
            let claimed_record = if next.is_some() || retired_wake || !later_wakes.is_empty() {
                state
                    .nodes_by_session
                    .get_mut(&session_id)
                    .and_then(|node| {
                        if !node.is_root() && node.status != AgentStatus::Shutdown {
                            node.updated_at = utc_now();
                            should_emit_claim = true;
                            node_to_record(node, true).ok()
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
            (
                next,
                stopping_or_closed,
                claimed_record,
                should_emit_claim,
                later_wakes,
            )
        };
        dispatch_claimed_wakes(&shared, later_wakes);
        shared.turn_settled.notify_waiters();
        if let Some(rec) = claimed_record {
            let _ = shared.store.write_record(&rec);
        }
        if should_emit_claim {
            emit_subagent_updated(&shared, &session_id);
        }

        let shared_term = Arc::clone(&shared);
        let sid = session_id;
        let gen = self.runtime_gen;
        let turn_id = finished_turn_id.to_string();
        let outcome_owned = outcome.clone();
        shared.terminal_tasks.spawn(async move {
            if !matches!(
                outcome_owned,
                TurnOutcome::Completed { .. } | TurnOutcome::Empty
            ) {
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
            let (partial, streamed_last_assistant_text) = partial_text
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .resolve_turn_capture(&turn_id, true);
            let (turn_status, raw_body) =
                turn_status_and_body_from_outcome(&outcome_owned, &partial, stopping_or_closed);
            let last_assistant_message = last_assistant_message_from_outcome(
                &outcome_owned,
                streamed_last_assistant_text.as_deref(),
            );
            route_turn_terminal_shared(
                &shared_term,
                &sid,
                gen,
                &turn_id,
                turn_status,
                raw_body,
                false,
                last_assistant_message,
                None,
            )
            .await;
        });

        next
    }

    fn on_turn_denied_with_guidance(&self, finished_turn_id: &str) -> GuidanceHandoff {
        let Some(shared) = self.shared.upgrade() else {
            return GuidanceHandoff::Blocked;
        };
        if shared.fence.is_closed() {
            return GuidanceHandoff::Blocked;
        }
        let Some(session_id) = self.resolve_session_id() else {
            return GuidanceHandoff::Blocked;
        };
        if session_id == shared.root_session_id {
            return GuidanceHandoff::NotNeeded;
        }
        let (next, handoff_record) = {
            let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if state.admission_mode() != AdmissionMode::Open
                || shared.fence.is_closed()
                || state.interrupt_requested(&session_id, finished_turn_id)
                || state
                    .runtimes_by_session
                    .get(&session_id)
                    .is_some_and(|rt| rt.stopping)
            {
                (None, None)
            } else {
                let next = state.handoff_denied_turn_for_guidance(
                    &session_id,
                    finished_turn_id,
                    self.runtime_gen,
                );
                let rec = if next.is_some() {
                    state
                        .nodes_by_session
                        .get_mut(&session_id)
                        .and_then(|node| {
                            node.updated_at = utc_now();
                            node_to_record(node, true).ok()
                        })
                } else {
                    None
                };
                (next, rec)
            }
        };
        match next {
            Some(next) => {
                shared.turn_settled.notify_waiters();
                if let Some(rec) = handoff_record {
                    let _ = shared.store.write_record(&rec);
                }
                emit_subagent_updated(&shared, &session_id);
                GuidanceHandoff::Handoff(next)
            }
            None => GuidanceHandoff::Blocked,
        }
    }
}

/// Restore only passive mail to the original live tree. Never turn a
/// recovered notification into a new turn or copy it into a history-only fork.
fn restore_mail(state: &mut TreeState, mail: PendingResultMail) -> bool {
    let draft = &mail.original;
    let Some(sender) = state.nodes_by_session.get(&draft.sender_session_id) else {
        return false;
    };
    if sender.history_only || sender.canonical_path != draft.sender_path {
        return false;
    }
    let summary = match (draft.kind, &draft.turn_id, draft.status) {
        (AgentMessageKind::TurnResult, Some(turn), Some(status))
            if sender.parent_session_id.as_ref() == Some(&draft.recipient_session_id)
                && draft.message_id
                    == format!("turn-result:{}:{turn}", draft.sender_session_id) =>
        {
            format!(
                "turn {turn} ({})",
                status_label(super::tree::agent_status_from_turn_status(status))
            )
        }
        (AgentMessageKind::Message, None, None) => "note received".to_owned(),
        _ => return false,
    };
    let Some(node) = state.nodes_by_session.get_mut(&draft.recipient_session_id) else {
        return false;
    };
    if node.history_only
        || node.canonical_path != draft.recipient_path
        || node.status == AgentStatus::Shutdown
    {
        return false;
    }
    let seq = mail.identity.inbox_seq;
    if node.inbox.pending_message(seq).is_some() || node.inbox.reports.contains_key(&seq) {
        return false;
    }
    if draft.background_tasks.is_none() {
        node.activity_log.push(
            Some(seq),
            Some(draft.message_id.clone()),
            draft.sender_path.clone(),
            draft.kind,
            draft.turn_id.clone(),
            summary,
        );
    }
    node.inbox.accept_mail(mail, true);
    true
}

impl AgentTreeManager {
    pub(super) fn for_tool_calls(mut self) -> Self {
        self.report_committed_on_cancel = true;
        self
    }

    fn committed_receipt<T>(
        &self,
        receipt: T,
        error: Option<SubagentError>,
    ) -> Result<T, SubagentError> {
        match error {
            None => Ok(receipt),
            Some(SubagentError::Cancelled) if self.report_committed_on_cancel => Ok(receipt),
            Some(error) => Err(error),
        }
    }

    pub fn new(
        root: &SessionHandle,
        factory: ChildSessionFactory,
        boot: SubagentBoot,
        config_resolver: Arc<dyn ChildConfigResolver>,
        config: AgentTreeManagerConfig,
    ) -> Self {
        let root_ref = root.session_ref();
        let root_session_id = root_ref.session_id().to_string();
        let mut tree_state = TreeState::new(root_session_id.clone(), config.max_resident_subagents);
        if let Some(root_node) = tree_state.nodes_by_session.get_mut(&root_session_id) {
            root_node.session_path = Some(root_ref.session_path().display().to_string());
        }
        for record in &boot.records {
            tree_state
                .nodes_by_session
                .insert(record.session_id.clone(), TreeNode::from_record(record));
            tree_state.path_to_session.insert(
                record.canonical_path.clone(),
                PathEntry::Committed(record.session_id.clone()),
            );
        }

        for (sid, seq) in boot.high_water {
            if let Some(node) = tree_state.nodes_by_session.get_mut(&sid) {
                node.inbox.restore_high_water(seq);
            }
        }
        // The store supplies reserved sequence order followed by legacy UUID order.
        // Group first so conflicting versions cannot race to create a new row.
        let mut groups = HashMap::<_, Vec<_>>::new();
        for mail in boot.pending_mail {
            let key = (
                mail.identity.recipient_session_id.clone(),
                mail.identity.message_id.clone(),
            );
            groups.entry(key).or_default().push(mail);
        }
        let mut groups: Vec<_> = groups.into_values().collect();
        groups.sort_by_key(|group| {
            let id = &group[0].identity;
            (id.inbox_seq == 0, id.inbox_seq, id.uuid)
        });
        for group in groups {
            let mut first = group[0].clone();
            let id = first.identity.uuid;
            let conflict = group.iter().skip(1).any(|m| {
                if m.original != first.original
                    || m.role_json != first.role_json
                    || (m.selected.is_some()
                        && first.selected.is_some()
                        && m.selected != first.selected)
                {
                    return true;
                }
                if m.selected.is_some() {
                    first.selected = m.selected.clone();
                    first.phase = m.phase.clone();
                }
                first.diagnosed |= m.diagnosed;
                false
            });
            if conflict {
                tracing::warn!(%id,"retaining conflicting pending mail versions");
                continue;
            }
            let legacy = first.identity.inbox_seq == 0;
            if legacy {
                if let Some(node) = tree_state
                    .nodes_by_session
                    .get_mut(&first.identity.recipient_session_id)
                {
                    first.identity.inbox_seq = node.inbox.reserve_seq();
                }
            }
            if !restore_mail(&mut tree_state, first.clone()) {
                tracing::warn!(%id,"skipping stale or invalid pending agent message");
                continue;
            }
            if legacy || group.len() > 1 {
                if let Err(error) = boot.store.save_mail(&first) {
                    tracing::warn!(%id,%error,"could not persist reconciled mail");
                    continue;
                }
                for duplicate in group.iter().skip(1) {
                    if let Err(error) = boot.store.acknowledge_mail(duplicate.identity.uuid) {
                        tracing::warn!(%id,%error,"could not remove duplicate mail");
                    }
                }
            }
        }

        let root_taint = root_ref
            .caller_taint()
            .unwrap_or_else(|| Arc::new(CallerTaintSession::new_root(root_session_id.clone())));
        let mut live_handles = HashMap::new();
        live_handles.insert(
            root_session_id.clone(),
            LiveHandle {
                cancellation: None,
                pending_delegations: HashMap::new(),
                active_delegation: None,
                runtime_gen: 1,
                session_ref: root_ref.clone(),
                handle: None,
                caller_taint: Some(root_taint),
                partial_text: Arc::new(Mutex::new(EventTurnState::default())),
                presentation: Arc::new(Mutex::new(None)),
                event_stop: CancellationToken::new(),
                event_done: Arc::new(Notify::new()),
                event_task: None,
            },
        );

        let user_checkpoint = Arc::new(SessionCheckpointTaint::new(root_ref.command_sender()));
        let taint_coordinator =
            CallerTaintCoordinator::new(Some(user_checkpoint), Arc::new(boot.store.clone()));

        let live_root_policy = root_ref.live_root_policy();

        let shared = Arc::new(SharedTree {
            task_directory: Arc::default(),
            root_session_id,
            root_ref,
            tree: Arc::new(Mutex::new(tree_state)),
            fence: Arc::new(TreeAdmissionFence::new()),
            shutdown_cancel: CancellationToken::new(),
            shutdown_lock: tokio::sync::Mutex::new(()),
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
            closing_history: Mutex::new(HashMap::new()),
            live_root_policy,
            child_control_factory: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            test_gate: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            drain_gate: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            terminal_route_gate: Mutex::new(None),
            abandoned_teardowns: Arc::new(Mutex::new(Vec::new())),
            #[cfg(test)]
            pending_check_gate: Mutex::new(None),
            #[cfg(test)]
            rollback_taint_gate: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            interrupt_gate: Mutex::new(None),
            #[cfg(test)]
            inject_note_drain_error: Mutex::new(None),
            #[cfg(test)]
            cancel_turn_timeout: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            wait_hooks: Mutex::new(WaitTestHooks::default()),
        });

        TreeTaskSupervisor::bind(&shared, &shared.root_ref, &shared.root_session_id, 1, None);
        let weak_shared = Arc::downgrade(&shared);
        *root
            .hub()
            .prompt_started
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(move |prompt_id: &str| {
            if let Some(shared) = weak_shared.upgrade() {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                state.start_root_turn(prompt_id);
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
                                    let state = s.tree.lock().unwrap_or_else(|p| p.into_inner());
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

        if let Some(events) = shared.root_ref.event_sender() {
            if events.has_processing() {
                if let Some(budget) = events.budget() {
                    let weak = Arc::downgrade(&shared);
                    let identity_ready = events
                        .set_presentation_root(
                            shared.root_ref.session_path(),
                            &shared.root_session_id,
                        )
                        .is_ok();
                    events.set_presentation_provider(move |event, inherited| {
                        if !identity_ready {
                            return Err(());
                        }
                        let shared = weak.upgrade().ok_or(())?;
                        prepare_presentation(&shared, event, &budget, inherited)
                    });
                }
            }
        }

        let manager = Self {
            shared,
            report_committed_on_cancel: false,
        };
        root.cleanup_coordinator().bind_manager(manager.clone());
        if manager
            .shared
            .tree
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .nodes_by_session
            .get(&manager.shared.root_session_id)
            .is_some_and(|n| !n.inbox.reports.is_empty())
        {
            let drainer = manager.drainer_for_session(&manager.shared.root_session_id);
            manager.shared.terminal_tasks.spawn(async move {
                drainer.retry_reports().await;
            });
        }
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

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_gate(&self, gate: Option<SpawnTestGate>) {
        *self
            .shared
            .test_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = gate;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_drain_gate(&self, gate: Option<SpawnTestGate>) {
        *self
            .shared
            .drain_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = gate.map(|g| (None, g));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_drain_gate_for(&self, session_id: &str, gate: Option<SpawnTestGate>) {
        *self
            .shared
            .drain_gate
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = gate.map(|g| (Some(session_id.to_string()), g));
    }

    #[cfg(any(test, feature = "test-support"))]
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

    #[cfg(any(test, feature = "test-support"))]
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
            .tree
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending_initial_turns
            .get(session_id)
            .is_some_and(|entry| entry.early_terminal.is_some())
    }

    #[cfg(any(test, feature = "test-support"))]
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

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn mark_node_shutdown_for_test(&self, session_id: &str) {
        let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(node) = state.nodes_by_session.get_mut(session_id) {
            node.finish_segment();
            node.status = AgentStatus::Shutdown;
        }
    }

    #[cfg(test)]
    pub fn pending_initial_turns_empty_for_test(&self) -> bool {
        self.shared
            .tree
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending_initial_turns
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
            .tree
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending_initial_turns
            .iter()
            .find(|(_, e)| e.early_terminal.is_some())
            .map(|(sid, _)| sid.clone())
    }

    #[cfg(test)]
    pub fn enqueue_followup_raw_for_test(&self, sid: &str, draft: protocol::AgentMessageDraft) {
        let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(node) = state.nodes_by_session.get_mut(sid) {
            node.inbox.enqueue(draft, DeliveryTiming::Queue);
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
    pub fn set_undelivered_reason_and_persist_for_test(&self, sid: &str, reason: Option<String>) {
        let rec = {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let node = state
                .nodes_by_session
                .get_mut(sid)
                .expect("target node exists");
            node.undelivered_result_reason = reason;
            node_to_record(node, true).expect("serialize record")
        };
        self.shared
            .store
            .write_record(&rec)
            .expect("persist record");
    }

    #[cfg(test)]
    pub async fn reload_boot_and_node_for_test(
        &self,
        sid: &str,
    ) -> (Option<String>, Option<String>) {
        let root_path = self.shared.root_ref.session_path().to_path_buf();
        let boot = SubagentBoot::load(root_path, self.shared.config_resolver.as_ref())
            .await
            .expect("boot load");
        let loaded_rec = boot
            .records
            .iter()
            .find(|r| r.session_id == sid)
            .expect("reloaded worker record");
        let rec_reason = loaded_rec.undelivered_result_reason.clone();
        let restored = TreeNode::from_record(loaded_rec);
        (rec_reason, restored.undelivered_result_reason)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn hold_child_input_closed(
        &self,
        session_id: &str,
        started: Arc<Notify>,
        release: Arc<Notify>,
    ) {
        let handles = self.shared.live_handles.lock().unwrap();
        let handle = handles[session_id].handle.as_ref().expect("resident child");
        handle.hold_input_closed((started, release));
    }

    #[cfg(any(test, feature = "test-support"))]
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

    /// Acquires an owned read lock on a resident child's `residency_gate` and re-verifies
    /// `runtime_gen == captured_gen` after awaiting so stale evictions/reloads cannot pin a new runtime.
    #[cfg(test)]
    async fn pin_residency(
        shared: &Arc<SharedTree>,
        session_id: &str,
    ) -> Option<(OwnedRwLockReadGuard<()>, u64)> {
        let (captured_gen, gate) = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let rt = state.runtimes_by_session.get(session_id)?;
            if rt.stopping {
                return None;
            }
            (rt.runtime_gen, Arc::clone(&rt.residency_gate))
        };
        let pin = gate.read_owned().await;
        let matches = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state
                .runtimes_by_session
                .get(session_id)
                .is_some_and(|rt| rt.runtime_gen == captured_gen && !rt.stopping)
        };
        matches.then_some((pin, captured_gen))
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
    pub fn insert_fake_resident_for_list_test(
        &self,
        sid: String,
        path: String,
        task_name: String,
        gen: u64,
    ) {
        let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let mut node = TreeNode::new_child(
            self.shared.root_session_id.clone(),
            sid.clone(),
            self.shared.root_session_id.clone(),
            path.clone(),
            task_name,
            "default".to_string(),
            ForkTurns::None,
        );
        node.status = AgentStatus::Completed;
        state.nodes_by_session.insert(sid.clone(), node);
        state
            .path_to_session
            .insert(path, PathEntry::Committed(sid.clone()));
        state
            .runtimes_by_session
            .insert(sid, ResidentRuntime::new(gen));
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
    pub fn simulate_sampling_submitted_for_test(&self, session_id: &str, message_ids: &[String]) {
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
    pub fn simulate_messages_compacted_for_test(&self, session_id: &str, message_ids: &[String]) {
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

    pub(crate) fn live_child_permission_refreshers(
        &self,
        exclude_session_id: &str,
    ) -> Vec<crate::session::EffectivePermissionRefresher> {
        self.shared
            .live_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|(sid, _)| sid.as_str() != exclude_session_id)
            .filter_map(|(_, live)| {
                live.handle
                    .as_ref()
                    .map(SessionHandle::effective_permission_refresher)
            })
            .collect()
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

    pub fn snapshot(&self, session_id: &str) -> Option<AgentSnapshot> {
        let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let node = state.nodes_by_session.get(session_id)?;
        let runtime = state.runtimes_by_session.get(session_id);
        let resident = runtime.is_some();
        let active_turn_id = runtime.and_then(|rt| rt.active_turn_id.clone());
        let waiting_for_approval =
            runtime.is_some_and(|rt| rt.permission_waiting_count.load(Ordering::SeqCst) > 0);
        Some(node.to_snapshot(resident, active_turn_id, waiting_for_approval))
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
            node_to_record(node, false).ok()
        };
        self.shared
            .live_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(session_id);
        if let Some(rec) = record {
            let _ = self.shared.store.write_record(&rec);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_agent(
        &self,
        caller_session_id: &str,
        task_name: &str,
        message: String,
        agent_type: Option<&str>,
        fork_turns: Option<ForkTurns>,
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

        let raw_model = model.map(str::trim).filter(|s| !s.is_empty());

        let (fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;
        let op_key =
            IdempotencyKey::new(caller_session_id, caller_call_id).with_turn_id(caller_turn_id);
        let op_fp = OpFingerprint::spawn(
            caller_session_id,
            task_name,
            &message,
            agent_type,
            fork_turns,
            raw_model,
            reasoning_effort,
        );
        match TreeState::check_accepted_op(&self.shared.tree, &op_key, &op_fp)? {
            Some(CachedOpResult::Spawn(res)) => return Ok(res),
            Some(_) => {
                return Err(SubagentError::InvalidArguments(
                    "idempotency key reused with mismatched operation kind".into(),
                ))
            }
            None => {}
        }

        let (caller_ref, caller_path, caller_taint_session) = {
            let caller_path = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let caller_path = validate_committed_open_caller(&state, caller_session_id)?;
                let caller_node = state
                    .nodes_by_session
                    .get(caller_session_id)
                    .ok_or(SubagentError::NotFound)?;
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
                caller_path
            };

            let handles = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let live = handles
                .get(caller_session_id)
                .ok_or_else(|| SubagentError::Runtime("caller session is not resident".into()))?;
            (
                live.session_ref.clone(),
                caller_path,
                live.caller_taint.clone(),
            )
        };

        let mut fork_snap = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
            _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
            _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
            res = caller_ref.snapshot_for_fork() => match res {
                Ok(snap) => snap,
                Err(msg) => return Err(SubagentError::Runtime(msg)),
            }
        };

        let captured_ctx = fork_snap.request_surfaces.as_ref().and_then(|slot| {
            slot.lock()
                .ok()
                .and_then(|guard| guard.get(caller_turn_id, caller_call_id))
        });
        let role_catalog_snapshot = captured_ctx
            .as_ref()
            .map(|ctx| (*ctx.role_catalog).clone())
            .unwrap_or_else(|| {
                self.shared
                    .role_catalog
                    .read()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
            });
        let role = fork::resolve_role(&role_catalog_snapshot, agent_type)?;
        let models = captured_ctx
            .as_ref()
            .map(|ctx| Arc::clone(&ctx.spawn_models))
            .unwrap_or_else(|| {
                Arc::new(
                    self.shared
                        .factory
                        .spawn_models_for_routes(&fork_snap.child_config.routes),
                )
            });
        let selection = models.select(&role, fork_turns, model)?;
        let mut effective_fork_turns = selection.fork_turns;
        let normalized_model = selection.model;
        let small_fallback_notice = selection
            .small_grade_unconfigured
            .then(|| Arc::clone(&models.small_fallback_notice));
        if let Some(captured) = captured_ctx.as_ref() {
            fork_snap.child_config.thinking_level = captured.surface.effective_thinking_level;
        }

        let mut resolved = fork::resolve_child_route_with_fallback(
            &fork_snap.child_config.route,
            fork_snap.child_config.thinking_level,
            &fork_snap.child_config.routes,
            &role,
            effective_fork_turns,
            normalized_model,
            selection.fallback_model,
            reasoning_effort,
            self.shared.default_thinking_level,
        )?;
        models.check_route(&role.name, &resolved.route)?;
        if let Some(fb) = resolved.role_model_fallback.as_mut() {
            if fb.fell_back_to_parent
                && !selection.caller_model_requested
                && fork_turns.is_none()
                && role.fork_turns.is_none()
            {
                effective_fork_turns = ForkTurns::All;
                fb.inherited_parent_history = true;
            }
        }
        let role_model_fallback = resolved.role_model_fallback;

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

        {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if let Err(err) = validate_committed_open_caller(&state, caller_session_id) {
                drop(state);
                op_guard.rollback(err.clone());
                return Err(err);
            }
        }

        let path_guard =
            match TreeState::reserve_path(&self.shared.tree, caller_session_id, task_name) {
                Ok(guard) => guard,
                Err(err) => {
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };
        let canonical_path = path_guard.canonical_path().to_string();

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
            .pause_gate(ManagerPausePoint::BeforeTaint, cancel, &barrier_cancel)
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

        let parent_cache_seed = (effective_fork_turns == ForkTurns::None)
            .then(|| {
                // A tool call inherits the exact parent's execution policy. Direct native
                // forks already have a confirmed endpoint in their snapshot. A guarded
                // direct fork has no permit and may use only the committed ordinary lineage.
                let policy = captured_ctx
                    .as_ref()
                    .map(|ctx| ctx.cache_policy.clone())
                    .unwrap_or_else(|| {
                        if fork_snap.native_cache_policy {
                            crate::session::prompt_cache::ForkCachePolicy::from_native_endpoint(
                                &fork_snap.child_config.route.endpoint,
                            )
                        } else {
                            Default::default()
                        }
                    });
                policy.seed(&fork_snap.cache_lineage, caller_session_id)
            })
            .flatten();
        let captured_fork_surface = if effective_fork_turns == ForkTurns::All {
            captured_ctx.map(|ctx| {
                // The triggering calls were appended after the parent's sampled prefix.
                // Keep that prefix and only remove delegation bodies from the new calls.
                if let Some(new_items) = fork_snap.items.get_mut(ctx.parent_history_len..) {
                    fork::omit_replayed_task_messages(new_items);
                }
                (*ctx.surface).clone()
            })
        } else {
            None
        };

        let waiting_notifier: Arc<dyn Fn(&str) + Send + Sync> = {
            let shared = Arc::downgrade(&self.shared);
            Arc::new(move |sid: &str| {
                if let Some(shared) = shared.upgrade() {
                    emit_subagent_updated(&shared, sid);
                }
            })
        };
        let req = SpawnRequest {
            parent_cache_seed,
            parent_cache_lineage: fork_snap.cache_lineage,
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
            fork_turns: effective_fork_turns,
            fork_surface: captured_fork_surface,
            model: normalized_model.map(ToString::to_string),
            reasoning_effort: reasoning_effort.map(ToString::to_string),
            role_catalog: role_catalog_snapshot,
            shared_role_catalog: Some(Arc::clone(&self.shared.role_catalog)),
            default_thinking_level: self.shared.default_thinking_level,
            live_root_policy,
            caller_taint: None,
            inbox_drainer: Some(node_drainer),
            waiting_counter: Some(Arc::clone(&waiting_counter)),
            waiting_notifier: Some(waiting_notifier),
            child_control_slot,
        };

        let created = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(SubagentError::Cancelled),
            _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
            _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
            res = self.shared.factory.create_tracked(
                req,
                Arc::clone(&child_handle_slot),
                Some(Arc::clone(&staged_slot)),
                Some(fork_snap.file_reads),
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
        child_handle.permission().hold_child_permissions();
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
            canonical_path
                .rsplit('/')
                .next()
                .unwrap_or(task_name)
                .to_owned(),
            spawned.config.role.name.clone(),
            effective_fork_turns,
        );
        node.pending_task_cache_key = spawned.pending_task_cache_key;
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
            background_tasks: None,
            truncated: false,
        };
        let inbox_seq = node.inbox.enqueue_followup(
            initial_draft,
            DeliveryTiming::Queue,
            models.prohibited.clone(),
        );
        node.activity_log.push(
            Some(inbox_seq),
            Some(initial_msg_id.clone()),
            caller_path,
            AgentMessageKind::Followup,
            Some(turn_id.clone()),
            "initial task",
        );
        let pending_record = match node_to_record(&mut node, false) {
            Ok(rec) => rec,
            Err(err) => {
                pending.owned_handle = Some(child_handle);
                pending.rollback_now(err.clone()).await;
                return Err(err);
            }
        };
        if let Err(err) = self.shared.store.write_record(&pending_record) {
            pending.owned_handle = Some(child_handle);
            pending.rollback_now(err.clone()).await;
            return Err(err);
        }

        let partial_text = Arc::new(Mutex::new(EventTurnState::default()));
        let event_stop = CancellationToken::new();
        let event_done = Arc::new(Notify::new());
        TreeTaskSupervisor::bind(
            &self.shared,
            &child_ref,
            &child_session_id,
            runtime_gen,
            Some(caller_session_id.to_owned()),
        );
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
            let active_delegation = live
                .get(caller_session_id)
                .and_then(|parent| Delegation::capture(parent, caller_turn_id))
                .map(|delegation| (turn_id.clone(), delegation));
            live.insert(
                child_session_id.clone(),
                LiveHandle {
                    cancellation: None,
                    pending_delegations: HashMap::new(),
                    active_delegation,
                    runtime_gen,
                    session_ref: child_ref,
                    handle: Some(child_handle),
                    caller_taint: child_taint,
                    partial_text,
                    presentation: Arc::new(Mutex::new(None)),
                    event_stop,
                    event_done,
                    event_task: Some(event_task),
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
                state.pending_initial_turns.insert(
                    child_session_id.clone(),
                    PendingInitialTurn {
                        runtime_gen,
                        turn_id: turn_id.clone(),
                        early_terminal: None,
                        committed_assistant_message: None,
                    },
                );
                state
                    .nodes_by_session
                    .insert(child_session_id.clone(), node);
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
            role_model_fallback,
            small_fallback_notice,
        };
        pending.set_accept_pending(accept_rx, ctx.clone());

        if let Err(err) = self
            .pause_gate(
                ManagerPausePoint::BeforeAcceptObserve,
                cancel,
                &barrier_cancel,
            )
            .await
        {
            if matches!(pending.probe_accept(true), AcceptProbeVerdict::Accepted) {
                return self.finalize_spawn_commit(pending, ctx, Some(err)).await;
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
        self.park_gate_uninterruptible(ManagerPausePoint::AfterAcceptBeforeCommit)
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
        let commit_handle =
            tokio::spawn(async move { commit_accepted_spawn_parts(shared, parts, ctx).await });
        let result = match commit_handle.await {
            Ok(res) => res?,
            Err(err) => {
                return Err(SubagentError::Runtime(format!(
                    "spawn commit task failed: {err}"
                )));
            }
        };

        self.committed_receipt(result, post_accept_err)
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
        let op_key =
            IdempotencyKey::new(caller_session_id, caller_call_id).with_turn_id(caller_turn_id);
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

        // A note neither starts work nor changes the recipient's model policy.
        // Use the caller's captured tool batch, without taking a history snapshot.
        let prohibited = if mode == AgentMessageMode::Note {
            Default::default()
        } else {
            let surfaces = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(caller_session_id)
                .and_then(|live| live.session_ref.request_surfaces.upgrade());
            surfaces
                .and_then(|slot| {
                    slot.lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(caller_turn_id, caller_call_id)
                })
                .map(|captured| captured.spawn_models.prohibited.clone())
                .unwrap_or_default()
        };
        type ResolvedSendTarget = (
            String,
            String,
            String,
            String,
            bool,
            Arc<tokio::sync::Mutex<()>>,
        );
        let target_res: Result<ResolvedSendTarget, SubagentError> = (|| {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let sender_path = validate_committed_open_caller(&state, caller_session_id)?;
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
                // Do not evict another child to restore a prohibited route.
                if !prohibited.is_empty() && !state.runtimes_by_session.contains_key(&target_sid) {
                    let route = &target_node
                        .creation_config
                        .as_ref()
                        .ok_or(SubagentError::NotFound)?
                        .route;
                    prohibited.check(
                        &target_node.role_name,
                        &route.provider_id,
                        &route.model_id,
                    )?;
                }
            }
            Ok((
                target_sid,
                sender_path,
                target_node.canonical_path.clone(),
                target_node.role_name.clone(),
                is_root,
                Arc::clone(&target_node.reload_lock),
            ))
        })();

        let (target_sid, sender_path, recipient_path, target_role, is_target_root, reload_lock) =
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
            background_tasks: None,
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
                .map(|live| {
                    (
                        live.session_ref.clone(),
                        live.handle
                            .as_ref()
                            .and_then(SessionHandle::live_route_slot),
                    )
                })
        };
        let Some((target_ref, live_route)) = target_handle_ref else {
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

        // Validate the pinned runtime as well as any cold configuration. This
        // covers a route change since the original spawn or a concurrent load.
        if !prohibited.is_empty() {
            let checked = live_route.ok_or(SubagentError::NotFound).and_then(|route| {
                let route = route.lock().unwrap_or_else(|p| p.into_inner());
                prohibited.check(&target_role, &route.route_name, &route.model_id)
            });
            if let Err(err) = checked {
                op_guard.rollback(err.clone());
                return Err(err);
            }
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

            let plan = if is_running {
                let node = state
                    .nodes_by_session
                    .get_mut(&target_sid)
                    .ok_or(SubagentError::NotFound)?;
                let seq =
                    node.inbox
                        .enqueue_followup(draft, DeliveryTiming::from(mode), prohibited);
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
                SendPlan::Running { inbox_seq: seq }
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
                    let seq =
                        node.inbox
                            .enqueue_followup(draft, DeliveryTiming::from(mode), prohibited);
                    node.inbox.preview_task(seq);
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
                SendPlan::WakeIdle {
                    turn_id,
                    prev_status,
                    prev_task_line,
                    inbox_seq: seq,
                    exec_permit,
                }
            };
            let node = state
                .nodes_by_session
                .get(&target_sid)
                .ok_or(SubagentError::NotFound)?;
            if node.parent_session_id.as_deref() == Some(caller_session_id) {
                let mut handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let delegation = handles
                    .get(caller_session_id)
                    .and_then(|parent| Delegation::capture(parent, caller_turn_id));
                if let Some(live) = handles
                    .get_mut(&target_sid)
                    .filter(|live| live.runtime_gen == runtime_gen)
                {
                    live.pending_delegations
                        .retain(|seq, _| node.inbox.pending_message(*seq).is_some());
                    if let Some(delegation) = delegation {
                        let (SendPlan::Running { inbox_seq }
                        | SendPlan::WakeIdle { inbox_seq, .. }) = &plan;
                        live.pending_delegations.insert(*inbox_seq, delegation);
                    }
                }
            }
            Ok(plan)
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
                        steer_preview_seq: is_steer_child.then_some(inbox_seq),
                        persist_and_emit_update: is_steer_child,
                        result: send_result.clone(),
                    },
                );
                self.park_gate_uninterruptible(ManagerPausePoint::AfterAcceptBeforeCommit)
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
                    .pause_gate(
                        ManagerPausePoint::BeforeInitialSubmit,
                        cancel,
                        &barrier_cancel,
                    )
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
                    .pause_gate(
                        ManagerPausePoint::BeforeAcceptObserve,
                        cancel,
                        &barrier_cancel,
                    )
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
                            return self.committed_receipt(pending.commit_now().await, Some(err));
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
                    Accepted {
                        post_accept_err: Option<SubagentError>,
                    },
                    Rejected {
                        err: SubagentError,
                        purge_dead: bool,
                    },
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
                                post_accept_err: None,
                            }
                        }
                        Ok(Ok(Ok(Err(msg)))) => {
                            let is_closed =
                                msg.contains("session actor closed") || msg.contains("shut down");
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
                                post_accept_err: None,
                            },
                            AcceptProbeVerdict::Rejected { err, actor_closed } => {
                                WakeAcceptOutcome::Rejected {
                                    err,
                                    purge_dead: actor_closed,
                                }
                            }
                            AcceptProbeVerdict::CheckPendingOnly => WakeAcceptOutcome::Rejected {
                                err: SubagentError::Runtime(
                                    "timed out waiting for target accept".into(),
                                ),
                                purge_dead: false,
                            },
                        },
                        Err(cancel_err) => match pending.probe_and_mark_accept(true) {
                            AcceptProbeVerdict::Accepted => WakeAcceptOutcome::Accepted {
                                post_accept_err: Some(cancel_err),
                            },
                            AcceptProbeVerdict::Rejected { actor_closed, .. } => {
                                WakeAcceptOutcome::Rejected {
                                    err: cancel_err,
                                    purge_dead: actor_closed,
                                }
                            }
                            AcceptProbeVerdict::CheckPendingOnly => WakeAcceptOutcome::Rejected {
                                err: cancel_err,
                                purge_dead: false,
                            },
                        },
                    }
                };

                let post_accept_err = match wake_outcome {
                    WakeAcceptOutcome::Accepted { post_accept_err } => post_accept_err,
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

                self.park_gate_uninterruptible(ManagerPausePoint::AfterAcceptBeforeCommit)
                    .await;
                self.committed_receipt(pending.commit_now().await, post_accept_err)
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
        let pin_res: Result<(Option<OwnedRwLockReadGuard<()>>, Option<u64>), SubagentError> =
            (|| {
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

        if !is_target_root && pin.is_some() {
            match target_ref_if_resident {
                Some(ref tref) if tref.command_sender().is_closed() => {
                    drop(pin);
                    if let Some(gen) = resident_gen {
                        purge_dead_child_runtime(&self.shared, target_sid, gen);
                    }
                    let err = SubagentError::Runtime("session actor closed".into());
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
                None => {
                    drop(pin);
                    let err = SubagentError::Runtime("session actor closed".into());
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
                Some(_) => {}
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

        // An unloaded recipient has no actor that could persist this note.
        // Finish the durable write before returning an accepted receipt.
        let mail_id = pin.is_none().then(uuid::Uuid::now_v7);
        let reserved = if let Some(id) = mail_id {
            let seq = self
                .shared
                .tree
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .nodes_by_session
                .get_mut(target_sid)
                .ok_or(SubagentError::NotFound)?
                .inbox
                .reserve_seq();
            if let Err(err) =
                self.shared
                    .store
                    .save_mail(&PendingResultMail::new(id, seq, draft.clone(), false))
            {
                let _ = taint_guard.rollback_pre_accept().await;
                op_guard.rollback(err.clone());
                return Err(err);
            }
            Some(seq)
        } else {
            None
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
                && target_ref_if_resident.is_some()
                && state
                    .runtimes_by_session
                    .get(target_sid)
                    .is_some_and(|rt| rt.active_turn_id.is_none() && !rt.stopping)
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
            let seq = reserved.unwrap_or_else(|| node.inbox.reserve_seq());
            node.inbox
                .enqueue_reserved(seq, draft, DeliveryTiming::Note, mail_id);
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
                if let Some(id) = mail_id {
                    if let Err(error) = self.shared.store.acknowledge_mail(id) {
                        tracing::warn!(%error,%id,"could not retire rejected note");
                    }
                }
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
                .pause_gate(
                    ManagerPausePoint::BeforeInitialSubmit,
                    cancel,
                    barrier_cancel,
                )
                .await
            {
                let delivered = pending.resolve_idle_note_now(err.clone(), false).await;
                if delivered {
                    return self.committed_receipt(send_result, Some(err));
                }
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
                if pending
                    .resolve_idle_note_now(err.clone(), !is_target_root)
                    .await
                {
                    return Ok(send_result);
                }
                return Err(err);
            }
            pending.set_accept_rx(accept_rx);

            if let Err(err) = self
                .pause_gate(
                    ManagerPausePoint::BeforeAcceptObserve,
                    cancel,
                    barrier_cancel,
                )
                .await
            {
                match pending.probe_and_mark_accept(!is_target_root) {
                    AcceptProbeVerdict::Accepted => {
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
                        return self.committed_receipt(pending.commit_now().await, Some(err));
                    }
                    AcceptProbeVerdict::Rejected {
                        err: probe_err,
                        actor_closed: true,
                    } => {
                        let delivered = pending
                            .resolve_idle_note_now(probe_err, !is_target_root)
                            .await;
                        if delivered {
                            return self.committed_receipt(send_result, Some(err));
                        }
                        return Err(err);
                    }
                    AcceptProbeVerdict::Rejected {
                        actor_closed: false,
                        ..
                    }
                    | AcceptProbeVerdict::CheckPendingOnly => {
                        let delivered = pending.resolve_idle_note_now(err.clone(), false).await;
                        if delivered {
                            return self.committed_receipt(send_result, Some(err));
                        }
                        return Err(err);
                    }
                }
            }

            let post_accept_err = {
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
                        None
                    }
                    Ok(Ok(Ok(Err(msg)))) => {
                        let is_closed =
                            msg.contains("session actor closed") || msg.contains("shut down");
                        let runtime_err = SubagentError::Runtime(msg);
                        if pending
                            .resolve_idle_note_now(
                                runtime_err.clone(),
                                is_closed && !is_target_root,
                            )
                            .await
                        {
                            return Ok(send_result);
                        }
                        return Err(runtime_err);
                    }
                    Ok(Ok(Err(_))) => {
                        let err = SubagentError::Runtime("session actor closed".into());
                        if pending
                            .resolve_idle_note_now(err.clone(), !is_target_root)
                            .await
                        {
                            return Ok(send_result);
                        }
                        return Err(err);
                    }
                    Ok(Err(_)) => match pending.probe_and_mark_accept(!is_target_root) {
                        AcceptProbeVerdict::Accepted => None,
                        AcceptProbeVerdict::Rejected { err, actor_closed } => {
                            if pending
                                .resolve_idle_note_now(err.clone(), actor_closed && !is_target_root)
                                .await
                            {
                                return Ok(send_result);
                            }
                            return Err(err);
                        }
                        AcceptProbeVerdict::CheckPendingOnly => {
                            let err = SubagentError::Runtime(
                                "timed out waiting for idle note flush".into(),
                            );
                            if pending.resolve_idle_note_now(err.clone(), false).await {
                                return Ok(send_result);
                            }
                            return Err(err);
                        }
                    },
                    Err(cancel_err) => match pending.probe_and_mark_accept(!is_target_root) {
                        AcceptProbeVerdict::Accepted => Some(cancel_err),
                        AcceptProbeVerdict::Rejected { actor_closed, .. } => {
                            let delivered = pending
                                .resolve_idle_note_now(
                                    cancel_err.clone(),
                                    actor_closed && !is_target_root,
                                )
                                .await;
                            if delivered {
                                return self.committed_receipt(send_result, Some(cancel_err));
                            }
                            return Err(cancel_err);
                        }
                        AcceptProbeVerdict::CheckPendingOnly => {
                            let delivered = pending
                                .resolve_idle_note_now(cancel_err.clone(), false)
                                .await;
                            if delivered {
                                return self.committed_receipt(send_result, Some(cancel_err));
                            }
                            return Err(cancel_err);
                        }
                    },
                }
            };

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
            if let Some(err) = post_accept_err {
                return self.committed_receipt(pending.commit_now().await, Some(err));
            }
            pending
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
                    steer_preview_seq: None,
                    persist_and_emit_update: false,
                    result: send_result.clone(),
                },
            )
        };

        self.park_gate_uninterruptible(ManagerPausePoint::AfterAcceptBeforeCommit)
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

        let reload_guard_lock = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
            _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
            _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
            guard = Arc::clone(reload_lock).lock_owned() => guard,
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
        let (
            saved_cfg,
            session_path,
            canonical_path,
            parent_session_id,
            reload_excluded,
            target_fork_turns,
            pending_task_cache_key,
        ) = {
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
                Some(caller_sid) => state.collect_ancestors_and_self(&[caller_sid, target_sid]),
                None => state.collect_ancestors_and_self(&[target_sid]),
            };
            (
                cfg,
                PathBuf::from(path),
                node.canonical_path.clone(),
                parent_sid,
                excluded,
                node.fork_turns,
                node.pending_task_cache_key.clone(),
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
            Ok(mut cfg) => {
                let sidecar_res = if target_fork_turns == ForkTurns::All {
                    let expected_path = self
                        .shared
                        .store
                        .fork_surface_path(target_sid)
                        .map_err(|_| ReloadConfigError::MissingForkSurface);
                    match expected_path.and_then(|expected| {
                        if let Some(ref persisted_path) = saved_cfg.fork_surface_path {
                            if persisted_path != &expected {
                                return Err(ReloadConfigError::MissingForkSurface);
                            }
                        }
                        self.shared
                            .store
                            .read_fork_surface(target_sid)
                            .map_err(|_| ReloadConfigError::MissingForkSurface)
                    }) {
                        Ok(surface) => {
                            cfg.fork_surface = Some(surface);
                            Ok(())
                        }
                        Err(err) => Err(err),
                    }
                } else {
                    Ok(())
                };
                match sidecar_res.and_then(|()| self.shared.config_resolver.preflight_runtime(&cfg))
                {
                    Ok(()) => cfg,
                    Err(reload_err) => {
                        mark_reload_failed(&self.shared, target_sid, reload_err);
                        return Err(SubagentError::NotResumable(reload_err.as_str().to_string()));
                    }
                }
            }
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
            Some(reload_guard_lock),
            slot_guard,
            target_sid.to_string(),
            runtime_gen,
        );
        let runtime = ResidentRuntime::new(runtime_gen);
        let waiting_counter = Arc::clone(&runtime.permission_waiting_count);
        let pin = runtime
            .try_pin_residency()
            .expect("brand-new runtime must be pinnable");

        let node_drainer =
            NodeInboxDrainer::for_session(&self.shared, target_sid.to_string(), runtime_gen);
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
                    control_view::child_control_for(self, target_sid, path) as Arc<dyn AgentControl>
                })
            });

        let mut reload_origins = self.shared.origins.clone();
        if let Some(live_providers) = self.shared.config_resolver.live_catalog_provider_origins() {
            reload_origins.providers = live_providers;
        }
        let waiting_notifier: Arc<dyn Fn(&str) + Send + Sync> = {
            let shared = Arc::downgrade(&self.shared);
            Arc::new(move |sid: &str| {
                if let Some(shared) = shared.upgrade() {
                    emit_subagent_updated(&shared, sid);
                }
            })
        };
        let reload_req = ReloadRequest {
            pending_task_cache_key,
            config,
            origins: reload_origins,
            session_path,
            root_session_id: self.shared.root_session_id.clone(),
            parent_session_id: parent_session_id.clone(),
            session_id: target_sid.to_string(),
            agent_path: canonical_path,
            role_catalog: self
                .shared
                .role_catalog
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            shared_role_catalog: Some(Arc::clone(&self.shared.role_catalog)),
            live_root_policy,
            caller_taint: Some(Arc::clone(&caller_taint)),
            inbox_drainer: Some(node_drainer),
            waiting_counter: Some(waiting_counter),
            waiting_notifier: Some(waiting_notifier),
            child_control_slot,
        };

        let closing_rx = self
            .shared
            .closing_history
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(target_sid)
            .cloned();
        if let Some(mut rx) = closing_rx {
            let waited = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = rx.wait_for(|done| *done) => Ok(()),
            };
            if let Err(err) = waited {
                reload_guard.rollback_now().await;
                return Err(err);
            }
        }

        let reload_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(SubagentError::Cancelled),
            _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
            _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
            res = self.shared.factory.reload(reload_req) => res,
        };
        let handle = match reload_res {
            Ok(handle) => handle,
            Err(err) => {
                reload_guard.rollback_now().await;
                if matches!(&err,SubagentError::NotResumable(reason) if reason==ReloadConfigError::MissingForkSurface.as_str())
                {
                    mark_reload_failed(
                        &self.shared,
                        target_sid,
                        ReloadConfigError::MissingForkSurface,
                    );
                }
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
        TreeTaskSupervisor::bind(
            &self.shared,
            &child_ref,
            target_sid,
            runtime_gen,
            Some(parent_session_id),
        );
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
                    cancellation: None,
                    pending_delegations: HashMap::new(),
                    active_delegation: None,
                    runtime_gen,
                    session_ref: child_ref,
                    handle,
                    caller_taint: Some(caller_taint),
                    partial_text,
                    presentation: Arc::new(Mutex::new(None)),
                    event_stop,
                    event_done,
                    event_task: Some(event_task),
                },
            );
            reload_guard.inserted_live_handle = true;
        }

        if let Err(err) = self
            .pause_gate(ManagerPausePoint::AfterActorCreated, cancel, barrier_cancel)
            .await
        {
            reload_guard.rollback_now().await;
            return Err(err);
        }

        let rec_res: Result<
            (
                Option<AgentRecord>,
                Option<tokio::sync::OwnedMutexGuard<()>>,
            ),
            SubagentError,
        > = {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            (|| {
                ensure_open_non_root_send_eligible(&state, target_sid)?;
                let slot_guard = reload_guard
                    .take_slot_for_commit()
                    .expect("slot guard present before commit");
                slot_guard.commit(&mut state, target_sid.to_string(), runtime)?;
                let held_lock = reload_guard.disarm();
                state.touch_lru(target_sid);
                Ok((
                    state.nodes_by_session.get_mut(target_sid).and_then(|node| {
                        node.reload_failure = None;
                        node.resumable = true;
                        node.updated_at = utc_now();
                        node_to_record(node, true).ok()
                    }),
                    held_lock,
                ))
            })()
        };
        let (rec, _held_reload_lock) = match rec_res {
            Ok((rec, held_lock)) => (rec, held_lock),
            Err(err) => {
                reload_guard.rollback_now().await;
                return Err(err);
            }
        };
        if let Some(rec) = rec {
            let _ = self.shared.store.write_record(&rec);
        }
        emit_subagent_updated(&self.shared, target_sid);
        self.drainer_for_session(target_sid).retry_reports().await;
        Ok((pin, runtime_gen))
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

        let activity_notify = {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let _ = validate_committed_open_caller(&state, caller_session_id)?;
            let node = state
                .nodes_by_session
                .get(caller_session_id)
                .ok_or(SubagentError::NotFound)?;
            node.activity_log.notify()
        };
        let caller_input = self
            .shared
            .live_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(caller_session_id)
            .map(|live| live.session_ref.parent_input());
        // Evicted callers retain their activity log but have no user input to subscribe to.
        let no_input = Notify::new();
        let input_notify = caller_input
            .as_ref()
            .map_or(&no_input, |input| input.notify());
        let input_pending = || {
            caller_input
                .as_ref()
                .is_some_and(|input| input.is_pending())
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(effective_ms);

        enum WaitLoopOutcome {
            Interrupted,
            TimedOut,
            Ready {
                summary: String,
                max_seq: u64,
                activity_woke: bool,
                hooks: ActiveWaitHooks,
            },
        }

        let interrupted_result = || AgentWaitResult {
            message: format_wait_message(
                clamped,
                effective_ms,
                "Wait interrupted by new input.".to_string(),
            ),
            timed_out: false,
        };

        loop {
            let outcome = {
                // Subscribe to notifiers BEFORE checking pending input or NodeActivityLog!
                let activity_notified = activity_notify.notified();
                tokio::pin!(activity_notified);
                activity_notified.as_mut().enable();

                let input_notified = input_notify.notified();
                tokio::pin!(input_notified);
                input_notified.as_mut().enable();

                let hooks = active_wait_hooks(&self.shared);
                hooks.park_after_subscribe(cancel, &barrier_cancel).await?;

                if input_pending() {
                    WaitLoopOutcome::Interrupted
                } else {
                    let peeked = peek_wait_activity_bounded(
                        &self.shared,
                        caller_session_id,
                        &hooks,
                        None,
                        cancel,
                        &barrier_cancel,
                    )
                    .await?;
                    if input_pending() {
                        WaitLoopOutcome::Interrupted
                    } else if !peeked.is_empty() {
                        WaitLoopOutcome::Ready {
                            summary: format_activity_summary(&peeked),
                            max_seq: peeked.last().map_or(0, |ev| ev.activity_seq),
                            activity_woke: false,
                            hooks,
                        }
                    } else if tokio::time::Instant::now() >= deadline {
                        WaitLoopOutcome::TimedOut
                    } else {
                        hooks.park_after_recheck(cancel, &barrier_cancel).await?;
                        hooks.notify_parked();

                        let timeout_fut = hooks.await_timeout(deadline);

                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                            _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                            _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                            _ = &mut input_notified => {
                                if input_pending() {
                                    WaitLoopOutcome::Interrupted
                                } else {
                                    continue;
                                }
                            }
                            _ = &mut activity_notified => WaitLoopOutcome::Ready {
                                summary: String::new(),
                                max_seq: 0,
                                activity_woke: true,
                                hooks,
                            },
                            _ = timeout_fut => {
                                hooks.park_on_timeout(cancel, &barrier_cancel).await?;
                                if input_pending() {
                                    WaitLoopOutcome::Interrupted
                                } else {
                                    let peeked = peek_wait_activity_bounded(
                                        &self.shared,
                                        caller_session_id,
                                        &hooks,
                                        None,
                                        cancel,
                                        &barrier_cancel,
                                    )
                                    .await?;
                                    if input_pending() {
                                        WaitLoopOutcome::Interrupted
                                    } else if !peeked.is_empty() {
                                        WaitLoopOutcome::Ready {
                                            summary: format_activity_summary(&peeked),
                                            max_seq: peeked.last().map_or(0, |ev| ev.activity_seq),
                                            activity_woke: false,
                                            hooks,
                                        }
                                    } else {
                                        WaitLoopOutcome::TimedOut
                                    }
                                }
                            }
                        }
                    }
                }
            };

            match outcome {
                WaitLoopOutcome::Interrupted => return Ok(interrupted_result()),
                WaitLoopOutcome::TimedOut => {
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
                WaitLoopOutcome::Ready {
                    summary,
                    max_seq,
                    activity_woke: false,
                    ..
                } => {
                    // `activity_notified` and `input_notified` are already dropped above.
                    commit_wait_activity_up_to(&self.shared, caller_session_id, max_seq);
                    return Ok(AgentWaitResult {
                        message: format_wait_message(clamped, effective_ms, summary),
                        timed_out: false,
                    });
                }
                WaitLoopOutcome::Ready {
                    activity_woke: true,
                    hooks,
                    ..
                } => {
                    let (initial_max_seq, should_coalesce, coalesce_ms) = {
                        let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                        let initial_batch = select_wait_batch(&state, caller_session_id, None)?;
                        if initial_batch.is_empty() {
                            (None, false, 0)
                        } else {
                            let first_is_direct_turn = is_direct_child_turn_result(
                                &state,
                                caller_session_id,
                                &initial_batch[0],
                            );
                            let max_seq = initial_batch.last().map_or(0, |ev| ev.activity_seq);
                            let has_pending_child = state.has_coalescing_child(caller_session_id);
                            (
                                Some(max_seq),
                                first_is_direct_turn
                                    && !input_pending()
                                    && has_pending_child
                                    && tokio::time::Instant::now() < deadline,
                                hooks.coalesce_ms(),
                            )
                        }
                    };
                    let Some(initial_max_seq) = initial_max_seq else {
                        continue;
                    };

                    if should_coalesce {
                        let coalesce_deadline = (tokio::time::Instant::now()
                            + Duration::from_millis(coalesce_ms))
                        .min(deadline);
                        loop {
                            let c_act = activity_notify.notified();
                            tokio::pin!(c_act);
                            c_act.as_mut().enable();

                            let c_input = input_notify.notified();
                            tokio::pin!(c_input);
                            c_input.as_mut().enable();

                            if input_pending() {
                                return Ok(interrupted_result());
                            }

                            let exit_coalesce = {
                                let state =
                                    self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                                let node = state
                                    .nodes_by_session
                                    .get(caller_session_id)
                                    .ok_or(SubagentError::NotFound)?;
                                let evs = node.activity_log.peek_unobserved();
                                let non_direct_turn = evs.iter().any(|ev| {
                                    !is_direct_child_turn_result(&state, caller_session_id, ev)
                                });
                                non_direct_turn
                                    || !state.has_coalescing_child(caller_session_id)
                                    || tokio::time::Instant::now() >= coalesce_deadline
                            };
                            if exit_coalesce {
                                break;
                            }

                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                                _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                                _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                                _ = &mut c_input => {
                                    if input_pending() {
                                        return Ok(interrupted_result());
                                    }
                                }
                                _ = &mut c_act => {}
                                _ = tokio::time::sleep_until(coalesce_deadline) => {
                                    break;
                                }
                            }
                        }
                    }

                    // Photo-finish: check caller input, peek bounded winner batch, drop listeners, commit cursor.
                    if input_pending() {
                        return Ok(interrupted_result());
                    }
                    let seq_cap = (!should_coalesce).then_some(initial_max_seq);
                    let final_delivery = {
                        let c_act = activity_notify.notified();
                        tokio::pin!(c_act);
                        c_act.as_mut().enable();
                        let c_input = input_notify.notified();
                        tokio::pin!(c_input);
                        c_input.as_mut().enable();
                        let peeked = peek_wait_activity_bounded(
                            &self.shared,
                            caller_session_id,
                            &hooks,
                            seq_cap,
                            cancel,
                            &barrier_cancel,
                        )
                        .await?;
                        if input_pending() {
                            Err(interrupted_result())
                        } else if peeked.is_empty() {
                            Ok(None)
                        } else {
                            let summary = format_activity_summary(&peeked);
                            let max_seq = peeked.last().map_or(0, |ev| ev.activity_seq);
                            Ok(Some((summary, max_seq)))
                        }
                    };
                    match final_delivery {
                        Err(interrupted) => return Ok(interrupted),
                        Ok(Some((summary, max_seq))) => {
                            // `c_act` and `c_input` are dropped before cursor advances!
                            commit_wait_activity_up_to(&self.shared, caller_session_id, max_seq);
                            return Ok(AgentWaitResult {
                                message: format_wait_message(clamped, effective_ms, summary),
                                timed_out: false,
                            });
                        }
                        Ok(None) => continue,
                    }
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
        let (fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;

        let op_key =
            IdempotencyKey::new(caller_session_id, caller_call_id).with_turn_id(caller_turn_id);
        let op_fp = OpFingerprint::interrupt(caller_session_id, target);

        let op_guard = match TreeState::begin_op(&self.shared.tree, op_key, op_fp)? {
            OpAdmission::Owner(guard) => guard,
            OpAdmission::Accepted(CachedOpResult::Interrupt(res)) => return Ok(res),
            OpAdmission::Accepted(_) => {
                return Err(SubagentError::InvalidArguments(
                    "idempotency key reused with mismatched operation kind".into(),
                ))
            }
            OpAdmission::Waiter(mut waiter) => {
                let receipt = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(SubagentError::Cancelled),
                    _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    res = waiter.wait() => res?,
                };
                return match receipt {
                    CachedOpResult::Interrupt(res) => Ok(res),
                    _ => Err(SubagentError::InvalidArguments(
                        "idempotency key reused with mismatched operation kind".into(),
                    )),
                };
            }
        };

        let setup = (|| {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            validate_committed_open_caller(&state, caller_session_id)?;
            let sid = state.resolve_target(caller_session_id, target)?;
            if sid == self.shared.root_session_id {
                return Err(SubagentError::InvalidArguments(
                    "cannot interrupt /root".into(),
                ));
            }
            if sid == caller_session_id {
                return Err(SubagentError::InvalidArguments(
                    "agent cannot interrupt itself".into(),
                ));
            }
            let node = state
                .nodes_by_session
                .get(&sid)
                .ok_or(SubagentError::NotFound)?;
            if node.parent_session_id.as_deref() != Some(caller_session_id) {
                return Err(SubagentError::InvalidArguments(
                    "Only a direct parent may interrupt an agent turn.".into(),
                ));
            }
            if node.history_only {
                return Err(SubagentError::NotResumable(
                    "agent history is read-only after fork".into(),
                ));
            }
            let rt = state.runtimes_by_session.get(&sid);
            if rt.is_some_and(|rt| rt.stopping) {
                return Err(SubagentError::ShuttingDown);
            }
            if let Some(rt) = rt {
                reject_live_commands(&self.shared, &sid, rt.runtime_gen)?;
            }
            let active = rt.is_some_and(|rt| {
                rt.active_turn_id.is_some() || node.status == AgentStatus::Running
            });
            let work = if active || node.inbox.has_pending_followup() {
                let pin = rt
                    .map(|rt| rt.try_pin_residency().ok_or(SubagentError::ShuttingDown))
                    .transpose()?;
                Some((
                    sid,
                    rt.map(|rt| rt.runtime_gen),
                    rt.and_then(|rt| rt.active_turn_id.clone()),
                    pin,
                    Arc::clone(&node.drain_lock),
                ))
            } else {
                None
            };
            Ok((node.status, work))
        })();
        let (target_sid, generation, target_turn, pin, drain_lock) = match setup {
            Ok((_, Some(work))) => work,
            Ok((previous_status, None)) => {
                let result = AgentInterruptResult {
                    previous_status,
                    dropped_followups: 0,
                };
                op_guard.finish_ephemeral_ok(CachedOpResult::Interrupt(result.clone()));
                return Ok(result);
            }
            Err(err) => {
                op_guard.rollback(err.clone());
                return Err(err);
            }
        };

        // Inspect the same inbox boundary used for delivery. Only an actual
        // running turn needs a provisional checkpoint mark. Release both locks
        // for that async operation, then recheck before dispatch.
        let mut taint_guard: Option<ProvisionalTaintGuard> = None;
        let (result, running) = loop {
            let dispatch = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(SubagentError::Cancelled),
                _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                _drain = drain_lock.lock() => dispatch_agent_interrupt(
                    &self.shared, &target_sid, generation, target_turn.as_deref(), taint_guard.is_some()
                ),
            };
            match dispatch {
                Ok(Some(dispatch)) => break dispatch,
                Err(err) => {
                    drop(pin);
                    if let Some(guard) = taint_guard {
                        let _ = guard.rollback_pre_accept().await;
                    }
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
                Ok(None) => {}
            }
            let caller_taint_session = self.caller_taint_for_session(caller_session_id);
            let origin = resolve_caller_origin(
                &self.shared,
                caller_session_id,
                caller_turn_id,
                caller_call_id,
                caller_taint_session.as_ref(),
            );
            let guard = match self
                .shared
                .taint_coordinator
                .begin_effect(&origin, TurnEffectKind::InterruptAgent)
                .await
            {
                Ok(guard) => guard,
                Err(msg) => {
                    let err = SubagentError::Runtime(msg);
                    op_guard.rollback(err.clone());
                    return Err(err);
                }
            };
            #[cfg(any(test, feature = "test-support"))]
            {
                let gate = self
                    .shared
                    .interrupt_gate
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                if let Some(gate) = gate {
                    if let Err(err) = park_wait_gate(&gate, cancel, &barrier_cancel).await {
                        drop(pin);
                        let _ = guard.rollback_pre_accept().await;
                        op_guard.rollback(err.clone());
                        return Err(err);
                    }
                }
            }
            taint_guard = Some(guard);
        };
        // Shutdown may need the exclusive pin to settle a mutating tool.
        drop(pin);
        if running.is_none() && result.dropped_followups == 0 {
            return finish_noop_interrupt(taint_guard, op_guard, result.previous_status).await;
        }

        // Once dispatched, the receipt and taint belong to the operation, even
        // if the tool future is dropped before the actor acknowledges the turn.
        let shared = Arc::clone(&self.shared);
        let cancel = cancel.clone();
        let report_committed = self.report_committed_on_cancel;
        let (reply, response) = oneshot::channel();
        tokio::spawn(async move {
            let _fence = fence_token;
            let mut reply = reply;
            let mut effective = running.as_ref().is_some_and(|turn| !turn.queue_only);
            let outcome = if let Some(running) = running {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled(), if !report_committed => Err(SubagentError::Cancelled),
                    _ = reply.closed() => Err(SubagentError::Cancelled),
                    _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                    _ = shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                    settled = tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, running.settle(&shared, &target_sid)) => {
                        match settled {
                            Ok(Ok(Some(status))) if result.dropped_followups == 0 => {
                                let res = finish_noop_interrupt(taint_guard, op_guard, status).await;
                                let _ = reply.send(res);
                                return;
                            }
                            Ok(Err(err)) if result.dropped_followups == 0 => {
                                if let Some(guard) = taint_guard { let _ = guard.rollback_pre_accept().await; }
                                op_guard.rollback(err.clone());
                                let _ = reply.send(Err(err));
                                return;
                            }
                            Ok(Ok(Some(_))) => {
                                effective = false;
                                Ok(result.clone())
                            }
                            _ => Ok(result.clone()),
                        }
                    }
                }
            } else {
                Ok(result.clone())
            };
            if let Some(guard) = taint_guard {
                if effective {
                    let _ = guard.finalize().await;
                } else {
                    let _ = guard.rollback_pre_accept().await;
                }
            }
            op_guard.commit(CachedOpResult::Interrupt(result));
            let _ = reply.send(outcome);
        });
        response
            .await
            .map_err(|_| SubagentError::Runtime("interrupt settlement stopped".into()))?
    }

    /// Resolve a trusted host action once and dispatch it through the actor's
    /// turn-bound cancellation path. A stale path cannot target a successor.
    pub async fn cancel_agent(&self, target: &str) -> Result<AgentInterruptResult, SubagentError> {
        let _admission = self.shared.fence.admit_start()?;
        let (sid, turn, previous_status, idle) = {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let root = &self.shared.root_session_id;
            let sid = state.resolve_target(root, target)?;
            let node = ensure_open_non_root_host_target(&state, root, root, &sid)?;
            let runtime = state.runtimes_by_session.get(&sid);
            if runtime.is_some_and(|rt| rt.stopping) {
                return Err(SubagentError::ShuttingDown);
            }
            let turn = runtime.and_then(|rt| rt.active_turn_id.clone());
            // An explicit host cancellation can target an idle receiver with
            // inherited jobs. Cancelling a wait or idle follow-up cannot.
            let idle = if let Some(rt) = runtime.filter(|_| turn.is_none()) {
                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let handle = handles
                    .get(&sid)
                    .filter(|live| live.runtime_gen == rt.runtime_gen)
                    .and_then(|live| live.handle.as_ref())
                    .ok_or(SubagentError::ShuttingDown)?;
                let tasks = handle.tasks().ok_or(SubagentError::ShuttingDown)?;
                if tasks.has_active_tasks() {
                    handle
                        .tasks_coordinator()
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .set_auto_wake_suppressed(true);
                    let mut cleanup = HostCancellation::new("");
                    cleanup.accept(&self.shared, sid.clone(), tasks);
                    Some(cleanup.records.subscribe())
                } else {
                    None
                }
            } else {
                None
            };
            (sid, turn, node.status, idle)
        };
        if let Some(mut records) = idle {
            tokio::time::timeout(
                self.cancel_turn_timeout(),
                records.wait_for(Option::is_some),
            )
            .await
            .map_err(|_| SubagentError::Runtime("agent cancellation timed out".into()))?
            .map_err(|_| SubagentError::Runtime("task cleanup receipt lost".into()))?;
        }
        if let Some(turn) = turn {
            match self
                .cancel_agent_turn(&self.shared.root_session_id, &sid, Some(&turn))
                .await?
            {
                HostCancelOutcome::Confirmed => {}
                HostCancelOutcome::StaleOrIdle => {
                    return Err(SubagentError::InvalidArguments("stale agent turn".into()))
                }
                HostCancelOutcome::Failed(reason) => return Err(SubagentError::Runtime(reason)),
                HostCancelOutcome::TimedOut => {
                    return Err(SubagentError::Runtime(
                        "agent cancellation timed out".into(),
                    ))
                }
            }
        }
        Ok(AgentInterruptResult {
            previous_status,
            dropped_followups: 0,
        })
    }

    #[cfg(test)]
    pub fn set_cancel_turn_timeout_for_test(&self, timeout: Option<Duration>) {
        *self
            .shared
            .cancel_turn_timeout
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = timeout;
    }

    fn cancel_turn_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(custom) = *self
            .shared
            .cancel_turn_timeout
            .lock()
            .unwrap_or_else(|p| p.into_inner())
        {
            return custom;
        }
        ACCEPT_RECEIPT_TIMEOUT
    }

    /// A key pressed on an idle child must never cancel a turn that starts later.
    pub(crate) async fn cancel_idle_followups(
        &self,
        root_session_id: &str,
        sid: &str,
    ) -> Result<HostCancelOutcome, SubagentError> {
        let (_fence, barrier) = self.shared.fence.admit_start_with_barrier()?;
        let drain_lock = {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let node = ensure_open_non_root_host_target(
                &state,
                &self.shared.root_session_id,
                root_session_id,
                sid,
            )?;
            if !node.inbox.has_pending_followup() || node.status == AgentStatus::Running {
                return Ok(HostCancelOutcome::StaleOrIdle);
            }
            Arc::clone(&node.drain_lock)
        };
        let _drain = tokio::select! {
            biased;
            _ = barrier.cancelled() => return Err(SubagentError::ShuttingDown),
            _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
            res = tokio::time::timeout(self.cancel_turn_timeout(), drain_lock.lock()) => match res {
                Ok(lock) => lock,
                Err(_) => return Ok(HostCancelOutcome::TimedOut),
            },
        };
        let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let node = ensure_open_non_root_host_target(
            &state,
            &self.shared.root_session_id,
            root_session_id,
            sid,
        )?;
        if !Arc::ptr_eq(&node.drain_lock, &drain_lock)
            || node.status == AgentStatus::Running
            || state
                .runtimes_by_session
                .get(sid)
                .is_some_and(|rt| rt.stopping || rt.active_turn_id.is_some())
        {
            return Ok(HostCancelOutcome::StaleOrIdle);
        }
        Ok(
            if retire_pending_followups(&self.shared, &mut state, sid, None) > 0 {
                HostCancelOutcome::Confirmed
            } else {
                HostCancelOutcome::StaleOrIdle
            },
        )
    }

    pub async fn cancel_agent_turn(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Result<HostCancelOutcome, SubagentError> {
        self.cancel_agent_turn_with_report(root_session_id, target_session_id, expected_turn_id)
            .await
            .map(|(outcome, _)| outcome)
    }

    /// Host-only cancellation receipt. Different owner IDs identify tasks
    /// transferred before the cut. Unconfirmed cleanup never counts as success.
    pub async fn cancel_agent_turn_with_report(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Result<(HostCancelOutcome, Vec<TaskRecordSnapshot>), SubagentError> {
        let mut records = Vec::new();
        let outcome = self
            .cancel_agent_turn_inner(
                root_session_id,
                target_session_id,
                expected_turn_id,
                &mut records,
            )
            .await?;
        Ok((outcome, records))
    }

    async fn cancel_agent_turn_inner(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        expected_turn_id: Option<&str>,
        records: &mut Vec<TaskRecordSnapshot>,
    ) -> Result<HostCancelOutcome, SubagentError> {
        let (_fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;
        let (runtime_gen, active_turn_id, pin, session_ref, mut receipt) = {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            ensure_open_non_root_host_target(
                &state,
                &self.shared.root_session_id,
                root_session_id,
                target_session_id,
            )?;
            let Some(rt) = state.runtimes_by_session.get(target_session_id) else {
                return Ok(HostCancelOutcome::StaleOrIdle);
            };
            if rt.stopping {
                return Err(SubagentError::ShuttingDown);
            }
            let Some(turn_id) = rt.active_turn_id.as_ref() else {
                return Ok(HostCancelOutcome::StaleOrIdle);
            };
            if expected_turn_id.is_some_and(|expected| expected != turn_id) {
                return Ok(HostCancelOutcome::StaleOrIdle);
            }
            let Some(pin) = rt.try_pin_residency() else {
                return Err(SubagentError::ShuttingDown);
            };
            let mut handles = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Some(live) = handles
                .get_mut(target_session_id)
                .filter(|h| h.runtime_gen == rt.runtime_gen)
            else {
                return Ok(HostCancelOutcome::Failed("session actor closed".into()));
            };
            if live
                .cancellation
                .as_ref()
                .is_some_and(|c| c.turn != *turn_id)
            {
                live.cancellation = None;
            }
            let receipt = live
                .cancellation
                .get_or_insert_with(|| HostCancellation::new(turn_id))
                .records
                .subscribe();
            (
                rt.runtime_gen,
                turn_id.clone(),
                pin,
                live.session_ref.clone(),
                receipt,
            )
        };
        if session_ref.command_sender().is_closed() {
            drop(pin);
            return Ok(HostCancelOutcome::Failed("session actor closed".into()));
        }

        let (tx, rx) = oneshot::channel();
        if session_ref
            .command_sender()
            .send(SessionCommand::CancelTurn {
                expected_turn_id: Some(active_turn_id.clone()),
                respond_to: tx,
            })
            .is_err()
        {
            drop(pin);
            return Ok(HostCancelOutcome::Failed("session actor closed".into()));
        }
        // Release residency pin immediately after dispatch so concurrent terminate_agent cannot deadlock.
        drop(pin);

        let settle_deadline = tokio::time::Instant::now() + self.cancel_turn_timeout();
        let rx_wait = tokio::select! {
            biased;
            _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
            _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
            res = tokio::time::timeout_at(settle_deadline, rx) => res,
        };
        let outcome = match rx_wait {
            Err(_) => return Ok(HostCancelOutcome::TimedOut),
            Ok(Err(_)) => return Ok(HostCancelOutcome::Failed("session actor closed".into())),
            Ok(Ok(outcome)) => outcome,
        };
        if outcome != HostCancelOutcome::Confirmed {
            return Ok(outcome);
        }

        loop {
            let notified = self.shared.turn_settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let settled = {
                let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let rt_settled = match state.runtimes_by_session.get(target_session_id) {
                    None => true,
                    Some(rt) => {
                        rt.runtime_gen != runtime_gen
                            || rt.active_turn_id.as_deref() != Some(active_turn_id.as_str())
                    }
                };
                rt_settled || session_ref.command_sender().is_closed()
            };
            if settled {
                break;
            }
            tokio::select! {
                biased;
                _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                res = tokio::time::timeout_at(settle_deadline, notified) => {
                    if res.is_err() {
                        return Ok(HostCancelOutcome::TimedOut);
                    }
                }
            }
        }

        match tokio::time::timeout_at(settle_deadline, receipt.wait_for(Option::is_some)).await {
            Ok(Ok(items)) => {
                if let Some(items) = items.as_ref() {
                    records.extend_from_slice(items);
                }
            }
            Ok(Err(_)) => {
                return Ok(HostCancelOutcome::Failed(
                    "task cleanup receipt lost".into(),
                ))
            }
            Err(_) => return Ok(HostCancelOutcome::TimedOut),
        }
        Ok(HostCancelOutcome::Confirmed)
    }

    pub async fn submit_user_message(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        text: String,
        image_spans: Vec<ImageSpan>,
        _expected_running_turn_id: Option<&str>,
    ) -> Result<SubagentUserSubmitOutcome, SubagentError> {
        let (fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;
        self.submit_user_prompt_inner(
            root_session_id,
            target_session_id,
            text,
            image_spans,
            None,
            fence_token,
            barrier_cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn submit_user_skill(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        skill_name: &str,
        args: &str,
        original_input: &str,
        expected_running_turn_id: Option<&str>,
    ) -> Result<SubagentUserSubmitOutcome, SubagentError> {
        self.submit_user_skill_input(
            root_session_id,
            target_session_id,
            tools::SubagentSkillInput {
                name: skill_name.into(),
                args: args.into(),
                original_input: original_input.into(),
                image_spans: Vec::new(),
            },
            expected_running_turn_id,
        )
        .await
    }

    pub async fn submit_user_skill_input(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        input: tools::SubagentSkillInput,
        _expected_running_turn_id: Option<&str>,
    ) -> Result<SubagentUserSubmitOutcome, SubagentError> {
        let tools::SubagentSkillInput {
            name,
            args,
            original_input,
            image_spans,
        } = input;
        let (fence_token, barrier_cancel) = self.shared.fence.admit_start_with_barrier()?;
        {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            ensure_open_non_root_host_eligible(
                &state,
                &self.shared.root_session_id,
                root_session_id,
                target_session_id,
            )?;
        }
        let ext = self.shared.root_ref.extensions();
        let catalog = if ext.skills_dirty() {
            let scan_cancel = barrier_cancel.child_token();
            let bridge = self.shared.root_ref.bridge();
            let refreshed = tokio::select! {
                biased;
                _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                res = ext.refresh_dirty_for_bridge(bridge.as_deref(), &scan_cancel) => res,
            };
            match refreshed {
                Ok(catalog) => catalog,
                Err(err) => return Ok(SubagentUserSubmitOutcome::Rejected(err)),
            }
        } else {
            ext.skills()
        };
        let prepared =
            match skills::prepare_skill_call(catalog, &name, &args, skills::InvocationSource::User)
            {
                Ok(prepared) => prepared,
                Err(err) => return Ok(SubagentUserSubmitOutcome::Rejected(err.to_string())),
            };
        let loaded = if let Some(source) = ext.discovery_source() {
            tokio::select! {
                biased;
                _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                res = skills::load_prepared_from(&prepared, source.as_ref()) => {
                    match res {
                        Ok(loaded) => loaded,
                        Err(err) => return Ok(SubagentUserSubmitOutcome::Rejected(err.to_string())),
                    }
                }
            }
        } else {
            match tokio::task::spawn_blocking(move || skills::load_prepared(&prepared)).await {
                Ok(Ok(loaded)) => loaded,
                Ok(Err(err)) => return Ok(SubagentUserSubmitOutcome::Rejected(err.to_string())),
                Err(err) => {
                    return Ok(SubagentUserSubmitOutcome::Rejected(format!(
                        "skill load failed: {err}"
                    )))
                }
            }
        };

        let expanded_text = crate::session::turn::skill_user_content(&loaded, &args);
        let display =
            crate::session::turn::skill_invocation_display(&loaded, &args, &original_input);
        let skill_meta = crate::session::HostSubagentSkillMeta {
            name: loaded.name,
            expanded_text,
            display,
        };

        self.submit_user_prompt_inner(
            root_session_id,
            target_session_id,
            original_input,
            image_spans,
            Some(skill_meta),
            fence_token,
            barrier_cancel,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn submit_user_prompt_inner(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        text: String,
        mut image_spans: Vec<ImageSpan>,
        skill: Option<crate::session::HostSubagentSkillMeta>,
        mut fence_token: TaskTrackerToken,
        mut barrier_cancel: CancellationToken,
    ) -> Result<SubagentUserSubmitOutcome, SubagentError> {
        let cancel = CancellationToken::new();
        let (target_cwd, child_session_path, accepts_images, reload_lock, before_gen) = {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let node = ensure_open_non_root_host_eligible(
                &state,
                &self.shared.root_session_id,
                root_session_id,
                target_session_id,
            )?;
            let cwd = node.creation_config.as_ref().map(|cfg| cfg.cwd.clone());
            let child_path = node.session_path.as_ref().map(PathBuf::from);
            let accepts_images = node
                .creation_config
                .as_ref()
                .is_some_and(|cfg| cfg.route.accepts_images);
            (
                cwd,
                child_path,
                accepts_images,
                Arc::clone(&node.reload_lock),
                state
                    .runtimes_by_session
                    .get(target_session_id)
                    .map(|rt| rt.runtime_gen),
            )
        };
        if let Err(reason) = validate_and_normalize_user_images(
            &text,
            &mut image_spans,
            accepts_images,
            target_cwd.as_deref(),
            child_session_path.as_deref(),
            self.shared.root_ref.session_path(),
        ) {
            return Ok(SubagentUserSubmitOutcome::Rejected(reason));
        }
        let (initial_pin, mut runtime_gen) = self
            .ensure_resident_and_pinned(
                None,
                target_session_id,
                &reload_lock,
                &fence_token,
                &cancel,
                &barrier_cancel,
            )
            .await?;
        let mut pin = Some(initial_pin);
        let mut reloaded = before_gen.is_none() || before_gen != Some(runtime_gen);
        let next_task_line = task_line_from(&text);

        enum StepPlan {
            Reload,
            Steer {
                running_turn_id: String,
                session_ref: SessionRef,
            },
            StartIdle {
                turn_id: String,
                prev_status: AgentStatus,
                prev_task_line: Option<String>,
                exec_permit: Arc<ExecutionPermit>,
                session_ref: SessionRef,
            },
        }

        loop {
            let plan = {
                let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                ensure_open_non_root_host_eligible(
                    &state,
                    &self.shared.root_session_id,
                    root_session_id,
                    target_session_id,
                )?;
                let live_turn = state
                    .runtimes_by_session
                    .get(target_session_id)
                    .filter(|rt| !rt.stopping && rt.runtime_gen == runtime_gen)
                    .and_then(|rt| {
                        if pin.is_none() {
                            pin = rt.try_pin_residency();
                            pin.as_ref()
                                .map(|_| (rt.runtime_gen, rt.active_turn_id.clone()))
                        } else {
                            Some((rt.runtime_gen, rt.active_turn_id.clone()))
                        }
                    });
                match live_turn {
                    None => StepPlan::Reload,
                    Some((_, Some(running_turn_id))) => {
                        let session_ref = {
                            let handles = self
                                .shared
                                .live_handles
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            handles
                                .get(target_session_id)
                                .filter(|live| live.runtime_gen == runtime_gen)
                                .map(|live| live.session_ref.clone())
                        };
                        let Some(session_ref) = session_ref else {
                            drop(pin.take());
                            return Err(SubagentError::Runtime("session actor closed".into()));
                        };
                        StepPlan::Steer {
                            running_turn_id,
                            session_ref,
                        }
                    }
                    Some((_, None)) => {
                        let session_ref = {
                            let handles = self
                                .shared
                                .live_handles
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            handles
                                .get(target_session_id)
                                .filter(|live| live.runtime_gen == runtime_gen)
                                .map(|live| live.session_ref.clone())
                        };
                        let Some(session_ref) = session_ref else {
                            drop(pin.take());
                            return Err(SubagentError::Runtime("session actor closed".into()));
                        };
                        let exec_permit = Arc::new(state.acquire_execution_permit()?);
                        let turn_id = uuid::Uuid::now_v7().to_string();
                        let (prev_status, prev_task_line) = {
                            let node = state
                                .nodes_by_session
                                .get_mut(target_session_id)
                                .ok_or(SubagentError::NotFound)?;
                            let prev_status = node.status;
                            let prev_task_line = node.task_line.clone();
                            if !node.is_root() {
                                node.task_line = next_task_line.clone();
                            }
                            (prev_status, prev_task_line)
                        };
                        if let Err(err) = state.record_turn_started(
                            target_session_id,
                            runtime_gen,
                            &turn_id,
                            None,
                            Some(exec_permit.as_ref()),
                            None,
                        ) {
                            if let Some(node) = state.nodes_by_session.get_mut(target_session_id) {
                                node.status = prev_status;
                                if !node.is_root() {
                                    node.task_line = prev_task_line;
                                }
                            }
                            drop(pin.take());
                            return Err(err);
                        }
                        StepPlan::StartIdle {
                            turn_id,
                            prev_status,
                            prev_task_line,
                            exec_permit,
                            session_ref,
                        }
                    }
                }
            };

            match plan {
                StepPlan::Reload => {
                    drop(pin.take());
                    let (new_pin, new_gen) = self
                        .ensure_resident_and_pinned(
                            None,
                            target_session_id,
                            &reload_lock,
                            &fence_token,
                            &cancel,
                            &barrier_cancel,
                        )
                        .await?;
                    pin = Some(new_pin);
                    runtime_gen = new_gen;
                    reloaded = true;
                }
                StepPlan::Steer {
                    running_turn_id,
                    session_ref,
                } => {
                    let (accept_tx, accept_rx) = oneshot::channel();
                    let (outcome_tx, outcome_rx) = oneshot::channel();
                    if session_ref
                        .command_sender()
                        .send(SessionCommand::SubmitSubagentUserPrompt {
                            prompt_id: uuid::Uuid::now_v7().to_string(),
                            text: text.clone(),
                            image_spans: image_spans.clone(),
                            skill: skill.clone(),
                            expected_running_turn_id: Some(running_turn_id.clone()),
                            steer_only: true,
                            execution_permit: None,
                            accept: accept_tx,
                            respond_to: outcome_tx,
                        })
                        .is_err()
                    {
                        drop(pin.take());
                        return Err(SubagentError::Runtime("session actor closed".into()));
                    }
                    // Release residency pin immediately after dispatch so waiting on accept_rx
                    // or turn_settled cannot deadlock with concurrent terminate_agent.
                    drop(pin.take());
                    let accept_res = tokio::select! {
                        biased;
                        res = tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, accept_rx) => res,
                        _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                        _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                    };
                    match accept_res {
                        Ok(Ok(Ok(_))) => {
                            // The actor owns the accepted steer. Release the admission fence so
                            // shutdown can settle it even while the worker is waiting to sample.
                            drop(fence_token);
                            match outcome_rx.await {
                                Ok(TurnOutcome::Steered { target_prompt_id }) => {
                                    return Ok(SubagentUserSubmitOutcome::SteeredTurn {
                                        turn_id: target_prompt_id,
                                    });
                                }
                                Ok(TurnOutcome::Error { message })
                                    if message == crate::session::STEER_TARGET_ENDED =>
                                {
                                    if barrier_cancel.is_cancelled() {
                                        return Err(SubagentError::ShuttingDown);
                                    }
                                    (fence_token, barrier_cancel) =
                                        self.shared.fence.admit_start_with_barrier()?;
                                }
                                Ok(TurnOutcome::Error { message }) => {
                                    return Ok(SubagentUserSubmitOutcome::Rejected(message));
                                }
                                Ok(TurnOutcome::Cancelled) => {
                                    return Ok(SubagentUserSubmitOutcome::Rejected(
                                        "steer cancelled before injection".into(),
                                    ));
                                }
                                Ok(_) => {
                                    return Err(SubagentError::Runtime(
                                        "unexpected steer outcome".into(),
                                    ))
                                }
                                Err(_) => {
                                    return Err(SubagentError::Runtime(
                                        "session actor closed".into(),
                                    ))
                                }
                            }
                        }
                        Ok(Ok(Err(err)))
                            if err == "steer target is not active" || err == "cancelled" => {}
                        Ok(Ok(Err(err))) => {
                            if err == "content budget exceeded"
                                || err == "image attachment state invalid"
                            {
                                return Ok(SubagentUserSubmitOutcome::Rejected(err));
                            }
                            return Err(SubagentError::Runtime(err));
                        }
                        Ok(Err(_)) => {
                            return Err(SubagentError::Runtime("session actor closed".into()));
                        }
                        Err(_) => {
                            return Err(SubagentError::Runtime(
                                "timed out waiting for steer acceptance".into(),
                            ));
                        }
                    }
                    // Wait for TreeState to advance past the ended/closing turn before retrying.
                    loop {
                        let notified = self.shared.turn_settled.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        let advanced = {
                            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                            state
                                .runtimes_by_session
                                .get(target_session_id)
                                .is_none_or(|rt| {
                                    rt.runtime_gen != runtime_gen
                                        || rt.stopping
                                        || rt.active_turn_id.as_deref()
                                            != Some(running_turn_id.as_str())
                                })
                                || session_ref.command_sender().is_closed()
                        };
                        if advanced {
                            break;
                        }
                        tokio::select! {
                            biased;
                            _ = barrier_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                            _ = self.shared.shutdown_cancel.cancelled() => return Err(SubagentError::ShuttingDown),
                            res = tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, notified) => {
                                if res.is_err() {
                                    return Err(SubagentError::Runtime(
                                        "timed out waiting for running turn transition".into(),
                                    ));
                                }
                            }
                        }
                    }
                }
                StepPlan::StartIdle {
                    turn_id,
                    prev_status,
                    prev_task_line,
                    exec_permit,
                    session_ref,
                } => {
                    let (accept_tx, accept_rx) = oneshot::channel();
                    let mut admission = PendingHumanStart {
                        shared: &self.shared,
                        target_sid: target_session_id,
                        runtime_gen,
                        turn_id: &turn_id,
                        prev_status,
                        prev_task_line,
                        accept_rx,
                        accepted: false,
                        runtime: tokio::runtime::Handle::current(),
                    };
                    let (outcome_tx, _outcome_rx) = oneshot::channel();
                    session_ref
                        .command_sender()
                        .send(SessionCommand::SubmitSubagentUserPrompt {
                            prompt_id: turn_id.clone(),
                            text: text.clone(),
                            image_spans: image_spans.clone(),
                            skill: skill.clone(),
                            expected_running_turn_id: None,
                            steer_only: false,
                            execution_permit: Some(exec_permit.clone()),
                            accept: accept_tx,
                            respond_to: outcome_tx,
                        })
                        .map_err(|_| SubagentError::Runtime("session actor closed".into()))?;
                    // Waiting for admission must not block a concurrent terminate_agent.
                    drop(pin.take());
                    let receipt = tokio::select! {
                        biased;
                        res = &mut admission.accept_rx => res.map_err(|_| SubagentError::Runtime("session actor closed".into())),
                        _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                        _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
                        _ = tokio::time::sleep(ACCEPT_RECEIPT_TIMEOUT) => Err(SubagentError::Runtime(
                            "timed out waiting for subagent user prompt acceptance".into()
                        )),
                    };
                    // A send racing the cancellation branch can still have transferred ownership.
                    let receipt = receipt.or_else(|err| {
                        check_cancelled_accept(&mut admission.accept_rx)
                            .map(Ok)
                            .ok_or(err)
                    })?;
                    let accepted_turn_id = match receipt {
                        Ok(id) => id,
                        Err(err) if err == "cancelled" => {
                            return Ok(SubagentUserSubmitOutcome::Rejected(
                                "turn cancelled before acceptance".into(),
                            ));
                        }
                        Err(err)
                            if err == "content budget exceeded"
                                || err == "image attachment state invalid" =>
                        {
                            return Ok(SubagentUserSubmitOutcome::Rejected(err));
                        }
                        Err(err) => return Err(SubagentError::Runtime(err)),
                    };
                    admission.accepted = true;
                    return Ok(if reloaded {
                        SubagentUserSubmitOutcome::ReloadedAndStarted {
                            session_id: target_session_id.to_string(),
                            turn_id: accepted_turn_id,
                        }
                    } else {
                        SubagentUserSubmitOutcome::StartedTurn {
                            turn_id: accepted_turn_id,
                        }
                    });
                }
            }
        }
    }

    pub async fn list_agents(
        &self,
        caller_session_id: &str,
        path_prefix: Option<&str>,
    ) -> Result<AgentListResult, SubagentError> {
        let result = {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            ensure_open(&state)?;
            let agents = state.list_resident_agents(caller_session_id, path_prefix)?;
            // Preserve the resident-only listing. An exact lookup can also tell
            // the caller that a known path can be reused without loading it.
            let resumable_path = path_prefix.and_then(|path| {
                let sid = state.resolve_target(caller_session_id, path).ok()?;
                let node = state.nodes_by_session.get(&sid)?;
                if node.is_root() || state.runtimes_by_session.contains_key(&sid) {
                    return None;
                }
                validate_non_root_send_eligible(&state, node).ok()?;
                Some(node.canonical_path.clone())
            });
            AgentListResult {
                agents,
                resumable_path,
            }
        };
        let encoded =
            serde_json::to_vec(&result).map_err(|err| SubagentError::Runtime(err.to_string()))?;
        if encoded.len() > LIST_AGENTS_MAX_RESPONSE_BYTES {
            return Err(SubagentError::ResultTooLarge(
                "Agent list exceeds 64 KiB; retry with a narrower path_prefix.".to_string(),
            ));
        }
        Ok(result)
    }

    /// Trusted UI close of one completed session. Never resolve a path, load
    /// an evicted worker or walk the target's subtree to stop other agents.
    pub async fn close_completed_subagent(
        &self,
        session_id: &str,
    ) -> Result<TreeCleanupReport, SubagentError> {
        let admission = self.shared.fence.admit_start()?;
        let (path, reload_guard) = {
            let mut state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            let root = &self.shared.root_session_id;
            let node = ensure_open_non_root_host_target(&state, root, root, session_id)?;
            if node.root_session_id != *root || node.session_id != session_id || node.is_root() {
                return Err(SubagentError::NotFound);
            }
            if node.status != AgentStatus::Completed
                || node.in_flight_delivery_count != 0
                || node.inbox.has_any_pending()
                || state.pending_initial_turns.contains_key(session_id)
            {
                return Err(SubagentError::InvalidArguments(
                    "Only completed subagents with no pending work can be closed.".into(),
                ));
            }
            if state.nodes_by_session.values().any(|child| {
                child.parent_session_id.as_deref() == Some(session_id)
                    && (child.status != AgentStatus::Shutdown
                        || state.runtimes_by_session.contains_key(&child.session_id))
            }) {
                return Err(SubagentError::InvalidArguments(
                    "Close the remaining child sessions first.".into(),
                ));
            }
            let path = node.canonical_path.clone();
            // Fail a concurrent reload without waiting for a replacement.
            let guard = node
                .reload_lock
                .clone()
                .try_lock_owned()
                .map_err(|_| SubagentError::ShuttingDown)?;
            let runtime = state
                .runtimes_by_session
                .get(session_id)
                .filter(|r| !r.stopping && !r.stop_failed && r.active_turn_id.is_none())
                .ok_or_else(|| SubagentError::InvalidArguments("no idle live instance".into()))?;
            let handles = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let live = handles
                .get(session_id)
                .filter(|live| {
                    live.runtime_gen == runtime.runtime_gen
                        && live.session_ref.session_id() == session_id
                        && live.handle.is_some()
                        && live.session_ref.running_turn().is_none()
                })
                .ok_or(SubagentError::ShuttingDown)?;
            let bridge = live
                .session_ref
                .bridge()
                .ok_or(SubagentError::ShuttingDown)?;
            // Same registry lock as launch/transfer. Forwarded tasks are no
            // longer active here and remain under the receiving owner's control.
            let _pause = bridge.try_pause_commands().ok_or_else(|| {
                SubagentError::InvalidArguments("subagent still has active commands".into())
            })?;
            if bridge.tasks.owner_session_id().as_deref() != Some(session_id)
                || bridge.tasks.record_snapshots().iter().any(|task| {
                    task.owner_session_id.as_deref() == Some(session_id)
                        && (task.phase != TaskPhase::Terminal || task.cleanup_unconfirmed)
                })
            {
                return Err(SubagentError::InvalidArguments(
                    "subagent task ownership or cleanup is unconfirmed".into(),
                ));
            }
            let node = state
                .nodes_by_session
                .get_mut(session_id)
                .ok_or(SubagentError::NotFound)?;
            node.status = AgentStatus::Shutdown;
            node.resumable = false;
            state
                .runtimes_by_session
                .get_mut(session_id)
                .ok_or(SubagentError::NotFound)?
                .mark_stopping();
            bridge.tasks.close_admissions();
            (path, guard)
        };
        // Once accepted, a dropped UI receiver cannot abandon shutdown.
        let shared = self.shared.clone();
        let sid = session_id.to_owned();
        tokio::spawn(async move {
            let _guards = (admission, reload_guard);
            let mut report = TreeCleanupReport::default();
            stop_live_resident_node(&shared, &sid, &path, None, true, &mut report).await;
            shared.turn_settled.notify_waiters();
            report
        })
        .await
        .map_err(|err| SubagentError::Runtime(format!("child shutdown failed: {err}")))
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
            let Some(PathEntry::Committed(_)) = state.path_to_session.get(resolved.as_str()) else {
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
                node.finish_segment();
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
            let handles = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for (_, sid, _, _) in &matched {
                if let Some(rt) = state.runtimes_by_session.get_mut(sid) {
                    rt.mark_stopping();
                    if let Some(bridge) = handles
                        .get(sid)
                        .filter(|live| live.runtime_gen == rt.runtime_gen)
                        .and_then(|live| live.session_ref.bridge())
                    {
                        bridge.tasks.close_admissions();
                    }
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
                let handles = self
                    .shared
                    .live_handles
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                for live in handles.values() {
                    if let Some(bridge) = live.session_ref.bridge() {
                        bridge.tasks.close_admissions();
                    }
                }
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
        {
            let abandoned = std::mem::take(
                &mut *self
                    .shared
                    .abandoned_teardowns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()),
            );
            for (path, reason) in abandoned {
                if !report.unconfirmed_agent_paths.contains(&path) {
                    report.unconfirmed_agent_paths.push(path.clone());
                }
                report.errors.push((path, reason));
            }
        }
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
                        report.errors.push((
                            "/root".to_string(),
                            format!("cleanup task failed: {join_err}"),
                        ));
                        if !report
                            .unconfirmed_agent_paths
                            .contains(&"/root".to_string())
                        {
                            report.unconfirmed_agent_paths.push("/root".to_string());
                        }
                    }
                }
            }
        }

        // Wait for any in-flight terminal routing (e.g. from running children stopped above).
        {
            let _shutdown_guard = self.shared.shutdown_lock.lock().await;
            self.shared.terminal_tasks.close();
            self.shared.terminal_tasks.wait().await;
            if !permanent && !self.shared.fence.is_permanently_closed() {
                self.shared.terminal_tasks.reopen();
            }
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

        // Persist all non-root AgentRecord snapshots cleanly (marking interrupted if any were still running).
        let records_to_write: Vec<AgentRecord> = {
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
                    if node.history_only {
                        continue;
                    }
                    if !is_resident {
                        node.inbox.clear_pending_followups();
                        if node.status == AgentStatus::PendingInit {
                            node.uninitialized_tombstone = true;
                            node.finish_segment();
                            node.status = AgentStatus::Interrupted;
                        } else if node.status == AgentStatus::Running {
                            node.finish_segment();
                            node.status = AgentStatus::Interrupted;
                        }
                    }
                    if node.status != AgentStatus::Shutdown {
                        node.resumable = node.session_path.is_some()
                            && node.reload_failure.is_none()
                            && !node.uninitialized_tombstone;
                    }
                    node.updated_at = utc_now();
                    if let Ok(rec) = node_to_record(node, is_resident) {
                        out.push(rec);
                    }
                }
            }
            out
        };
        for rec in records_to_write {
            if let Err(err) = self.shared.store.write_record(&rec) {
                confirmed_paths.remove(&rec.canonical_path);
                if !report.unconfirmed_agent_paths.contains(&rec.canonical_path) {
                    report
                        .unconfirmed_agent_paths
                        .push(rec.canonical_path.clone());
                }
                report.errors.push((rec.canonical_path, err.to_string()));
            }
            emit_subagent_updated(&self.shared, &rec.session_id);
        }

        self.shared.turn_settled.notify_waiters();
        Ok(report)
    }

    pub async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError> {
        let mut confirmed = HashSet::new();
        self.shutdown_descendants_with_cache(&mut confirmed, false)
            .await
    }

    pub async fn snapshots(&self) -> Result<Vec<AgentSnapshot>, SubagentError> {
        let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let mut out: Vec<AgentSnapshot> = state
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
                let runtime = state.runtimes_by_session.get(sid);
                let resident = runtime.is_some();
                let active_turn_id = runtime.and_then(|rt| rt.active_turn_id.clone());
                let waiting_for_approval = runtime
                    .is_some_and(|rt| rt.permission_waiting_count.load(Ordering::SeqCst) > 0);
                node.to_snapshot(resident, active_turn_id, waiting_for_approval)
            })
            .collect();
        out.sort_by(|a, b| a.canonical_path.cmp(&b.canonical_path));
        Ok(out)
    }

    pub(super) fn last_turn_background_report(
        &self,
        path: &str,
        session_id: &str,
        turn_id: &str,
    ) -> Option<protocol::BackgroundTaskReport> {
        let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let node = state.nodes_by_session.get(session_id)?;
        if node.history_only
            || node.canonical_path != path
            || node.last_turn_id.as_deref() != Some(turn_id)
        {
            return None;
        }
        node.current_background_report().cloned()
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

    pub fn agent_cwd(&self, target_path: &str) -> Option<PathBuf> {
        let resolved = AgentPath::root().resolve(target_path).ok()?;
        if resolved.is_root() {
            return None;
        }
        let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let PathEntry::Committed(sid) = state.path_to_session.get(resolved.as_str())? else {
            return None;
        };
        let node = state.nodes_by_session.get(sid)?;
        node.creation_config.as_ref().map(|cfg| cfg.cwd.clone())
    }

    pub(crate) fn running_descendant_task_ids(&self) -> HashSet<(String, String)> {
        // Take a snapshot of live sessions before touching their registries.
        // An attaching view needs only active identities, never persisted logs.
        let mut children: Vec<_> = self
            .shared
            .live_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|(sid, _)| **sid != self.shared.root_session_id)
            .map(|(sid, live)| (sid.clone(), live.session_ref.clone()))
            .collect();
        {
            let tree = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            children.retain(|(sid, _)| {
                tree.runtimes_by_session.contains_key(sid)
                    && tree.nodes_by_session.get(sid).is_some_and(|node| {
                        matches!(tree.path_to_session.get(&node.canonical_path),
                            Some(PathEntry::Committed(owner)) if owner == sid)
                    })
            });
        }
        let mut ids = HashSet::new();
        for (sid, session) in children {
            for task in session.running_tasks() {
                ids.insert((sid.clone(), task.id));
            }
        }
        ids
    }

    pub async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError> {
        type TreeTaskMeta = (
            String,
            String,
            Arc<tokio::sync::Mutex<()>>,
            Option<String>,
            bool,
        );
        type TreeTaskNode = (
            String,
            String,
            Arc<tokio::sync::Mutex<()>>,
            Option<String>,
            Option<SessionRef>,
        );
        let node_metas: Vec<TreeTaskMeta> = {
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
                        Arc::clone(&node.reload_lock),
                        node.session_path.clone(),
                        state.runtimes_by_session.contains_key(sid),
                    )
                })
                .collect()
        };
        let nodes: Vec<TreeTaskNode> = {
            let handles = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            node_metas
                .into_iter()
                .map(
                    |(sid, canonical_path, reload_lock, session_path, is_resident)| {
                        let sref = if is_resident {
                            handles.get(&sid).map(|live| live.session_ref.clone())
                        } else {
                            None
                        };
                        (sid, canonical_path, reload_lock, session_path, sref)
                    },
                )
                .collect()
        };

        let mut all_tasks = Vec::new();
        for (sid, canonical_path, reload_lock, session_path, live_ref) in nodes {
            let mut node_tasks: Option<Vec<TaskRecordSnapshot>> = None;
            if let Some(ref sref) = live_ref {
                if !sref.command_sender().is_closed() {
                    let (tx, rx) = oneshot::channel();
                    if sref
                        .command_sender()
                        .send(SessionCommand::ListTasks { respond_to: tx })
                        .is_ok()
                    {
                        match tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, rx).await {
                            Ok(Ok(Ok(tasks))) => node_tasks = Some(tasks),
                            Ok(Ok(Err(msg))) => {
                                if !msg.contains("session shut down") {
                                    return Err(SubagentError::Persistence(msg));
                                }
                            }
                            Ok(Err(_)) => {}
                            Err(_) => {
                                return Err(SubagentError::Runtime(
                                    "timed out waiting for list_tree_tasks receipt".into(),
                                ));
                            }
                        }
                    }
                }
            }
            let mut tasks = match node_tasks {
                Some(tasks) => tasks,
                None => {
                    let _reload_guard = reload_lock.lock().await;
                    let refreshed = match lookup_committed_task_owner(&self.shared, &sid) {
                        Ok(owner) => owner,
                        Err(SubagentError::NotFound) => continue,
                        Err(err) => return Err(err),
                    };
                    let mut refreshed_tasks = None;
                    if let Some(ref sref) = refreshed.2 {
                        if !sref.command_sender().is_closed() {
                            let (tx, rx) = oneshot::channel();
                            if sref
                                .command_sender()
                                .send(SessionCommand::ListTasks { respond_to: tx })
                                .is_ok()
                            {
                                match tokio::time::timeout(ACCEPT_RECEIPT_TIMEOUT, rx).await {
                                    Ok(Ok(Ok(tasks))) => refreshed_tasks = Some(tasks),
                                    Ok(Ok(Err(msg))) => {
                                        if !msg.contains("session shut down") {
                                            return Err(SubagentError::Persistence(msg));
                                        }
                                    }
                                    Ok(Err(_)) => {}
                                    Err(_) => {
                                        return Err(SubagentError::Runtime(
                                            "timed out waiting for list_tree_tasks receipt".into(),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    match refreshed_tasks {
                        Some(tasks) => tasks,
                        None => match refreshed.0.or(session_path) {
                            Some(ref path) => {
                                let checked = checked_node_session_path(&self.shared, &sid, path)?;
                                TaskLogStore::recover_persisted_tasks(&checked)
                                    .map_err(|err| SubagentError::Persistence(err.to_string()))?
                            }
                            None => Vec::new(),
                        },
                    }
                }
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
        let (_, reload_lock, live_ref) = lookup_committed_task_owner(&self.shared, target_sid)?;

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

        let _reload_guard = reload_lock.lock().await;
        let (session_path, _, live_ref) = lookup_committed_task_owner(&self.shared, target_sid)?;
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
        let session_path = checked_node_session_path(&self.shared, target_sid, &path)?;
        let page_res =
            TaskLogStore::read_persisted_log_page(&session_path, task_id, offset, length);
        match page_res {
            Ok(page) => Ok(page),
            Err(tools::TaskLogError::NotFound(_)) => Err(SubagentError::NotFound),
            Err(tools::TaskLogError::Unavailable) => {
                Err(SubagentError::Persistence("task log unavailable".into()))
            }
            Err(tools::TaskLogError::Io(err)) => Err(SubagentError::Persistence(err.to_string())),
        }
    }

    pub async fn kill_tree_task(
        &self,
        owner_session_id: Option<&str>,
        task_id: &str,
    ) -> Result<KillOutcome, SubagentError> {
        let target_sid = owner_session_id.unwrap_or(&self.shared.root_session_id);
        let (_, reload_lock, live_ref) = lookup_committed_task_owner(&self.shared, target_sid)?;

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

        let _reload_guard = reload_lock.lock().await;
        let (session_path, _, live_ref) = lookup_committed_task_owner(&self.shared, target_sid)?;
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
        try_evict_one_resident(&self.shared, &mut excluded, cancel, &barrier_cancel, true).await
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Preserve the manager's terminal routing interface"
    )]
    pub async fn route_turn_terminal(
        &self,
        session_id: &str,
        runtime_gen: u64,
        turn_id: &str,
        status: AgentTurnStatus,
        message: Option<String>,
        truncated: bool,
        last_assistant_message: Option<String>,
    ) {
        self.route_turn_terminal_with_report(
            session_id,
            runtime_gen,
            turn_id,
            status,
            message,
            truncated,
            last_assistant_message,
            None,
        )
        .await;
    }

    /// Route the host's frozen report through the same journal as every terminal producer.
    #[allow(
        clippy::too_many_arguments,
        reason = "Keeps terminal routing inputs separate from the host report"
    )]
    pub async fn route_turn_terminal_with_report(
        &self,
        session_id: &str,
        runtime_gen: u64,
        turn_id: &str,
        status: AgentTurnStatus,
        message: Option<String>,
        truncated: bool,
        last_assistant_message: Option<String>,
        report: Option<protocol::BackgroundTaskReport>,
    ) {
        route_turn_terminal_shared(
            &self.shared,
            session_id,
            runtime_gen,
            turn_id,
            status,
            message,
            truncated,
            last_assistant_message,
            report,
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

    #[cfg(any(test, feature = "test-support"))]
    async fn pause_gate(
        &self,
        phase: ManagerPausePoint,
        cancel: &CancellationToken,
        barrier_cancel: &CancellationToken,
    ) -> Result<(), SubagentError> {
        let phase = phase.as_spawn_pause();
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
        gate.entered.notify_one();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(SubagentError::Cancelled),
            _ = barrier_cancel.cancelled() => Err(SubagentError::ShuttingDown),
            _ = self.shared.shutdown_cancel.cancelled() => Err(SubagentError::ShuttingDown),
            _ = &mut release => Ok(()),
        }
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    async fn pause_gate(
        &self,
        _phase: ManagerPausePoint,
        _cancel: &CancellationToken,
        _barrier_cancel: &CancellationToken,
    ) -> Result<(), SubagentError> {
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn park_gate_uninterruptible(&self, phase: ManagerPausePoint) {
        let phase = phase.as_spawn_pause();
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

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    async fn park_gate_uninterruptible(&self, _phase: ManagerPausePoint) {}

    pub async fn association(
        &self,
        parent: &Path,
        id: &str,
        minimal: bool,
        budget: Arc<protocol::ContentBudget>,
    ) -> Result<tools::SubagentAssociations, SubagentError> {
        targeted_association(&self.shared, parent, id, minimal, budget)
    }

    pub async fn associations(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<tools::SubagentAssociations, SubagentError> {
        let root_path = self.shared.root_ref.session_path();
        let mut queue = std::collections::VecDeque::from([root_path.clone()]);
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        let mut reservations = Vec::new();
        while let Some(parent) = queue.pop_front() {
            if !seen.insert(parent.clone()) {
                return Err(SubagentError::Runtime("cyclic child history".into()));
            }
            let (mut records, holds) =
                read_fork_records(&parent, &budget, None).map_err(SubagentError::Runtime)?;
            reservations.extend(holds);
            if parent == *root_path {
                let state = self.shared.tree.lock().unwrap_or_else(|e| e.into_inner());
                for (sid, node) in &state.nodes_by_session {
                    if node.is_root() || node.creation_config.is_none() {
                        continue;
                    }
                    let n_clone_dummy_resident = state.runtimes_by_session.contains_key(sid);
                    if let Ok(rec) = node_to_record_readonly(node, n_clone_dummy_resident) {
                        records.insert(sid.clone(), rec);
                    }
                }
            }
            let mut sorted_records: Vec<(String, AgentRecord)> = records.into_iter().collect();
            sorted_records.sort_by(|(left_id, left), (right_id, right)| {
                let left_depth = tools::AgentPath::parse_absolute(&left.canonical_path)
                    .map(|p| p.depth())
                    .unwrap_or(0);
                let right_depth = tools::AgentPath::parse_absolute(&right.canonical_path)
                    .map(|p| p.depth())
                    .unwrap_or(0);
                left_depth
                    .cmp(&right_depth)
                    .then_with(|| left.canonical_path.cmp(&right.canonical_path))
                    .then_with(|| left_id.cmp(right_id))
            });
            for (id, record) in sorted_records {
                let mut snapshot = record.snapshot.clone();
                let (cancellable, active_turn_id, live_resident) = if parent == *root_path {
                    let state = self.shared.tree.lock().unwrap_or_else(|e| e.into_inner());
                    let rt = state.runtimes_by_session.get(&id);
                    let active = rt.and_then(|r| r.active_turn_id.clone());
                    let canc = !record.history_only
                        && rt.is_some_and(|r| !r.stopping && !r.stop_failed)
                        && active.is_some();
                    (canc, active, rt.is_some())
                } else {
                    (false, None, false)
                };
                if parent == *root_path {
                    snapshot.resident = live_resident;
                    snapshot.active_turn_id = active_turn_id.clone();
                }
                let history_path = if record.snapshot.session_path.is_some() {
                    let checked = checked_child_path(&parent, &record)
                        .or_else(|err| {
                            if parent == *root_path {
                                Err(err)
                            } else {
                                checked_child_path(root_path, &record)
                            }
                        })
                        .map_err(SubagentError::Persistence)?;
                    Some(checked)
                } else {
                    None
                };
                let native_id = history_path
                    .as_ref()
                    .and_then(|p| p.file_stem())
                    .and_then(|s| s.to_str())
                    .map(str::to_owned);
                if let Some(path) = &history_path {
                    if child_history_dir(path).is_ok_and(|d| d.is_dir()) {
                        queue.push_back(path.clone());
                    }
                }
                let entry = tools::SubagentAssociation {
                    parent_history_path: parent.clone(),
                    parent_native_id: record.parent_session_id.clone(),
                    agent_id: id,
                    native_id,
                    history_path,
                    history_only: record.history_only,
                    cancellable,
                    active_turn_id,
                    snapshot,
                };
                if let Some(budget) = &budget {
                    reservations.push(
                        budget
                            .try_reserve(
                                1,
                                chat::projection_allocation_bound(
                                    &entry,
                                    budget.snapshot().max_bytes,
                                ),
                            )
                            .map_err(|e| SubagentError::Runtime(e.to_string()))?,
                    );
                }
                entries.push(entry);
            }
        }
        Ok(tools::SubagentAssociations {
            entries,
            reservations,
        })
    }

    pub fn association_transcript(
        &self,
        a: &tools::SubagentAssociation,
        budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        read_association_transcript(&self.shared, a, budget, None)
    }

    pub fn replay_association_transcript(
        &self,
        a: &tools::SubagentAssociation,
        budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        read_association_transcript(&self.shared, a, budget, Some(&a.agent_id))
    }

    pub async fn freeze_for_fork(
        &self,
        budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<protocol::ForkTree, SubagentError> {
        let barrier = TreeBarrierScope::enter(&self.shared);
        let (memory, memory_content) = {
            let state = self.shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if state.fork_is_busy() {
                return Err(SubagentError::Runtime("subagent tree is busy".into()));
            }
            let mut memory = BTreeMap::new();
            for (sid, node) in &state.nodes_by_session {
                if node.is_root() {
                    continue;
                }
                if node.creation_config.is_some() {
                    if let Ok(rec) =
                        node_to_record_readonly(node, state.runtimes_by_session.contains_key(sid))
                    {
                        memory.insert(sid.clone(), rec);
                    }
                }
            }
            let memory_content = match &budget {
                Some(budget) => Some(
                    budget
                        .try_reserve(
                            0,
                            chat::projection_allocation_bound(&memory, budget.snapshot().max_bytes),
                        )
                        .map_err(|e| SubagentError::Runtime(e.to_string()))?,
                ),
                None => None,
            };
            (memory, memory_content)
        };
        let handles: BTreeMap<String, crate::fork::ForkHandle> = {
            let handles = self
                .shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut out = BTreeMap::new();
            for (sid, live) in handles.iter() {
                if let Some(handle) = live.handle.as_ref() {
                    out.insert(
                        sid.clone(),
                        handle.fork_handle().map_err(SubagentError::Runtime)?,
                    );
                }
            }
            out
        };
        let root_path = self.shared.root_ref.session_path();
        let (mut records, metadata_holds) =
            read_fork_records(root_path, &budget, None).map_err(SubagentError::Runtime)?;
        records.extend(memory);
        let mut tree = protocol::ForkTree::default();
        tree.holds.push(Box::new(barrier));
        tree.holds.push(Box::new(metadata_holds));
        tree.holds.push(Box::new(memory_content));
        for record in records.values() {
            if matches!(
                record.status,
                AgentStatus::PendingInit | AgentStatus::Running
            ) {
                return Err(SubagentError::Runtime(
                    "child is not at a safe point".into(),
                ));
            }
        }
        build_fork_subtree(
            root_path,
            &self.shared.root_session_id,
            &records,
            &handles,
            budget,
            &mut tree,
        )
        .await
        .map_err(SubagentError::Runtime)?;
        Ok(tree)
    }
}

#[cfg(any(test, feature = "test-support"))]
async fn park_optional_gate(slot: &Mutex<Option<SpawnTestGate>>) {
    let gate = slot.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let Some(gate) = gate else {
        return;
    };
    let release = gate.release.notified();
    tokio::pin!(release);
    release.as_mut().enable();
    gate.entered_count.fetch_add(1, Ordering::SeqCst);
    gate.entered.notify_one();
    release.await;
}

#[cfg(any(test, feature = "test-support"))]
async fn park_scoped_gate(slot: &Mutex<Option<(Option<String>, SpawnTestGate)>>, session_id: &str) {
    let gate = {
        let guard = slot.lock().unwrap_or_else(|p| p.into_inner());
        match guard.as_ref() {
            Some((None, gate)) => Some(gate.clone()),
            Some((Some(target), gate)) if target == session_id => Some(gate.clone()),
            _ => None,
        }
    };
    let Some(gate) = gate else {
        return;
    };
    let release = gate.release.notified();
    tokio::pin!(release);
    release.as_mut().enable();
    gate.entered_count.fetch_add(1, Ordering::SeqCst);
    gate.entered.notify_one();
    release.await;
}

#[cfg(any(test, feature = "test-support"))]
async fn park_drain_gate(shared: &SharedTree, session_id: &str) {
    park_scoped_gate(&shared.drain_gate, session_id).await;
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
async fn park_drain_gate(_shared: &SharedTree, _session_id: &str) {}

#[cfg(any(test, feature = "test-support"))]
async fn park_terminal_route_gate(shared: &SharedTree) {
    park_optional_gate(&shared.terminal_route_gate).await;
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
async fn park_terminal_route_gate(_shared: &SharedTree) {}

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
            // Reopen the fence under the tree lock so a concurrent rollback cannot see
            // Open after the stranded-wake scan but still fail to admit its own wake.
            drop(self.fence_guard.take());
            if state.admission_mode() == AdmissionMode::Open
                && !self.shared.fence.is_permanently_closed()
            {
                wakes = state.claim_stranded_followup_wakes(None);
            }
        }
        dispatch_claimed_wakes(&self.shared, wakes);
    }
}

fn dispatch_claimed_wakes(shared: &Arc<SharedTree>, wakes: Vec<super::tree::ClaimedWake>) {
    for (target_sid, runtime_gen, prev_status, prev_task_line, pin, next_turn) in wakes {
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
                    shared,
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

fn update_root_status_on_turn_end(shared: &Arc<SharedTree>, turn_id: &str, outcome: &TurnOutcome) {
    let shutting_down = shared.fence.is_permanently_closed();
    let root_status = match outcome {
        TurnOutcome::Error { message } if message == SHUTDOWN_TURN_ERROR && shutting_down => {
            AgentStatus::Interrupted
        }
        other => agent_status_from_turn_outcome(other),
    };
    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
    state.finish_root_turn(turn_id, root_status);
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
        children_by_parent
            .entry(parent_key)
            .or_default()
            .push(sid.clone());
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
                build_node(
                    state,
                    &child_sid,
                    children_by_parent,
                    confirmed_paths,
                    visited,
                )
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

    let mut root_children = children_by_parent
        .get(root_sid)
        .cloned()
        .unwrap_or_default();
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
        .filter_map(|sid| {
            build_node(
                state,
                &sid,
                &children_by_parent,
                confirmed_paths,
                &mut visited,
            )
        })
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
        Some((Some(handle), event_stop, event_task)) => match handle.shutdown_with_report().await {
            Ok(cleanup)
                if cleanup.cleanup_unconfirmed_task_ids.is_empty() && !cleanup.timed_out =>
            {
                if let Err(err) = handle.shutdown_history().await {
                    if !report
                        .unconfirmed_agent_paths
                        .contains(&canonical_path.to_string())
                    {
                        report
                            .unconfirmed_agent_paths
                            .push(canonical_path.to_string());
                    }
                    report.errors.push((canonical_path.to_string(), err));
                    (true, Some(handle), None, event_task)
                } else {
                    (false, None, Some(event_stop), event_task)
                }
            }
            Ok(cleanup) => {
                if !report
                    .unconfirmed_agent_paths
                    .contains(&canonical_path.to_string())
                {
                    report
                        .unconfirmed_agent_paths
                        .push(canonical_path.to_string());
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
                if !report
                    .unconfirmed_agent_paths
                    .contains(&canonical_path.to_string())
                {
                    report
                        .unconfirmed_agent_paths
                        .push(canonical_path.to_string());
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
            persist_shutdown_node(
                shared,
                sid,
                Some((rt_gen, true)),
                true,
                canonical_path,
                report,
            );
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
            persist_shutdown_node(
                shared,
                sid,
                Some((rt_gen, false)),
                false,
                canonical_path,
                report,
            );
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
                        report.errors.push((
                            plan.canonical_path.clone(),
                            format!("child cleanup task failed: {join_err}"),
                        ));
                    }
                }
            }
        }

        if !all_children_confirmed {
            if !report
                .unconfirmed_agent_paths
                .contains(&plan.canonical_path)
            {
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
        let parent_sid = state.nodes_by_session.get_mut(sid).map(|node| {
            node.finish_segment();
            node.status = AgentStatus::Shutdown;
            node.resumable = false;
            if !resident && node.in_flight_delivery_count == 0 {
                // The actor has stopped and this identity can never be reloaded.
                node.inbox = Default::default();
            } else {
                node.inbox.clear_pending_followups();
            }
            node.updated_at = utc_now();
            (
                node_to_record(node, resident).ok(),
                node.parent_session_id.clone(),
            )
        });
        if let Some((rec_opt, Some(psid))) = &parent_sid {
            let _ = rec_opt;
            if let Some(parent_node) = state.nodes_by_session.get(psid) {
                parent_node.activity_log.notify_wake();
            }
        }
        parent_sid.and_then(|(rec_opt, _)| rec_opt)
    };
    if let Some(rec) = rec {
        if let Err(err) = shared.store.write_record(&rec) {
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
    emit_subagent_updated(shared, sid);
}

struct InterruptedTurn {
    queue_only: bool,
    runtime_gen: u64,
    turn_id: String,
    session: SessionRef,
    ack: oneshot::Receiver<Vec<crate::session::RestoredQueueItem>>,
}

impl InterruptedTurn {
    // Some(status) means the turn completed normally before cancellation took effect.
    async fn settle(
        self,
        shared: &SharedTree,
        sid: &str,
    ) -> Result<Option<AgentStatus>, SubagentError> {
        let closed = self.ack.await.is_err();
        loop {
            let notified = shared.turn_settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                let rt = state.runtimes_by_session.get(sid);
                if !rt.is_some_and(|rt| {
                    rt.runtime_gen == self.runtime_gen
                        && rt.active_turn_id.as_ref() == Some(&self.turn_id)
                }) {
                    if state
                        .nodes_by_session
                        .get(sid)
                        .is_some_and(|node| node.status == AgentStatus::Shutdown)
                    {
                        return Ok(Some(AgentStatus::Shutdown));
                    }
                    return Ok(state.settled_status(sid, &self.turn_id).filter(|status| {
                        matches!(status, AgentStatus::Completed | AgentStatus::Errored)
                    }));
                }
                if closed {
                    return Err(SubagentError::Runtime("session actor closed".into()));
                }
                if self.session.command_sender().is_closed() {
                    return Ok(None);
                }
            }
            notified.await;
        }
    }
}

fn reject_live_commands(
    shared: &SharedTree,
    sid: &str,
    generation: u64,
) -> Result<(), SubagentError> {
    let handles = shared
        .live_handles
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let bridge = handles
        .get(sid)
        .filter(|live| live.runtime_gen == generation)
        .and_then(|live| live.session_ref.bridge())
        .ok_or_else(|| SubagentError::Runtime("session actor closed".into()))?;
    if bridge.has_live_commands() {
        return Err(SubagentError::InvalidArguments(
            "Cannot interrupt an agent with active commands. Wait for its report.".into(),
        ));
    }
    Ok(())
}

/// Dispatch, remove accepted mail and publish cancellation activity at a single
/// tree boundary. Later sends can immediately use the resident agent again.
fn dispatch_agent_interrupt(
    shared: &Arc<SharedTree>,
    sid: &str,
    generation: Option<u64>,
    target_turn: Option<&str>,
    taint_prepared: bool,
) -> Result<Option<(AgentInterruptResult, Option<InterruptedTurn>)>, SubagentError> {
    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
    ensure_open(&state)?;
    let node = state
        .nodes_by_session
        .get(sid)
        .ok_or(SubagentError::NotFound)?;
    let mut result = AgentInterruptResult {
        previous_status: node.status,
        dropped_followups: 0,
    };
    let rt = state.runtimes_by_session.get(sid);
    if rt.map(|rt| rt.runtime_gen) != generation
        || rt.is_some_and(|rt| {
            rt.stopping
                || (rt.active_turn_id.is_some() && rt.active_turn_id.as_deref() != target_turn)
        })
    {
        return Err(SubagentError::InvalidArguments(
            "stale interrupt target".into(),
        ));
    }
    if rt.and_then(|rt| rt.active_turn_id.as_deref()) != target_turn {
        // The requested turn has settled. Preserve the idempotent no-op
        // receipt without retiring work queued after the turn finished.
        return Ok(Some((result, None)));
    }
    let running = if let Some((rt, turn_id)) =
        rt.and_then(|rt| rt.active_turn_id.clone().map(|id| (rt, id)))
    {
        let queue_only = state.is_pending_wake(sid, &turn_id) || state.is_reserved(sid, &turn_id);
        if !queue_only && !taint_prepared {
            return Ok(None);
        }
        let session = shared
            .live_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(sid)
            .filter(|live| live.runtime_gen == rt.runtime_gen)
            .map(|live| live.session_ref.clone())
            .ok_or_else(|| SubagentError::Runtime("session actor closed".into()))?;
        // Reject before retiring any mail. The actor owns the pause through
        // deferral and cancellation, independent of the receipt's lifetime.
        let bridge = session
            .bridge()
            .ok_or_else(|| SubagentError::Runtime("session actor closed".into()))?;
        let command_pause = bridge.try_pause_commands().ok_or_else(|| {
            SubagentError::InvalidArguments(
                "Cannot interrupt an agent with active commands. Wait for its report.".into(),
            )
        })?;
        let (tx, ack) = oneshot::channel();
        session
            .command_sender()
            .send(SessionCommand::InterruptAgent {
                command_pause,
                turn_id: turn_id.clone(),
                respond_to: tx,
            })
            .map_err(|_| SubagentError::Runtime("session actor closed".into()))?;
        Some(InterruptedTurn {
            queue_only,
            runtime_gen: rt.runtime_gen,
            turn_id,
            session,
            ack,
        })
    } else {
        if let Some(rt) = rt {
            reject_live_commands(shared, sid, rt.runtime_gen)?;
        }
        None
    };
    result.dropped_followups = retire_pending_followups(
        shared,
        &mut state,
        sid,
        running.as_ref().map(|turn| turn.turn_id.as_str()),
    );
    Ok(Some((result, running)))
}

/// Both host and model stops hold the node drain lock and tree lock here.
/// Claimed wakes report their own terminal result through the actor.
fn retire_pending_followups(
    shared: &SharedTree,
    state: &mut TreeState,
    sid: &str,
    turn_id: Option<&str>,
) -> usize {
    let Some(node) = state.nodes_by_session.get(sid) else {
        return 0;
    };
    let sender_path = node.canonical_path.clone();
    let (count, dropped) = state.interrupt_followups(sid, turn_id);
    let mut flush = HashSet::new();
    for env in dropped {
        let recipient = env.draft.sender_session_id;
        if enqueue_cancelled_followup(
            state,
            sid,
            &sender_path,
            &recipient,
            &env.draft.message_id,
            None,
        ) {
            flush.insert(recipient);
        }
    }
    for recipient in flush {
        flush_idle_recipient(shared, state, &recipient);
    }
    count
}

fn enqueue_cancelled_followup(
    state: &mut TreeState,
    sid: &str,
    sender_path: &str,
    recipient: &str,
    origin: &str,
    turn_id: Option<&str>,
) -> bool {
    let Some(node) = state.nodes_by_session.get_mut(recipient) else {
        return false;
    };
    if node.status == AgentStatus::Shutdown {
        return false;
    }
    let message_id = format!("followup-cancelled:{sid}:{origin}");
    let summary = format!("follow-up {origin} cancelled");
    let seq = node.inbox.enqueue(
        AgentMessageDraft {
            message_id: message_id.clone(),
            sender_session_id: sid.to_owned(),
            sender_path: sender_path.to_owned(),
            recipient_session_id: recipient.to_owned(),
            recipient_path: node.canonical_path.clone(),
            kind: AgentMessageKind::TurnResult,
            turn_id: turn_id.map(str::to_owned),
            status: Some(AgentTurnStatus::Interrupted),
            body: summary.clone(),
            background_tasks: None,
            truncated: false,
        },
        DeliveryTiming::Note,
    );
    node.activity_log.push(
        Some(seq),
        Some(message_id),
        sender_path,
        AgentMessageKind::TurnResult,
        turn_id.map(str::to_owned),
        summary,
    );
    true
}

fn flush_idle_recipient(shared: &SharedTree, state: &TreeState, recipient: &str) {
    let Some(rt) = state
        .runtimes_by_session
        .get(recipient)
        .filter(|rt| !rt.stopping && rt.active_turn_id.is_none())
    else {
        return;
    };
    let Some(pin) = rt.try_pin_residency() else {
        return;
    };
    let session = shared
        .live_handles
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(recipient)
        .filter(|live| live.runtime_gen == rt.runtime_gen)
        .map(|live| live.session_ref.clone());
    if let Some(session) = session {
        shared.terminal_tasks.spawn(async move {
            let _pin = pin;
            let _ = session.drain_agent_inbox(false, None, None, None).await;
        });
    }
}

async fn finish_noop_interrupt(
    taint_guard: Option<ProvisionalTaintGuard>,
    op_guard: OpGuard,
    previous_status: AgentStatus,
) -> Result<AgentInterruptResult, SubagentError> {
    if let Some(guard) = taint_guard {
        let _ = guard.rollback_pre_accept().await;
    }
    let result = AgentInterruptResult {
        previous_status,
        dropped_followups: 0,
    };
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
        if !try_evict_one_resident(shared, &mut excluded, cancel, barrier_cancel, false).await? {
            return Err(SubagentError::CapacityExceeded);
        }
    }
}

fn notify_eviction_stop(
    shared: &SharedTree,
    victim: &str,
    unloaded: bool,
    stopped: &[String],
    uncertain: &[String],
) {
    if stopped.is_empty() && uncertain.is_empty() {
        return;
    }
    let id = uuid::Uuid::now_v7();
    let draft = {
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let Some(child) = state.nodes_by_session.get(victim) else {
            return;
        };
        let Some(parent_id) = &child.parent_session_id else {
            return;
        };
        let Some(parent) = state.nodes_by_session.get(parent_id) else {
            return;
        };
        if parent.status == AgentStatus::Shutdown {
            return;
        }
        let sender_path = &child.canonical_path;
        let mut body = if unloaded {
            format!("Tandrio unloaded {sender_path} to make room at the resident limit.")
        } else {
            format!("Tandrio could not finish unloading {sender_path} at the resident limit.")
        };
        if !stopped.is_empty() {
            body.push_str(&format!(
                " Background Bash tasks stopped: {}.",
                stopped.join(", ")
            ));
        }
        if !uncertain.is_empty() {
            body.push_str(&format!(
                " Cleanup unconfirmed for {}. Check before retrying.",
                uncertain.join(", ")
            ));
        }
        AgentMessageDraft {
            message_id: id.to_string(),
            sender_session_id: victim.to_string(),
            sender_path: sender_path.clone(),
            recipient_session_id: parent_id.clone(),
            recipient_path: parent.canonical_path.clone(),
            kind: AgentMessageKind::Message,
            turn_id: None,
            status: None,
            body,
            background_tasks: None,
            truncated: false,
        }
    };
    // Publish only after the durable write. A concurrent drain can then
    // acknowledge the entry without racing a late writer.
    let Some(seq) = shared
        .tree
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .nodes_by_session
        .get_mut(&draft.recipient_session_id)
        .map(|p| p.inbox.reserve_seq())
    else {
        return;
    };
    if let Err(error) =
        shared
            .store
            .save_mail(&PendingResultMail::new(id, seq, draft.clone(), false))
    {
        tracing::warn!(%id, %error, "eviction notification is only in memory");
    }
    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
    let recipient = &draft.recipient_session_id;
    let Some(parent) = state
        .nodes_by_session
        .get_mut(recipient)
        .filter(|node| node.status != AgentStatus::Shutdown)
    else {
        drop(state);
        if let Err(error) = shared.store.acknowledge_mail(id) {
            tracing::warn!(%error,%id,"could not retire eviction note");
        }
        return;
    };
    parent
        .inbox
        .enqueue_reserved(seq, draft.clone(), DeliveryTiming::Note, Some(id));
    parent.activity_log.push(
        Some(seq),
        Some(draft.message_id),
        draft.sender_path,
        draft.kind,
        None,
        draft.body,
    );
    flush_idle_recipient(shared, &state, recipient);
}

async fn try_evict_one_resident(
    shared: &Arc<SharedTree>,
    excluded: &mut HashSet<String>,
    cancel: &CancellationToken,
    barrier_cancel: &CancellationToken,
    explicit_host_eviction: bool,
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
            let candidates = state.eviction_candidates(excluded, &|sid| bash_active.contains(sid));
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
                // Automatic eviction must keep admission closed until the
                // detached shutdown finishes, even if the spawn is cancelled.
                let command_pause = if explicit_host_eviction {
                    None
                } else {
                    let bridge = shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .get(&cand.session_id)
                        .filter(|live| live.runtime_gen == rt.runtime_gen)
                        .and_then(|live| live.session_ref.bridge());
                    let Some(pause) = bridge.and_then(|bridge| bridge.try_pause_commands()) else {
                        continue;
                    };
                    Some(pause)
                };
                let runtime_gen = rt.runtime_gen;
                found = Some((
                    cand.session_id,
                    runtime_gen,
                    reload_guard,
                    write_guard,
                    command_pause,
                ));
                break;
            }
            if let Some((ref victim_sid, runtime_gen, _, _, _)) = found {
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
                found.map(|(sid, gen, rg, wg, pause)| (sid, gen, rg, wg, pause, fence_token))
            } else {
                None
            }
        };

        let Some((victim_sid, victim_gen, reload_guard, write_guard, command_pause, fence_token)) =
            picked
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
        let victim_path = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            state
                .nodes_by_session
                .get(&victim_sid)
                .map(|n| n.canonical_path.clone())
                .unwrap_or_else(|| format!("/unknown/{victim_sid}"))
        };
        let fence_guard = TeardownGuard::with_collector(
            fence_token,
            "eviction_cleanup",
            victim_path,
            Arc::clone(&shared.abandoned_teardowns),
        );
        // Detached task holds fence_guard + reload_guard + write_guard so caller cancellation
        // never leaves a half-stopped victim or allows replacement before shutdown confirms!
        tokio::spawn(async move {
            let _reload_guard = reload_guard;
            let _write_guard = write_guard;

            let _command_pause = command_pause;
            let running = victim_handle.running_tasks();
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

            // Shutdown can stop some commands even if another misses the
            // deadline. Never attribute a concurrent natural exit to eviction.
            let mut stopped = Vec::new();
            let mut uncertain = Vec::new();
            let tasks = victim_handle.tasks();
            for task in running {
                match tasks
                    .as_ref()
                    .and_then(|tasks| tasks.record_snapshot(&task.id))
                {
                    Some(snap)
                        if snap.cleanup_unconfirmed || snap.phase != tools::TaskPhase::Terminal =>
                    {
                        uncertain.push(task.id)
                    }
                    Some(snap)
                        if snap.termination == Some(tools::TerminationReason::SessionClosed) =>
                    {
                        stopped.push(task.id)
                    }
                    None if cleanup_ok.is_err() => uncertain.push(task.id),
                    _ => {}
                }
            }
            match cleanup_ok {
                Ok(()) => {
                    let _ = victim_handle.shutdown_history().await;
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
                        let mut state = shared_task.tree.lock().unwrap_or_else(|p| p.into_inner());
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
                            node_to_record(node, false).ok()
                        } else {
                            None
                        }
                    };
                    if let Some(rec) = rec {
                        let _ = shared_task.store.write_record(&rec);
                    }
                    notify_eviction_stop(
                        &shared_task,
                        &victim_sid_task,
                        true,
                        &stopped,
                        &uncertain,
                    );
                    emit_subagent_updated(&shared_task, &victim_sid_task);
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
                        let mut state = shared_task.tree.lock().unwrap_or_else(|p| p.into_inner());
                        if let Some(rt) = state.runtimes_by_session.get_mut(&victim_sid_task) {
                            if rt.runtime_gen == victim_gen {
                                rt.mark_stop_failed();
                            }
                        }
                    }
                    notify_eviction_stop(
                        &shared_task,
                        &victim_sid_task,
                        false,
                        &stopped,
                        &uncertain,
                    );
                    let _ = tx.send(Err(SubagentError::Runtime(msg)));
                }
            }
            fence_guard.complete();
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

// Both terminal producers read the same full actor result. Event previews
// are useful only for legacy/unstarted paths without an actor settlement.
fn settled_output(
    result: &crate::FinalizedTurn,
    partial: &str,
    stopping: bool,
) -> ResolvedTerminalOutput {
    // Stream events can arrive after a veto. The sealed outcome alone may
    // supply a body, including when cancellation overtakes a correction.
    let partial = if result.frozen.vetoed_through.is_some() {
        ""
    } else {
        partial
    };
    let (status, body) = turn_status_and_body_from_outcome(&result.outcome, partial, stopping);
    if let Some(role) = &result.role_output {
        return ResolvedTerminalOutput {
            status,
            preview: role.preview.clone(),
            preview_truncated: role.truncated,
            full_result: role.full.clone(),
        };
    }
    let body = body.unwrap_or_default();
    let (preview, preview_truncated) = cap_notice(&body);
    ResolvedTerminalOutput {
        status,
        preview,
        preview_truncated,
        full_result: result.frozen.report.is_some().then_some(body),
    }
}

struct ResolvedTerminalOutput {
    status: AgentTurnStatus,
    preview: String,
    preview_truncated: bool,
    full_result: Option<String>,
}

fn completed_turn_text(outcome: &TurnOutcome) -> Option<&str> {
    match outcome {
        TurnOutcome::Completed { final_text } => Some(final_text),
        TurnOutcome::Empty => Some(""),
        _ => None,
    }
}

fn resolve_terminal_output(
    status: AgentTurnStatus,
    raw_text: String,
    truncated: bool,
    schema_and_role: Option<(&str, &agent::RoleOutputSchema)>,
) -> ResolvedTerminalOutput {
    let output_check = (status == AgentTurnStatus::Completed)
        .then_some(schema_and_role)
        .flatten()
        .map(|(role_name, schema)| {
            agent::validate_role_output_json(schema, &raw_text).map_err(|err| (role_name, err))
        });
    match output_check {
        Some(Err((role_name, err_msg))) => {
            let prefix = format!(
                "Structured output validation failed for role '{role_name}': {err_msg}\nRaw output:\n"
            );
            // Allow the same raw output size as for valid JSON. The diagnostic is
            // already bounded by the validator and the snapshot has its own limit.
            let raw_end = if raw_text.len() <= MAX_MESSAGE_BYTES {
                raw_text.len()
            } else {
                tools::floor_char_boundary(&raw_text, MAX_NOTICE_BYTES.saturating_sub(prefix.len()))
            };
            let body = format!("{prefix}{}", &raw_text[..raw_end]);
            let (preview, preview_capped) = cap_notice(&body);
            ResolvedTerminalOutput {
                status: AgentTurnStatus::Errored,
                preview,
                preview_truncated: truncated || preview_capped || raw_end < raw_text.len(),
                full_result: preview_capped.then_some(body),
            }
        }
        Some(Ok(())) if raw_text.len() > MAX_MESSAGE_BYTES => ResolvedTerminalOutput {
            status: AgentTurnStatus::Errored,
            preview: format!(
                "Structured output exceeds the {MAX_MESSAGE_BYTES}-byte agent message limit. Return a smaller JSON result."
            ),
            preview_truncated: true,
            full_result: None,
        },
        check => {
            let (preview, capped) = cap_notice(&raw_text);
            // Keep the existing snapshot size while delivering valid JSON intact.
            let full_result = (check.is_some() && capped).then_some(raw_text);
            ResolvedTerminalOutput {
                status,
                preview,
                preview_truncated: truncated || capped,
                full_result,
            }
        }
    }
}

fn resolve_turn_output(
    shared: &SharedTree,
    session_id: &str,
    status: AgentTurnStatus,
    message: Option<String>,
    truncated: bool,
) -> (ResolvedTerminalOutput, bool) {
    let schema_and_role = if status == AgentTurnStatus::Completed {
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        state.nodes_by_session.get(session_id).and_then(|node| {
            node.creation_config.as_ref().and_then(|cfg| {
                cfg.output
                    .as_ref()
                    .map(|s| (node.role_name.clone(), s.clone()))
            })
        })
    } else {
        None
    };
    let resolved = resolve_terminal_output(
        status,
        message.unwrap_or_default(),
        truncated,
        schema_and_role
            .as_ref()
            .map(|(name, schema)| (name.as_str(), schema)),
    );
    (resolved, schema_and_role.is_some())
}

/// Return the same durable receipt to both terminal producers. Only the
/// winner of record_turn_terminal publishes it to the parent's inbox.
fn journal_terminal(
    shared: &SharedTree,
    session_id: &str,
    generation: u64,
    turn_id: &str,
    output: &ResolvedTerminalOutput,
    truncated: bool,
    report: Option<protocol::BackgroundTaskReport>,
) -> Option<(PendingResultMail, bool)> {
    let slot = {
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        if state.admission_mode() == AdmissionMode::Closed {
            return None;
        }

        let sender = state.nodes_by_session.get(session_id)?;
        let parent_id = sender.parent_session_id.as_ref()?;
        let parent = state.nodes_by_session.get(parent_id)?;
        if parent.status == AgentStatus::Shutdown
            || (!parent.is_root()
                && !state.runtimes_by_session.contains_key(parent_id)
                && !parent.resumable)
        {
            return None;
        }
        let (body, truncated) = if let Some(id) = state.dropped_origin(session_id, turn_id) {
            (
                format!("turn {turn_id} (follow-up {id} cancelled)"),
                truncated,
            )
        } else if let Some(full) = &output.full_result {
            (full.clone(), truncated)
        } else {
            (output.preview.clone(), output.preview_truncated)
        };
        let role_json = output.status == AgentTurnStatus::Completed
            && sender
                .creation_config
                .as_ref()
                .is_some_and(|c| c.output.is_some());
        let draft = AgentMessageDraft {
            message_id: format!("turn-result:{session_id}:{turn_id}"),
            sender_session_id: session_id.into(),
            sender_path: sender.canonical_path.clone(),
            recipient_session_id: parent_id.clone(),
            recipient_path: parent.canonical_path.clone(),
            kind: AgentMessageKind::TurnResult,
            turn_id: Some(turn_id.to_owned()),
            status: Some(output.status),
            body,
            background_tasks: None,
            truncated,
        }
        .with_background_tasks(report);
        state.terminal_mail_slot(session_id, generation, turn_id, draft, role_json)?
    };
    // Serialize competing producers on the reservation, not the whole tree.
    // A failed write leaves the original identity available for the next attempt.
    let mut saved = slot.persisted.lock().unwrap_or_else(|p| p.into_inner());
    if !*saved {
        match shared.store.save_mail(&slot.mail) {
            Ok(()) => *saved = true,
            Err(error) => {
                tracing::warn!(id = %slot.mail.identity.uuid, %error, "could not persist terminal notification");
            }
        }
    }
    Some((slot.mail.clone(), *saved))
}

#[allow(
    clippy::too_many_arguments,
    reason = "The turn identity, parent preview, and last assistant message are distinct routing inputs"
)]
async fn route_turn_terminal_shared(
    shared: &Arc<SharedTree>,
    session_id: &str,
    runtime_gen: u64,
    turn_id: &str,
    status: AgentTurnStatus,
    message: Option<String>,
    truncated: bool,
    last_assistant_message: Option<String>,
    report: Option<protocol::BackgroundTaskReport>,
) {
    let pending = {
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        state
            .turn_pending(session_id, runtime_gen, turn_id)
            .then(|| state.finalized_turn(session_id, runtime_gen, turn_id))
    };
    let Some(finalized) = pending else {
        // Reliable completion must also exercise the pre-release barrier
        // for a duplicate terminal event after a guidance handoff.
        park_terminal_route_gate(shared).await;
        return;
    };
    let mut report = report;
    let mut last_assistant_message = last_assistant_message;
    let original = report.as_ref().and(message.as_ref()).cloned();
    let (mut output, structured) = if let Some(result) = finalized {
        report = result.frozen.report.as_deref().cloned();
        if result.frozen.vetoed_through.is_some() || result.role_output.is_some() {
            last_assistant_message = completed_turn_text(&result.outcome).map(str::to_owned);
        }
        (
            settled_output(
                &result,
                message.as_deref().unwrap_or_default(),
                status == AgentTurnStatus::Interrupted,
            ),
            true,
        )
    } else {
        resolve_turn_output(shared, session_id, status, message, truncated)
    };
    // Ordinary snapshots keep the established preview cap. A carrying mail
    // chooses its transport body later, against the recipient's actual budget.
    if !structured && original.is_some() {
        output.full_result = original;
    }
    let mail = journal_terminal(
        shared,
        session_id,
        runtime_gen,
        turn_id,
        &output,
        truncated,
        report.clone(),
    );
    park_terminal_route_gate(shared).await;
    let ResolvedTerminalOutput {
        status,
        preview,
        preview_truncated,
        ..
    } = output;
    let (sender_record, parent_session_id, parent_pin, parent_gen, parent_idle_flush) = {
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let disp = state.record_turn_terminal(
            session_id,
            runtime_gen,
            turn_id,
            status,
            Some(preview.clone()),
            preview_truncated,
            last_assistant_message,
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
            if node.last_turn_id.as_deref() == Some(turn_id) {
                // A competing producer may already have journaled the result.
                let frozen = match &mail {
                    Some((mail, _)) => mail.original.background_tasks.clone(),
                    None => report.and_then(|r| r.for_owner(&node.canonical_path)),
                };
                node.last_turn_background_report = frozen.map(|r| (turn_id.to_owned(), r));
            }
            if !superseded_or_retired {
                node.clear_tool_activity();
            }
            node.canonical_path.clone()
        }) else {
            return;
        };

        let dropped_origin = state.dropped_origin(session_id, turn_id);
        let summary_label = match dropped_origin {
            Some(id) => format!("turn {turn_id} (follow-up {id} cancelled)"),
            None => format!("turn {} ({})", turn_id, status_label(agent_status)),
        };
        let mut undelivered_reason_str: Option<&'static str> = None;
        let mut parent_pin = None;
        let mut parent_gen = None;
        let mut parent_idle_flush = false;

        // Deliver TurnResult body to direct parent (if present) atomically with terminal
        // status transition so wait_agent never races snapshots().
        // Human-initiated turns (`initiator_session_id.is_none()`) persist snapshots and update
        // UI state without notifying the parent agent or waking `wait_agent`.
        let notify_parent = initiator_session_id.is_some();
        if notify_parent {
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

                    if let Some((mail, saved)) = mail {
                        if !saved {
                            undelivered_reason_str =
                                Some("could not persist terminal notification");
                        }
                        let msg_id = mail.identity.message_id.clone();
                        let inbox_seq = mail.identity.inbox_seq;
                        let pnode = state
                            .nodes_by_session
                            .get_mut(parent_id)
                            .expect("validated parent");
                        pnode.inbox.accept_mail(mail, false);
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
        }

        // A cancelled wake also owes its sender a receipt. Other sibling
        // results remain summary-only and the parent still gets the turn body.
        if let Some(init_id) = initiator_session_id {
            if Some(&init_id) != parent_session_id.as_ref() {
                if let Some(origin) = state.dropped_origin(session_id, turn_id).map(str::to_owned) {
                    if enqueue_cancelled_followup(
                        &mut state,
                        session_id,
                        &sender_path,
                        &init_id,
                        &origin,
                        Some(turn_id),
                    ) {
                        flush_idle_recipient(shared, &state, &init_id);
                    }
                } else if let Some(init_node) = state.nodes_by_session.get_mut(&init_id) {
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

        let sender_record = state
            .nodes_by_session
            .get_mut(session_id)
            .and_then(|snode| {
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
                    node_to_record(snode, sender_resident).ok()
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
        let _ = shared.store.write_record(&rec);
    }
    emit_subagent_updated(shared, session_id);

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

    type CommitSpawnOutcome = (Option<AgentRecord>, Option<(TurnOutcome, bool)>);
    let commit_outcome: Result<CommitSpawnOutcome, SubagentError> = {
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let pending = state.pending_initial_turns.remove(&ctx.child_session_id);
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
                    .ok_or_else(|| SubagentError::Runtime("missing path reservation guard".into()))?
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
                if state
                    .runtimes_by_session
                    .contains_key(&ctx.child_session_id)
                {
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
                let early = pending.and_then(|pending| {
                    if let Some(message) = pending.committed_assistant_message {
                        state.record_committed_assistant_message(
                            &ctx.child_session_id,
                            ctx.runtime_gen,
                            &ctx.turn_id,
                            message,
                        );
                    }
                    pending.early_terminal
                });
                let mut early_dispatch = None;
                if let Some((outcome, _allow_chain, drop_followups)) = early {
                    let resolved_terminal = if let Some(result) =
                        state.finalized_turn(&ctx.child_session_id, ctx.runtime_gen, &ctx.turn_id)
                    {
                        result.role_output.as_ref().map(|_| {
                            let output = settled_output(&result, "", false);
                            (
                                output.status,
                                Some(output.preview),
                                output.preview_truncated,
                            )
                        })
                    } else if let Some(final_text) = completed_turn_text(&outcome) {
                        state
                            .nodes_by_session
                            .get(&ctx.child_session_id)
                            .and_then(|node| {
                                node.creation_config.as_ref().and_then(|cfg| {
                                    cfg.output.as_ref().map(|schema| {
                                        let resolved = resolve_terminal_output(
                                            AgentTurnStatus::Completed,
                                            final_text.to_owned(),
                                            false,
                                            Some((&node.role_name, schema)),
                                        );
                                        (
                                            resolved.status,
                                            Some(resolved.preview),
                                            resolved.preview_truncated,
                                        )
                                    })
                                })
                            })
                    } else {
                        None
                    };
                    let _ = state.finish_turn_and_claim_next_with_terminal(
                        &ctx.child_session_id,
                        &ctx.turn_id,
                        &outcome,
                        resolved_terminal,
                        false,
                        drop_followups,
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
                    .and_then(|node| node_to_record(node, true).ok());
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

    if let Some(fb) = &ctx.role_model_fallback {
        let notice = fb.format_notice();
        tracing::warn!(
            role = %fb.role_name,
            requested_model = %fb.requested_model,
            fallback_model = %fb.fallback_model,
            inherited_parent_history = fb.inherited_parent_history,
            "{notice}"
        );
        if let Some(events) = shared.root_ref.event_sender() {
            let _ = events.send(SessionEvent::Notice { text: notice });
        }
    }
    if let Some(notice) = &ctx.small_fallback_notice {
        // Concurrent siblings share a turn. Only committed spawns may emit the notice.
        notice.get_or_init(|| {
            if let Some(events) = shared.root_ref.event_sender() {
                let _ = events.send(SessionEvent::Notice {
                    text: "Using parent model for @small. Configure with /model --small <model>."
                        .into(),
                });
            }
        });
    }

    let child_permission = shared
        .live_handles
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&ctx.child_session_id)
        .and_then(|live| live.handle.as_ref().map(SessionHandle::permission));
    if let Some(child_permission) = child_permission {
        child_permission.release_child_permissions();
    }

    drop(parts.exec_permit.take());
    if let Some(rec) = record_to_write {
        let _ = shared.store.write_record(&rec);
    }
    emit_subagent_updated(&shared, &ctx.child_session_id);
    if let Some((outcome, stopping_or_closed)) = early_terminal_dispatch {
        shared.turn_settled.notify_waiters();
        let shared_term = Arc::clone(&shared);
        let sid = ctx.child_session_id;
        let tid = ctx.turn_id;
        let gen = ctx.runtime_gen;
        shared.terminal_tasks.spawn(async move {
            let (partial, streamed_last_assistant_text) = shared_term
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&sid)
                .filter(|live| live.runtime_gen == gen)
                .map(|live| {
                    live.partial_text
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .resolve_turn_capture(&tid, false)
                })
                .unwrap_or_default();
            let (st, body) =
                turn_status_and_body_from_outcome(&outcome, &partial, stopping_or_closed);
            let last_assistant_message = last_assistant_message_from_outcome(
                &outcome,
                streamed_last_assistant_text.as_deref(),
            );
            route_turn_terminal_shared(
                &shared_term,
                &sid,
                gen,
                &tid,
                st,
                body,
                false,
                last_assistant_message,
                None,
            )
            .await;
        });
    }
    if let Some(fence_guard) = parts.fence_guard.take() {
        fence_guard.complete();
    }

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
    events.discard_unforwarded_child_terminals_on_drop();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    while let Ok(ev) = events.try_recv() {
                        let ev = match ev {
                            SessionEvent::OutputBarrier { receipt } => {
                                events.finish_write();
                                receipt.confirm();
                                continue;
                            }
                            other => other,
                        };
                        let packet = ChildEventPacket {
                            event: ev,
                            source: events.last_source(),
                            workspace: events.processing_workspace(events.last_write_token()),
                            presentation: events.processing_presentation(events.last_write_token()),
                        };
                        if !handle_child_event(
                            &shared,
                            &session_id,
                            runtime_gen,
                            &partial_text,
                            &event_done,
                            &stop,
                            packet,
                        )
                        .await
                        {
                            return;
                        }
                        events.finish_write();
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
                        let ev = match ev {
                            SessionEvent::OutputBarrier { receipt } => {
                                events.finish_write();
                                receipt.confirm();
                                continue;
                            }
                            other => other,
                        };
                        let packet = ChildEventPacket {
                            event: ev,
                            source: events.last_source(),
                            workspace: events.processing_workspace(events.last_write_token()),
                            presentation: events.processing_presentation(events.last_write_token()),
                        };
                        if !handle_child_event(
                            &shared,
                            &session_id,
                            runtime_gen,
                            &partial_text,
                            &event_done,
                            &stop,
                            packet,
                        )
                        .await
                        {
                            return;
                        }
                        events.finish_write();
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

struct ChildEventPacket {
    event: SessionEvent,
    source: Option<Arc<crate::PresentationSource>>,
    workspace: Option<Arc<protocol::ContentWorkspace>>,
    presentation: Option<Arc<crate::EventPresentation>>,
}

fn prepare_presentation(
    shared: &Arc<SharedTree>,
    event: &SessionEvent,
    budget: &Arc<protocol::ContentBudget>,
    inherited: Option<&crate::EventPresentation>,
) -> Result<Option<Arc<crate::EventPresentation>>, ()> {
    if !matches!(
        event,
        SessionEvent::SubagentUpdated { .. }
            | SessionEvent::SubagentStatusChanged { .. }
            | SessionEvent::SubagentTranscript { .. }
    ) {
        return Ok(None);
    }
    let mut count = 1usize;
    let mut inner = event;
    while let SessionEvent::SubagentTranscript { event, .. } = inner {
        count = count.checked_add(1).ok_or(())?;
        inner = event;
    }
    if count > 128 {
        return Err(());
    }
    let metadata = budget
        .try_reserve(
            0,
            std::mem::size_of::<crate::EventPresentation>()
                + count
                    * (std::mem::size_of::<Arc<crate::PresentationAssociation>>()
                        + std::mem::size_of::<Arc<()>>()
                        + std::mem::size_of::<bool>()
                        + std::mem::size_of::<PreparedPresentationCache>())
                + 2 * std::mem::size_of::<usize>(),
        )
        .map_err(|_| ())?;
    let mut associations = Vec::with_capacity(count);
    let mut metadata_changed = Vec::with_capacity(count);
    let mut pending_caches = Vec::with_capacity(count);
    if let Some(inherited) = inherited {
        pending_caches.extend(inherited.pending_caches.iter().cloned());
    }
    collect_presentation(
        shared,
        shared.root_ref.session_path(),
        event,
        budget,
        inherited,
        &mut PresentationCollection {
            output: &mut associations,
            changed: &mut metadata_changed,
            pending: &mut pending_caches,
        },
    )?;
    Ok(Some(Arc::new(crate::EventPresentation {
        associations,
        sources: Vec::new(),
        root_source: None,
        metadata_changed,
        pending_caches,
        _metadata: metadata,
    })))
}

struct PresentationCollection<'a> {
    output: &'a mut Vec<Arc<crate::PresentationAssociation>>,
    changed: &'a mut Vec<bool>,
    pending: &'a mut Vec<PreparedPresentationCache>,
}

fn collect_presentation(
    shared: &Arc<SharedTree>,
    parent: &Path,
    event: &SessionEvent,
    budget: &Arc<protocol::ContentBudget>,
    inherited: Option<&crate::EventPresentation>,
    collection: &mut PresentationCollection<'_>,
) -> Result<(), ()> {
    let (id, minimal, refresh, inner) = match event {
        SessionEvent::SubagentUpdated { snapshot } => {
            (snapshot.session_id.as_str(), false, true, None)
        }
        SessionEvent::SubagentStatusChanged { patch } => {
            (patch.agent_id.as_str(), true, false, None)
        }
        SessionEvent::SubagentTranscript {
            agent_id, event, ..
        } => {
            let mut leaf = event.as_ref();
            while let SessionEvent::SubagentTranscript { event, .. } = leaf {
                leaf = event;
            }
            let terminal = matches!(
                leaf,
                SessionEvent::TurnEnded { .. }
                    | SessionEvent::PromptCompletedBeforeStart { .. }
                    | SessionEvent::SubagentStatusChanged { .. }
            );
            (agent_id.as_str(), terminal, false, Some(event.as_ref()))
        }
        _ => return Ok(()),
    };
    if let Some((index, entry)) = inherited.and_then(|p| {
        p.associations.iter().enumerate().find(|(_, entry)| {
            entry.association.parent_history_path == parent && entry.association.agent_id == id
        })
    }) {
        if let SessionEvent::SubagentTranscript {
            source: Some(source),
            ..
        } = event
        {
            if entry.association.native_id.as_deref() != Some(source.owner.session_id.as_str()) {
                return Err(());
            }
        }
        collection.output.push(entry.clone());
        collection.changed.push(
            inherited
                .and_then(|p| p.metadata_changed.get(index))
                .copied()
                .unwrap_or(false),
        );
        if let Some(inner) = inner {
            collect_presentation(
                shared,
                entry.association.history_path.as_deref().ok_or(())?,
                inner,
                budget,
                inherited,
                collection,
            )?;
        }
        return Ok(());
    }
    let cache = if parent == shared.root_ref.session_path() {
        shared
            .live_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .filter(|live| live.handle.is_some())
            .map(|live| Arc::clone(&live.presentation))
    } else {
        None
    };
    let cached = cache
        .as_ref()
        .and_then(|cache| cache.lock().unwrap_or_else(|e| e.into_inner()).clone());
    let reusable = !refresh
        && cached
            .as_ref()
            .is_some_and(|entry| minimal || entry.complete);
    let entry = if reusable {
        cached.as_ref().expect("reusable presentation").clone()
    } else {
        let snapshot = match event {
            SessionEvent::SubagentUpdated { snapshot } => Some(snapshot),
            _ => None,
        };
        prepare_association(
            shared,
            parent,
            id,
            minimal,
            snapshot,
            budget,
            cached.as_ref().map(|entry| entry.projection_id.as_str()),
        )?
    };
    collection.changed.push(!reusable && !minimal);
    if !reusable && entry.association.history_path.is_some() {
        if let Some(cache) = &cache {
            collection.pending.push(PreparedPresentationCache::new(
                Arc::downgrade(shared),
                Arc::downgrade(cache),
                entry.clone(),
                cached,
            ));
        }
    }
    collection.output.push(entry.clone());
    if let Some(inner) = inner {
        if matches!(
            inner,
            SessionEvent::SubagentUpdated { .. }
                | SessionEvent::SubagentStatusChanged { .. }
                | SessionEvent::SubagentTranscript { .. }
        ) {
            collect_presentation(
                shared,
                entry.association.history_path.as_deref().ok_or(())?,
                inner,
                budget,
                inherited,
                collection,
            )?;
        }
    }
    Ok(())
}

fn prepare_association(
    shared: &SharedTree,
    parent: &Path,
    id: &str,
    minimal: bool,
    snapshot: Option<&AgentSnapshot>,
    budget: &Arc<protocol::ContentBudget>,
    frozen_identity: Option<&str>,
) -> Result<Arc<crate::PresentationAssociation>, ()> {
    let metadata = budget
        .try_reserve(
            0,
            std::mem::size_of::<crate::PresentationAssociation>()
                + 2 * std::mem::size_of::<usize>(),
        )
        .map_err(|_| ())?;
    let mut tree =
        targeted_association(shared, parent, id, minimal, budget.clone()).map_err(|_| ())?;
    let mut association = tree.entries.pop().ok_or(())?;
    tree.reservations.push(metadata);
    if let Some(snapshot) = snapshot {
        tree.reservations.push(
            budget
                .try_reserve(0, snapshot.projection_bytes(false))
                .map_err(|_| ())?,
        );
        association.snapshot = snapshot.clone();
    }
    let root_identity = shared
        .root_ref
        .event_sender()
        .and_then(|events| events.presentation_root());
    let journal_path = root_identity
        .as_ref()
        .map_or(shared.root_ref.session_path().as_path(), |root| {
            root.path.as_path()
        });
    let root_native = root_identity
        .as_ref()
        .map_or(shared.root_session_id.as_str(), |root| root.native.as_str());
    let projection_id = if let Some(identity) = frozen_identity {
        tree.reservations
            .push(budget.try_reserve(0, identity.len()).map_err(|_| ())?);
        identity.to_owned()
    } else {
        let (identity, guard) =
            chat::ProjectionJournal::association_identity(journal_path, parent, id, budget)
                .map_err(|_| ())?;
        tree.reservations.push(guard);
        match identity {
            Some(identity) => identity,
            None => {
                let key_guard = budget
                    .try_reserve(
                        0,
                        chat::projection_allocation_bound(
                            &(parent, id),
                            budget.snapshot().max_bytes,
                        ),
                    )
                    .map_err(|_| ())?;
                let bytes = "child-"
                    .len()
                    .saturating_add(root_native.len())
                    .saturating_add(1 + 64);
                tree.reservations
                    .push(budget.try_reserve(0, bytes).map_err(|_| ())?);
                let key = serde_json::to_string(&(parent, id)).map_err(|_| ())?;
                let identity = format!(
                    "child-{}-{}",
                    root_native,
                    chat::ProjectionJournal::public_association_id(&key)
                );
                drop(key_guard);
                identity
            }
        }
    };
    Ok(Arc::new(crate::PresentationAssociation {
        association,
        projection_id,
        complete: !minimal,
        _holds: tree.reservations,
    }))
}

fn emit_subagent_updated(shared: &Arc<SharedTree>, session_id: &str) {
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
        let runtime = state.runtimes_by_session.get(session_id);
        let resident = runtime.is_some();
        let active_turn_id = runtime.and_then(|rt| rt.active_turn_id.clone());
        let waiting_for_approval =
            runtime.is_some_and(|rt| rt.permission_waiting_count.load(Ordering::SeqCst) > 0);
        node.to_snapshot(resident, active_turn_id, waiting_for_approval)
    };
    if matches!(
        events.send(SessionEvent::SubagentUpdated { snapshot }),
        Err(crate::session::SessionSendError::Budget(_))
    ) {
        fail_child_content_budget(shared, session_id);
    }
}

fn fail_child_content_budget(shared: &Arc<SharedTree>, session_id: &str) {
    let cmd = {
        let live = shared
            .live_handles
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Some(entry) = live.get(session_id) else {
            return;
        };
        if let Some(handle) = entry.handle.as_ref() {
            handle.cancel_immediate_turn();
        }
        if let Some(events) = entry.session_ref.event_sender() {
            events.note_budget_failure();
        }
        entry.session_ref.command_sender()
    };
    let (tx, _rx) = oneshot::channel();
    let _ = cmd.send(SessionCommand::Cancel {
        drop_queue: false,
        quiet_drop: true,
        respond_to: tx,
    });
}

async fn emit_child_transcript(
    shared: &Arc<SharedTree>,
    stop: &CancellationToken,
    session_id: &str,
    event: SessionEvent,
    source: Option<&Arc<crate::PresentationSource>>,
    workspace: Option<Arc<protocol::ContentWorkspace>>,
    presentation: Option<Arc<crate::EventPresentation>>,
) -> bool {
    if !mirrored_child_event(&event) {
        return true;
    }
    let Some(events) = shared.root_ref.event_sender() else {
        return false;
    };
    let (parent_session_id, agent_path, node_turn_id) = {
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let Some(node) = state.nodes_by_session.get(session_id) else {
            return true;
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
    let outer_charge = if let Some(workspace) = &workspace {
        let source_ids = source.map_or(0, |snapshot| {
            let source = snapshot.display_source();
            source
                .owner
                .session_id
                .len()
                .saturating_add(source.owner.executor_id.as_ref().map_or(0, String::len))
                .saturating_add(source.owner.turn_id.as_ref().map_or(0, String::len))
        });
        let correlation_bytes = correlation
            .root_session_id
            .len()
            .saturating_add(
                correlation
                    .parent_session_id
                    .as_ref()
                    .map_or(0, String::len),
            )
            .saturating_add(correlation.session_id.len())
            .saturating_add(correlation.agent_path.len())
            .saturating_add(correlation.turn_id.as_ref().map_or(0, String::len))
            .saturating_add(correlation.tool_call_id.as_ref().map_or(0, String::len));
        let bytes = crate::session::event_payload_bytes(&event)
            .saturating_add(std::mem::size_of::<SessionEvent>())
            .saturating_add(session_id.len())
            .saturating_add(correlation_bytes)
            .saturating_add(source_ids);
        match workspace.take(1, bytes) {
            Ok(guard) => Some(guard),
            Err(_) => return false,
        }
    } else {
        None
    };
    let (written, receipt) = if source.is_some() {
        let (tx, rx) = crate::SubagentWriteReceipt::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let outer = SessionEvent::SubagentTranscript {
        written,
        source: source.map(|s| s.display_source().clone()),
        generation: source.map_or(0, |s| s.generation()),
        agent_id: session_id.to_string(),
        correlation,
        event: Box::new(event),
    };
    {
        let mut failure = None;
        let sent = match (workspace, outer_charge) {
            (Some(workspace), Some(guard)) => events.send_prepaid_with_presentation(
                outer,
                workspace,
                guard,
                presentation,
                None,
                &mut failure,
            ),
            _ => events
                .send(outer)
                .map_err(|error| error.store(&mut failure)),
        };
        match sent {
            Ok(()) => {}
            Err(error) if error.is_budget() => {
                fail_child_content_budget(shared, session_id);
                return true;
            }
            Err(_) => return false,
        }
    }
    let Some(receipt) = receipt else {
        return true;
    };
    let status = tokio::select! {
        biased;
        _ = stop.cancelled() => return false,
        _ = shared.shutdown_cancel.cancelled() => return false,
        result = receipt => result.unwrap_or(crate::SubagentWriteStatus::Unconfirmed),
    };
    match status {
        crate::SubagentWriteStatus::Written | crate::SubagentWriteStatus::Discarded => true,
        crate::SubagentWriteStatus::Unconfirmed => {
            tokio::select! {
                biased;
                _ = stop.cancelled() => {}
                _ = shared.shutdown_cancel.cancelled() => {}
            }
            false
        }
    }
}

fn update_child_activity(
    state: &mut TreeState,
    session_id: &str,
    runtime_gen: u64,
    event: &SessionEvent,
) -> bool {
    // A stopped event task may still drain packets after the child was reloaded.
    if state
        .runtimes_by_session
        .get(session_id)
        .is_none_or(|rt| rt.runtime_gen != runtime_gen)
    {
        return false;
    }
    let Some(node) = state.nodes_by_session.get_mut(session_id) else {
        return false;
    };
    match event {
        SessionEvent::ToolStarted {
            call_id,
            name,
            summary,
            ..
        } => {
            node.start_tool(call_id, name, summary);
            true
        }
        SessionEvent::ToolFinished { call_id, .. } => node.finish_tool(call_id),
        SessionEvent::Retrying { .. } => node.clear_tool_activity(),
        _ => false,
    }
}

async fn handle_child_event(
    shared: &Arc<SharedTree>,
    session_id: &str,
    runtime_gen: u64,
    partial_text: &Arc<Mutex<EventTurnState>>,
    event_done: &Arc<Notify>,
    stop: &CancellationToken,
    packet: ChildEventPacket,
) -> bool {
    let ChildEventPacket {
        event,
        source,
        workspace,
        presentation,
    } = packet;
    if let SessionEvent::ForkBarrier { done } = &event {
        if let Some(done) = done.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = done.send(());
        }
        return true;
    }
    match &event {
        SessionEvent::PromptStarted { .. } => {
            partial_text
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .on_prompt_started();
            emit_child_transcript(
                shared,
                stop,
                session_id,
                event,
                source.as_ref(),
                workspace,
                presentation,
            )
            .await
        }
        SessionEvent::StreamStarted => {
            partial_text
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .on_stream_started();
            emit_child_transcript(
                shared,
                stop,
                session_id,
                event,
                source.as_ref(),
                workspace,
                presentation,
            )
            .await
        }
        SessionEvent::TextDelta { ref text } => {
            partial_text
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .on_text_delta(text);
            emit_child_transcript(
                shared,
                stop,
                session_id,
                event,
                source.as_ref(),
                workspace,
                presentation,
            )
            .await
        }
        SessionEvent::ToolStarted { .. }
        | SessionEvent::ToolFinished { .. }
        | SessionEvent::Retrying { .. } => {
            let changed = {
                let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                update_child_activity(&mut state, session_id, runtime_gen, &event)
            };
            if changed {
                emit_subagent_updated(shared, session_id);
            }
            emit_child_transcript(
                shared,
                stop,
                session_id,
                event,
                source.as_ref(),
                workspace,
                presentation,
            )
            .await
        }
        SessionEvent::TurnEnded {
            prompt_id,
            outcome,
            report,
        } => {
            let prompt_id = prompt_id.clone();
            let outcome = outcome.clone();
            let transcript_ev = SessionEvent::TurnEnded {
                report: report.clone(),
                prompt_id: prompt_id.clone(),
                outcome: outcome.clone(),
            };
            let (partial, streamed_last_assistant_text) = {
                let mut state = partial_text.lock().unwrap_or_else(|p| p.into_inner());
                let captured = state.take_active_on_turn_ended();
                if state
                    .invalidated
                    .as_ref()
                    .is_some_and(|(id, _)| id == &prompt_id)
                {
                    state.invalidated = None;
                    (String::new(), None)
                } else {
                    captured
                }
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
            // Under reliable delivery (workspace.is_some()), TurnEnded clips
            // Completed final_text to COMPLETION_NOTICE_BYTES (+1 scalar).
            // Defer terminal routing to on_turn_finished_and_claim_next so the
            // full unclipped final_text drives schema validation and 32 KiB
            // tail capture without being preempted by result_delivered = true.
            let clipped_completed_output = workspace.is_some()
                && matches!(
                    &outcome,
                    TurnOutcome::Completed { final_text } if final_text.len() > MAX_NOTICE_BYTES
                );
            if !clipped_completed_output {
                let (turn_status, raw_body) =
                    turn_status_and_body_from_outcome(&outcome, &partial, stopping_or_closed);
                let last_assistant_message = last_assistant_message_from_outcome(
                    &outcome,
                    streamed_last_assistant_text.as_deref(),
                );
                route_turn_terminal_shared(
                    shared,
                    session_id,
                    runtime_gen,
                    &prompt_id,
                    turn_status,
                    raw_body,
                    false,
                    last_assistant_message,
                    None,
                )
                .await;
            }
            {
                let mut st = partial_text.lock().unwrap_or_else(|p| p.into_inner());
                if st.ended_turns.len() >= 128 {
                    st.ended_turns.clear();
                }
                st.ended_turns.insert(
                    prompt_id.clone(),
                    EndedTurnCapture {
                        partial,
                        last_assistant_text: streamed_last_assistant_text,
                    },
                );
            }
            event_done.notify_waiters();
            if !emit_child_transcript(
                shared,
                stop,
                session_id,
                transcript_ev,
                source.as_ref(),
                workspace,
                presentation,
            )
            .await
            {
                return false;
            }
            if source.is_some() {
                let cmd = {
                    let live = shared
                        .live_handles
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    live.get(session_id)
                        .map(|entry| entry.session_ref.command_sender())
                };
                if let Some(cmd) = cmd {
                    let _ = cmd.send(SessionCommand::ReleaseTurn { prompt_id });
                }
            }
            true
        }
        _ if mirrored_child_event(&event) => {
            emit_child_transcript(
                shared,
                stop,
                session_id,
                event,
                source.as_ref(),
                workspace,
                presentation,
            )
            .await
        }
        _ => true,
    }
}

fn validate_committed_open_caller(
    state: &TreeState,
    caller_session_id: &str,
) -> Result<String, SubagentError> {
    ensure_open(state)?;
    let caller_node = state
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
                state.path_to_session.get(&caller_node.canonical_path),
                Some(PathEntry::Committed(sid)) if sid == caller_session_id
            ))
    {
        return Err(SubagentError::Runtime(
            "caller agent is not committed yet".into(),
        ));
    }
    Ok(caller_node.canonical_path.clone())
}

fn purge_dead_child_runtime(shared: &Arc<SharedTree>, session_id: &str, expected_gen: u64) {
    if session_id == shared.root_session_id {
        return;
    }
    let (matches_gen, rec, should_emit) = {
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let matches_gen = state
            .runtimes_by_session
            .get(session_id)
            .is_some_and(|rt| rt.runtime_gen == expected_gen && !rt.stopping);
        if !matches_gen {
            (false, None, false)
        } else {
            state.unload_runtime(session_id);
            if let Some(node) = state.nodes_by_session.get_mut(session_id) {
                if node.status != AgentStatus::Shutdown {
                    node.finish_segment();
                    node.status = AgentStatus::Errored;
                    if node.reload_failure.is_none() {
                        node.resumable =
                            node.session_path.is_some() && !node.uninitialized_tombstone;
                    }
                    node.updated_at = utc_now();
                    let out = (true, node_to_record(node, false).ok(), true);
                    if let Some(parent_sid) = node.parent_session_id.clone() {
                        if let Some(parent_node) = state.nodes_by_session.get(&parent_sid) {
                            parent_node.activity_log.notify_wake();
                        }
                    }
                    out
                } else {
                    (true, None, false)
                }
            } else {
                (true, None, false)
            }
        }
    };
    if matches_gen {
        let removed_handle = {
            let mut handles = shared
                .live_handles
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if handles
                .get(session_id)
                .is_some_and(|live| live.runtime_gen == expected_gen)
            {
                handles.remove(session_id).and_then(|mut live| {
                    live.event_stop.cancel();
                    if let Some(task) = live.event_task.take() {
                        task.abort();
                    }
                    live.handle.take()
                })
            } else {
                None
            }
        };
        if let Some(handle) = removed_handle {
            let (tx, rx) = tokio::sync::watch::channel(false);
            shared
                .closing_history
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(session_id.to_string(), rx);
            tokio::spawn(async move {
                let _ = handle.shutdown_history().await;
                let _ = tx.send(true);
            });
        }
    }
    if let Some(rec) = rec {
        let _ = shared.store.write_record(&rec);
    }
    if should_emit {
        emit_subagent_updated(shared, session_id);
    }
    shared.turn_settled.notify_waiters();
}

fn mark_reload_failed(shared: &Arc<SharedTree>, session_id: &str, reload_err: ReloadConfigError) {
    let rec = {
        let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        let resident = state.runtimes_by_session.contains_key(session_id);
        let Some(node) = state.nodes_by_session.get_mut(session_id) else {
            return;
        };
        if node.status == AgentStatus::Shutdown {
            return;
        }
        node.resumable = false;
        node.reload_failure = Some(reload_err);
        node.updated_at = utc_now();
        node_to_record(node, resident).ok()
    };
    if let Some(rec) = rec {
        let _ = shared.store.write_record(&rec);
    }
    emit_subagent_updated(shared, session_id);
}

fn is_direct_child_turn_result(
    state: &TreeState,
    caller_session_id: &str,
    ev: &ActivityEvent,
) -> bool {
    ev.kind == AgentMessageKind::TurnResult
        && state.is_direct_child_path(caller_session_id, &ev.sender_path)
}

fn select_wait_batch(
    state: &TreeState,
    caller_session_id: &str,
    max_seq_cap: Option<u64>,
) -> Result<Vec<ActivityEvent>, SubagentError> {
    let node = state
        .nodes_by_session
        .get(caller_session_id)
        .ok_or(SubagentError::NotFound)?;
    let mut selected = Vec::new();
    let mut winner_is_direct_turn: Option<bool> = None;
    for ev in node.activity_log.peek_unobserved() {
        if let Some(cap) = max_seq_cap {
            if ev.activity_seq > cap {
                break;
            }
        }
        let is_direct_turn = is_direct_child_turn_result(state, caller_session_id, &ev);
        match winner_is_direct_turn {
            None => {
                winner_is_direct_turn = Some(is_direct_turn);
                selected.push(ev);
            }
            Some(flag) if flag == is_direct_turn => selected.push(ev),
            Some(_) => break,
        }
    }
    Ok(selected)
}

async fn peek_wait_activity_bounded(
    shared: &Arc<SharedTree>,
    caller_session_id: &str,
    hooks: &ActiveWaitHooks,
    max_seq_cap: Option<u64>,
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
    hooks.park_before_claim(cancel, barrier_cancel).await?;
    let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
    select_wait_batch(&state, caller_session_id, max_seq_cap)
}

fn commit_wait_activity_up_to(shared: &Arc<SharedTree>, caller_session_id: &str, max_seq: u64) {
    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(node) = state.nodes_by_session.get_mut(caller_session_id) {
        node.activity_log.commit_observed_up_to(max_seq);
    }
}

fn commit_send_snapshot_and_emit(
    shared: &Arc<SharedTree>,
    target_sid: &str,
    steer_preview_seq: Option<u64>,
    persist_and_emit_update: bool,
) {
    if !persist_and_emit_update && steer_preview_seq.is_none() {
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
        if let Some(seq) = steer_preview_seq {
            node.inbox.preview_task(seq);
        }
        node.updated_at = utc_now();
        (node_to_record(node, resident).ok(), true)
    };
    if let Some(rec) = rec {
        let _ = shared.store.write_record(&rec);
    }
    if should_emit {
        emit_subagent_updated(shared, target_sid);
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
    let retired = turn_id
        .as_deref()
        .and_then(|turn| state.dropped_origin(target_sid, turn))
        == Some(message_id);
    if let Some(node) = state.nodes_by_session.get_mut(target_sid) {
        node.in_flight_delivery_count = node.in_flight_delivery_count.saturating_sub(1);
        node.in_flight_message_ids.remove(message_id);
        let early_sampled = node.sampled_before_push.remove(message_id);
        if retired {
            return;
        }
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

/// Atomically checks whether `inbox_seq` is still pending in `node.inbox` under
/// `drain_lock` + `shared.tree`. If still pending, removes it from `node.inbox` and
/// rolls back `in_flight_delivery_count`/`in_flight_message_ids`/`sampled_before_push`,
/// returning `false` (cancelled). If no longer pending, returns `true` (already delivered).
async fn try_cancel_uncommitted_idle_note(
    shared: &Arc<SharedTree>,
    target_sid: &str,
    _expected_gen: Option<u64>,
    inbox_seq: u64,
    message_id: &str,
) -> bool {
    #[cfg(test)]
    park_optional_gate(&shared.pending_check_gate).await;

    let drain_lock = {
        let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
        state
            .nodes_by_session
            .get(target_sid)
            .map(|node| Arc::clone(&node.drain_lock))
    };
    let _guard = match drain_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    let mut state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
    let Some(node) = state.nodes_by_session.get_mut(target_sid) else {
        return false;
    };
    let still_pending = node
        .inbox
        .pending_envelopes()
        .iter()
        .any(|e| e.seq == inbox_seq);
    if still_pending {
        node.in_flight_delivery_count = node.in_flight_delivery_count.saturating_sub(1);
        node.in_flight_message_ids.remove(message_id);
        node.sampled_before_push.remove(message_id);
        node.inbox.commit_delivered(&[inbox_seq]);
        false
    } else {
        true
    }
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
    let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
    rollback_handoff_locked(
        shared,
        state,
        target_sid,
        runtime_gen,
        turn_id,
        prev_status,
        prev_task_line,
    );
}

fn rollback_handoff_locked(
    shared: &Arc<SharedTree>,
    mut state: std::sync::MutexGuard<'_, TreeState>,
    target_sid: &str,
    runtime_gen: u64,
    turn_id: &str,
    prev_status: AgentStatus,
    prev_task_line: Option<String>,
) {
    if state.dropped_origin(target_sid, turn_id).is_some() {
        // Interrupt already removed the envelope and counted it. No actor
        // accepted this handoff, so settle its turn and receipt here instead.
        drop(state);
        NodeInboxDrainer::for_session(shared, target_sid.to_owned(), runtime_gen)
            .on_turn_finished_and_claim_next(turn_id, &TurnOutcome::Cancelled, false, false);
    } else {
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
    mut barrier_cancel: CancellationToken,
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
            .filter(|live| live.runtime_gen == runtime_gen || target_sid == shared.root_session_id)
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
        emit_subagent_updated(&shared, &target_sid);
        return;
    };

    let mut attempts = 0usize;
    loop {
        attempts += 1;
        // A barrier may have entered after the replacement was claimed, before this
        // task got to run. Restore the idle slot before the barrier's reopen scan.
        let (accept_tx, mut accept_rx) = oneshot::channel();
        let sent = {
            let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
            if state.admission_mode() != AdmissionMode::Open
                || shared.fence.is_closed()
                || state
                    .dropped_origin(&target_sid, &next_turn.turn_id)
                    .is_some()
            {
                rollback_handoff_locked(
                    &shared,
                    state,
                    &target_sid,
                    runtime_gen,
                    &next_turn.turn_id,
                    prev_status,
                    prev_task_line,
                );
                emit_subagent_updated(&shared, &target_sid);
                return;
            }
            target_ref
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
        };
        if sent.is_err() {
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
                emit_subagent_updated(&shared, &target_sid);
                return;
            }
            Ok(Err(_)) | Err(()) => {
                if check_cancelled_accept(&mut accept_rx).is_some() {
                    commit_send_snapshot_and_emit(&shared, &target_sid, None, true);
                    return;
                }
                let state = shared.tree.lock().unwrap_or_else(|p| p.into_inner());
                // An aborted rewind can reopen before its cancelled wake gets polled.
                // The reopen scan saw this slot occupied. Retry its unaccepted wake
                // under the new barrier token, or roll it back before that scan runs.
                if accept_wait.is_err() && state.admission_mode() == AdmissionMode::Open {
                    if let Some(reopened) =
                        shared
                            .fence
                            .check_open_and_barrier_token()
                            .ok()
                            .filter(|token| {
                                !token.is_cancelled() && !shared.shutdown_cancel.is_cancelled()
                            })
                    {
                        barrier_cancel = reopened;
                        continue;
                    }
                }
                rollback_handoff_locked(
                    &shared,
                    state,
                    &target_sid,
                    runtime_gen,
                    &next_turn.turn_id,
                    prev_status,
                    prev_task_line,
                );
                emit_subagent_updated(&shared, &target_sid);
                return;
            }
        }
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

fn ensure_open_non_root_host_target<'a>(
    state: &'a TreeState,
    expected_root_session_id: &str,
    root_session_id: &str,
    target_sid: &str,
) -> Result<&'a TreeNode, SubagentError> {
    ensure_open(state)?;
    if root_session_id != expected_root_session_id {
        return Err(SubagentError::InvalidArguments(
            "root_session_id mismatch".into(),
        ));
    }
    if target_sid == expected_root_session_id {
        return Err(SubagentError::InvalidArguments(
            "cannot target /root".into(),
        ));
    }
    let node = state
        .nodes_by_session
        .get(target_sid)
        .ok_or(SubagentError::NotFound)?;
    let committed = matches!(
        state.path_to_session.get(&node.canonical_path),
        Some(PathEntry::Committed(sid)) if sid == target_sid
    );
    if !committed || node.status == AgentStatus::PendingInit || node.uninitialized_tombstone {
        return Err(SubagentError::InvalidArguments(
            "target agent is still initializing".into(),
        ));
    }
    if node.history_only {
        return Err(SubagentError::NotResumable(
            "agent history is read-only after fork".into(),
        ));
    }
    if node.status == AgentStatus::Shutdown {
        return Err(SubagentError::NotResumable(
            "agent identity has been shut down".into(),
        ));
    }
    Ok(node)
}

fn ensure_open_non_root_host_eligible<'a>(
    state: &'a TreeState,
    expected_root_session_id: &str,
    root_session_id: &str,
    target_sid: &str,
) -> Result<&'a TreeNode, SubagentError> {
    let node = ensure_open_non_root_host_target(
        state,
        expected_root_session_id,
        root_session_id,
        target_sid,
    )?;
    validate_non_root_send_eligible(state, node)?;
    Ok(node)
}

fn validate_and_normalize_user_images(
    text: &str,
    image_spans: &mut [ImageSpan],
    accepts_images: bool,
    target_cwd: Option<&Path>,
    child_session_path: Option<&Path>,
    root_session_path: &Path,
) -> Result<(), String> {
    if text.trim().is_empty() && image_spans.is_empty() {
        return Err("message text is empty".into());
    }
    protocol::validate_image_spans(text, image_spans).map_err(|err| err.to_string())?;
    if image_spans.is_empty() {
        return Ok(());
    }
    if !accepts_images {
        return Err("target agent model does not accept images".into());
    }
    let Some(target_cwd) = target_cwd else {
        return Err("target working directory unavailable".into());
    };
    let canon_cwd = std::fs::canonicalize(target_cwd)
        .map_err(|err| format!("target working directory unavailable: {err}"))?;
    let mut allowed_roots = vec![canon_cwd];
    if let Some(child_path) = child_session_path {
        if let Ok(canon) = std::fs::canonicalize(chat::image_dir_for(child_path)) {
            allowed_roots.push(canon);
        }
    }
    if let Ok(canon) = std::fs::canonicalize(chat::image_dir_for(root_session_path)) {
        allowed_roots.push(canon);
    }
    for span in image_spans {
        match &mut span.image {
            ImageRef::Path { path } => {
                let raw = Path::new(path.as_str());
                let joined = if raw.is_absolute() {
                    raw.to_path_buf()
                } else {
                    target_cwd.join(raw)
                };
                let canon = std::fs::canonicalize(&joined)
                    .map_err(|_| format!("image file not found: {path}"))?;
                if !canon.is_file() {
                    return Err(format!("image path is not a regular file: {path}"));
                }
                if !allowed_roots.iter().any(|root| canon.starts_with(root)) {
                    return Err(format!("image path is outside target workspace: {path}"));
                }
                if raw.is_relative() {
                    *path = canon.to_string_lossy().into_owned();
                }
            }
            ImageRef::Url { url } => {
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return Err(format!("unsupported image url: {url}"));
                }
            }
        }
    }
    Ok(())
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

type CommittedTaskOwner = (
    Option<String>,
    Arc<tokio::sync::Mutex<()>>,
    Option<SessionRef>,
);

fn lookup_committed_task_owner(
    shared: &SharedTree,
    target_sid: &str,
) -> Result<CommittedTaskOwner, SubagentError> {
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
            "message exceeds {MAX_MESSAGE_BYTES} bytes"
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
    if node.history_only {
        return Err(SubagentError::NotResumable(
            "agent history is read-only after fork".into(),
        ));
    }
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

fn last_assistant_message_from_outcome(
    outcome: &TurnOutcome,
    streamed_last_assistant_text: Option<&str>,
) -> Option<String> {
    match outcome {
        // Successful samples are tracked from committed assistant items, including prior tool steps.
        TurnOutcome::Completed { .. } | TurnOutcome::Empty => None,
        TurnOutcome::Cancelled
        | TurnOutcome::Error { .. }
        | TurnOutcome::MaxTurnsReached { .. }
        | TurnOutcome::StationarityEnded
        | TurnOutcome::Steered { .. }
        | TurnOutcome::PermissionDenied
        | TurnOutcome::WaitingUser { .. }
        | TurnOutcome::RejectedInteraction { .. } => streamed_last_assistant_text
            .filter(|text| !text.is_empty())
            .map(str::to_string),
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
                CANCELLED_BODY.to_string()
            } else {
                partial.to_string()
            };
            (AgentTurnStatus::Interrupted, Some(body))
        }
        TurnOutcome::Error { message } if message == SHUTDOWN_TURN_ERROR && stopping_or_closed => {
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
        TurnOutcome::PermissionDenied => (
            AgentTurnStatus::Interrupted,
            Some("permission denied".to_string()),
        ),
        TurnOutcome::WaitingUser { message, .. }
        | TurnOutcome::RejectedInteraction { message, .. } => {
            (AgentTurnStatus::Interrupted, Some(message.clone()))
        }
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

fn node_to_record(node: &mut TreeNode, resident: bool) -> Result<AgentRecord, SubagentError> {
    let parent_session_id = node.parent_session_id.clone().ok_or_else(|| {
        SubagentError::Persistence("cannot persist root node as AgentRecord".into())
    })?;
    let creation_config = node.creation_config.clone().ok_or_else(|| {
        SubagentError::Persistence("missing creation_config on child node".into())
    })?;
    node.persist_seq = node.persist_seq.saturating_add(1);
    let snapshot = node.to_snapshot(resident, None, false);
    Ok(AgentRecord {
        history_only: node.history_only,
        version: AGENT_RECORD_VERSION,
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
        last_turn_full_message: node.last_turn_full_message.clone(),
        last_turn_background_report: node.current_background_report().cloned(),
        last_turn_full_truncated: node.last_turn_full_truncated,
    })
}

fn node_to_record_readonly(node: &TreeNode, resident: bool) -> Result<AgentRecord, SubagentError> {
    let parent_session_id = node.parent_session_id.clone().ok_or_else(|| {
        SubagentError::Persistence("cannot persist root node as AgentRecord".into())
    })?;
    let creation_config = node.creation_config.clone().ok_or_else(|| {
        SubagentError::Persistence("missing creation_config on child node".into())
    })?;
    Ok(AgentRecord {
        history_only: node.history_only,
        version: AGENT_RECORD_VERSION,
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
        snapshot: node.to_snapshot(resident, None, false),
        created_at: node.created_at.clone(),
        updated_at: node.updated_at.clone(),
        last_used_seq: node.last_used_seq,
        persist_seq: node.persist_seq,
        uninitialized_tombstone: node.uninitialized_tombstone,
        last_turn_full_message: node.last_turn_full_message.clone(),
        last_turn_background_report: node.current_background_report().cloned(),
        last_turn_full_truncated: node.last_turn_full_truncated,
    })
}

fn targeted_association(
    shared: &SharedTree,
    parent: &Path,
    id: &str,
    minimal: bool,
    budget: Arc<protocol::ContentBudget>,
) -> Result<tools::SubagentAssociations, SubagentError> {
    if !super::store::valid_session_id(id) {
        return Err(SubagentError::NotFound);
    }
    let root = shared.root_ref.session_path();
    if parent != root
        && !parent.starts_with(child_history_dir(root).map_err(SubagentError::Persistence)?)
    {
        return Err(SubagentError::NotFound);
    }
    let mut reservations = Vec::new();
    let record = if parent == root {
        let state = shared.tree.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(node) = state.nodes_by_session.get(id).filter(|n| !n.is_root()) {
            let runtime = state.runtimes_by_session.get(id);
            let resident = runtime.is_some();
            let live_turn = runtime.and_then(|rt| rt.active_turn_id.clone());
            let waiting_for_approval =
                runtime.is_some_and(|rt| rt.permission_waiting_count.load(Ordering::SeqCst) > 0);
            let mut snapshot = node
                .to_snapshot(resident, live_turn.clone(), waiting_for_approval)
                .clone_for_projection(minimal);
            if let Some(turn_id) = live_turn {
                snapshot.last_turn_id = Some(turn_id);
            }
            let parent_sid = node
                .parent_session_id
                .clone()
                .unwrap_or_else(|| node.root_session_id.clone());
            let bytes = snapshot.projection_bytes(minimal) + parent_sid.len();
            reservations.push(
                budget
                    .try_reserve(0, bytes)
                    .map_err(|e| SubagentError::Runtime(e.to_string()))?,
            );
            Some(super::live_metadata::LiveRecord {
                version: AGENT_RECORD_VERSION,
                root_session_id: node.root_session_id.clone(),
                parent_session_id: parent_sid,
                history_only: node.history_only,
                snapshot,
            })
        } else {
            None
        }
    } else {
        None
    };
    let record = match record {
        Some(record) => record,
        None => {
            let dir = child_history_dir(parent).map_err(SubagentError::Persistence)?;
            for path in [dir.parent().ok_or(SubagentError::NotFound)?, dir.as_path()] {
                let metadata =
                    std::fs::symlink_metadata(path).map_err(|_| SubagentError::NotFound)?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return Err(SubagentError::NotFound);
                }
            }
            let (record, hold) =
                super::live_metadata::read(&dir.join(format!("{id}.meta.json")), minimal, &budget)
                    .map_err(SubagentError::Persistence)?;
            reservations.push(hold);
            record
        }
    };
    let parent_stem = parent.file_stem().and_then(|s| s.to_str());
    if record.version != AGENT_RECORD_VERSION
        || record.snapshot.session_id != id
        || (parent_stem != Some(record.parent_session_id.as_str())
            && parent_stem != Some(record.root_session_id.as_str()))
    {
        return Err(SubagentError::NotFound);
    }
    let bytes = std::mem::size_of::<tools::SubagentAssociation>()
        + id.len()
        + parent.as_os_str().len()
        + record
            .snapshot
            .session_path
            .as_ref()
            .map_or(0, |p| p.len().saturating_mul(2));
    reservations.push(
        budget
            .try_reserve(0, bytes)
            .map_err(|e| SubagentError::Runtime(e.to_string()))?,
    );
    let history_path = record
        .snapshot
        .session_path
        .as_deref()
        .map(|path| checked_child_snapshot_path(parent, path))
        .transpose()
        .map_err(SubagentError::Persistence)?;
    let native_id = history_path
        .as_ref()
        .and_then(|p| p.file_stem())
        .and_then(|s| s.to_str())
        .map(str::to_owned);
    let (cancellable, active_turn_id) = if parent == root {
        let state = shared.tree.lock().unwrap_or_else(|e| e.into_inner());
        let rt = state.runtimes_by_session.get(id);
        let active = rt.and_then(|r| r.active_turn_id.clone());
        if let Some(ref turn_id) = active {
            reservations.push(
                budget
                    .try_reserve(0, turn_id.len())
                    .map_err(|e| SubagentError::Runtime(e.to_string()))?,
            );
        }
        let cancellable = !record.history_only
            && rt.is_some_and(|r| !r.stopping && !r.stop_failed)
            && active.is_some();
        (cancellable, active)
    } else {
        (false, None)
    };
    Ok(tools::SubagentAssociations {
        entries: vec![tools::SubagentAssociation {
            parent_history_path: parent.to_path_buf(),
            parent_native_id: record.parent_session_id,
            agent_id: id.to_owned(),
            native_id,
            history_path,
            history_only: record.history_only,
            cancellable,
            active_turn_id,
            snapshot: record.snapshot,
        }],
        reservations,
    })
}

fn read_association_transcript(
    shared: &SharedTree,
    a: &tools::SubagentAssociation,
    budget: &Arc<protocol::ContentBudget>,
    selected_id: Option<&str>,
) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
    let path = a.history_path.as_ref().ok_or(SubagentError::NotFound)?;
    let checked = super::store::checked_transcript_path_in_store(shared.store.directory(), path)?;
    if selected_id.is_some() {
        let directory =
            child_history_dir(&a.parent_history_path).map_err(SubagentError::Persistence)?;
        if checked.parent() != Some(directory.as_path()) {
            return Err(SubagentError::NotFound);
        }
    }
    let (records, _holds) =
        read_fork_records(&a.parent_history_path, &Some(budget.clone()), selected_id)
            .map_err(SubagentError::Persistence)?;
    let record = records.get(&a.agent_id).ok_or(SubagentError::NotFound)?;
    if checked_child_path(&a.parent_history_path, record).map_err(SubagentError::Persistence)?
        != checked
    {
        return Err(SubagentError::NotFound);
    }
    let (bytes, guard) =
        chat::SessionTransactions::read_owned_file_reserved(&checked, Some(budget))
            .map_err(|e| SubagentError::Persistence(e.to_string()))?;
    let items = read_transcript(std::io::BufReader::new(std::io::Cursor::new(bytes)))?;
    Ok((items, guard.ok_or_else(transcript_unavailable)?))
}

struct ForkRecord {
    record: AgentRecord,
    raw: serde_json::Value,
}
fn fork_metadata(
    parent: &Path,
    record: AgentRecord,
) -> Result<Box<dyn protocol::ForkMetadata>, String> {
    let path = child_history_dir(parent)?.join(format!("{}.meta.json", record.session_id));
    let raw = match chat::SessionTransactions::read_owned_file(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string())?,
        Err(chat::ChatError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            serde_json::Value::Null
        }
        Err(error) => return Err(error.to_string()),
    };
    Ok(Box::new(ForkRecord { record, raw }))
}
impl protocol::ForkMetadata for ForkRecord {
    fn submission_id(&self) -> Option<&str> {
        self.record.last_turn_id.as_deref()
    }
    fn remap(
        &self,
        agent: &str,
        parent: &str,
        path: Option<&Path>,
        turns: &BTreeMap<String, String>,
    ) -> serde_json::Value {
        fn overlay(raw: &mut serde_json::Value, known: serde_json::Value) {
            match (raw, known) {
                (serde_json::Value::Object(raw), serde_json::Value::Object(known)) => {
                    for (key, value) in known {
                        overlay(raw.entry(key).or_insert(serde_json::Value::Null), value);
                    }
                }
                (raw, known) => *raw = known,
            }
        }
        let mut raw = self.raw.clone();
        overlay(
            &mut raw,
            protocol::ForkMetadata::remap(&self.record, agent, parent, path, turns),
        );
        raw
    }
}
impl protocol::ForkMetadata for AgentRecord {
    fn submission_id(&self) -> Option<&str> {
        self.last_turn_id.as_deref()
    }
    fn remap(
        &self,
        agent: &str,
        parent_native: &str,
        path: Option<&Path>,
        turns: &BTreeMap<String, String>,
    ) -> serde_json::Value {
        let mut record = self.clone();
        record.history_only = true;
        if let Some(id) = &mut record.last_turn_id {
            if let Some(mapped) = turns.get(id) {
                *id = mapped.clone();
            }
        }
        if let Some(id) = &mut record.snapshot.last_turn_id {
            if let Some(mapped) = turns.get(id) {
                *id = mapped.clone();
            }
        }
        record.root_session_id = parent_native.into();
        record.parent_session_id = parent_native.into();
        record.session_id = agent.into();
        record.snapshot.root_session_id = parent_native.into();
        record.snapshot.parent_session_id = parent_native.into();
        record.snapshot.session_id = agent.into();
        record.snapshot.session_path = path.map(|path| path.to_string_lossy().into_owned());
        record.resumable = false;
        record.snapshot.resident = false;
        record.snapshot.resumable = false;
        record.snapshot.activity_name = None;
        record.snapshot.activity_summary = None;
        if matches!(
            record.status,
            AgentStatus::PendingInit | AgentStatus::Running
        ) {
            record.status = AgentStatus::Interrupted;
        }
        if matches!(
            record.snapshot.status,
            AgentStatus::PendingInit | AgentStatus::Running
        ) {
            record.snapshot.status = AgentStatus::Interrupted;
        }
        serde_json::to_value(record).expect("serializable child history")
    }
}
fn child_history_dir(path: &Path) -> Result<PathBuf, String> {
    Ok(path
        .parent()
        .ok_or_else(|| "missing history parent".to_string())?
        .join("subagents")
        .join(
            path.file_stem()
                .ok_or_else(|| "missing native id".to_string())?,
        ))
}
fn read_fork_records(
    path: &Path,
    budget: &Option<Arc<protocol::ContentBudget>>,
    selected_id: Option<&str>,
) -> Result<
    (
        BTreeMap<String, AgentRecord>,
        Vec<protocol::ContentReservation>,
    ),
    String,
> {
    let dir = child_history_dir(path)?;
    if std::fs::symlink_metadata(dir.parent().unwrap())
        .is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir())
    {
        return Err("unsafe child container".into());
    }
    let parent = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "invalid parent identity".to_string())?;
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((BTreeMap::new(), Vec::new()))
        }
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        _ => return Err("unsafe child history directory".into()),
    }
    let mut records = BTreeMap::new();
    let mut holds = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.ends_with(".jsonl.meta.json") {
            continue;
        }
        let Some(id) = name
            .strip_suffix(".meta.json")
            .filter(|id| super::store::valid_session_id(id))
        else {
            continue;
        };
        if selected_id.is_some_and(|selected| selected != id) {
            continue;
        }
        let (bytes, guard) =
            chat::SessionTransactions::read_owned_file_reserved(&entry.path(), budget.as_ref())
                .map_err(|e| e.to_string())?;
        if let Some(guard) = guard {
            holds.push(guard);
        }
        let record: AgentRecord =
            serde_json::from_slice(&bytes).map_err(|_| "invalid child metadata".to_string())?;
        if record.version != AGENT_RECORD_VERSION
            || record.session_id != id
            || (record.parent_session_id != parent && record.root_session_id != parent)
        {
            return Err("child ownership mismatch".into());
        }
        records.insert(id.into(), record);
    }
    Ok((records, holds))
}
fn checked_child_path(parent: &Path, record: &AgentRecord) -> Result<PathBuf, String> {
    checked_child_snapshot_path(
        parent,
        record
            .snapshot
            .session_path
            .as_deref()
            .ok_or_else(|| "child has no committed history".to_owned())?,
    )
}
fn checked_child_snapshot_path(parent: &Path, path: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(path);
    let directory = child_history_dir(parent)?;
    if path.parent() != Some(directory.as_path())
        || path.extension().is_none_or(|s| s != "jsonl")
        || path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_none_or(|s| uuid::Uuid::parse_str(s).is_err())
    {
        return Err("child history ownership mismatch".into());
    }
    let meta = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err("unsafe child history".into());
    }
    Ok(path)
}
fn build_fork_subtree<'a>(
    storage_root_path: &'a Path,
    parent_sid: &'a str,
    all_records: &'a BTreeMap<String, AgentRecord>,
    owners: &'a BTreeMap<String, crate::fork::ForkHandle>,
    budget: Option<Arc<protocol::ContentBudget>>,
    tree: &'a mut protocol::ForkTree,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
    Box::pin(async move {
        for (id, record) in all_records {
            if record.parent_session_id != parent_sid {
                continue;
            }
            if record.snapshot.session_path.is_none() {
                tree.interrupted.push(protocol::ForkInterrupted {
                    agent_id: id.clone(),
                    parent_native_id: record.parent_session_id.clone(),
                    metadata: fork_metadata(storage_root_path, record.clone())?,
                });
                continue;
            }
            let child = checked_child_path(storage_root_path, record)?;
            let mut descendants = protocol::ForkTree::default();
            let history = if let Some(owner) = owners.get(id) {
                let (h, mut sub) = owner.freeze(budget.clone()).await?;
                build_fork_subtree(
                    storage_root_path,
                    id,
                    all_records,
                    owners,
                    budget.clone(),
                    &mut sub,
                )
                .await?;
                if sub.children.is_empty() && sub.interrupted.is_empty() {
                    let nested = freeze_disk_tree(&child, budget.clone()).await?;
                    if !nested.children.is_empty() || !nested.interrupted.is_empty() {
                        sub = nested;
                    }
                }
                descendants = sub;
                h
            } else {
                let h = chat::SessionTransactions::freeze_disk_history(&child, budget.clone())
                    .map_err(|e| e.to_string())?;
                build_fork_subtree(
                    storage_root_path,
                    id,
                    all_records,
                    owners,
                    budget.clone(),
                    &mut descendants,
                )
                .await?;
                if descendants.children.is_empty() && descendants.interrupted.is_empty() {
                    let nested = freeze_disk_tree(&child, budget.clone()).await?;
                    if !nested.children.is_empty() || !nested.interrupted.is_empty() {
                        descendants = nested;
                    }
                }
                h
            };
            tree.children.push(protocol::ForkChild {
                agent_id: id.clone(),
                parent_native_id: record.parent_session_id.clone(),
                history,
                descendants,
                metadata: fork_metadata(storage_root_path, record.clone())?,
            });
        }
        Ok(())
    })
}
pub(crate) fn freeze_disk_tree(
    path: &Path,
    budget: Option<Arc<protocol::ContentBudget>>,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<protocol::ForkTree, String>> + Send + '_>,
> {
    Box::pin(async move {
        let (records, metadata_holds) = read_fork_records(path, &budget, None)?;
        let mut tree = protocol::ForkTree::default();
        tree.holds.push(Box::new(metadata_holds));
        let parent_sid = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| "invalid parent identity".to_string())?;
        let owners = BTreeMap::new();
        build_fork_subtree(path, parent_sid, &records, &owners, budget, &mut tree).await?;
        Ok(tree)
    })
}
