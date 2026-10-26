use std::collections::BTreeSet;
use std::path::PathBuf;

use protocol::{
    ClientMessageMeta, ConversationItem, ConversationRequest, ProviderScope, RouteItem,
    SubagentNoticeDraft, SubagentNoticeReceipt, TokenUsage, ToolSpec, UserItem,
};
use tokio::sync::oneshot;

use crate::client_content::{PreparedContent, PromptAccepted, PromptInsertError};
use crate::usage::TokenLedger;
use crate::{ChatResult, CommittedCompaction, CompactCommitBudget, CompactSnapshot, RequestAnchor};

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub request: ConversationRequest,
    pub ledger: TokenLedger,
    pub anchor: RequestAnchor,
}

#[derive(Debug, Clone)]
pub struct RewindPrepareInfo {
    pub conversation_tmp: PathBuf,
    pub meta_tmp: PathBuf,
    pub history_tmp: PathBuf,
}

pub(crate) enum ChatCommand {
    FreezeForFork {
        budget: Option<std::sync::Arc<protocol::ContentBudget>>,
        release: oneshot::Receiver<()>,
        reply: oneshot::Sender<
            ChatResult<(
                Vec<ConversationItem>,
                Vec<Vec<u8>>,
                Vec<protocol::ContentReservation>,
            )>,
        >,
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
    AppendRoute {
        item: RouteItem,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    PushBatch {
        items: Vec<ConversationItem>,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    BuildRequest {
        tools: Vec<ToolSpec>,
        provider_scope: ProviderScope,
        extension_context: String,
        reply: oneshot::Sender<ChatResult<ChatRequest>>,
    },
    Items {
        reply: oneshot::Sender<ChatResult<Vec<ConversationItem>>>,
    },
    ItemsOwned {
        reply: oneshot::Sender<ChatResult<crate::HistorySnapshot>>,
    },
    RewindHistory {
        reply: oneshot::Sender<ChatResult<Vec<ConversationItem>>>,
    },
    CaptureRewindHistory {
        live: Vec<ConversationItem>,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    Delete {
        reply: oneshot::Sender<ChatResult<()>>,
    },
    Replace {
        items: Vec<ConversationItem>,
        /// Compact installs the last route still on the actor, including ones
        /// appended while the summary was running.
        keep_last_route: bool,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    DiscardUnacceptedPrompt {
        prompt_index: u64,
        previous_items: Vec<ConversationItem>,
        previous_ledger: TokenLedger,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    RecordUsage {
        usage: TokenUsage,
        reply: oneshot::Sender<ChatResult<()>>,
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
        items: Vec<ConversationItem>,
        ledger: TokenLedger,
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
    AppendSubagentNotice {
        notice: SubagentNoticeDraft,
        reply: oneshot::Sender<ChatResult<SubagentNoticeReceipt>>,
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
        response_items: Vec<ConversationItem>,
        usage: TokenUsage,
        extension_context: String,
        display_content: Option<protocol::ContentReservation>,
        reply: oneshot::Sender<ChatResult<u64>>,
    },
    AppendClientUser {
        item: UserItem,
        prepared: PreparedContent,
        meta: ClientMessageMeta,
        reply: oneshot::Sender<Result<PromptAccepted, PromptInsertError>>,
    },
    SealUncertainReceipt {
        reply: oneshot::Sender<Result<(), PromptInsertError>>,
    },
    AssociatePrompt {
        prompt_id: String,
        prompt_index: u64,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    ExcludeTurn {
        prompt_id: String,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    HistoryEpoch {
        reply: oneshot::Sender<ChatResult<u64>>,
    },
    ModelContextItems {
        reply: oneshot::Sender<ChatResult<Vec<ConversationItem>>>,
    },
    ExcludedPromptIndexes {
        reply: oneshot::Sender<ChatResult<BTreeSet<u64>>>,
    },
}
