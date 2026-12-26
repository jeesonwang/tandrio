//! Client prompt submission. The content guard stays here until chat commits it.

use chat::PreparedContent;
use protocol::ClientMessageMeta;
use tokio_util::sync::CancellationToken;

use super::CancelRecordPolicy;

/// A client turn can be cancelled before its submission reaches the actor.
/// Publish the cause before waking any child token, including waiting answers.
#[derive(Clone, Default)]
pub struct ClientTurnCancel {
    token: CancellationToken,
    pub(super) policy: CancelRecordPolicy,
}

impl ClientTurnCancel {
    /// Pass a clone to preflight and other cancellable operations.
    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    /// Interrupt a turn at the client's request.
    pub fn cancel(&self) {
        self.policy.mark_record_aborted();
        self.token.cancel();
    }

    /// Stop work during teardown without adding an interruption to history.
    pub fn cancel_silent(&self) {
        self.policy.mark_silent();
        self.token.cancel();
    }
}

impl From<CancellationToken> for ClientTurnCancel {
    fn from(token: CancellationToken) -> Self {
        // A bare token is the original client interrupt API. Callers that also
        // signal teardown use ClientTurnCancel to distinguish the two causes.
        let policy = CancelRecordPolicy::new();
        policy.mark_record_aborted();
        Self { token, policy }
    }
}

/// Owns the published sidecar and the identity that will be stored on the user item.
///
/// Callers pass this value into [`super::SessionCommand::Prompt`]. They must not
/// clone the reference out and drop the guard before `append_client_user`.
pub struct ClientSubmission {
    prepared: PreparedContent,
    meta: ClientMessageMeta,
    turn_cancel: Option<ClientTurnCancel>,
    user_authored_text: Option<String>,
    legacy_file_mentions: bool,
}

impl ClientSubmission {
    pub fn new(prepared: PreparedContent, meta: ClientMessageMeta) -> Self {
        Self {
            prepared,
            meta,
            turn_cancel: None,
            user_authored_text: None,
            legacy_file_mentions: false,
        }
    }

    /// Carry the original user-authored prompt text (pre-skill expansion) for auxiliary models.
    pub fn with_user_authored_text(mut self, text: impl Into<String>) -> Self {
        self.user_authored_text = Some(text.into());
        self
    }

    pub fn with_legacy_file_mentions(mut self) -> Self {
        self.legacy_file_mentions = true;
        self
    }

    pub(super) fn mention_source(&self, text: &str) -> super::commands::MentionSource {
        use super::commands::MentionSource;
        if self.legacy_file_mentions {
            MentionSource::LegacyClient {
                authored: self
                    .user_authored_text
                    .as_ref()
                    .filter(|authored| *authored != text)
                    .cloned(),
            }
        } else {
            MentionSource::Disabled
        }
    }

    /// Carry the original client turn cancellation through queued actor work.
    pub fn with_turn_cancel(mut self, cancel: impl Into<ClientTurnCancel>) -> Self {
        self.turn_cancel = Some(cancel.into());
        self
    }

    pub(super) fn client_cancel(&self) -> Option<ClientTurnCancel> {
        self.turn_cancel.clone()
    }

    pub(crate) fn turn_cancel(&self) -> Option<CancellationToken> {
        self.turn_cancel.as_ref().map(ClientTurnCancel::token)
    }

    pub fn with_content_reservation(mut self, reservation: protocol::ContentReservation) -> Self {
        self.prepared = self.prepared.with_content_reservation(reservation);
        self
    }

    pub fn content_ref(&self) -> &protocol::StoredContentRef {
        self.prepared.content_ref()
    }

    pub(crate) fn into_parts_with_authored(
        self,
    ) -> (PreparedContent, ClientMessageMeta, Option<String>) {
        (self.prepared, self.meta, self.user_authored_text)
    }

    pub fn reclaim(self) {
        let _ = self.reject();
    }

    pub fn reject(self) -> chat::PromptInsertError {
        self.prepared.reject()
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    #[tokio::test]
    async fn content_reservation_reaches_the_chat_writer_commit() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("s.jsonl");
        let chat = chat::ChatStateHandle::spawn(path.clone(), "system".into())
            .await
            .unwrap();
        let store = chat::ClientContentStore::open(&path).unwrap();
        let staged = store
            .stage(vec![serde_json::json!({"type":"text","text":"hello"})])
            .await
            .unwrap();
        let prepared = store.publish_ready(staged).await.unwrap();
        let meta = ClientMessageMeta {
            message_id: "m".into(),
            content_ref: prepared.content_ref().clone(),
            history_epoch: 0,
        };
        let budget = protocol::ContentBudget::new(10, 1000);
        let submission = ClientSubmission::new(prepared, meta)
            .with_content_reservation(budget.try_reserve(1, 100).unwrap());
        let (prepared, meta, user_authored_text) = submission.into_parts_with_authored();
        let pause = chat::client_insert_fault::arm_prefix_pause(&path);
        let writer = chat.clone();
        let append = tokio::spawn(async move {
            writer
                .append_client_user(
                    protocol::UserItem {
                        content: "hello".into(),
                        images: vec![],
                        prompt_index: None,
                        skill_invocation: None,
                        created_at: None,
                        interjection: false,
                        client_message: None,
                        user_authored_text,
                    },
                    prepared,
                    meta,
                )
                .await
        });
        pause.wait_entered().await;
        let reserved = budget.snapshot().bytes;
        pause.release();
        append.await.unwrap().unwrap();
        assert_eq!(
            reserved, 100,
            "guard must survive ClientSubmission::into_parts and the chat validation/commit"
        );
        assert_eq!(budget.snapshot().bytes, 0);
    }
    #[tokio::test]
    async fn closed_actor_reclaims_unsubmitted_content() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("s.jsonl");
        let store = chat::ClientContentStore::open(&path).unwrap();
        let staged = store
            .stage(vec![serde_json::json!({"type":"text","text":"hello"})])
            .await
            .unwrap();
        let prepared = store.publish_ready(staged).await.unwrap();
        let reference = prepared.content_ref().clone();
        let meta = ClientMessageMeta {
            message_id: "m".into(),
            content_ref: reference.clone(),
            history_epoch: 0,
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        let (_events, receiver) = super::super::events::session_event_channel();
        let handle = super::super::SessionHandle::from_parts(
            tx,
            receiver,
            "s".into(),
            home.path().to_path_buf(),
            path,
            std::sync::Arc::new(tools::AtomicPermission::allow_all()),
        );
        assert!(handle
            .prompt_client(
                "p".into(),
                "hello".into(),
                ClientSubmission::new(prepared, meta)
            )
            .is_err());
        assert!(
            store.load(&reference).await.is_err(),
            "a failed send proves no user row was inserted"
        );
    }
}
