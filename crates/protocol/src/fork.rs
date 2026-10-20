//! In-process snapshot ownership shared by history and execution layers.
use crate::ConversationItem;
use std::path::PathBuf;

pub struct FrozenHistory {
    pub path: PathBuf,
    pub items: Vec<ConversationItem>,
    pub raw_lines: Vec<Vec<u8>>,
    /// Keeps the real writer or disk lease frozen through transaction prepare.
    pub hold: Box<dyn Send + Sync>,
}
#[derive(Default)]
pub struct ForkTree {
    pub children: Vec<ForkChild>,
    pub interrupted: Vec<ForkInterrupted>,
    pub holds: Vec<Box<dyn Send + Sync>>,
}
pub struct ForkChild {
    pub agent_id: String,
    pub parent_native_id: String,
    pub history: FrozenHistory,
    pub descendants: ForkTree,
    pub metadata: Box<dyn ForkMetadata>,
}
pub struct ForkInterrupted {
    pub agent_id: String,
    pub parent_native_id: String,
    pub metadata: Box<dyn ForkMetadata>,
}
pub trait ForkMetadata: Send + Sync {
    fn submission_id(&self) -> Option<&str>;
    fn remap(
        &self,
        agent: &str,
        parent_native: &str,
        native_path: Option<&std::path::Path>,
        turns: &std::collections::BTreeMap<String, String>,
    ) -> serde_json::Value;
}
