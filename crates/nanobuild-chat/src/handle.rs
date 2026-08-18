use std::path::PathBuf;

use nanobuild_types::{
    AssistantItem, ConversationItem, ConversationRequest, ToolResultItem, ToolSpec,
};
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, oneshot};

use crate::commands::ChatCommand;
use crate::persist;
use crate::{actor, ChatError, ChatResult};

#[derive(Clone)]
pub struct ChatStateHandle {
    cmd_tx: mpsc::UnboundedSender<ChatCommand>,
    path: PathBuf,
}

impl ChatStateHandle {
    pub async fn spawn(path: PathBuf, initial_system: String) -> ChatResult<Self> {
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .await?;
        Self::spawn_with_writer(path, file, initial_system).await
    }

    pub async fn load(path: PathBuf, current_system: String) -> ChatResult<Self> {
        let mut items = persist::read_jsonl(&path)?;
        persist::apply_current_system(&mut items, current_system);
        persist::fill_missing_tool_results(&mut items);

        let tmp = path.with_extension("jsonl.tmp");
        {
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp)
                .await?;
            for item in &items {
                persist::write_item(&mut file, item).await?;
            }
        }
        tokio::fs::rename(&tmp, &path).await?;
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .append(true)
            .open(&path)
            .await?;
        Ok(Self::start(path, file, items))
    }

    /// Inject a custom writer (tests: fail-after-N / in-memory). Production uses [`Self::spawn`].
    pub async fn spawn_with_writer<W>(
        path: PathBuf,
        mut writer: W,
        initial_system: String,
    ) -> ChatResult<Self>
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let system = ConversationItem::system(initial_system);
        persist::write_item(&mut writer, &system).await?;
        Ok(Self::start(path, writer, vec![system]))
    }

    fn start<W>(path: PathBuf, writer: W, items: Vec<ConversationItem>) -> Self
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        tokio::spawn(actor::run(writer, items, cmd_rx));
        Self { cmd_tx, path }
    }

    pub async fn push_user_message(&self, text: String) -> ChatResult<()> {
        self.push(ConversationItem::user(text)).await
    }

    pub async fn push_assistant(&self, item: AssistantItem) -> ChatResult<()> {
        self.push(ConversationItem::Assistant(item)).await
    }

    pub async fn push_tool_result(&self, item: ToolResultItem) -> ChatResult<()> {
        self.push(ConversationItem::ToolResult(item)).await
    }

    pub async fn build_request(
        &self,
        tools: Vec<ToolSpec>,
        model: String,
    ) -> ChatResult<ConversationRequest> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::BuildRequest {
                tools,
                model,
                reply,
            })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub async fn items(&self) -> ChatResult<Vec<ConversationItem>> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::Items { reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }

    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    async fn push(&self, item: ConversationItem) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::Push { item, reply })
            .map_err(|_| ChatError::ActorClosed)?;
        rx.await.map_err(|_| ChatError::ActorClosed)?
    }
}
