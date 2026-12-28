pub mod client_content;
mod content_workspace;
pub mod conversation;
pub use content_workspace::{
    capture_content_workspace, with_content_workspace, with_content_workspace_sync,
    ContentWorkspace,
};
pub mod delivery;
pub mod display;
pub mod error;
pub mod file_mention;
pub mod image;
mod model_token;
pub use model_token::{resolve_model_identity, ModelTokenError};
mod prefix_guard;
pub use prefix_guard::{
    HistoryObservation, HistoryPrefixDiagnostic, PrefixDiagnostic, PrefixEpochGuard, SummaryHistory,
};
mod prompt_cache;
pub mod thinking;
pub mod types;
pub mod workspace;

pub use client_content::*;
pub use conversation::*;
pub use delivery::{
    charge_copy, enter_encode_budget, take_encode_charges, BudgetExceeded, BudgetSnapshot,
    ContentBudget, ContentReservation, CONNECTION_CONTENT_BYTES,
};
pub use display::*;
pub use error::*;
pub use image::*;
pub use prompt_cache::{
    normalize_prompt_cache_key, resolve_openai_options, OpenAiPromptCacheOptions,
    PromptCacheBreakpoint, PromptCacheMode, PromptCacheOverrides, PromptCachePolicy,
    PromptCacheTtl, PromptCacheWireOptions,
};
pub use thinking::*;
pub use types::*;
pub use workspace::{ExecutionOwner, WorkspaceError, WorkspaceIdentity};

impl PartialOrd for ThinkingLevel {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ThinkingLevel {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        thinking_level_index(*self).cmp(&thinking_level_index(*other))
    }
}

fn thinking_level_index(level: ThinkingLevel) -> usize {
    ThinkingLevel::ORDER
        .iter()
        .position(|candidate| *candidate == level)
        .unwrap_or(0)
}

mod fork;
pub use fork::{ForkChild, ForkInterrupted, ForkMetadata, ForkTree, FrozenHistory};

mod storage;
pub use storage::item_heap_bytes;
mod request_payload;
pub use request_payload::{RequestBuilder, RequestPayload, RequestTraceContext};
