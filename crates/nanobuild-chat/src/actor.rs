use std::path::PathBuf;

use nanobuild_types::ConversationItem;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;

use crate::commands::ChatCommand;
use crate::persist;
use crate::{ChatError, ChatResult};

pub(crate) enum ChatPersistence {
    File {
        path: PathBuf,
        writer: tokio::fs::File,
    },
    Injected(Box<dyn AsyncWrite + Unpin + Send>),
}

impl ChatPersistence {
    async fn append(&mut self, item: &ConversationItem) -> ChatResult<()> {
        match self {
            Self::File { writer, .. } => persist::write_item(writer, item).await,
            Self::Injected(writer) => persist::write_item(writer.as_mut(), item).await,
        }
    }

    async fn rewrite(&mut self, items: &[ConversationItem]) -> ChatResult<()> {
        match self {
            Self::File { path, writer } => {
                *writer = persist::rewrite_jsonl(path, items).await?;
                Ok(())
            }
            Self::Injected(_) => Err(ChatError::PersistenceFailed(
                "cannot rewrite an injected append-only writer".into(),
            )),
        }
    }
}

pub(crate) async fn run(
    mut persistence: ChatPersistence,
    mut items: Vec<ConversationItem>,
    mut cmd_rx: mpsc::UnboundedReceiver<ChatCommand>,
) {
    let mut failed: Option<String> = None;

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            ChatCommand::Push { item, reply } => {
                let _ = reply.send(push(&mut persistence, &mut items, &mut failed, item).await);
            }
            ChatCommand::BuildRequest {
                tools,
                provider_scope,
                reply,
            } => {
                let _ = reply.send(
                    repair_and_build(
                        &mut persistence,
                        &mut items,
                        &mut failed,
                        tools,
                        provider_scope,
                    )
                    .await,
                );
            }
            ChatCommand::Items { reply } => {
                let _ = reply.send(snapshot(&failed, || items.clone()));
            }
            ChatCommand::Replace { items: next, reply } => {
                let _ = reply.send(replace(&mut persistence, &mut items, &mut failed, next).await);
            }
        }
    }
}

async fn push(
    persistence: &mut ChatPersistence,
    items: &mut Vec<ConversationItem>,
    failed: &mut Option<String>,
    item: ConversationItem,
) -> ChatResult<()> {
    if let Some(msg) = failed.as_ref() {
        return Err(ChatError::PersistenceFailed(msg.clone()));
    }
    match persistence.append(&item).await {
        Ok(()) => {
            items.push(item);
            Ok(())
        }
        Err(err) => {
            *failed = Some(err.to_string());
            Err(err)
        }
    }
}

async fn replace(
    persistence: &mut ChatPersistence,
    items: &mut Vec<ConversationItem>,
    failed: &mut Option<String>,
    next: Vec<ConversationItem>,
) -> ChatResult<()> {
    snapshot(failed, || ())?;
    match persistence.rewrite(&next).await {
        Ok(()) => {
            *items = next;
            Ok(())
        }
        Err(err) => {
            *failed = Some(err.to_string());
            Err(err)
        }
    }
}

fn snapshot<T>(failed: &Option<String>, build: impl FnOnce() -> T) -> ChatResult<T> {
    if let Some(msg) = failed {
        Err(ChatError::PersistenceFailed(msg.clone()))
    } else {
        Ok(build())
    }
}

async fn repair_and_build(
    persistence: &mut ChatPersistence,
    items: &mut Vec<ConversationItem>,
    failed: &mut Option<String>,
    tools: Vec<nanobuild_types::ToolSpec>,
    provider_scope: nanobuild_types::ProviderScope,
) -> ChatResult<nanobuild_types::ConversationRequest> {
    snapshot(failed, || ())?;
    let repaired = persist::fill_missing_tool_results(items);
    if repaired > 0 {
        if let Err(err) = persistence.rewrite(items).await {
            *failed = Some(err.to_string());
            return Err(err);
        }
    }
    Ok(nanobuild_types::ConversationRequest::new(
        provider_scope,
        items.clone(),
        tools,
    ))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use tokio::io::AsyncWrite;

    use crate::handle::ChatStateHandle;
    use crate::ChatError;

    struct FailAfterNWriter {
        remaining_ok: usize,
    }

    impl AsyncWrite for FailAfterNWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if self.remaining_ok == 0 {
                return Poll::Ready(Err(std::io::Error::other("injected write failure")));
            }
            self.remaining_ok -= 1;
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            if self.remaining_ok == 0 {
                return Poll::Ready(Err(std::io::Error::other("injected flush failure")));
            }
            self.remaining_ok -= 1;
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn write_or_flush_failure_is_returned_to_caller() {
        let writer = FailAfterNWriter { remaining_ok: 2 };
        let chat = ChatStateHandle::spawn_with_writer(
            PathBuf::from("/tmp/unused.jsonl"),
            writer,
            "sys".into(),
        )
        .await
        .unwrap();
        let err = chat
            .push_user_message("must fail".into())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ChatError::Io(_) | ChatError::PersistenceFailed(_)
        ));
        assert!(chat
            .build_request(
                vec![],
                nanobuild_types::ProviderScope::new(
                    nanobuild_types::ApiBackend::ChatCompletions,
                    "test",
                    "m",
                ),
            )
            .await
            .is_err());
    }
}
