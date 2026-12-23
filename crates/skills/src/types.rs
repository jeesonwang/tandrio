use std::path::PathBuf;

pub const MAX_SKILL_DEPTH: usize = 8;
pub const MAX_SKILL_ENTRIES_PER_ROOT: usize = 10_000;
pub const MAX_SKILL_FILE_BYTES: usize = 256 * 1024;
pub const MAX_SKILLS: usize = 256;
pub const MAX_SKILL_NAME_LEN: usize = 64;
pub const MAX_SKILL_DESCRIPTION_CHARS: usize = 512;
pub const MAX_SKILL_ARGS_BYTES: usize = 8 * 1024;
pub const MAX_MODEL_LISTING_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationSource {
    User,
    Model,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    pub name: String,
    pub source: String,
    pub model_source: String,
    pub base_directory: PathBuf,
    pub model_base_directory: String,
    /// Frontmatter-stripped, template-expanded body for the model.
    pub content: String,
    /// Raw SKILL.md (including YAML) for TUI file view.
    pub raw_markdown: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub base_directory: PathBuf,
    pub model_base_directory: String,
    pub source: String,
    pub model_source: String,
    pub hash: String,
    pub enabled: bool,
    pub user_invocable: bool,
    pub disable_model_invocation: bool,
    pub argument_hint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillDiagnosticKind {
    InvalidMetadata,
    InvalidName,
    Overridden,
    Conflict,
    Ignored,
    UnknownField,
    UnsupportedExecution,
    OutsideRoot,
    /// A configured root is absent. Unlike an I/O failure, the scan is complete.
    MissingPath,
    Io,
    Limit,
    NotUtf8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDiagnostic {
    pub path: PathBuf,
    pub kind: SkillDiagnosticKind,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SkillError {
    #[error("invalid skill metadata: {0}")]
    InvalidMetadata(String),
    #[error("invalid skill name: {0}")]
    InvalidName(String),
    #[error("skill io error: {0}")]
    Io(String),
    #[error("cancelled")]
    Cancelled,
    #[error("skill catalog limit: {0}")]
    Limit(String),
    #[error("skill not found: {0}")]
    NotFound(String),
    #[error("skill '{0}' is disabled")]
    Disabled(String),
    #[error("skill invocation denied: {0}")]
    InvocationDenied(String),
    #[error("skill changed: {0}")]
    Changed(String),
    #[error("skill path outside root: {0}")]
    OutsideRoot(String),
}
