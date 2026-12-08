mod builder;
mod config;
mod prompt;
mod roles;
mod roles_md;

pub use builder::{PromptBundle, PromptCompiler, PromptEnvironment};
pub use config::{
    InteractionMode, PromptAudience, PromptMode, PromptProfile, SystemPromptBase,
    DEFAULT_MVP_PROMPT_TOOLS,
};
pub use prompt::{
    collect_agents_md, collect_agents_md_with_user_dir, collect_startup_agents_md_with_roots,
    render_current_environment_context, render_current_environment_context_with_shell,
    render_current_remote_environment_context,
    render_current_remote_environment_context_with_shell, render_environment_context,
    render_environment_context_with_shell, render_fork_boundary_message,
    render_fork_boundary_message_with_restrictions, render_remote_environment_context,
    render_remote_environment_context_with_shell, render_skill_catalog, render_system_prompt,
    render_system_prompt_with_capabilities,
    render_system_prompt_with_capabilities_and_agents_and_git, tandrio_user_dir,
    try_collect_startup_agents_md_with_roots, BUILTIN_SYSTEM_PROMPT,
    MAX_AVAILABLE_ROLES_PROMPT_BYTES, SKILL_CATALOG_BEGIN, SKILL_CATALOG_DISABLED,
    SKILL_CATALOG_END, SUBAGENT_SYSTEM_PROMPT,
};
pub use roles::{
    sanitize_role_description, validate_role_model, validate_role_name, validate_role_output_json,
    AgentCapabilities, AgentRole, ModelOptionInfo, RoleCatalog, RoleOutputFieldType,
    RoleOutputSchema, RoleSource, RoleSourceKind, MAX_ROLE_DESCRIPTION_BYTES, MAX_ROLE_MODEL_BYTES,
};
pub use roles_md::{
    discover_agent_role_dirs, discover_agent_role_dirs_tagged, discover_custom_roles_local,
    discover_custom_roles_with, discover_roles_with_precedence, format_role_source_location,
    normalize_role_model, normalize_role_tool_name, parse_agent_role_markdown,
    RoleDiscoveryOutcome, KNOWN_BUILTIN_TOOL_NAMES, MAX_ROLE_FILE_BYTES,
};
