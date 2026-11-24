mod agent_path;
mod agents_md;
mod anchored;
mod bridge;
mod changes;
mod dispatch;
mod file_op_lock;
pub mod implementations;
mod paths;
mod permission;
mod presentation;
mod preview;
pub mod process_group;
mod registry;
pub mod rules;
mod schema;
mod serde_lenient;
mod shell_state;
mod subagents;
pub mod task_logs;
mod tasks;
mod tool;

pub use agent_path::{AgentPath, PathError};
pub use agents_md::{
    build_gitignore, format_agents_md_discovery_reminder, git_root,
    parse_agents_md_discovery_reminder, startup_dir_chain, AgentsMdTracker, AGENTS_MD_FILENAME,
};
pub use anchored::{
    copy_nofollow, filesystem_available_bytes, open_snapshot_nofollow, relative_to_root,
    rename_nofollow, unlink_nofollow, write_nofollow, write_nofollow_with_mode, SnapshotOpen,
};
pub use bridge::{
    ActiveBashCallState, BashRegistry, ForegroundBashGuard, ToolBridge, TransferError,
    TransferRequest,
};
pub use changes::{
    inject_write_fault, text_line_delta, ChangesAvailability, FileChangeCall, FileChangeObserver,
    FileChangeSnapshot, FileChangeStatus, FileChangeToken, SessionChangesSnapshot,
};
pub use dispatch::{ErasedTool, ToolAdapter};
pub use file_op_lock::{FileOpLock, FileOpLockGuard, FileOpLockReleaser, PendingFileOpLock};
pub use implementations::bash::{truncate_head_tail, BashTool};
pub use implementations::load_skill::LoadSkillTool;
pub use implementations::todo::{TodoItem, TodoListSnapshot, TodoStatus};
pub use paths::{
    canonicalize_nearest_existing, normalize_path, resolve_path, workspace_display_path,
};
pub use permission::{
    grant_for, grant_for_registered, is_auto_allow, is_edit_tool, AtomicPermission,
    PermissionDecision, PermissionGrant, PermissionHandle, PermissionPreview, AUTO_ALLOW_TOOLS,
};
pub use presentation::{
    bounded_display_text, clamp_display_text, mcp_display, mcp_display_from_origin,
    mcp_header_summary, mcp_status_label, sanitize_display_text, sanitize_restored_display,
    sanitize_skill_display, skill_header_summary, skill_status_label, started_display,
    started_display_for, DiffHunk, DiffLine, DiffLineKind, EditDisplay, EditKind, ExecuteDisplay,
    ListDisplay, ListRow, McpDisplay, McpResultPreview, ReadDisplay, SearchDisplay, SearchGroup,
    SearchLine, SearchLineKind, SkillDisplay, TaskDisplay, TaskItem, ToolDisplayData,
    ToolDisplayStatus, MAX_DISPLAY_BYTES, MCP_REWIND_NOTE, MCP_STATUS_RUNNING, MCP_UNKNOWN_RESULT,
    SKILL_STATUS_LOADING, TOOL_DISPLAY_VERSION,
};
pub use preview::{
    history_summary, permission_preview, permission_preview_for, plain_text_preview,
    preview_summary, tool_argument_summary,
};
pub use registry::{
    PrepareError, PreparedAccess, PreparedInvocation, RegisteredTool, RegistrationAccess,
    RegistrationError, ToolOrigin, ToolSnapshot,
};
pub use rules::{
    accesses_for, default_sensitive_rules, split_shell_commands, within_write_boundary,
    ApprovalScope, ApprovedAccessSet, AskMatch, BashEnforcement, PermissionPolicy, PermissionRule,
    PolicyCompileError, PolicyEvaluation, PolicyVerdict, ReadGuardPhase, ReadPathGuard, RuleAction,
    RuleTool, SessionPolicy, ToolAccess, WritePathGuard,
};
pub use process_group::{
    pgid_has_live_members, reap_leader, spawn_pgid_leader_with_pipes, terminate_controlled_pgid,
    wait_leader_unreaped, ChildOwnershipGuard, LeaderExit, PgidCleanupOutcome,
};
pub use schema::{generate_schema, IntegerSchema};
pub use shell_state::{private_state_file, ShellState};
pub use skills::{InvocationSource, LoadedSkill, PreparedSkillCall, SkillCatalog, SkillError};
pub use subagents::{
    AgentControl, AgentInterruptResult, AgentListResult, AgentListRow, AgentMessageMode,
    AgentSendResult, AgentSnapshotV2, AgentSpawnResult, AgentStatus, AgentWaitResult, ForkTurns,
    InterruptAgentTool, ListAgentsTool, SendAgentMessageTool, SpawnAgentTool, SubagentControl,
    SubagentDelivery, SubagentError, SubagentInterruptResult, SubagentListResult, SubagentListRow,
    SubagentSnapshot, SubagentSpawnResult, SubagentStatus, SubagentUpdate, SubagentWaitResult,
    ToolScope, TreeCleanupReport, WaitAgentTool, WaitBounds, V2_AGENT_COORDINATION_TOOLS,
};
pub use task_logs::{
    remove_task_sidecar_dir, task_dir_for, tasks_meta_path_for, TaskLogConfig, TaskLogError,
    TaskLogPage, TaskLogStore, DEFAULT_SESSION_LIMIT_BYTES, DEFAULT_TASK_LIMIT_BYTES,
    DEFAULT_WRITER_QUEUE_CAPACITY, MAX_LOG_PAGE_BYTES,
};
pub use tasks::{
    BackgroundTask, CapacityError, KillOutcome, LogAvailability, OutputDrainState,
    RunningTaskSnapshot, ShutdownCleanupReport, StopOrigin, TaskCompleteEvent, TaskEventSink,
    TaskLifecycleEvent, TaskPhase, TaskRecordSnapshot, TaskRegistry, TaskReservation,
    TaskSnapshot, TaskStartEvent, TaskStatus, TerminationReason, DEFAULT_PIPE_DRAIN,
    MAX_ACTIVE_TASKS, MAX_COMPLETED_TASKS, MAX_UNDELIVERED_TASKS, REAP_TIMEOUT,
    SHUTDOWN_BUDGET, SIGTERM_GRACE, STOP_POST_KILL_DRAIN,
};
pub use tool::{
    mutation_intent_for, permission_denied, CaptureStatus, ImageStore, MutationIntent,
    SnapshotObserver, Tool, ToolContext, ToolOutputDelta, ToolRunResult,
};
