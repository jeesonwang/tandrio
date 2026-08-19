mod actor;
mod commands;
mod compact;
mod handle;
mod persist;
mod session_id;

pub use compact::{split_for_compact, CompactSplit};
pub use handle::ChatStateHandle;
pub use session_id::{
    create_session_file, cwd_hash, latest_session_path, list_session_paths, sessions_dir,
};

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
