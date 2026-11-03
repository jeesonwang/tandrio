mod agent;
mod builder;
mod config;
mod prompt;

pub use agent::Agent;
pub use builder::AgentBuilder;
pub use config::{AgentDefinition, PermissionMode, PromptMode};
pub use prompt::{
    collect_agents_md, collect_agents_md_with_user_dir, nanobuild_user_dir,
    render_current_environment_context, render_current_remote_environment_context,
    render_delegation_prompt, render_delegation_prompt_with_agents, render_environment_context,
    render_remote_environment_context, render_skill_catalog, render_system_prompt,
    DelegationPromptMode, BUILTIN_SYSTEM_PROMPT, SKILL_CATALOG_BEGIN, SKILL_CATALOG_DISABLED,
    SKILL_CATALOG_END,
};
