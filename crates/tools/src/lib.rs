mod agent_path;
mod agents_md;
mod anchored;
pub mod auto_mode;
mod backends;
mod bridge;
mod changes;
pub mod classifier_input;
mod deferred;
mod dispatch;
mod file_op_lock;
mod file_read_state;
pub mod implementations;
pub mod interaction;
pub use interaction::run_pattern_worker;
mod name_match;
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
pub use tasks::ownership::{OwnerKey, TaskDirectory, TransferError, TransferReservation};
mod terminal_presentation;
mod tool;
pub use terminal_presentation::{
    terminal_presentation_metadata_bytes, terminal_reference_metadata_bytes, TerminalObserver,
    TerminalPresentation, TerminalPresentationAck, TerminalPresentationStatus,
    TerminalReferenceAck, TerminalReferenceError,
};

pub use agent_path::{AgentPath, PathError};
pub use agents_md::{
    ancestor_dirs, build_gitignore, escape_agents_md_body, format_agents_md_discovery_reminder,
    format_startup_agents_md, format_startup_agents_md_with_mode, git_root, is_ignored,
    parse_agents_md_compaction_manifest, parse_agents_md_discovery_reminder,
    parse_agents_md_reminder_paths, startup_candidate_paths, startup_dir_chain, unescape_xml_attr,
    AgentsMdTracker, FormattedStartupAgentsMd, ParsedAgentsMdReminder, AGENTS_MD_DISCOVERY_PREFIX,
    AGENTS_MD_FILENAME, AGENTS_MD_MANIFEST_BEGIN, AGENTS_MD_MANIFEST_END,
    DEFAULT_STARTUP_AGENTS_MD_MAX_BYTES, MAX_COMPACTION_AGENTS_MD_INLINE_BYTES,
    MAX_COMPACTION_AGENTS_MD_MANIFEST_BYTES, MAX_COMPACTION_AGENTS_MD_PATHS,
    STARTUP_AGENTS_MD_MAX_INLINE_BYTES,
};
pub use anchored::{
    copy_nofollow, filesystem_available_bytes, open_snapshot_nofollow, read_dir_nofollow_limited,
    read_regular_bounded_nofollow, relative_to_root, rename_nofollow, unlink_nofollow,
    write_nofollow, write_nofollow_with_mode, BoundedRegularRead, SnapshotOpen,
};
pub use auto_mode::{
    evaluate_workspace_edit_fast_path, is_auto_protected_write_path, is_auto_safe_tool,
    resolve_local_target, FastPathEscalation, FastPathOutcome, VerifiedEditTarget, AUTO_SAFE_TOOLS,
};
pub use backends::{
    command_model_text, ensure_command_sandbox, job_token, BackendAuthorityId, BackendError,
    BackendErrorKind, BackendOperationContext, BackendResult, BackendShell, ByteSpan,
    ClientCommandBackend, CommandBackend, CommandCompletion, CommandExit, CommandHandle,
    CommandOutput, CommandSpec, CommandStartAdmission, DirectoryEntry, DirectoryEntryKind,
    FileBackend, FileIntent, HeartbeatReport, HelperCommandBackend, HelperExit, HelperJobId,
    HelperJobStatus, HelperOutput, HelperSnapshot, HelperStreamSnapshot, IdleCommandHandle,
    JobParams, NativeCommandBackend, NativeFileBackend, OutputCursor, OutputMonitoring,
    OutputParams, OutputView, OutputWire, PathIdentity, PrepareParams, PreparedShellJob,
    ReadonlyEnvPolicy, SandboxRequirement, SandboxWire, SnapshotWire, StateWire,
    StreamSnapshotWire, TextRevision, TextSnapshot, WriteGuarantee, WritePrecondition,
    WriteReceipt, HEARTBEAT_INTERVAL, HELPER_ROOT_ENV, HELPER_SERVER_NAME, HELPER_SNAPSHOT_BUDGET,
    JOB_ARG_PREFIX, LEASE_TIMEOUT, TOOL_HEARTBEAT, TOOL_KILL, TOOL_OUTPUT, TOOL_PREPARE,
    TOOL_RELEASE, TOOL_START, TOOL_STATE, TOOL_STATUS,
};
pub use bridge::{
    BackgroundTaskPolicy, BashRegistry, FileReadInitialization, FinishPolicy, ToolBridge,
};
#[cfg(any(test, feature = "test-support"))]
pub use changes::inject_write_fault;
pub use changes::{
    text_line_delta, ChangesAvailability, FileChangeCall, FileChangeObserver, FileChangeSnapshot,
    FileChangeStatus, FileChangeToken, SessionChangesSnapshot, TurnDiffSnapshot,
};
pub use classifier_input::{
    bounded_text, build_mcp_classifier_input, mask_sensitive_json,
    mask_sensitive_json_preserving_newlines, project_tool_call_classifier_input, redact_and_bound,
    redact_sensitive_text, redact_sensitive_text_multiline, McpToolHints,
};
pub use deferred::{
    cap_external_inline_description, deferred_declaration_fingerprint, escape_json_tag_chars,
    floor_char_boundary, parse_executed_tool_metadata, render_deferred_tools_reminder,
    resolve_persisted_tool_call, resolve_registered_tool_name, strip_matching_quotes,
    strip_mcp_prefix, truncate_deferred_summary, DeferredToolSummary, ExecutedToolMetadata,
    ExecutedToolOrigin, ReviewedDeclarations, ToolNameResolution, ToolsConfig, ToolsLoadMode,
    EXECUTED_TOOL_METADATA_KEY, EXECUTED_TOOL_METADATA_VERSION, MAX_DEFERRED_CATALOG_BYTES,
    MAX_DEFERRED_TOOL_DESC_BYTES, TOOL_DOCS_PER_TOOL_CAP_BYTES, TOOL_DOCS_TOTAL_BUDGET_BYTES,
    TOOL_EXTERNAL_DESC_CAP_BYTES,
};
pub use dispatch::{ErasedTool, ToolAdapter};
pub use file_op_lock::{
    file_paths_overlap, workspace_mutations, FileOpLock, FileOpLockGuard, FileOpLockReleaser,
    LocalFilePin, PendingFileOpLock, TrackedWorkspaceWrite, WorkspaceMutationCoordinator,
};
pub use file_read_state::{
    admissible_track_key, file_read_digest, read_mention_text, read_native_mention, track_key,
    validate_edit_precondition, EditGuardError, EditOpKind, EditPrecondition, FileReadEntry,
    FileReadEvidence, FileReadKey, FileReadPathMode, FileReadSnapshot, FileReadState, MentionRead,
    MentionReadError, MAX_FILE_READS,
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
    canonicalize_nearest_existing, format_session_display_path,
    format_session_display_path_lexical, logical_workspace_path, normalize_path, resolve_path,
    resolve_session_path, scrub_home_dir_text, scrub_home_dir_text_lexical,
    scrub_home_dir_text_with_mode, terminal_file_path, workspace_display_path,
};
pub use permission::{
    grant_for, grant_for_registered_mode, grant_for_registered_mode_with_home, is_auto_allow,
    is_edit_tool, ApprovalReply, AtomicPermission, OnceApprovalBinding, OnceApprovalReason,
    OnceApprovalReceipt, OnceApprovalReply, OnceApprovalRequest, PermissionDecision,
    PermissionGrant, PermissionHandle, PermissionPreview, PermissionRequirement, AUTO_ALLOW_TOOLS,
};
pub use presentation::{
    bounded_display_text, clamp_display_text, mcp_display, mcp_display_from_origin,
    mcp_header_summary, mcp_status_label, needs_terminal_escape, redact_display_text,
    sanitize_display_text, sanitize_restored_display, sanitize_skill_display, skill_header_summary,
    skill_status_label, started_display, started_display_for, started_display_for_with_home,
    started_display_for_with_home_and_mode, started_display_with_home,
    started_display_with_home_and_mode, DiffHunk, DiffLine, DiffLineKind, EditDisplay, EditKind,
    ExecuteDisplay, ListDisplay, ListRow, McpDisplay, McpResultPreview, ReadDisplay, SearchDisplay,
    SearchGroup, SearchLine, SearchLineKind, SkillDisplay, TaskDisplay, TaskItem, ToolDisplayData,
    ToolDisplayStatus, MAX_DISPLAY_BYTES, MCP_REWIND_NOTE, MCP_STATUS_RUNNING, MCP_UNKNOWN_RESULT,
    SKILL_STATUS_LOADING, TOOL_DISPLAY_VERSION,
};
pub use preview::{
    compact_failure_reason, history_summary, history_summary_with_home,
    history_summary_with_home_and_mode, path_failure_summary, permission_preview,
    permission_preview_for_checked, permission_preview_for_checked_target, plain_text_preview,
    preview_summary, tool_argument_summary,
};
pub use process_group::{
    pgid_has_live_members, reap_leader, spawn_pgid_leader_with_pipes, terminate_controlled_pgid,
    wait_leader_unreaped, ChildOwnershipGuard, LeaderExit, PgidCleanupOutcome,
};
pub use protocol::{ExecutionOwner, WorkspaceError, WorkspaceIdentity};
pub use registry::{
    is_valid_mcp_qualified_tool_name, matches_legacy_bash, PrepareError, PreparedAccess,
    PreparedInvocation, RegisteredTool, RegistrationAccess, RegistrationError, ToolLookupError,
    ToolOrigin, ToolSnapshot,
};
pub use rules::shell_policy::{
    materialize_shell_accesses, LocalShellPathEvidence, ResolvedShellAccess,
    ShellDestinationEvidence, ShellMaterialization, ShellPathResolution, ShellPolicyEvaluation,
};
pub use rules::{
    accesses_for, accesses_for_with_home, anchored_workspace_root, default_sensitive_rules,
    path_within_roots, split_shell_commands, within_write_boundary, ApprovalScope,
    ApprovedAccessSet, AskMatch, BashEnforcement, PermissionPolicy, PermissionRule,
    PolicyCompileError, PolicyEvaluation, PolicyVerdict, ReadGuardPhase, ReadPathGuard, RuleAction,
    RuleTool, SessionPolicy, ToolAccess, WritePathGuard,
};
pub use schema::{generate_schema, IntegerSchema};
pub use shell_ast::access::{
    analyze_shell_command, DangerousShellKind, DangerousShellOperation, ShellAccessKind,
    ShellAnalysis, ShellAnalysisContext, ShellAnalysisIssue, ShellDeferredWrite,
    ShellDestinationMode, ShellEnvironmentEvidence, ShellFileAccess, ShellPathExtent,
    ShellTransferKind,
};
pub use shell_ast::{
    classify_shell_command_safety, classify_shell_command_safety_with_probe, git_inspection_trust,
    is_shell_command_read_only_ast, verified_system_reader, GitConfigProbe, InspectionTrust,
    ShellCommandSafety,
};
pub use shell_state::{
    has_unsafe_shell_env_override, is_unsafe_startup_env_key, private_state_file,
    resolve_posix_shell, OwnedStateDump, ShellState, ShellStateSnapshot,
};
pub use skills::{InvocationSource, LoadedSkill, PreparedSkillCall, SkillCatalog, SkillError};
pub use subagents::{
    cap_list_agent_message_tail, AgentControl, AgentInterruptResult, AgentListResult, AgentListRow,
    AgentMessageMode, AgentSendResult, AgentSnapshot, AgentSpawnResult, AgentStatus,
    AgentWaitResult, ForkTurns, HostCancelOutcome, InterruptAgentTool, ListAgentsTool,
    SendAgentMessageArgs, SendAgentMessageTool, SpawnAgentArgs, SpawnAgentTool,
    SubagentAssociation, SubagentAssociations, SubagentError, SubagentSkillInput,
    SubagentStatusPatch, SubagentUserSubmitOutcome, ToolScope, TreeCleanupReport, WaitAgentTool,
    WaitBounds, AGENT_COORDINATION_TOOLS, LIST_AGENTS_MAX_MESSAGE_BYTES,
    LIST_AGENTS_MAX_RESPONSE_BYTES, LIST_AGENTS_TRUNCATION_PREFIX,
};
pub use task_logs::{
    decode_log_prefix, first_decodable_unit_len, remove_task_sidecar_dir, task_dir_for,
    tasks_meta_path_for, TaskLogConfig, TaskLogError, TaskLogPage, TaskLogRawPage, TaskLogStore,
    DEFAULT_SAFE_LOG_PAGE_BYTES, DEFAULT_SESSION_LIMIT_BYTES, DEFAULT_TASK_LIMIT_BYTES,
    DEFAULT_WRITER_QUEUE_CAPACITY, MAX_LOG_PAGE_BYTES,
};
pub use tasks::{
    BackgroundTask, CapacityError, CommandPause, DeliveryProof, DeliveryProofKind, KillOutcome,
    LogAvailability, ObservationBatch, ObservationProof, RunningTaskSnapshot,
    ShutdownCleanupReport, StallEvidence, StallView, StopOrigin, SubmissionAnchor,
    TaskCompleteEvent, TaskEventSink, TaskLifecycleEvent, TaskOrigin, TaskOriginRef, TaskPhase,
    TaskProgress, TaskRecordSnapshot, TaskRegistration, TaskRegistry, TaskReservation,
    TaskSnapshot, TaskStartEvent, TaskStatus, TaskSupervisor, TerminationReason, WaitBatch,
    WaitItem, WaitReason, DEFAULT_PIPE_DRAIN, MAX_ACTIVE_TASKS, MAX_COMPLETED_TASKS,
    MAX_UNDELIVERED_TASKS, SHUTDOWN_BUDGET, SIGTERM_GRACE, STOP_POST_KILL_DRAIN,
};
pub use tool::{
    mutation_intent_for, permission_denied, CaptureStatus, ClassifierProjection, ImageStore,
    MutationIntent, ShellDispatchCheck, SnapshotObserver, StallDiagnostic, TaskObservation,
    TaskOperation, TaskVisibleProof, Tool, ToolContext, ToolControl, ToolOutputDelta,
    ToolOutputObserver, ToolRunResult, RELIABLE_OUTPUT_BLOCK_BYTES,
};
