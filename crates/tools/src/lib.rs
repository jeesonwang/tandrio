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
mod agents_md;
mod anchored;
mod backends;
mod bridge;
mod changes;
mod dispatch;
mod file_op_lock;
pub mod implementations;
pub mod interaction;
pub use interaction::run_pattern_worker;
mod paths;
pub mod permission;
mod presentation;
mod preview;
mod registry;
pub mod rules;
mod schema;
mod serde_lenient;
mod shell_state;
mod subagents;
mod tasks;
mod terminal_presentation;
mod tool;
pub use terminal_presentation::{
    terminal_presentation_metadata_bytes, terminal_reference_metadata_bytes, TerminalObserver,
    TerminalPresentation, TerminalPresentationAck, TerminalPresentationStatus,
    TerminalReferenceAck, TerminalReferenceError,
};

pub use agents_md::{
    build_gitignore, format_agents_md_discovery_reminder, git_root,
    parse_agents_md_discovery_reminder, startup_dir_chain, AgentsMdTracker, AGENTS_MD_FILENAME,
};
pub use anchored::{
    copy_nofollow, filesystem_available_bytes, open_snapshot_nofollow, relative_to_root,
    rename_nofollow, unlink_nofollow, write_nofollow, write_nofollow_with_mode, SnapshotOpen,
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
pub use bridge::{BashRegistry, ToolBridge};
pub use changes::{
    inject_write_fault, text_line_delta, ChangesAvailability, FileChangeCall, FileChangeObserver,
    FileChangeSnapshot, FileChangeStatus, FileChangeToken, SessionChangesSnapshot,
};
pub use dispatch::{ErasedTool, ToolAdapter};
pub use file_op_lock::{
    workspace_mutations, FileOpLock, FileOpLockGuard, LocalFilePin, TrackedWorkspaceWrite,
    WorkspaceMutationCoordinator,
};
pub use implementations::bash::truncate_head_tail;
pub use implementations::load_skill::LoadSkillTool;
pub use implementations::todo::{TodoItem, TodoListSnapshot, TodoStatus};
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
    history_summary, permission_preview, permission_preview_for, plain_text_preview,
    preview_summary, tool_argument_summary,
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
pub use shell_state::{private_state_file, OwnedStateDump, ShellState, ShellStateSnapshot};
pub use skills::{InvocationSource, LoadedSkill, PreparedSkillCall, SkillCatalog, SkillError};
pub use subagents::{
    SubagentAssociation, SubagentAssociations, SubagentControl, SubagentDelivery, SubagentError,
    SubagentInterruptResult, SubagentListResult, SubagentListRow, SubagentSnapshot,
    SubagentSpawnResult, SubagentStatus, SubagentStatusPatch, SubagentUpdate, SubagentWaitResult,
};
pub use tasks::{
    BackgroundTask, KillOutcome, RunningTaskSnapshot, TaskRegistry, TaskSnapshot, TaskStatus,
};
pub use tool::{
    mutation_intent_for, permission_denied, CaptureStatus, ImageStore, MutationIntent,
    SnapshotObserver, Tool, ToolContext, ToolControl, ToolOutputDelta, ToolOutputObserver,
    ToolRunResult, RELIABLE_OUTPUT_BLOCK_BYTES,
};
