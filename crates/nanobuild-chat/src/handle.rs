use std::path::PathBuf;

use nanobuild_types::{
    AssistantItem, ConversationItem, ConversationRequest, ProviderScope, ToolResultItem, ToolSpec,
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
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .await?;
        let system = ConversationItem::system(initial_system);
        persist::write_item(&mut file, &system).await?;
        let persistence = actor::ChatPersistence::File {
            path: path.clone(),
            writer: file,
        };
        Ok(Self::start(path, persistence, vec![system]))
    }

    pub async fn load(path: PathBuf, current_system: String) -> ChatResult<Self> {
        let mut items = persist::read_jsonl(&path)?;
        persist::apply_current_system(&mut items, current_system);
        persist::fill_missing_tool_results(&mut items);
        let file = persist::rewrite_jsonl(&path, &items).await?;
        let persistence = actor::ChatPersistence::File {
            path: path.clone(),
            writer: file,
        };
        Ok(Self::start(path, persistence, items))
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
        Ok(Self::start(
            path,
            actor::ChatPersistence::Injected(Box::new(writer)),
            vec![system],
        ))
    }

    fn start(
        path: PathBuf,
        persistence: actor::ChatPersistence,
        items: Vec<ConversationItem>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        tokio::spawn(actor::run(persistence, items, cmd_rx));
        Self { cmd_tx, path }
    }

    pub async fn push_user_message(&self, text: String) -> ChatResult<()> {
        self.push(ConversationItem::user(text)).await
    }

    pub async fn push_system_reminder(&self, text: String) -> ChatResult<()> {
        self.push(ConversationItem::system_reminder(text)).await
    }

    pub async fn push_item(&self, item: ConversationItem) -> ChatResult<()> {
        self.push(item).await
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
        provider_scope: ProviderScope,
    ) -> ChatResult<ConversationRequest> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::BuildRequest {
                tools,
                provider_scope,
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

    pub async fn replace_items(&self, items: Vec<ConversationItem>) -> ChatResult<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(ChatCommand::Replace { items, reply })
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
