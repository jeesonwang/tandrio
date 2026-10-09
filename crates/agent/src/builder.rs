use std::path::PathBuf;
use std::sync::Arc;

use tools::{build_gitignore, startup_dir_chain, ToolBridge, AGENTS_MD_FILENAME};

use crate::agent::Agent;
use crate::config::AgentDefinition;
use crate::prompt::{
    nanobuild_user_dir, render_delegation_prompt, render_environment_context, DelegationPromptMode,
};

pub struct AgentBuilder {
    cwd: PathBuf,
    definition: AgentDefinition,
    tools: Option<Arc<ToolBridge>>,
    delegation: DelegationPromptMode,
}

impl AgentBuilder {
    pub fn new(cwd: PathBuf, definition: AgentDefinition) -> Self {
        Self {
            cwd,
            definition,
            tools: None,
            delegation: DelegationPromptMode::Disabled,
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

    pub fn build(self) -> Agent {
        let tools = self.tools.unwrap_or_else(|| Arc::new(ToolBridge::mvp()));
        if self.definition.agents_md {
            seed_agents_md_tracker(&tools, &self.cwd);
        }
        let now = chrono::Local::now().date_naive();
        let system_prompt =
            render_delegation_prompt(&self.cwd, &self.definition, now, self.delegation);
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
    if let Some(dir) = nanobuild_user_dir() {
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
