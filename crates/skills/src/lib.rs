mod catalog;
mod config;
mod discovery;
mod load;
mod parse;
mod source;
mod template;
mod types;

pub use catalog::SkillCatalog;
pub use config::SkillsConfig;
pub use discovery::{
    discover, discover_with, discovery_root_paths, format_skill_model_dir, DiscoveryRoots,
};
pub use load::{
    load_prepared, load_prepared_from, load_skill, prepare_skill_call, PreparedSkillCall,
};
pub use parse::{normalize_skill_name, parse_skill};
pub use source::{DiscoverySource, SkillSourceEntry, SkillSourceError};
pub use template::expand_template;
pub use types::{
    InvocationSource, LoadedSkill, SkillDiagnostic, SkillDiagnosticKind, SkillError, SkillInfo,
    MAX_MODEL_LISTING_BYTES, MAX_SKILLS, MAX_SKILL_ARGS_BYTES, MAX_SKILL_DEPTH,
    MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_ENTRIES_PER_ROOT, MAX_SKILL_FILE_BYTES,
    MAX_SKILL_NAME_LEN,
};
