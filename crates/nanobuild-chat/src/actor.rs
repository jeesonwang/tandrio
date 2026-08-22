use std::path::PathBuf;

use nanobuild_types::{ConversationItem, TokenUsage};
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;

use crate::commands::{ChatCommand, ChatRequest};
use crate::persist;
use crate::usage::{
    estimate_items_tokens, is_provider_output_item, meta_path_for, write_meta_atomic, SessionMeta,
    TokenLedger,
};
use crate::{ChatError, ChatResult};

pub(crate) enum ChatPersistence {
    File {
        path: PathBuf,
        writer: tokio::fs::File,
        format: persist::PersistenceFormat,
    },
    Injected(Box<dyn AsyncWrite + Unpin + Send>),
}

impl ChatPersistence {
    async fn append(&mut self, item: &ConversationItem) -> ChatResult<()> {
        match self {
            Self::File { writer, format, .. } => match *format {
                persist::PersistenceFormat::LegacyV1 | persist::PersistenceFormat::SchemaV2 => {
                    persist::write_item(writer, item).await
                }
            },
            Self::Injected(writer) => persist::write_item(writer.as_mut(), item).await,
        }
    }

    async fn rewrite(&mut self, items: &[ConversationItem]) -> ChatResult<()> {
        match self {
            Self::File {
                path,
                writer,
                format,
            } => {
                *writer = persist::rewrite_jsonl(path, items).await?;
                *format = persist::PersistenceFormat::SchemaV2;
                Ok(())
            }
            Self::Injected(_) => Err(ChatError::PersistenceFailed(
                "cannot rewrite an injected append-only writer".into(),
            )),
        }
    }

    fn session_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::File { path, .. } => Some(path),
            Self::Injected(_) => None,
        }
    }
}

pub(crate) async fn run(
    mut persistence: ChatPersistence,
    mut items: Vec<ConversationItem>,
    mut ledger: TokenLedger,
    mut next_prompt_index: u64,
    mut cmd_rx: mpsc::UnboundedReceiver<ChatCommand>,
) {
    let mut failed: Option<String> = None;
    let mut meta_dirty = false;

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            ChatCommand::Push { item, reply } => {
                let _ = reply
                    .send(push(&mut persistence, &mut items, &mut ledger, &mut failed, item).await);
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
                        &ledger,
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
            ChatCommand::RecordUsage { usage, reply } => {
                let _ = reply.send(record_usage(
                    &persistence,
                    &items,
                    &mut ledger,
                    next_prompt_index,
                    &mut failed,
                    &mut meta_dirty,
                    usage,
                ));
            }
            ChatCommand::UsageSnapshot { reply } => {
                let _ = reply.send(snapshot(&failed, || ledger.clone()));
            }
            ChatCommand::ReseedAfterCompaction { items: next, reply } => {
                let _ = reply.send(reseed_after_compaction(
                    &persistence,
                    &next,
                    &mut ledger,
                    next_prompt_index,
                    &mut failed,
                    &mut meta_dirty,
                ));
            }
            ChatCommand::ReseedForRewind { items: next, reply } => {
                let _ = reply.send(reseed_for_rewind(
                    &persistence,
                    &next,
                    &mut ledger,
                    next_prompt_index,
                    &mut failed,
                    &mut meta_dirty,
                ));
            }
            ChatCommand::ReservePromptIndex { reply } => {
                let _ = reply.send(reserve_prompt_index(
                    &persistence,
                    &items,
                    &ledger,
                    &mut next_prompt_index,
                    &mut failed,
                    &mut meta_dirty,
                ));
            }
        }
    }
}

async fn push(
    persistence: &mut ChatPersistence,
    items: &mut Vec<ConversationItem>,
    ledger: &mut TokenLedger,
    failed: &mut Option<String>,
    item: ConversationItem,
) -> ChatResult<()> {
    if let Some(msg) = failed.as_ref() {
        return Err(ChatError::PersistenceFailed(msg.clone()));
    }
    match persistence.append(&item).await {
        Ok(()) => {
            if !is_provider_output_item(&item) {
                ledger.estimated_since_model = ledger
                    .estimated_since_model
                    .saturating_add(estimate_items_tokens(std::slice::from_ref(&item)));
            }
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
    ledger: &TokenLedger,
    failed: &mut Option<String>,
    tools: Vec<nanobuild_types::ToolSpec>,
    provider_scope: nanobuild_types::ProviderScope,
) -> ChatResult<ChatRequest> {
    snapshot(failed, || ())?;
    let repaired = persist::fill_missing_tool_results(items);
    if repaired > 0 {
        if let Err(err) = persistence.rewrite(items).await {
            *failed = Some(err.to_string());
            return Err(err);
        }
    }
    Ok(ChatRequest {
        request: nanobuild_types::ConversationRequest::new(provider_scope, items.clone(), tools),
        ledger: ledger.clone(),
    })
}

fn record_usage(
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    ledger: &mut TokenLedger,
    next_prompt_index: u64,
    failed: &mut Option<String>,
    meta_dirty: &mut bool,
    usage: TokenUsage,
) -> ChatResult<()> {
    snapshot(failed, || ())?;
    ledger.record_usage(&usage, estimate_items_tokens(items), items.len() as u64);
    let _ = persist_meta(persistence, items, ledger, next_prompt_index, meta_dirty);
    Ok(())
}

fn reseed_after_compaction(
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    ledger: &mut TokenLedger,
    next_prompt_index: u64,
    failed: &mut Option<String>,
    meta_dirty: &mut bool,
) -> ChatResult<()> {
    snapshot(failed, || ())?;
    ledger.reseed_after_compaction(estimate_items_tokens(items), items.len() as u64);
    let _ = persist_meta(persistence, items, ledger, next_prompt_index, meta_dirty);
    Ok(())
}

fn reseed_for_rewind(
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    ledger: &mut TokenLedger,
    next_prompt_index: u64,
    failed: &mut Option<String>,
    meta_dirty: &mut bool,
) -> ChatResult<()> {
    snapshot(failed, || ())?;
    *ledger = TokenLedger::reseeded_for_items(items);
    let _ = persist_meta(persistence, items, ledger, next_prompt_index, meta_dirty);
    Ok(())
}

fn reserve_prompt_index(
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    ledger: &TokenLedger,
    next_prompt_index: &mut u64,
    failed: &mut Option<String>,
    meta_dirty: &mut bool,
) -> ChatResult<u64> {
    snapshot(failed, || ())?;
    let reserved = *next_prompt_index;
    *next_prompt_index = next_prompt_index.saturating_add(1);
    match persist_meta(persistence, items, ledger, *next_prompt_index, meta_dirty) {
        Ok(()) => Ok(reserved),
        Err(error) => {
            *next_prompt_index = reserved;
            Err(error.into())
        }
    }
}

fn persist_meta(
    persistence: &ChatPersistence,
    items: &[ConversationItem],
    ledger: &TokenLedger,
    next_prompt_index: u64,
    meta_dirty: &mut bool,
) -> std::io::Result<()> {
    let Some(path) = persistence.session_path() else {
        return Ok(());
    };
    let meta = SessionMeta::new(next_prompt_index, items.len() as u64, ledger.clone());
    match write_meta_atomic(&meta_path_for(path), &meta) {
        Ok(()) => {
            *meta_dirty = false;
            Ok(())
        }
        Err(error) => {
            tracing::error!(
                error = %error,
                already_dirty = *meta_dirty,
                "failed to persist session meta sidecar"
            );
            *meta_dirty = true;
            Err(error)
        }
    }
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
