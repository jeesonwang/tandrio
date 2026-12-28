pub(crate) type HistoryCommit =
    Box<dyn FnOnce(&std::path::Path, &std::path::Path) -> crate::ChatResult<()> + Send + Sync>;

use std::collections::BTreeSet;
use std::path::PathBuf;

use protocol::{
    AgentMessagePayload, AgentMessageReceipt, BackgroundTaskNoticeDraft,
    BackgroundTaskNoticeReceipt, ClientMessageMeta, ConversationItem, ProviderScope,
    RequestPayload, RouteItem, TokenUsage, ToolSpec, UserItem,
};
use tokio::sync::oneshot;

use crate::client_content::{PreparedContent, PromptAccepted, PromptInsertError};
use crate::usage::TokenLedger;
use crate::{
    CacheLineage, ChatResult, CommittedCompaction, CompactCommitBudget, CompactSnapshot,
    PendingTaskCacheKey, RequestAnchor,
};

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub request: RequestPayload,
    pub ledger: TokenLedger,
    pub anchor: RequestAnchor,
    pub live_rows: LiveRequestRows,
    pub observed_tool_search_rows: ObservedResultRows,
}

#[derive(Clone, Default)]
pub struct ObservedResultRows(Option<std::sync::Arc<ObservedResultRowStorage>>);

impl std::fmt::Debug for ObservedResultRows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_slice().fmt(f)
    }
}

struct ObservedResultRowStorage {
    rows: Vec<usize>,
    _claim: Option<protocol::ContentReservation>,
}

fn mapped(map: &[Option<usize>], row: usize) -> ChatResult<Option<usize>> {
    map.get(row)
        .copied()
        .ok_or(crate::ChatError::PreconditionRejected)
}

impl ObservedResultRows {
    pub fn remap(
        &self,
        map: &[Option<usize>],
        budget: Option<&std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<Self> {
        let mut rows = Vec::new();
        for &row in self.as_slice() {
            if let Some(new) = mapped(map, row)? {
                rows.push(new);
            }
        }
        rows.sort_unstable();
        Self::collect(rows, budget)
    }

    pub(crate) fn collect(
        rows: Vec<usize>,
        budget: Option<&std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<Self> {
        if rows.is_empty() {
            return Ok(Self::default());
        }
        let bytes = rows
            .capacity()
            .saturating_mul(std::mem::size_of::<usize>())
            .saturating_add(
                std::mem::size_of::<ObservedResultRowStorage>() + 2 * std::mem::size_of::<usize>(),
            );
        let claim = budget
            .map(|budget| budget.try_reserve(0, bytes))
            .transpose()
            .map_err(|_| crate::ChatError::ContentBudgetExceeded)?;
        Ok(Self(Some(std::sync::Arc::new(ObservedResultRowStorage {
            rows,
            _claim: claim,
        }))))
    }

    pub fn as_slice(&self) -> &[usize] {
        self.0.as_ref().map_or(&[], |storage| &storage.rows)
    }
}

#[derive(Clone, Default)]
pub struct LiveRequestRows(Option<std::sync::Arc<LiveRequestRowStorage>>);

impl std::fmt::Debug for LiveRequestRows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_slice().fmt(f)
    }
}

struct LiveRequestRowStorage {
    rows: Vec<(usize, crate::LiveRequestRow)>,
    _claim: Option<protocol::ContentReservation>,
}

impl LiveRequestRows {
    pub fn remap(
        &self,
        map: &[Option<usize>],
        budget: Option<&std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<Self> {
        let mut rows = Vec::new();
        for (row, marker) in self.as_slice() {
            let Some(new) = mapped(map, *row)? else {
                continue;
            };
            let mut marker = marker.clone();
            if let crate::LiveRequestRow::RepeatedRead { source_row, .. } = &mut marker {
                *source_row = mapped(map, *source_row)?
                    .filter(|source| *source < new)
                    .ok_or(crate::ChatError::PreconditionRejected)?;
            }
            rows.push((new, marker));
        }
        rows.sort_by_key(|r| r.0);
        Self::collect(rows.into_iter(), budget)
    }

    pub(crate) fn collect(
        rows: impl Iterator<Item = (usize, crate::LiveRequestRow)> + Clone,
        budget: Option<&std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<Self> {
        let n = rows.clone().count();
        if n == 0 {
            return Ok(Self::default());
        }
        let bytes = n
            .saturating_mul(std::mem::size_of::<(usize, crate::LiveRequestRow)>())
            .saturating_add(
                std::mem::size_of::<LiveRequestRowStorage>() + 2 * std::mem::size_of::<usize>(),
            );
        let claim = budget
            .map(|budget| budget.try_reserve(0, bytes))
            .transpose()
            .map_err(|_| crate::ChatError::ContentBudgetExceeded)?;
        let mut selected = Vec::with_capacity(n);
        selected.extend(rows);
        Ok(Self(Some(std::sync::Arc::new(LiveRequestRowStorage {
            rows: selected,
            _claim: claim,
        }))))
    }

    pub fn as_slice(&self) -> &[(usize, crate::LiveRequestRow)] {
        self.0.as_ref().map_or(&[], |storage| &storage.rows)
    }
}

#[derive(Debug, Clone)]
pub struct RewindPrepareInfo {
    pub observations: crate::usage::ObservationBook,
    pub conversation_tmp: PathBuf,
    pub meta_tmp: PathBuf,
    pub history_tmp: PathBuf,
}

type FrozenHistory = (
    Vec<ConversationItem>,
    Vec<Vec<u8>>,
    Vec<protocol::ContentReservation>,
);

pub(crate) enum ChatCommand {
    ToolWait {
        token: u64,
        start: Option<(crate::tool_wait::WaitCall, bool, crate::ToolWait)>,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    FreezeForFork {
        budget: Option<std::sync::Arc<protocol::ContentBudget>>,
        release: oneshot::Receiver<()>,
        reply: oneshot::Sender<ChatResult<FrozenHistory>>,
    },
    PrepareDelete {
        reply: oneshot::Sender<ChatResult<crate::DeleteGuard>>,
    },
    ReplayAllocationBound {
        limit: usize,
        reply: oneshot::Sender<usize>,
    },
    ClientSequence {
        reply: oneshot::Sender<u64>,
    },
    ForkSession {
        children: protocol::ForkTree,
        transactions: crate::SessionTransactions,
        target: crate::SessionDescriptor,
        creation_source: Option<protocol::SessionCreationSource>,
        reply: oneshot::Sender<ChatResult<crate::ForkedSession>>,
    },
    CloseWriter {
        reply: oneshot::Sender<ChatResult<()>>,
    },
    ResumeNativeAppend {
        request: std::sync::Arc<tokio::sync::Mutex<crate::native_append::NativeAppendState>>,
        reply: oneshot::Sender<crate::NativeAppendResult>,
    },
    Push {
        item: ConversationItem,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    PushToolResultWithBinding {
        item: protocol::ToolResultItem,
        binding: Option<crate::ToolResultBinding>,
        mark_live: bool,
        reply: oneshot::Sender<ChatResult<bool>>,
    },
    AppendRoute {
        item: RouteItem,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    PrepareRouteUsage {
        item: Option<RouteItem>,
        decision: oneshot::Receiver<()>,
        snapshot: oneshot::Sender<ChatResult<(crate::HistorySnapshot, TokenLedger)>>,
        committed: oneshot::Sender<ChatResult<()>>,
    },
    PushBatch {
        commit: Option<HistoryCommit>,
        items: Vec<ConversationItem>,
        steer_reads: Vec<crate::AttachedFileRead>,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    BindForkBoundary {
        boundary: crate::compact::ForkBoundary,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    BuildRequest {
        tools: Vec<ToolSpec>,
        provider_scope: ProviderScope,
        extension_context: String,
        budget: Option<std::sync::Arc<protocol::ContentBudget>>,
        reply: oneshot::Sender<ChatResult<ChatRequest>>,
    },
    Items {
        reply: oneshot::Sender<ChatResult<crate::HistorySnapshot>>,
    },
    TaskHistory {
        reply: oneshot::Sender<ChatResult<(crate::HistorySnapshot, crate::usage::ObservationBook)>>,
    },
    RewindHistory {
        reply: oneshot::Sender<ChatResult<crate::HistorySnapshot>>,
    },
    WorkingReplayBundle {
        visible_only: bool,
        reply: oneshot::Sender<
            ChatResult<(crate::ReplayHistoryBundle, std::collections::BTreeSet<u64>)>,
        >,
    },
    ArchivedReplayBundle {
        reply: oneshot::Sender<ChatResult<Option<crate::ReplayHistoryBundle>>>,
    },
    ReplayHistoryBundle {
        reply: oneshot::Sender<ChatResult<crate::ReplayHistoryBundle>>,
    },
    CaptureRewindHistory {
        live: Vec<ConversationItem>,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    Delete {
        reply: oneshot::Sender<ChatResult<()>>,
    },
    /// Consume pending question controls against the actor-owned current history.
    ConsumeWaitingQuestions {
        precondition: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
        admit: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
        commit: Option<HistoryCommit>,
        reply: oneshot::Sender<ChatResult<Option<u64>>>,
    },
    Replace {
        items: crate::history_items::HistoryItems,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    UpdateSystemPrompt {
        system_prompt: String,
        reply: oneshot::Sender<ChatResult<bool>>,
    },
    DiscardUnacceptedPrompt {
        prompt_index: u64,
        previous_items: crate::history_items::HistoryItems,
        previous_ledger: TokenLedger,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    RecordUsage {
        usage: TokenUsage,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    CacheLineage {
        reply: oneshot::Sender<ChatResult<CacheLineage>>,
    },
    InitCacheLineage {
        inherited: CacheLineage,
        candidate: Option<PendingTaskCacheKey>,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    AttachPendingTaskCacheKey {
        candidate: PendingTaskCacheKey,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    ResolveCacheLineage {
        shared: bool,
        promote: bool,
        reply: oneshot::Sender<ChatResult<Option<String>>>,
    },
    UsageSnapshot {
        reply: oneshot::Sender<ChatResult<TokenLedger>>,
    },
    ReseedAfterCompaction {
        items: Vec<ConversationItem>,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    ReseedForRewind {
        items: Vec<ConversationItem>,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    ReservePromptIndex {
        reply: oneshot::Sender<ChatResult<u64>>,
    },
    PrepareRewind {
        task_origins: Vec<(String, String)>,
        items: Vec<ConversationItem>,
        txn_id: String,
        reply: oneshot::Sender<ChatResult<RewindPrepareInfo>>,
    },
    CommitRewind {
        txn_id: String,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    AbortRewind {
        txn_id: String,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    RestoreAfterRewindRollback {
        reply: oneshot::Sender<ChatResult<()>>,
    },
    RecordObservation {
        batch: tools::ObservationBatch,
        lookup_only: bool,
        #[cfg(any(test, feature = "test-support"))]
        gate: Option<oneshot::Receiver<bool>>,
        reply: oneshot::Sender<ChatResult<tools::SubmissionAnchor>>,
    },
    LookupBackgroundTaskNotice {
        delivery_id: String,
        task_ids: Vec<String>,
        reply: oneshot::Sender<ChatResult<Option<u64>>>,
    },
    AppendBackgroundTaskNotice {
        notice: BackgroundTaskNoticeDraft,
        reply: oneshot::Sender<ChatResult<BackgroundTaskNoticeReceipt>>,
    },
    InspectResult {
        draft: Box<protocol::AgentMessageDraft>,
        reply: oneshot::Sender<ChatResult<crate::usage::ResultInspection>>,
    },
    PendingResults {
        reply: oneshot::Sender<ChatResult<Vec<protocol::AgentMessageItem>>>,
    },
    ObserveResults {
        receipts: Vec<protocol::ResultReceipt>,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    AppendAgentMessage {
        message: AgentMessagePayload,
        reply: oneshot::Sender<ChatResult<AgentMessageReceipt>>,
    },
    SnapshotForCompact {
        reply: oneshot::Sender<ChatResult<CompactSnapshot>>,
    },
    CommitCompact {
        snapshot: CompactSnapshot,
        candidate: Vec<ConversationItem>,
        budget: CompactCommitBudget,
        reply: oneshot::Sender<ChatResult<CommittedCompaction>>,
    },
    CommitSample {
        anchor: RequestAnchor,
        deferred_overflow: Option<crate::usage::DeferredOverflow>,
        response_items: Vec<ConversationItem>,
        usage: TokenUsage,
        extension_context: String,
        display_content: Option<protocol::ContentReservation>,
        tool_batch_request: Option<crate::SampleToolBatch>,
        reply: oneshot::Sender<ChatResult<crate::CommittedSample>>,
    },
    AppendClientUser {
        item: Box<UserItem>,
        allocation_hold: Option<protocol::ContentReservation>,
        prepared: PreparedContent,
        meta: ClientMessageMeta,
        reply: oneshot::Sender<Result<PromptAccepted, PromptInsertError>>,
    },
    SealUncertainReceipt {
        reply: oneshot::Sender<Result<(), PromptInsertError>>,
    },
    RecordTurnOutcome {
        prompt_id: String,
        outcome: crate::LastTurn,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    AssociatePrompt {
        prompt_id: String,
        prompt_index: u64,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    PromptIndexForTurn {
        prompt_id: String,
        epoch: u64,
        reply: oneshot::Sender<ChatResult<Option<u64>>>,
    },
    ExcludeTurn {
        prompt_id: String,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    HistoryEpoch {
        reply: oneshot::Sender<ChatResult<u64>>,
    },
    ModelContextItems {
        reply: oneshot::Sender<ChatResult<crate::HistorySnapshot>>,
    },
    ModelContextAndUsage {
        reply: oneshot::Sender<ChatResult<(crate::HistorySnapshot, TokenLedger)>>,
    },
    ExcludedPromptIndexes {
        reply: oneshot::Sender<ChatResult<BTreeSet<u64>>>,
    },
    PushAutoTitleIfUnset {
        title: String,
        expected_meta_count: usize,
        expected_history_epoch: u64,
        reply: oneshot::Sender<ChatResult<bool>>,
    },
    AutoTitleContext {
        max_messages: usize,
        reply: oneshot::Sender<ChatResult<Option<crate::AutoTitleContext>>>,
    },
}
