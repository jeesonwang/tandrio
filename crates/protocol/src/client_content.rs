use serde::{Deserialize, Serialize};

/// Reference to bytes stored inside one session's private directory.
///
/// `relative_path` is lexical and must not escape that directory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredContentRef {
    pub relative_path: String,
    pub sha256: String,
    pub bytes: u64,
}

/// Stable identity for one client message. Absent on records written before this field existed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientMessageMeta {
    pub message_id: String,
    pub content_ref: StoredContentRef,
    pub history_epoch: u64,
}
