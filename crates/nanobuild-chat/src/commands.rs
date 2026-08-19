use nanobuild_types::{ConversationItem, ConversationRequest, ToolSpec};
use tokio::sync::oneshot;

use crate::ChatResult;

pub(crate) enum ChatCommand {
    Push {
        item: ConversationItem,
        reply: oneshot::Sender<ChatResult<()>>,
    },
    BuildRequest {
        tools: Vec<ToolSpec>,
        model: String,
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
