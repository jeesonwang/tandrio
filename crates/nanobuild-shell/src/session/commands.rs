use std::path::PathBuf;

use nanobuild_chat::rewind::{CheckpointTaint, Conflict};
use tokio::sync::oneshot;

pub enum SessionCommand {
    Prompt {
        prompt_id: String,
        text: String,
        respond_to: oneshot::Sender<TurnOutcome>,
    },
    Cancel {
        respond_to: oneshot::Sender<()>,
    },
    Compact {
        focus: Option<String>,
        respond_to: oneshot::Sender<Result<bool, String>>,
    },
    Rewind {
        target: Option<u64>,
        respond_to: oneshot::Sender<RewindReport>,
    },
    GetItems {
        respond_to: oneshot::Sender<Result<Vec<nanobuild_types::ConversationItem>, String>>,
    },
    Delete {
        respond_to: oneshot::Sender<Result<(), String>>,
    },
    Shutdown,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RewindReport {
    pub target: Option<u64>,
    pub prompt_text: Option<String>,
    pub restored: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
    pub conflicts: Vec<Conflict>,
    pub taints: Vec<CheckpointTaint>,
    pub recovered_transaction: bool,
    pub message: String,
}

impl RewindReport {
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Default::default()
        }
    }

    pub fn conflicts(target: u64, conflicts: Vec<Conflict>) -> Self {
        Self {
            target: Some(target),
            conflicts,
            message: "rewind refused: files were modified outside the session".into(),
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed { final_text: String },
    Cancelled,
    Empty,
    Error { message: String },
    StationarityEnded,
    MaxTurnsReached { limit: u32 },
}
