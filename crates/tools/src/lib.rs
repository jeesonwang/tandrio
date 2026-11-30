mod diagnostic_channel;
pub use diagnostic_channel::{
    diagnostic_channel, diagnostic_mutex_heap_metadata_bytes, diagnostic_oneshot_metadata_bytes,
    diagnostic_raw_watch_metadata_bytes, diagnostic_watch, diagnostic_watch_metadata_bytes,
    DiagnosticReceiver, DiagnosticSender, DiagnosticWatchProbe, DiagnosticWatchReceiver,
    DiagnosticWatchSender,
};
mod diagnostic;
pub use diagnostic::{Diagnostic, DiagnosticContext, PaidDiagnosticText, PreparedDiagnostic};
mod subagent_owned;
pub use subagent_owned::{
    KnownSubagentError, OwnedSubagentError, OwnedSubagentErrors, OwnedSubagentResult,
};
mod agent_path;
mod agents_md;
mod anchored;
mod backends;
mod bridge;
mod changes;
mod deferred;
mod dispatch;
mod file_op_lock;
mod file_read_state;
pub mod implementations;
pub mod interaction;
pub use interaction::run_pattern_worker;
mod paths;
pub mod permission;
mod presentation;
mod preview;
pub mod process_group;
mod registry;
pub mod rules;
mod schema;
mod serde_lenient;
mod shell_ast;
mod shell_state;
mod subagents;
pub mod task_logs;
mod tasks;
mod terminal_presentation;
mod tool;
pub use terminal_presentation::{
    terminal_presentation_metadata_bytes, terminal_reference_metadata_bytes, TerminalObserver,
    TerminalPresentation, TerminalPresentationAck, TerminalPresentationStatus,
    TerminalReferenceAck, TerminalReferenceError,
};

pub use agent_path::{AgentPath, PathError};
pub use agents_md::{
    build_gitignore, format_agents_md_discovery_reminder, git_root,
    parse_agents_md_discovery_reminder, startup_dir_chain, AgentsMdTracker, AGENTS_MD_FILENAME,
};
pub use anchored::{
    copy_nofollow, filesystem_available_bytes, open_snapshot_nofollow,
    read_regular_bounded_nofollow, relative_to_root, rename_nofollow, unlink_nofollow,
    write_nofollow, write_nofollow_with_mode, BoundedRegularRead, SnapshotOpen,
};
pub use backends::{
    command_model_text, ensure_command_sandbox, job_token, BackendAuthorityId, BackendError,
    BackendErrorKind, BackendOperationContext, BackendResult, ByteSpan, ClientCommandBackend,
    CommandBackend, CommandCompletion, CommandExit, CommandHandle, CommandOutput, CommandSpec,
    DirectoryEntry, DirectoryEntryKind, FileBackend, FileIntent, HeartbeatReport,
    HelperCommandBackend, HelperExit, HelperJobId, HelperJobStatus, HelperOutput, HelperSnapshot,
    HelperStreamSnapshot, IdleCommandHandle, JobParams, NativeCommandBackend, NativeFileBackend,
    OutputCursor, OutputParams, OutputView, OutputWire, PathIdentity, PrepareParams,
    PreparedShellJob, SandboxRequirement, SandboxWire, SnapshotWire, StateWire, StreamSnapshotWire,
    TextRevision, TextSnapshot, WriteGuarantee, WritePrecondition, WriteReceipt,
    HEARTBEAT_INTERVAL, HELPER_ROOT_ENV, HELPER_SERVER_NAME, HELPER_SNAPSHOT_BUDGET,
    JOB_ARG_PREFIX, LEASE_TIMEOUT, TOOL_HEARTBEAT, TOOL_KILL, TOOL_OUTPUT, TOOL_PREPARE,
    TOOL_RELEASE, TOOL_START, TOOL_STATE, TOOL_STATUS,
};
pub use bridge::{
    ActiveBashCallState, BashRegistry, FileReadInitialization, ForegroundBashGuard, ToolBridge,
    TransferError, TransferRequest,
};
pub use changes::{
    inject_write_fault, text_line_delta, ChangesAvailability, FileChangeCall, FileChangeObserver,
    FileChangeSnapshot, FileChangeStatus, FileChangeToken, SessionChangesSnapshot,
};
pub use deferred::{
    cap_external_inline_description, deferred_declaration_fingerprint, escape_json_tag_chars,
    floor_char_boundary, parse_executed_tool_metadata, render_deferred_tools_reminder,
    resolve_persisted_tool_call, resolve_registered_tool_name, strip_matching_quotes,
    truncate_deferred_summary, DeferredToolSummary, ExecutedToolMetadata, ExecutedToolOrigin,
    ReviewedDeclarations, ToolNameResolution, ToolsConfig, ToolsLoadMode,
    EXECUTED_TOOL_METADATA_KEY, EXECUTED_TOOL_METADATA_VERSION, MAX_DEFERRED_TOOL_DESC_BYTES,
    TOOL_DOCS_PER_TOOL_CAP_BYTES, TOOL_DOCS_TOTAL_BUDGET_BYTES, TOOL_EXTERNAL_DESC_CAP_BYTES,
};
pub use dispatch::{ErasedTool, ToolAdapter};
pub use file_op_lock::{
    file_paths_overlap, workspace_mutations, FileOpLock, FileOpLockGuard, FileOpLockReleaser,
    LocalFilePin, PendingFileOpLock, TrackedWorkspaceWrite, WorkspaceMutationCoordinator,
};
pub use file_read_state::{
    admissible_track_key, file_read_digest, local_stat_if_matching_len, track_key,
    validate_edit_precondition, EditGuardError, EditOpKind, EditPrecondition, FileReadEntry,
    FileReadEvidence, FileReadKey, FileReadPathMode, FileReadSnapshot, FileReadState,
    LocalFileStat, LocalReadCache, MAX_FILE_READS,
};
pub use implementations::bash::{truncate_head_tail, BashTool};
pub use implementations::load_skill::LoadSkillTool;
pub use implementations::todo::{TodoItem, TodoListSnapshot, TodoStatus};
pub use implementations::tool_call::{
    describe_bridged_argument_error, resolve_deferred_tool_call, DeferredCallRefusal,
    ResolvedDeferredCall, ToolCallArgs, ToolCallTool, DEFERRED_TOOL_CALL_REFUSAL_PREFIX,
};
pub use implementations::tool_search::{
    execute_tool_search, score_tool, tokenize, ToolSearchArgs, ToolSearchTool, DEFAULT_MAX_RESULTS,
    HARD_MAX_RESULTS,
};
pub use paths::{
    canonicalize_nearest_existing, logical_workspace_path, normalize_path, resolve_path,
    workspace_display_path,
};
pub use permission::{
    grant_for, grant_for_registered, grant_for_registered_mode, is_auto_allow, is_edit_tool,
    AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle, PermissionPreview,
    AUTO_ALLOW_TOOLS,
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
    history_summary, permission_preview, permission_preview_for, permission_preview_for_checked,
    plain_text_preview, preview_summary, tool_argument_summary,
};
pub use process_group::{
    pgid_has_live_members, reap_leader, spawn_pgid_leader_with_pipes, terminate_controlled_pgid,
    wait_leader_unreaped, ChildOwnershipGuard, LeaderExit, PgidCleanupOutcome,
};
pub use protocol::{ExecutionOwner, WorkspaceError, WorkspaceIdentity};
pub use registry::{
    PrepareError, PreparedAccess, PreparedInvocation, RegisteredTool, RegistrationAccess,
    RegistrationError, ToolOrigin, ToolSnapshot,
};
pub use rules::{
    accesses_for, anchored_workspace_root, default_sensitive_rules, path_within_roots,
    split_shell_commands, within_write_boundary, ApprovalScope, ApprovedAccessSet, AskMatch,
    BashEnforcement, PermissionPolicy, PermissionRule, PolicyCompileError, PolicyEvaluation,
    PolicyVerdict, ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool, SessionPolicy, ToolAccess,
    WritePathGuard,
};
pub use schema::{generate_schema, IntegerSchema};
pub use shell_ast::{
    classify_shell_command_safety, classify_shell_command_safety_with_probe,
    is_shell_command_read_only_ast, GitConfigProbe, ShellCommandSafety,
};
pub use shell_state::{
    has_unsafe_shell_env_override, private_state_file, OwnedStateDump, ShellState,
    ShellStateSnapshot,
};
pub use skills::{InvocationSource, LoadedSkill, PreparedSkillCall, SkillCatalog, SkillError};
pub use subagents::{
    AgentControl, AgentInterruptResult, AgentListResult, AgentListRow, AgentMessageMode,
    AgentSendResult, AgentSnapshot, AgentSpawnResult, AgentStatus, AgentWaitResult, ForkTurns,
    InterruptAgentTool, ListAgentsTool, SendAgentMessageTool, SpawnAgentTool,
    SubagentAssociation, SubagentAssociations, SubagentError, SubagentStatusPatch, ToolScope,
    TreeCleanupReport, WaitAgentTool, WaitBounds, AGENT_COORDINATION_TOOLS,
};
pub use task_logs::{
    remove_task_sidecar_dir, task_dir_for, tasks_meta_path_for, TaskLogConfig, TaskLogError,
    TaskLogPage, TaskLogStore, DEFAULT_SESSION_LIMIT_BYTES, DEFAULT_TASK_LIMIT_BYTES,
    DEFAULT_WRITER_QUEUE_CAPACITY, MAX_LOG_PAGE_BYTES,
};
pub use tasks::{
    BackgroundTask, CapacityError, KillOutcome, LogAvailability, OutputDrainState,
    RunningTaskSnapshot, ShutdownCleanupReport, StopOrigin, TaskCompleteEvent, TaskEventSink,
    TaskLifecycleEvent, TaskPhase, TaskRecordSnapshot, TaskRegistry, TaskReservation, TaskSnapshot,
    TaskStartEvent, TaskStatus, TerminationReason, DEFAULT_PIPE_DRAIN, MAX_ACTIVE_TASKS,
    MAX_COMPLETED_TASKS, MAX_UNDELIVERED_TASKS, REAP_TIMEOUT, SHUTDOWN_BUDGET, SIGTERM_GRACE,
    STOP_POST_KILL_DRAIN,
};
pub use tool::{
    mutation_intent_for, permission_denied, CaptureStatus, ImageStore, MutationIntent,
    SnapshotObserver, Tool, ToolContext, ToolControl, ToolOutputDelta, ToolOutputObserver,
    ToolRunResult, RELIABLE_OUTPUT_BLOCK_BYTES,
};
