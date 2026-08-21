mod actor;
mod commands;
mod compact;
mod handle;
mod persist;
mod session_id;
pub mod usage;

pub use compact::{split_for_compact, CompactSplit};
pub use handle::{ChatRequest, ChatStateHandle};
pub use nanobuild_types::UsageCompleteness;
pub use session_id::{
    create_session_file, cwd_hash, latest_session_path, list_session_paths, sessions_dir,
};
pub use usage::{estimate_items_tokens, TokenLedger};

#[derive(Debug, thiserror::Error)]
pub enum ChatError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("chat state actor closed")]
    ActorClosed,
    #[error("chat state persistence failed: {0}")]
    PersistenceFailed(String),
}

pub type ChatResult<T> = Result<T, ChatError>;
