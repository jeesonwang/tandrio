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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionMode {
    Default,
    AcceptEdits,
    Auto,
    BypassPermissions,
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

#[derive(Debug, Clone)]
pub struct AgentDefinition {
    pub prompt_mode: PromptMode,
    pub custom_system_prompt: Option<String>,
    pub interaction_mode: InteractionMode,
    pub permission_mode: PermissionMode,
    pub agents_md: bool,
}

impl AgentDefinition {
    pub fn builtin() -> Self {
        Self {
            prompt_mode: PromptMode::Extend,
            custom_system_prompt: None,
            interaction_mode: InteractionMode::Interactive,
            permission_mode: PermissionMode::Default,
            agents_md: true,
        }
    }
}
