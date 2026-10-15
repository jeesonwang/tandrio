use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ExecutionOwner;

pub type DisplayId = String;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DisplayKind {
    User,
    Assistant,
    Thought,
    Tool,
    Plan,
    Compaction,
    ChildSession,
    Terminal,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplaySource {
    pub owner: ExecutionOwner,
    pub history_epoch: u64,
}

/// Projection row. It is not model input.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplayRecord {
    pub id: DisplayId,
    pub kind: DisplayKind,
    pub source: DisplaySource,
    pub payload: Value,
}
