use thiserror::Error;

#[derive(Debug, Error)]
pub enum TypesError {
    #[error("unknown api backend: {0}")]
    UnknownApiBackend(String),
    #[error("unknown auth scheme: {0}")]
    UnknownAuthScheme(String),
    #[error("invalid conversation item: {0}")]
    InvalidItem(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, TypesError>;
