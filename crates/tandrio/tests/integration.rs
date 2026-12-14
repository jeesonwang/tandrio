pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[path = "integration/acp_credential_source.rs"]
mod acp_credential_source;
#[path = "integration/acp_entrypoints.rs"]
mod acp_entrypoints;
#[path = "integration/acp_helper.rs"]
mod acp_helper;
#[cfg(unix)]
#[path = "integration/acp_helper_fixes.rs"]
mod acp_helper_fixes;
#[path = "integration/acp_login.rs"]
mod acp_login;
#[path = "integration/acp_remote_profile.rs"]
mod acp_remote_profile;
#[path = "integration/acp_stdio.rs"]
mod acp_stdio;
#[path = "integration/acp_workspace_service.rs"]
mod acp_workspace_service;
#[path = "integration/cli_config.rs"]
mod cli_config;
#[path = "integration/headless.rs"]
mod headless;
#[path = "integration/mcp_config.rs"]
mod mcp_config;
#[cfg(unix)]
#[path = "integration/model_switch_pty.rs"]
mod model_switch_pty;
#[path = "integration/skills_cli.rs"]
mod skills_cli;
#[path = "integration/small_model_and_auto_cli.rs"]
mod small_model_and_auto_cli;
#[cfg(unix)]
#[path = "integration/stdio_cleanup.rs"]
mod stdio_cleanup;
#[path = "integration/subagent_config_recovery.rs"]
mod subagent_config_recovery;
#[path = "integration/subagents_cli.rs"]
mod subagents_cli;
#[path = "integration/worktree_cli.rs"]
mod worktree_cli;
