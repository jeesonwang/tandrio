use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use tools::{build_gitignore, startup_dir_chain, BackendShell, ToolBridge};

use crate::agent::Agent;
use crate::config::{AgentDefinition, PromptAudience};
use crate::prompt::{
    collect_startup_agents_md_with_roots, render_environment_context_with_shell,
    render_remote_environment_context_with_shell,
    render_system_prompt_with_capabilities_and_agents_and_git,
    render_system_prompt_with_tools_and_agents_and_git, tandrio_user_dir,
};
use crate::roles::AgentCapabilities;

pub struct AgentBuilder {
    cwd: PathBuf,
    definition: AgentDefinition,
    tools: Option<Arc<ToolBridge>>,
    /// When set, project rules come from this text instead of a local AGENTS.md scan.
    agents_text: Option<String>,
    agent_paths: Option<(Vec<PathBuf>, Option<PathBuf>, Vec<PathBuf>)>,
    workspace_git_root: Option<Option<PathBuf>>,
    session_home: Option<Option<PathBuf>>,
    user_dir: Option<Option<PathBuf>>,
    remote_workspace: bool,
    capabilities: Option<AgentCapabilities>,
}

impl AgentBuilder {
    pub fn new(cwd: PathBuf, definition: AgentDefinition) -> Self {
        Self {
            cwd,
            definition,
            tools: None,
            agents_text: None,
            agent_paths: None,
            workspace_git_root: None,
            session_home: None,
            user_dir: None,
            remote_workspace: false,
            capabilities: None,
        }
    }

    pub fn with_session_home(mut self, session_home: Option<PathBuf>) -> Self {
        self.session_home = Some(session_home);
        self
    }

    pub fn with_user_dir(mut self, user_dir: Option<PathBuf>) -> Self {
        self.user_dir = Some(user_dir);
        self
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

    /// Explicit git root discovered from an authorized workspace backend (`Some(None)` = non-git).
    pub fn with_workspace_git_root(mut self, git_root: Option<PathBuf>) -> Self {
        self.workspace_git_root = Some(git_root);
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

    pub fn with_capabilities(mut self, caps: AgentCapabilities) -> Self {
        self.capabilities = Some(caps);
        self
    }

    pub fn build(self) -> Agent {
        self.build_with_agents_text().0
    }

    pub fn build_with_agents_text(self) -> (Agent, Option<String>) {
        let explicit_tools = self.tools.is_some();
        let tools = self.tools.unwrap_or_else(|| Arc::new(ToolBridge::mvp()));
        tools.set_agents_md_remote_paths(self.remote_workspace);
        let effective_agents_text = if self.definition.agents_md {
            if let Some((paths, git_root, chain)) = self.agent_paths.clone() {
                tools.seed_agents_md(paths, git_root, chain, None);
                self.agents_text
            } else if self.agents_text.is_none() && !self.remote_workspace {
                let home = self.session_home.clone().unwrap_or_else(dirs::home_dir);
                let user_dir = self.user_dir.clone().unwrap_or_else(tandrio_user_dir);
                let formatted = collect_startup_agents_md_with_roots(
                    &self.cwd,
                    user_dir.as_deref(),
                    home.as_deref(),
                );
                let (git_root, chain) = startup_dir_chain(&self.cwd);
                let mut initial_paths = formatted.inlined_paths;
                initial_paths.extend(formatted.overflow_paths);
                let gitignore = git_root.as_deref().and_then(build_gitignore);
                tools.seed_agents_md(initial_paths, git_root, chain, gitignore);
                Some(formatted.rendered)
            } else {
                self.agents_text
            }
        } else {
            self.agents_text
        };
        let is_git_repo = match &self.workspace_git_root {
            Some(root) => root.is_some(),
            None if self.remote_workspace => false,
            None => {
                if let Some((_, git_root, _)) = &self.agent_paths {
                    git_root.is_some()
                } else {
                    tools::git_root(&self.cwd).is_some()
                }
            }
        };
        let now = chrono::Local::now().date_naive();
        let active_bridge = tools.active_tool_names();
        let hidden_bridge = tools.hidden_deferred_names();
        let bridge_tools: BTreeSet<String> = tools.callable_tool_names();
        let effective_caps = self.capabilities.map(|mut caps| {
            caps.registered_tools = caps
                .registered_tools
                .intersection(&bridge_tools)
                .cloned()
                .collect();
            caps.deferred_tools = caps
                .registered_tools
                .intersection(&hidden_bridge)
                .cloned()
                .collect();
            caps.can_background_bash = caps.can_background_bash
                && tools.can_background_bash()
                && caps.registered_tools.contains("bash");
            caps
        });
        let system_prompt = if let Some(caps) = effective_caps.as_ref() {
            render_system_prompt_with_capabilities_and_agents_and_git(
                &self.cwd,
                &self.definition,
                now,
                Some(caps),
                effective_agents_text.as_deref(),
                is_git_repo,
            )
        } else if explicit_tools {
            let can_background_bash = tools.can_background_bash() && bridge_tools.contains("bash");
            render_system_prompt_with_tools_and_agents_and_git(
                &self.cwd,
                &self.definition,
                PromptAudience::Primary,
                &active_bridge,
                &hidden_bridge,
                can_background_bash,
                is_git_repo,
                effective_agents_text.as_deref(),
            )
        } else {
            render_system_prompt_with_capabilities_and_agents_and_git(
                &self.cwd,
                &self.definition,
                now,
                None,
                effective_agents_text.as_deref(),
                is_git_repo,
            )
        };
        let env_shell =
            if self.remote_workspace && (!explicit_tools || tools.commands().is_native()) {
                BackendShell::Unknown
            } else {
                tools.commands().shell_capability()
            };
        let environment_context = if self.remote_workspace {
            render_remote_environment_context_with_shell(&self.cwd, now, &env_shell)
        } else {
            render_environment_context_with_shell(&self.cwd, now, &env_shell)
        };
        let initial_agents_text = if self.definition.agents_md {
            effective_agents_text
        } else {
            None
        };
        let agent = Agent {
            definition: self.definition,
            system_prompt,
            environment_context,
            tools,
        };
        (agent, initial_agents_text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_user_dir_overrides_default_user_agents_lookup() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let user_dir = tmp.path().join("custom_user_dir");
        let empty_home = tmp.path().join("empty_home");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::create_dir_all(&empty_home).unwrap();
        std::fs::write(
            user_dir.join("AGENTS.md"),
            "CUSTOM-USER-DIR-AGENTS-MARKER\n",
        )
        .unwrap();

        let (_agent, agents_text) = AgentBuilder::new(proj.clone(), AgentDefinition::builtin())
            .with_session_home(Some(empty_home.clone()))
            .with_user_dir(Some(user_dir))
            .build_with_agents_text();
        assert!(
            agents_text
                .as_deref()
                .is_some_and(|t| t.contains("CUSTOM-USER-DIR-AGENTS-MARKER")),
            "expected overridden user_dir AGENTS.md, got: {agents_text:?}"
        );

        let (_agent_none, none_text) = AgentBuilder::new(proj, AgentDefinition::builtin())
            .with_session_home(Some(empty_home))
            .with_user_dir(None)
            .build_with_agents_text();
        assert!(
            !none_text
                .as_deref()
                .is_some_and(|t| t.contains("CUSTOM-USER-DIR-AGENTS-MARKER")),
            "expected None user_dir to omit custom marker"
        );
    }
}
