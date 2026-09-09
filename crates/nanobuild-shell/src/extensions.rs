use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use nanobuild_agent::render_skill_catalog;
use nanobuild_mcp::{McpRuntime, McpServerConfig};
use nanobuild_skills::{discover, DiscoveryRoots, SkillCatalog, SkillsConfig};
use nanobuild_tools::{git_root, ToolSnapshot};

#[derive(Clone, Default)]
pub struct ExtensionRuntime {
    pub mcp: Option<Arc<McpRuntime>>,
    pub skills: Arc<SkillCatalog>,
    pub skills_config: SkillsConfig,
    pub discovery_roots: DiscoveryRoots,
}

#[derive(Clone)]
pub struct ExtensionTurnSnapshot {
    pub tools: ToolSnapshot,
    pub skills: Arc<SkillCatalog>,
    pub extension_context: String,
}

impl ExtensionRuntime {
    pub fn new(
        configs: BTreeMap<String, McpServerConfig>,
        cwd: PathBuf,
        skills_config: SkillsConfig,
        skill_user_dir: Option<PathBuf>,
        skill_home: Option<PathBuf>,
    ) -> Self {
        let discovery_roots = DiscoveryRoots {
            git_root: git_root(&cwd),
            cwd,
            user_dir: skill_user_dir,
            home: skill_home,
        };
        let skills = Arc::new(match discover(&discovery_roots, &skills_config) {
            Ok(catalog) => catalog,
            Err(error) => SkillCatalog::from_error(error),
        });
        let mcp = if configs.values().any(|config| config.enabled) {
            Some(Arc::new(McpRuntime::new(
                configs,
                discovery_roots.cwd.clone(),
            )))
        } else {
            None
        };
        Self {
            mcp,
            skills,
            skills_config,
            discovery_roots,
        }
    }
}

pub fn skill_extension_context(catalog: &SkillCatalog) -> String {
    render_skill_catalog(catalog)
}
