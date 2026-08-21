use nanobuild_types::{ConversationItem, ConversationRequest, ProviderScope, ToolSpec};
use tokio::sync::oneshot;

use crate::ChatResult;

pub(crate) enum ChatCommand {
    Push {
        item: ConversationItem,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    BuildRequest {
        tools: Vec<ToolSpec>,
        provider_scope: ProviderScope,
        reply: oneshot::Sender<ChatResult<ConversationRequest>>,
    },
    Items {
        reply: oneshot::Sender<ChatResult<Vec<ConversationItem>>>,
    },
    Replace {
        items: Vec<ConversationItem>,
        reply: oneshot::Sender<ChatResult<()>>,
    },
}
