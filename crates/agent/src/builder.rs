use std::collections::BTreeSet;
use std::ops::Range;
use std::path::Path;

use chrono::NaiveDate;
use tools::BackendShell;

use crate::config::{PromptAudience, PromptProfile, DEFAULT_MVP_PROMPT_TOOLS};
use crate::prompt::render_environment_context;
use crate::roles::AgentCapabilities;

/// Resolved environment inputs for a prompt. The caller supplies the path and platform details.
pub struct PromptEnvironment<'a> {
    pub cwd: &'a Path,
    pub date: NaiveDate,
    pub shell: &'a BackendShell,
    pub os: &'a str,
    pub git_branch: Option<&'a str>,
    pub is_git_repo: bool,
}

/// Pure compiled prompt outputs produced by [`PromptCompiler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptBundle {
    pub system_prompt: String,
    pub environment_context: String,
    pub initial_agents_text: Option<String>,
    pub spans: Vec<PromptSpan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum PartKind {
    System,
    Project,
    Extension,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct PromptSpan {
    pub bytes: Range<usize>,
    pub kind: PartKind,
    pub label: String,
}

/// Tool names and background-shell capability resolved by the caller for a prompt.
#[derive(Debug, Clone, Default)]
pub struct PromptToolSurface {
    pub active_names: BTreeSet<String>,
    pub hidden_deferred_names: BTreeSet<String>,
    pub callable_names: BTreeSet<String>,
    pub background_policy: tools::BackgroundTaskPolicy,
}

/// Stateless compiler that turns a [`PromptProfile`] and [`PromptEnvironment`] into a [`PromptBundle`].
pub struct PromptCompiler<'a> {
    profile: &'a PromptProfile,
    environment: PromptEnvironment<'a>,
    tool_surface: Option<PromptToolSurface>,
    capabilities: Option<AgentCapabilities>,
    agents_text: Option<String>,
    agents_ranges: Vec<(String, Range<usize>)>,
}

impl<'a> PromptCompiler<'a> {
    pub fn new(profile: &'a PromptProfile, environment: PromptEnvironment<'a>) -> Self {
        Self {
            profile,
            environment,
            tool_surface: None,
            capabilities: None,
            agents_text: None,
            agents_ranges: Vec::new(),
        }
    }

    pub fn with_tool_surface(mut self, surface: PromptToolSurface) -> Self {
        self.tool_surface = Some(surface);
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

    pub fn with_agents_ranges(mut self, ranges: Vec<(String, Range<usize>)>) -> Self {
        self.agents_ranges = ranges;
        self
    }

    pub fn compile(self) -> PromptBundle {
        let effective_agents_text = self
            .profile
            .include_agents_md
            .then(|| self.agents_text.unwrap_or_default());
        let agents = effective_agents_text.as_deref().unwrap_or_default();

        let effective_caps = self.capabilities.map(|mut caps| {
            if let Some(surface) = &self.tool_surface {
                caps.registered_tools = caps
                    .registered_tools
                    .intersection(&surface.callable_names)
                    .cloned()
                    .collect();
                caps.deferred_tools = caps
                    .registered_tools
                    .intersection(&surface.hidden_deferred_names)
                    .cloned()
                    .collect();
                caps.auto_wake = surface.background_policy.auto_wake;
                caps.service_handoff = surface.background_policy.service_handoff;
                caps.can_background_bash = caps.can_background_bash
                    && surface.background_policy.can_background_bash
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

        let (system_prompt, spans) = if let Some(caps) = effective_caps.as_ref() {
            crate::prompt::render_system_prompt_with_capabilities_and_agents_and_git_with_ranges(
                self.profile,
                Some(caps),
                agents,
                self.environment.is_git_repo,
                &self.agents_ranges,
            )
        } else if let Some(mut surface) = self.tool_surface {
            // A restricted role can hide tools without exposing the deferred-tool bridge.
            surface
                .hidden_deferred_names
                .retain(|name| surface.callable_names.contains(name));
            crate::prompt::render_system_prompt_with_tools_and_agents_and_git_with_ranges(
                self.profile,
                PromptAudience::Primary,
                &surface,
                self.environment.is_git_repo,
                agents,
                &self.agents_ranges,
            )
        } else {
            crate::prompt::render_system_prompt_with_capabilities_and_agents_and_git_with_ranges(
                self.profile,
                None,
                agents,
                self.environment.is_git_repo,
                &self.agents_ranges,
            )
        };

        PromptBundle {
            system_prompt,
            environment_context: render_environment_context(&self.environment),
            initial_agents_text: effective_agents_text,
            spans,
        }
    }
}
