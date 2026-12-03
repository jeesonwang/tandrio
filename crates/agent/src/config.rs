use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptMode {
    #[default]
    Extend,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InteractionMode {
    #[default]
    Interactive,
    Headless,
    Acp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PromptAudience {
    #[default]
    Primary,
    Subagent,
}

pub const DEFAULT_MVP_PROMPT_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "grep",
    "write_file",
    "edit_file",
    "bash",
    "get_task_output",
    "kill_task",
    "todo_write",
];

/// Base template selection for system prompt compilation.
/// An empty `Custom` body preserves legacy `PromptMode::Full` empty-body section ordering.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SystemPromptBase {
    #[default]
    Builtin,
    Custom(String),
}

/// Pure value configuration controlling single system prompt and `AGENTS.md` assembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptProfile {
    pub base: SystemPromptBase,
    pub interaction_mode: InteractionMode,
    pub include_agents_md: bool,
}

impl Default for PromptProfile {
    fn default() -> Self {
        Self {
            base: SystemPromptBase::Builtin,
            interaction_mode: InteractionMode::Interactive,
            include_agents_md: true,
        }
    }
}

impl PromptProfile {
    pub fn with_base(mut self, base: SystemPromptBase) -> Self {
        self.base = base;
        self
    }

    pub fn with_interaction_mode(mut self, mode: InteractionMode) -> Self {
        self.interaction_mode = mode;
        self
    }

    pub fn with_agents_md(mut self, include: bool) -> Self {
        self.include_agents_md = include;
        self
    }
}

#[derive(Debug, Clone)]
pub struct AgentDefinition {
    pub prompt_mode: PromptMode,
    pub custom_system_prompt: Option<String>,
    pub interaction_mode: InteractionMode,
    pub agents_md: bool,
}

impl AgentDefinition {
    pub fn builtin() -> Self {
        Self {
            prompt_mode: PromptMode::Extend,
            custom_system_prompt: None,
            interaction_mode: InteractionMode::Interactive,
            agents_md: true,
        }
    }

    pub fn to_prompt_profile(&self) -> PromptProfile {
        let base = match self.prompt_mode {
            PromptMode::Extend => SystemPromptBase::Builtin,
            PromptMode::Full => {
                SystemPromptBase::Custom(self.custom_system_prompt.clone().unwrap_or_default())
            }
        };
        PromptProfile {
            base,
            interaction_mode: self.interaction_mode,
            include_agents_md: self.agents_md,
        }
    }
}

impl From<&AgentDefinition> for PromptProfile {
    fn from(definition: &AgentDefinition) -> Self {
        definition.to_prompt_profile()
    }
}

impl From<&PromptProfile> for PromptProfile {
    fn from(profile: &PromptProfile) -> Self {
        profile.clone()
    }
}
