use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use agent::render_skill_catalog;
use mcp::{McpRuntime, McpServerConfig};
use skills::{discover, DiscoveryRoots, SkillCatalog, SkillsConfig};
use tools::{git_root, ToolSnapshot};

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
        skill_config_dir: Option<PathBuf>,
    ) -> Self {
        Self::assemble(
            configs,
            cwd,
            skills_config,
            skill_user_dir,
            skill_home,
            skill_config_dir,
            true,
        )
    }

    /// Explicit discovery installs its catalog only after that read succeeds.
    pub(crate) fn without_skill_scan(
        configs: BTreeMap<String, McpServerConfig>,
        cwd: PathBuf,
        skills_config: SkillsConfig,
        skill_user_dir: Option<PathBuf>,
        skill_home: Option<PathBuf>,
        skill_config_dir: Option<PathBuf>,
    ) -> Self {
        Self::assemble(
            configs,
            cwd,
            skills_config,
            skill_user_dir,
            skill_home,
            skill_config_dir,
            false,
        )
    }

    fn assemble(
        configs: BTreeMap<String, McpServerConfig>,
        cwd: PathBuf,
        skills_config: SkillsConfig,
        skill_user_dir: Option<PathBuf>,
        skill_home: Option<PathBuf>,
        skill_config_dir: Option<PathBuf>,
        scan_local_skills: bool,
    ) -> Self {
        let discovery_roots = DiscoveryRoots {
            git_root: if scan_local_skills {
                git_root(&cwd)
            } else {
                None
            },
            cwd,
            user_dir: skill_user_dir,
            home: skill_home,
            config_dir: skill_config_dir,
        };
        let skills = if scan_local_skills {
            Arc::new(discover_catalog(&discovery_roots, &skills_config))
        } else {
            Arc::new(SkillCatalog::default())
        };
        let mcp = if configs.is_empty() {
            None
        } else {
            Some(Arc::new(McpRuntime::new(
                configs,
                discovery_roots.cwd.clone(),
            )))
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

pub fn build_turn_extension_context(
    catalog: &SkillCatalog,
    load_skill_allowed: bool,
    tools: &ToolSnapshot,
) -> String {
    let skills = if load_skill_allowed
        && tools.contains("load_skill")
        && (tools.is_bridge_available() || !tools.is_deferred_and_hidden("load_skill"))
    {
        skill_extension_context(catalog)
    } else {
        String::new()
    };
    let deferred = tools.render_deferred_tools_reminder();
    match (skills.is_empty(), deferred.is_empty()) {
        (true, true) => String::new(),
        (false, true) => skills,
        (true, false) => deferred,
        (false, false) => format!("{skills}\n\n{deferred}"),
    }
}

fn discover_catalog(roots: &DiscoveryRoots, config: &SkillsConfig) -> SkillCatalog {
    let run = || match discover(roots, config) {
        Ok(catalog) => catalog,
        Err(error) => SkillCatalog::from_error(error),
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(run)
        }
        _ => run(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp::McpServerStatus;

    fn disabled_http(name: &str) -> McpServerConfig {
        let mut config = McpServerConfig::http(name, "http://127.0.0.1:9/mcp");
        config.enabled = false;
        config
    }

    #[test]
    fn external_discovery_does_not_use_the_hosts_git_root() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".git")).unwrap();
        let cwd = home.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let runtime = ExtensionRuntime::without_skill_scan(
            BTreeMap::new(),
            cwd,
            SkillsConfig::default(),
            None,
            None,
            None,
        );
        assert!(
            runtime.discovery_roots.git_root.is_none(),
            "a host .git directory is not evidence of a remote workspace git root"
        );
    }

    #[test]
    fn empty_configs_do_not_build_runtime() {
        let runtime = ExtensionRuntime::new(
            BTreeMap::new(),
            PathBuf::from("/tmp"),
            SkillsConfig::default(),
            None,
            None,
            None,
        );
        assert!(runtime.mcp.is_none());
    }

    #[test]
    fn all_disabled_servers_still_build_runtime() {
        let mut configs = BTreeMap::new();
        configs.insert("docs".into(), disabled_http("docs"));
        let runtime = ExtensionRuntime::new(
            configs,
            PathBuf::from("/tmp"),
            SkillsConfig::default(),
            None,
            None,
            None,
        );
        let mcp = runtime.mcp.expect("runtime for configured servers");
        let status = mcp.status_list();
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].name, "docs");
        assert_eq!(status[0].status, McpServerStatus::Disabled);
        assert!(!mcp.has_enabled_servers());
    }
}
