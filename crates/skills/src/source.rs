use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

/// Failure from a neutral skill/AGENTS discovery read. Skills do not see workspace backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSourceError {
    pub message: String,
    kind: SkillSourceErrorKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillSourceErrorKind {
    Other,
    NotFound,
    Cancelled,
}

impl SkillSourceError {
    /// A general error. Text alone does not prove a missing path.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: SkillSourceErrorKind::Other,
        }
    }

    pub fn not_found() -> Self {
        Self {
            message: "not found".into(),
            kind: SkillSourceErrorKind::NotFound,
        }
    }

    pub fn cancelled() -> Self {
        Self {
            message: "cancelled".into(),
            kind: SkillSourceErrorKind::Cancelled,
        }
    }

    pub fn is_not_found(&self) -> bool {
        self.kind == SkillSourceErrorKind::NotFound
    }

    pub fn is_cancelled(&self) -> bool {
        self.kind == SkillSourceErrorKind::Cancelled
    }
}

impl std::fmt::Display for SkillSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SkillSourceError {}

/// One directory entry. Discovery does not learn a file kind beyond directory-or-not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSourceEntry {
    pub path: PathBuf,
    pub is_dir: bool,
}

/// Authorized AGENTS and skill bytes. The future is `'static` so the caller can cancel it.
pub trait DiscoverySource: Send + Sync {
    fn read(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, SkillSourceError>> + Send>>;

    fn list(
        &self,
        path: PathBuf,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<SkillSourceEntry>, SkillSourceError>> + Send>>;
}
