mod agent;
mod builder;
mod config;
mod prompt;
mod roles;

pub use agent::Agent;
pub use builder::AgentBuilder;
pub use config::{AgentDefinition, InteractionMode, PermissionMode, PromptAudience, PromptMode};
pub use prompt::{
    collect_agents_md, collect_agents_md_with_user_dir, render_current_environment_context,
    render_current_environment_context_with_shell, render_current_remote_environment_context,
    render_current_remote_environment_context_with_shell, render_environment_context,
    render_environment_context_with_shell, render_fork_boundary_message,
    render_remote_environment_context, render_remote_environment_context_with_shell,
    render_skill_catalog, render_system_prompt, render_system_prompt_with_capabilities,
    tandrio_user_dir, BUILTIN_SYSTEM_PROMPT, SKILL_CATALOG_BEGIN, SKILL_CATALOG_DISABLED,
    SKILL_CATALOG_END, SUBAGENT_SYSTEM_PROMPT,
};
pub use roles::{AgentCapabilities, AgentRole, ModelOptionInfo, RoleCatalog};
