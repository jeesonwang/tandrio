use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use tools::{build_gitignore, startup_dir_chain, ToolBridge, AGENTS_MD_FILENAME};

use crate::agent::Agent;
use crate::config::AgentDefinition;
use crate::prompt::{
    render_delegation_prompt, render_environment_context, render_v2_system_prompt,
    tandrio_user_dir, DelegationPromptMode,
};
use crate::roles::AgentCapabilities;

pub struct AgentBuilder {
    cwd: PathBuf,
    definition: AgentDefinition,
    tools: Option<Arc<ToolBridge>>,
    delegation: DelegationPromptMode,
    capabilities: Option<AgentCapabilities>,
}

impl AgentBuilder {
    pub fn new(cwd: PathBuf, definition: AgentDefinition) -> Self {
        Self {
            cwd,
            definition,
            tools: None,
            delegation: DelegationPromptMode::Disabled,
            capabilities: None,
        }
    }

    pub fn tools(mut self, tools: Arc<ToolBridge>) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn delegation_prompt_mode(mut self, mode: DelegationPromptMode) -> Self {
        self.delegation = mode;
        self
    }

    pub fn with_capabilities(mut self, caps: AgentCapabilities) -> Self {
        self.capabilities = Some(caps);
        self
    }

    pub fn build(self) -> Agent {
        let tools = self.tools.unwrap_or_else(|| Arc::new(ToolBridge::mvp()));
        if self.definition.agents_md {
            seed_agents_md_tracker(&tools, &self.cwd);
        }
        let now = chrono::Local::now().date_naive();
        let system_prompt = if let Some(mut caps) = self.capabilities {
            let bridge_tools: BTreeSet<String> = tools
                .tool_definitions()
                .into_iter()
                .map(|spec| spec.name)
                .collect();
            caps.registered_tools = caps
                .registered_tools
                .intersection(&bridge_tools)
                .cloned()
                .collect();
            caps.can_background_bash = caps.can_background_bash
                && tools.can_background_bash()
                && caps.registered_tools.contains("bash");
            render_v2_system_prompt(&self.cwd, &self.definition, now, Some(&caps))
        } else {
            render_delegation_prompt(&self.cwd, &self.definition, now, self.delegation)
        };
        let environment_context = render_environment_context(&self.cwd, now);
        Agent {
            definition: self.definition,
            system_prompt,
            environment_context,
            tools,
        }
    }
}

fn seed_agents_md_tracker(tools: &ToolBridge, cwd: &std::path::Path) {
    let (git_root, chain) = startup_dir_chain(cwd);
    let mut initial_paths = Vec::new();
    if let Some(dir) = tandrio_user_dir() {
        let path = dir.join(AGENTS_MD_FILENAME);
        if path.is_file() {
            initial_paths.push(path);
        }
    }
    for dir in &chain {
        let path = dir.join(AGENTS_MD_FILENAME);
        if path.is_file() {
            initial_paths.push(path);
        }
    }
    let gitignore = git_root.as_deref().and_then(build_gitignore);
    tools.seed_agents_md(initial_paths, git_root, chain, gitignore);
}
