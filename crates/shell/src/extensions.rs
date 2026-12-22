use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use agent::{PartKind, PromptSpan};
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
    pub spans: Vec<PromptSpan>,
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
    skill_extension_context_with_spans(catalog).0
}

fn skill_extension_context_with_spans(catalog: &SkillCatalog) -> (String, Vec<PromptSpan>) {
    let (listing, ranges) = match catalog.model_listing_with_ranges() {
        Ok(value) => value,
        Err(_) => return (String::new(), Vec::new()),
    };
    if listing.is_empty() {
        return (String::new(), Vec::new());
    }
    let prefix = format!(
        "{}\n\n{}\n",
        agent::SKILL_CATALOG_INSTRUCTIONS,
        agent::SKILL_CATALOG_BEGIN
    );
    let text = format!("{prefix}{listing}{0}", agent::SKILL_CATALOG_END);
    let mut spans = Vec::new();
    spans.push(PromptSpan {
        bytes: 0..prefix.len(),
        kind: PartKind::Extension,
        label: "Skill catalog instructions".to_owned(),
    });
    for (name, range) in ranges {
        spans.push(PromptSpan {
            bytes: prefix.len() + range.start..prefix.len() + range.end,
            kind: PartKind::Extension,
            label: format!("Skill {name}"),
        });
    }
    spans.push(PromptSpan {
        bytes: prefix.len() + listing.len()..text.len(),
        kind: PartKind::Extension,
        label: "Skill catalog boundary".to_owned(),
    });
    (text, spans)
}

fn append_extension_part(
    out: &mut String,
    spans: &mut Vec<PromptSpan>,
    text: &str,
    local_spans: &[PromptSpan],
    fallback_label: &str,
) {
    let start = out.len();
    if !spans.is_empty() {
        out.push_str("\n\n");
    }
    let content_start = out.len();
    out.push_str(text);
    if local_spans.is_empty() {
        spans.push(PromptSpan {
            bytes: start..out.len(),
            kind: PartKind::Extension,
            label: fallback_label.to_owned(),
        });
        return;
    }
    for (index, span) in local_spans.iter().enumerate() {
        spans.push(PromptSpan {
            bytes: if index == 0 && span.bytes.start == 0 {
                start
            } else {
                content_start + span.bytes.start
            }..content_start + span.bytes.end,
            kind: span.kind,
            label: span.label.clone(),
        });
    }
}

pub fn build_turn_extension_context(
    catalog: &SkillCatalog,
    load_skill_allowed: bool,
    tools: &ToolSnapshot,
) -> String {
    build_turn_extension_context_with_spans(catalog, load_skill_allowed, tools).0
}

pub fn build_turn_extension_context_with_spans(
    catalog: &SkillCatalog,
    load_skill_allowed: bool,
    tools: &ToolSnapshot,
) -> (String, Vec<PromptSpan>) {
    let skills = if load_skill_allowed
        && tools.contains("load_skill")
        && (tools.is_bridge_available() || !tools.is_deferred_and_hidden("load_skill"))
    {
        skill_extension_context_with_spans(catalog)
    } else {
        (String::new(), Vec::new())
    };
    let deferred = tools.render_deferred_tools_reminder();
    let mut text = String::new();
    let mut spans = Vec::new();
    if !skills.0.is_empty() {
        append_extension_part(&mut text, &mut spans, &skills.0, &skills.1, "Skill catalog");
    }
    if !deferred.is_empty() {
        append_extension_part(
            &mut text,
            &mut spans,
            &deferred,
            &[],
            "Deferred tools reminder",
        );
    }
    (text, spans)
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
