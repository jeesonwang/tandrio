mod actor;
mod catalog;
mod changes;
mod client_content;
mod commands;
mod compact;
mod handle;
mod history_items;
pub mod identity_batch;
mod projection_identity;
pub use history_items::{
    native_history_growth_bytes, HistoryReplacement, HistorySnapshot, OwnedHistory,
};
pub use identity_batch::{
    batch_assistant_indices, format_v4_tool_display_id, observed_call_triples, CommittedSample,
    ForkToolHistory, IdentityWatermark, ReplayHistoryBundle, SampleToolBatch, ToolBatchCallEntry,
    ToolBatchMode, ToolBatchRecord, ToolBatchRequest, ToolResultBinding, ToolResultSource,
    IDENTITY_WATERMARK_VERSION, TOOL_BATCH_IDENTITY_VERSION, TOOL_RESULT_BINDING_VERSION,
};
mod images;
mod lease;
mod model_context;
mod native_append;
mod persist;
mod projection;
mod readonly_results;
pub mod rewind;
mod rewind_txn;
mod session_id;
mod session_preview;
mod session_transactions;
mod tool_wait;
pub use tool_wait::{StreamedToolIds, ToolWait};
pub mod usage;

pub use actor::PendingTaskCacheKey;
pub use catalog::{
    read_manifest_parent_session_id, session_activity_timestamp, session_manifest_path,
    set_manifest_parent_session_id, write_session_manifest, CatalogPage, CatalogSnapshot,
    SessionCatalog, SessionDescriptor, CATALOG_PAGE_SIZE,
};
pub use changes::{
    changes_lock_path, changes_path_for, read_changes_bytes, with_changes_lock,
    write_changes_bytes_atomic,
};
#[cfg(any(test, feature = "test-support"))]
pub use client_content::fault as client_insert_fault;
pub use client_content::{
    ClientContentStore, PreparedContent, PromptAccepted, PromptInsertError, StagedContent,
};
pub use compact::{
    assemble_compacted_history, assemble_compacted_history_with, drop_extra_compaction_reminders,
    drop_working_tail, fit_conversation_to_budget, fit_skeleton_working_tail, is_compactable,
    is_fork_boundary_reminder, last_turn_anchor_index, last_user_index, merge_rewind_history,
    overlay_live_envelope, prepare_compact_history, prepare_compact_history_excluding,
    prepare_lossy_history, select_working_tail, select_working_tail_from, CompactAssembleError,
    CompactAssembleOptions, CONTINUATION_PREFIX, WORKING_TAIL_TOKEN_BUDGET,
};
pub use handle::{ChatRequest, ChatRewindGuard, ChatStateHandle, RouteUsageAdmission};
pub use images::{image_dir_for, SessionImageStore, StagedImages};
#[cfg(any(test, feature = "test-support"))]
pub use lease::{arm_writer_pause_for_test, WriterPause, WriterPauseGate};
pub use lease::{session_write_lock_path, SessionWriteLease};
pub use model_context::omit_excluded_turns;
#[cfg(any(test, feature = "test-support"))]
pub use persist::fault as persist_fault;
pub use persist::{
    append_route_item, ensure_private_session_dir, fill_missing_tool_results,
    history_writer_scratch_bytes, read_session_user_items, remove_session_artifacts,
    rewind_history_path, session_artifact_paths, validate_jsonl_items, ScanOutcome,
    JSONL_SCHEMA_VERSION, MAX_JSONL_LINE_BYTES,
};
#[cfg(any(test, feature = "test-support"))]
pub use projection::fault as projection_fault;
pub use projection::{
    projection_path, projection_replay_bound, PreparedPublicAppend, ProjectionAssociationLookup,
    ProjectionAssociationSnapshot, ProjectionJournal, PACKED_TERMINAL_CODEC,
};
pub use protocol::UsageCompleteness;
pub use session_id::{
    create_session, create_session_file, cwd_hash, format_time_ago,
    latest_interactive_session_path, latest_session_path, list_session_paths,
    list_session_paths_cancellable, resume_hint_id, sessions_dir, workspace_hash,
    SessionStorageLayout,
};
pub use session_preview::{
    conversation_has_user_turn, conversation_is_unused, first_user_preview,
    inspect_resume_candidate, inspect_resume_log, inspect_resume_log_cancellable, session_file_id,
    session_picker_meta, session_picker_title, transcript_preview_from_tail, LastTurn,
    ResumeEligibility, SessionPickerMeta, TranscriptPreviewLine, TranscriptSpeaker,
    SESSION_PREVIEW_TITLE_CHARS, TRANSCRIPT_PREVIEW_MAX_LINES, TRANSCRIPT_PREVIEW_SCAN_BYTES,
};
pub use usage::{
    attach_extension_context, estimate_items_tokens, estimate_items_tokens_with_extension_context,
    CacheLineage, ObservationBook, SessionMeta, TokenLedger,
};

use std::sync::Arc;

pub use projection::assistant_projection_digest;
pub use projection::{
    projection_allocation_bound, projection_shape_bounds, projection_value_bound,
    projection_wire_bound, ProjectionAppendWorkspace,
};
use protocol::ConversationItem;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestAnchor {
    pub history_epoch: u64,
    pub item_count: u64,
    pub notice_seq: u64,
}

/// Bounded recent non-excluded conversation items for background session titling.
#[derive(Clone)]
pub struct AutoTitleContext {
    pub history_epoch: u64,
    pub meta_count: usize,
    pub dialog_items: Vec<ConversationItem>,
    pub(crate) _budget_reservation: Option<std::sync::Arc<protocol::ContentReservation>>,
}

impl std::fmt::Debug for AutoTitleContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutoTitleContext")
            .field("history_epoch", &self.history_epoch)
            .field("meta_count", &self.meta_count)
            .field("dialog_items", &self.dialog_items)
            .field(
                "reserved_bytes",
                &self._budget_reservation.as_ref().map(|r| r.bytes()),
            )
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct CompactSnapshot {
    pub is_v4: bool,
    pub revision: u64,
    pub history_epoch: u64,
    pub items: HistorySnapshot,
    pub notice_seq: u64,
}

/// Estimates the request tokens of a compaction candidate.
pub type CompactTokenEstimator = Arc<dyn Fn(&[ConversationItem]) -> u64 + Send + Sync>;

pub struct CompactCommitBudget {
    pub context_window: u64,
    pub estimate: CompactTokenEstimator,
}

/// Facts from a confirmed compact commit. The summary is the flagged slot
/// that survived the commit, not a scan of user or reminder text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedCompaction {
    pub applied: bool,
    pub is_v4: bool,
    pub excluded_prompt_indexes: std::collections::BTreeSet<u64>,
    pub epoch: u64,
    pub items: HistorySnapshot,
    pub retained_summary: Option<String>,
}

pub fn retained_compaction_summary(items: &[ConversationItem]) -> Option<String> {
    let reminder = items.iter().rev().find_map(|item| match item {
        ConversationItem::SystemReminder(reminder) if reminder.compaction_summary => Some(reminder),
        _ => None,
    })?;
    let body = reminder
        .content
        .strip_prefix(CONTINUATION_PREFIX)
        .unwrap_or(&reminder.content)
        .trim();
    if body.is_empty() {
        None
    } else {
        Some(body.to_string())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ChatError {
    #[error("content budget exceeded")]
    ContentBudgetExceeded,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("chat state actor closed")]
    ActorClosed,
    #[error("chat state persistence failed: {0}")]
    PersistenceFailed(String),
    #[error("chat state persistence failed: {0}")]
    ForkCommittedNeedsRecovery(String),
    #[error("chat state persistence failed: {0}")]
    ForkTargetPresent(String),
    #[error("UnsupportedSchema: session JSONL schema version {found} exceeds supported version {supported}")]
    UnsupportedSchema { found: u32, supported: u32 },
    #[error("jsonl line {line} exceeds max {max} bytes (got {bytes}, kind=oversized)")]
    OversizedJsonlLine { line: u64, bytes: usize, max: usize },
    #[error("jsonl item exceeds max {max} bytes (got {bytes}, kind=oversized)")]
    OversizedJsonlItem { bytes: usize, max: usize },
    #[error("rewind points unavailable: {0}")]
    Rewind(#[from] rewind::RewindLoadError),
    #[error("rewind recovery failed: {0}")]
    RewindRecovery(String),
    #[error("atomic batch is unsupported for this chat persistence backend")]
    AtomicBatchUnsupported,
    #[error("concurrent mutation")]
    ConcurrentMutation,
    #[error("history rewrite precondition rejected")]
    PreconditionRejected,
    #[error("session history writer is already active")]
    WriterActive,
    #[error("compact size exceeded")]
    SizeExceeded,
}

impl ChatError {
    pub fn is_fork_published(&self) -> bool {
        matches!(self, Self::ForkCommittedNeedsRecovery(_))
    }

    pub fn is_fork_confirmed_unpublished(&self) -> bool {
        !matches!(
            self,
            Self::ForkCommittedNeedsRecovery(_) | Self::ForkTargetPresent(_) | Self::ActorClosed
        )
    }
}

pub type ChatResult<T> = Result<T, ChatError>;

#[cfg(test)]
mod subagent_notice_tests;

pub use session_transactions::{
    delete_history_at_path, recover_history_deletions, session_deletion_pending, DeleteGuard,
    ForkIdentityKey, ForkIdentityKind, ForkIdentityManifest, ForkNativeIdentity, ForkedSession,
    SessionTransactions,
};

pub use native_append::{
    native_assistant_append_bound, native_assistant_display_bound, native_display_bytes,
    native_fallback_display_id, native_fallback_identity_bound, NativeAppendError,
    NativeAppendPhase, NativeAppendReceipt, NativeAppendRequest, NativeAppendResult,
    NATIVE_FALLBACK_DISPLAY_ID_BYTES,
};

pub use history_items::{AttachedFileRead, LiveRequestRow, SteerReads};
