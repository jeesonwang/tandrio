#[path = "integration/agents_md.rs"]
mod agents_md;
#[path = "integration/auto_mode.rs"]
mod auto_mode;
#[path = "integration/bash.rs"]
mod bash;
#[path = "integration/bridge.rs"]
mod bridge;
#[path = "integration/classifier_input.rs"]
mod classifier_input;
#[path = "integration/command_backend.rs"]
mod command_backend;
#[path = "integration/dangerous_shell.rs"]
mod dangerous_shell;
#[path = "integration/dynamic_registry.rs"]
mod dynamic_registry;
#[path = "integration/edit_tools.rs"]
mod edit_tools;
#[path = "integration/load_skill.rs"]
mod load_skill;
#[path = "integration/native_fs_limits.rs"]
mod native_fs_limits;
#[path = "integration/pattern_ecma.rs"]
mod pattern_ecma;
#[path = "integration/readonly_tools.rs"]
mod readonly_tools;
#[path = "integration/remote_grep.rs"]
mod remote_grep;
#[cfg(unix)]
#[path = "integration/remote_policy.rs"]
mod remote_policy;
#[path = "integration/resolved_path_guard.rs"]
mod resolved_path_guard;
#[path = "integration/shell_access.rs"]
mod shell_access;
#[path = "integration/shell_ast.rs"]
mod shell_ast;
#[path = "integration/shell_policy.rs"]
mod shell_policy;
#[path = "integration/subagents.rs"]
mod subagents;
#[path = "integration/task_log_regressions.rs"]
mod task_log_regressions;
#[path = "integration/tool_search.rs"]
mod tool_search;
#[path = "integration/workspace_backend.rs"]
mod workspace_backend;
