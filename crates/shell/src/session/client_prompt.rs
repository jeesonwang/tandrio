//! Client prompt submission. The content guard stays here until chat commits it.

use chat::PreparedContent;
use protocol::ClientMessageMeta;

/// Owns the published sidecar and the identity that will be stored on the user item.
///
/// Callers pass this value into [`super::SessionCommand::Prompt`]. They must not
/// clone the reference out and drop the guard before `append_client_user`.
pub struct ClientSubmission {
    prepared: PreparedContent,
    meta: ClientMessageMeta,
}

impl ClientSubmission {
    pub fn new(prepared: PreparedContent, meta: ClientMessageMeta) -> Self {
        Self { prepared, meta }
    }

    pub fn content_ref(&self) -> &protocol::StoredContentRef {
        self.prepared.content_ref()
    }

    pub(crate) fn into_parts(self) -> (PreparedContent, ClientMessageMeta) {
        (self.prepared, self.meta)
    }

    pub fn reclaim(self) {
        let _ = self.prepared.reclaim();
    }
}
