use nanobuild_types::{ConversationItem, ConversationRequest, ProviderScope, TokenUsage, ToolSpec};
use tokio::sync::oneshot;

use crate::usage::TokenLedger;
use crate::ChatResult;

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub request: ConversationRequest,
    pub ledger: TokenLedger,
}

pub(crate) enum ChatCommand {
    Push {
        item: ConversationItem,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    BuildRequest {
        tools: Vec<ToolSpec>,
        provider_scope: ProviderScope,
        reply: oneshot::Sender<ChatResult<ChatRequest>>,
    },
    Items {
        reply: oneshot::Sender<ChatResult<Vec<ConversationItem>>>,
    },
    Replace {
        items: Vec<ConversationItem>,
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
}
