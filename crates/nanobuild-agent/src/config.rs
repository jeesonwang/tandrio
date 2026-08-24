#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptMode {
    Extend,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionMode {
    Default,
    AcceptEdits,
    BypassPermissions,
}

#[derive(Debug, Clone)]
pub struct AgentDefinition {
    pub name: String,
    pub description: String,
    pub prompt_mode: PromptMode,
    pub permission_mode: PermissionMode,
    pub tools: Vec<String>,
    pub agents_md: bool,
    pub model: Option<String>,
}

impl AgentDefinition {
    pub fn builtin() -> Self {
        Self {
            name: "nanobuild".into(),
            description: "CLI coding assistant".into(),
            prompt_mode: PromptMode::Extend,
            permission_mode: PermissionMode::Default,
            tools: vec![
                "read_file".into(),
                "list_dir".into(),
                "grep".into(),
                "write_file".into(),
                "search_replace".into(),
                "delete_file".into(),
                "bash".into(),
                "get_task_output".into(),
                "kill_task".into(),
            ],
            agents_md: true,
            model: None,
        }
    }
}
