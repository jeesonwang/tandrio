use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use nanobuild_agent::render_skill_catalog;
use nanobuild_mcp::{McpRuntime, McpServerConfig};
use nanobuild_skills::SkillCatalog;
use nanobuild_tools::ToolSnapshot;

#[derive(Clone, Default)]
pub struct ExtensionRuntime {
    pub mcp: Option<Arc<McpRuntime>>,
    pub skills: Arc<SkillCatalog>,
}

#[derive(Clone)]
pub struct ExtensionTurnSnapshot {
    pub tools: ToolSnapshot,
    pub skills: Arc<SkillCatalog>,
    pub extension_context: String,
}

impl ExtensionRuntime {
    pub fn new(configs: BTreeMap<String, McpServerConfig>, cwd: PathBuf) -> Self {
        if configs.values().any(|config| config.enabled) {
            Self {
                mcp: Some(Arc::new(McpRuntime::new(configs, cwd))),
                skills: Arc::new(SkillCatalog::default()),
            }
        } else {
            Self {
                mcp: None,
                skills: Arc::new(SkillCatalog::default()),
            }
        }
    }
}

pub fn skill_extension_context(catalog: &SkillCatalog) -> String {
    render_skill_catalog(catalog)
}
