use std::path::PathBuf;
use std::sync::Arc;

use tools::{build_gitignore, startup_dir_chain, ToolBridge, AGENTS_MD_FILENAME};

use crate::agent::Agent;
use crate::config::AgentDefinition;
use crate::prompt::{
    nanobuild_user_dir, render_delegation_prompt_with_agents, render_environment_context,
    render_remote_environment_context, DelegationPromptMode,
};

pub struct AgentBuilder {
    cwd: PathBuf,
    definition: AgentDefinition,
    tools: Option<Arc<ToolBridge>>,
    delegation: DelegationPromptMode,
    /// When set, project rules come from this text instead of a local AGENTS.md scan.
    agents_text: Option<String>,
    agent_paths: Option<(Vec<PathBuf>, Option<PathBuf>, Vec<PathBuf>)>,
    remote_workspace: bool,
}

impl AgentBuilder {
    pub fn new(cwd: PathBuf, definition: AgentDefinition) -> Self {
        Self {
            cwd,
            definition,
            tools: None,
            delegation: DelegationPromptMode::Disabled,
            agents_text: None,
            agent_paths: None,
            remote_workspace: false,
        }
    }

    /// Pre-read AGENTS.md text. `None` keeps the local scan. `Some` never reads the local files.
    pub fn with_agents_text(mut self, text: String) -> Self {
        self.agents_text = Some(text);
        self
    }

    pub fn with_agent_paths(
        mut self,
        paths: Vec<PathBuf>,
        git_root: Option<PathBuf>,
        chain: Vec<PathBuf>,
    ) -> Self {
        self.agent_paths = Some((paths, git_root, chain));
        self
    }

    /// Do not derive remote workspace identity from agent-host files.
    pub fn with_remote_workspace(mut self) -> Self {
        self.remote_workspace = true;
        if self.agents_text.is_none() {
            self.agents_text = Some(String::new());
        }
        self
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
            if let Some((paths, git_root, chain)) = self.agent_paths.clone() {
                tools.seed_agents_md(paths, git_root, chain, None);
            } else if self.agents_text.is_none() {
                seed_agents_md_tracker(&tools, &self.cwd);
            }
        }
        let now = chrono::Local::now().date_naive();
        let system_prompt = render_delegation_prompt_with_agents(
            &self.cwd,
            &self.definition,
            now,
            self.delegation,
            self.agents_text.as_deref(),
        );
        let environment_context = if self.remote_workspace {
            render_remote_environment_context(&self.cwd, now)
        } else {
            render_environment_context(&self.cwd, now)
        };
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
