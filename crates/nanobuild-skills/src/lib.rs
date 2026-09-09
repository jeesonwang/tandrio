mod catalog;
mod config;
mod discovery;
mod parse;
mod types;

pub use catalog::SkillCatalog;
pub use config::SkillsConfig;
pub use discovery::{discover, DiscoveryRoots};
pub use parse::parse_skill;
pub use types::{
    SkillDiagnostic, SkillDiagnosticKind, SkillError, SkillInfo, MAX_SKILLS, MAX_SKILL_DEPTH,
    MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_ENTRIES_PER_ROOT, MAX_SKILL_FILE_BYTES,
    MAX_SKILL_NAME_LEN,
};
