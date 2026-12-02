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

#[derive(Debug, Clone)]
pub struct AgentDefinition {
    pub name: String,
    pub description: String,
    pub prompt_mode: PromptMode,
    pub custom_system_prompt: Option<String>,
    pub interaction_mode: InteractionMode,
    pub permission_mode: PermissionMode,
    pub tools: Vec<String>,
    pub agents_md: bool,
    pub model: Option<String>,
}

impl AgentDefinition {
    pub fn builtin() -> Self {
        Self {
            name: "Tandrio".into(),
            description: "CLI coding assistant".into(),
            prompt_mode: PromptMode::Extend,
            custom_system_prompt: None,
            interaction_mode: InteractionMode::Interactive,
            permission_mode: PermissionMode::Default,
            tools: vec![
                "read_file".into(),
                "list_dir".into(),
                "grep".into(),
                "write_file".into(),
                "edit_file".into(),
                "bash".into(),
                "get_task_output".into(),
                "kill_task".into(),
                "todo_write".into(),
            ],
            agents_md: true,
            model: None,
        }
    }
}
