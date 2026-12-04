use std::collections::BTreeSet;
use std::path::Path;

use chrono::NaiveDate;
use tools::{BackendShell, ToolBridge};

use crate::config::{PromptAudience, PromptProfile, DEFAULT_MVP_PROMPT_TOOLS};
use crate::prompt::{
    collect_agents_md, render_environment_context_with_shell,
    render_remote_environment_context_with_shell,
    render_system_prompt_with_capabilities_and_agents_and_git,
    render_system_prompt_with_tools_and_agents_and_git,
};
use crate::roles::AgentCapabilities;

/// Inputs describing the execution environment for a single prompt compilation.
pub struct PromptEnvironment<'a> {
    pub cwd: &'a Path,
    pub date: NaiveDate,
    pub shell: &'a BackendShell,
    pub remote_workspace: bool,
    pub is_git_repo: bool,
}

/// Pure compiled prompt outputs produced by [`PromptCompiler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptBundle {
    pub system_prompt: String,
    pub environment_context: String,
    pub initial_agents_text: Option<String>,
}

/// Stateless compiler that turns a [`PromptProfile`] and [`PromptEnvironment`] into a [`PromptBundle`].
pub struct PromptCompiler<'a> {
    profile: &'a PromptProfile,
    environment: PromptEnvironment<'a>,
    tools: Option<&'a ToolBridge>,
    capabilities: Option<AgentCapabilities>,
    agents_text: Option<String>,
}

impl<'a> PromptCompiler<'a> {
    pub fn new(profile: &'a PromptProfile, environment: PromptEnvironment<'a>) -> Self {
        Self {
            profile,
            environment,
            tools: None,
            capabilities: None,
            agents_text: None,
        }
    }

    pub fn with_tools(mut self, tools: &'a ToolBridge) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn with_capabilities(mut self, capabilities: AgentCapabilities) -> Self {
        self.capabilities = Some(capabilities);
        self
    }

    pub fn with_agents_text(mut self, text: String) -> Self {
        self.agents_text = Some(text);
        self
    }

    pub fn compile(self) -> PromptBundle {
        let effective_agents_text = if self.profile.include_agents_md {
            match self.agents_text {
                Some(text) => Some(text),
                None if self.environment.remote_workspace => Some(String::new()),
                None => Some(collect_agents_md(self.environment.cwd)),
            }
        } else {
            None
        };

        let effective_caps = self.capabilities.map(|mut caps| {
            if let Some(tools) = self.tools {
                let bridge_tools: BTreeSet<String> = tools.callable_tool_names();
                let hidden_bridge = tools.hidden_deferred_names();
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
            } else {
                // The default MVP bridge exposes its tools eagerly and supports background Bash.
                caps.registered_tools.retain(|name| {
                    let name = name.as_str();
                    DEFAULT_MVP_PROMPT_TOOLS.contains(&name)
                        || matches!(name, "ask_user" | "tool_search" | "tool_call")
                });
                caps.deferred_tools.clear();
                caps.can_background_bash &= caps.registered_tools.contains("bash");
            }
            caps
        });

        let system_prompt = if let Some(caps) = effective_caps.as_ref() {
            render_system_prompt_with_capabilities_and_agents_and_git(
                self.environment.cwd,
                self.profile,
                self.environment.date,
                Some(caps),
                effective_agents_text.as_deref(),
                self.environment.is_git_repo,
            )
        } else if let Some(tools) = self.tools {
            let active_bridge = tools.active_tool_names();
            let hidden_bridge = tools.hidden_deferred_names();
            let bridge_tools: BTreeSet<String> = tools.callable_tool_names();
            let can_background_bash = tools.can_background_bash() && bridge_tools.contains("bash");
            render_system_prompt_with_tools_and_agents_and_git(
                self.environment.cwd,
                self.profile,
                PromptAudience::Primary,
                &active_bridge,
                &hidden_bridge,
                can_background_bash,
                self.environment.is_git_repo,
                effective_agents_text.as_deref(),
            )
        } else {
            render_system_prompt_with_capabilities_and_agents_and_git(
                self.environment.cwd,
                self.profile,
                self.environment.date,
                None,
                effective_agents_text.as_deref(),
                self.environment.is_git_repo,
            )
        };

        let environment_context = if self.environment.remote_workspace {
            render_remote_environment_context_with_shell(
                self.environment.cwd,
                self.environment.date,
                self.environment.shell,
            )
        } else {
            render_environment_context_with_shell(
                self.environment.cwd,
                self.environment.date,
                self.environment.shell,
            )
        };

        PromptBundle {
            system_prompt,
            environment_context,
            initial_agents_text: effective_agents_text,
        }
    }
}
