use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use protocol::{ConversationItem, InvocationOutcome};

use crate::agent_path::{AgentPath, PathError};
use crate::paths::floor_char_boundary;
use crate::presentation::MAX_DISPLAY_BYTES;
use crate::schema::IntegerSchema;
use crate::task_logs::TaskLogPage;
use crate::tasks::{KillOutcome, ShutdownCleanupReport, TaskRecordSnapshot};
use crate::tool::{Tool, ToolContext, ToolRunResult};

const MAX_MESSAGE_BYTES: usize = 64 * 1024;
const MAX_WAIT_MS: i64 = 300_000;

fn default_wait_timeout_ms() -> i64 {
    10_000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum SubagentDelivery {
    #[default]
    Steer,
    Queue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentUpdate {
    pub agent_id: String,
    pub status: SubagentStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentWaitResult {
    pub updated: Vec<SubagentUpdate>,
    pub timed_out: bool,
    pub interrupted: bool,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentListRow {
    pub agent_id: String,
    pub status: SubagentStatus,
    pub resident: bool,
    pub reloadable: bool,
    pub submission_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentListResult {
    pub agents: Vec<SubagentListRow>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentInterruptResult {
    pub agent_id: String,
    pub previous_status: SubagentStatus,
    pub status: SubagentStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentSpawnResult {
    pub agent_id: String,
    pub submission_id: String,
    pub status: SubagentStatus,
    pub resident: bool,
    pub reloadable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentSnapshot {
    pub agent_id: String,
    pub submission_id: Option<String>,
    pub status: SubagentStatus,
    pub resident: bool,
    pub reloadable: bool,
    pub message: Option<String>,
    pub result_truncated: bool,
    pub session_path: Option<String>,
    pub reload_failure: Option<String>,
    #[serde(default)]
    pub task_line: Option<String>,
    // Tool activity and the latest follow-up stay in memory. Metadata skips them.
    #[serde(default, skip_serializing)]
    pub activity_name: Option<String>,
    #[serde(default, skip_serializing)]
    pub activity_summary: Option<String>,
    #[serde(default)]
    pub segment_started_at: Option<String>,
    #[serde(default, skip_serializing)]
    pub follow_up: Option<SubagentDelivery>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubagentError {
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),
    #[error("subagent not found")]
    NotFound,
    #[error("subagent is not resumable: {0}")]
    NotResumable(String),
    #[error("subagent name conflict: {0}")]
    NameConflict(String),
    #[error("subagent capacity exceeded")]
    CapacityExceeded,
    #[error("subagent result too large: {0}")]
    ResultTooLarge(String),
    #[error("subagent operation cancelled")]
    Cancelled,
    #[error("subagents are shutting down")]
    ShuttingDown,
    /// Stored for callers. Display and model text omit the raw string so a
    /// persistence failure cannot echo credentials.
    #[error("subagent persistence failed")]
    Persistence(String),
    /// Stored for callers. Display and model text omit the raw string so a
    /// runtime failure cannot echo credentials.
    #[error("subagent runtime failed")]
    Runtime(String),
}

#[async_trait]
pub trait SubagentControl: Send + Sync {
    async fn spawn(
        &self,
        message: String,
        cancel: &CancellationToken,
    ) -> Result<SubagentSpawnResult, SubagentError>;
    async fn send_message(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
        cancel: &CancellationToken,
    ) -> Result<String, SubagentError>;
    async fn wait(
        &self,
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> Result<SubagentWaitResult, SubagentError>;
    async fn interrupt(&self, id: &str) -> Result<SubagentInterruptResult, SubagentError>;
    async fn list(&self) -> Result<SubagentListResult, SubagentError>;
    async fn close_all(&self) -> Result<(), SubagentError>;
    async fn shutdown(&self) -> Result<(), SubagentError>;
    async fn snapshots(&self) -> Result<Vec<SubagentSnapshot>, SubagentError>;
    fn has_open_agents(&self) -> bool;
    /// Child JSONL for a closed view. A symlink at any path component, a missing
    /// file, or a damaged line is an error. The error does not include the path
    /// or file bytes.
    fn read_transcript(&self, id: &str) -> Result<Vec<ConversationItem>, SubagentError>;
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpawnSubagentArgs {
    #[schemars(
        description = "Initial task text. Must be non-blank and at most 64 KiB of UTF-8 bytes. Spaces and newlines are preserved."
    )]
    message: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendSubagentMessageArgs {
    #[schemars(description = "Id of a subagent in this session. Matched exactly.")]
    id: String,
    #[schemars(
        description = "Follow-up text. Must be non-blank and at most 64 KiB of UTF-8 bytes. Spaces and newlines are preserved."
    )]
    message: String,
    #[serde(default)]
    #[schemars(
        description = "steer or queue. Defaults to steer. Only steer and queue are accepted."
    )]
    delivery: SubagentDelivery,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WaitSubagentArgs {
    #[serde(default = "default_wait_timeout_ms")]
    #[schemars(
        with = "IntegerSchema",
        default = "default_wait_timeout_ms",
        description = "Milliseconds to wait. There is no id list. Default 10000. Maximum 300000. 0 returns immediately."
    )]
    timeout_ms: i64,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct InterruptSubagentArgs {
    #[schemars(description = "Id of the subagent whose current turn should be cancelled.")]
    id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListSubagentArgs {}

#[derive(Serialize)]
struct AcceptedSubmission {
    submission_id: String,
}

pub(crate) struct SpawnSubagentTool {
    pub(crate) control: Arc<dyn SubagentControl>,
}

pub(crate) struct SendSubagentMessageTool {
    pub(crate) control: Arc<dyn SubagentControl>,
}

pub(crate) struct WaitSubagentTool {
    pub(crate) control: Arc<dyn SubagentControl>,
}

pub(crate) struct InterruptSubagentTool {
    pub(crate) control: Arc<dyn SubagentControl>,
}

pub(crate) struct ListSubagentsTool {
    pub(crate) control: Arc<dyn SubagentControl>,
}

#[async_trait]
impl Tool for SpawnSubagentTool {
    type Args = SpawnSubagentArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "spawn_subagent"
    }

    fn description(&self) -> &'static str {
        "Start a subagent and return once its initial task is accepted.\n\n\
         Usage notes:\n\
         - Pass message, the task text. It must be non-blank and at most 64 KiB of UTF-8 bytes.\n\
         - Returns agent_id, submission_id, status, resident, and reloadable. It does not wait for the task to finish."
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        if let Err(rejected) = validate_message(&args.message) {
            return invalid_arguments(rejected);
        }
        match self.control.spawn(args.message, &ctx.cancel).await {
            Ok(result) => success_json(&result, "spawn_subagent"),
            Err(err) => tool_error(err),
        }
    }
}

#[async_trait]
impl Tool for SendSubagentMessageTool {
    type Args = SendSubagentMessageArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "send_subagent_message"
    }

    fn description(&self) -> &'static str {
        "Send a follow-up to a subagent in this session.\n\n\
         Usage notes:\n\
         - Pass id and message. delivery is steer or queue and defaults to steer. Only steer and queue are accepted.\n\
         - Returns submission_id when the input is accepted. Acceptance does not mean the task has finished."
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        if let Err(rejected) = validate_id(&args.id) {
            return invalid_arguments(rejected);
        }
        if let Err(rejected) = validate_message(&args.message) {
            return invalid_arguments(rejected);
        }
        match self
            .control
            .send_message(&args.id, args.message, args.delivery, &ctx.cancel)
            .await
        {
            Ok(submission_id) => success_json(
                &AcceptedSubmission { submission_id },
                "send_subagent_message",
            ),
            Err(err) => tool_error(err),
        }
    }
}

#[async_trait]
impl Tool for WaitSubagentTool {
    type Args = WaitSubagentArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "wait_subagent"
    }

    fn description(&self) -> &'static str {
        "Wait for subagent updates in this session.\n\n\
         Usage notes:\n\
         - Pass timeout_ms only. There is no id list. The default timeout_ms is 10000 and the maximum is 300000. 0 returns immediately.\n\
         - Reports only agent_id and the current status. It does not report bash tasks and does not include message bodies."
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let timeout_ms = match validate_timeout(args.timeout_ms) {
            Ok(timeout_ms) => timeout_ms,
            Err(rejected) => return invalid_arguments(rejected),
        };
        match self.control.wait(timeout_ms, &ctx.cancel).await {
            Ok(result) => success_json(&bound_wait(result), "wait_subagent"),
            Err(err) => tool_error(err),
        }
    }
}

#[async_trait]
impl Tool for InterruptSubagentTool {
    type Args = InterruptSubagentArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "interrupt_subagent"
    }

    fn description(&self) -> &'static str {
        "Cancel a subagent's current turn without unloading it.\n\n\
         Usage notes:\n\
         - Pass id. Returns previous_status and the status after cancellation.\n\
         - Does not publish Interrupted and does not release the resident slot."
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        if let Err(rejected) = validate_id(&args.id) {
            return invalid_arguments(rejected);
        }
        match self.control.interrupt(&args.id).await {
            Ok(result) => success_json(&result, "interrupt_subagent"),
            Err(err) => tool_error(err),
        }
    }
}

#[async_trait]
impl Tool for ListSubagentsTool {
    type Args = ListSubagentArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "list_subagents"
    }

    fn description(&self) -> &'static str {
        "List subagents for this session.\n\n\
         Usage notes:\n\
         - Takes no arguments.\n\
         - Returns agents and truncated. Each row has agent_id, status, resident, reloadable, and submission_id, and no message body."
    }

    async fn run(&self, _ctx: &ToolContext, _args: Self::Args) -> Self::Output {
        match self.control.list().await {
            Ok(result) => success_json(&bound_list(result), "list_subagents"),
            Err(err) => tool_error(err),
        }
    }
}

fn validate_message(message: &str) -> Result<(), &'static str> {
    // Whitespace-only text is blank. Any accepted message is passed through unchanged.
    if message.trim().is_empty() {
        return Err("Message must not be blank.");
    }
    if message.len() > MAX_MESSAGE_BYTES {
        return Err("Message exceeds 64 KiB.");
    }
    Ok(())
}

fn validate_id(id: &str) -> Result<(), &'static str> {
    if id.trim().is_empty() {
        return Err("ID must not be blank.");
    }
    Ok(())
}

fn validate_timeout(timeout_ms: i64) -> Result<u64, &'static str> {
    if !(0..=MAX_WAIT_MS).contains(&timeout_ms) {
        return Err("timeout_ms must be from 0 to 300000.");
    }
    Ok(timeout_ms as u64)
}

fn invalid_arguments(message: &str) -> ToolRunResult {
    let text = error_json("invalid_arguments", message);
    ToolRunResult::new(false, text, "invalid_arguments")
}

fn tool_error(err: SubagentError) -> ToolRunResult {
    let (category, message) = match &err {
        SubagentError::InvalidArguments(detail) => ("invalid_arguments", detail.clone()),
        SubagentError::NotFound => (
            "not_found",
            "No subagent with that id exists in this session.".to_string(),
        ),
        SubagentError::NotResumable(reason) => (
            "not_resumable",
            if reason.trim().is_empty() {
                "That subagent cannot be resumed.".to_string()
            } else {
                format!("That subagent cannot be resumed: {reason}")
            },
        ),
        SubagentError::NameConflict(detail) => (
            "name_conflict",
            if detail.trim().is_empty() {
                "An agent with that task_name already exists under this parent.".to_string()
            } else {
                detail.clone()
            },
        ),
        SubagentError::CapacityExceeded => (
            "capacity_exceeded",
            "The subagent limit has been reached.".to_string(),
        ),
        SubagentError::ResultTooLarge(detail) => (
            "result_too_large",
            if detail.trim().is_empty() {
                "Result exceeded 16 KiB; retry with a narrower path_prefix.".to_string()
            } else {
                detail.clone()
            },
        ),
        SubagentError::Cancelled => (
            "cancelled",
            "The subagent operation was cancelled.".to_string(),
        ),
        SubagentError::ShuttingDown => {
            ("shutting_down", "Subagents are shutting down.".to_string())
        }
        SubagentError::Persistence(_) => (
            "persistence",
            "Subagent state could not be saved.".to_string(),
        ),
        SubagentError::Runtime(_) => ("runtime", "The subagent runtime failed.".to_string()),
    };
    let text = error_json(category, &message);
    let outcome = if matches!(err, SubagentError::Cancelled) {
        InvocationOutcome::Cancelled
    } else {
        InvocationOutcome::Failed
    };
    ToolRunResult::from_outcome(outcome, text, category)
}

fn error_json(category: &str, message: &str) -> String {
    let body = serde_json::json!({
        "error": category,
        "message": message,
    });
    serde_json::to_string(&body).unwrap_or_else(|_| format!("{{\"error\":\"{category}\"}}"))
}

fn success_json(value: &impl Serialize, summary: &str) -> ToolRunResult {
    match serde_json::to_string(value) {
        Ok(text) if text.len() <= MAX_DISPLAY_BYTES => ToolRunResult::new(true, text, summary),
        Ok(_) => tool_error(SubagentError::Runtime(
            "subagent result exceeded 16 KiB".to_string(),
        )),
        Err(_) => tool_error(SubagentError::Runtime(
            "subagent result could not be encoded".to_string(),
        )),
    }
}

fn json_len(value: &impl Serialize) -> usize {
    serde_json::to_string(value)
        .map(|text| text.len())
        .unwrap_or(usize::MAX)
}

/// Keep a legal JSON prefix. Rows leave from the tail, so resident rows already
/// placed at the front stay. The encoded document is never passed to a text clamp.
fn bound_list(mut result: SubagentListResult) -> SubagentListResult {
    if json_len(&result) <= MAX_DISPLAY_BYTES {
        return result;
    }
    result.truncated = true;
    while !result.agents.is_empty() && json_len(&result) > MAX_DISPLAY_BYTES {
        result.agents.pop();
    }
    result
}

fn bound_wait(mut result: SubagentWaitResult) -> SubagentWaitResult {
    if json_len(&result) <= MAX_DISPLAY_BYTES {
        return result;
    }
    result.truncated = true;
    while !result.updated.is_empty() && json_len(&result) > MAX_DISPLAY_BYTES {
        result.updated.pop();
    }
    result
}

// --- MultiAgent V2 contracts and 5 model tools ---

pub const V2_AGENT_COORDINATION_TOOLS: &[&str] = &[
    "spawn_agent",
    "send_agent_message",
    "interrupt_agent",
    "list_agents",
    "wait_agent",
];

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolScope {
    #[default]
    All,
    AllowSet(BTreeSet<String>),
    Exclude(BTreeSet<String>),
}

impl ToolScope {
    pub fn allows(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::AllowSet(allowed) => allowed.contains(name),
            Self::Exclude(excluded) => !excluded.contains(name),
        }
    }

    pub fn intersect(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::All, x) | (x, Self::All) => x.clone(),
            (Self::AllowSet(a), Self::AllowSet(b)) => {
                Self::AllowSet(a.intersection(b).cloned().collect())
            }
            (Self::AllowSet(allowed), Self::Exclude(excluded))
            | (Self::Exclude(excluded), Self::AllowSet(allowed)) => {
                Self::AllowSet(allowed.difference(excluded).cloned().collect())
            }
            (Self::Exclude(a), Self::Exclude(b)) => {
                Self::Exclude(a.union(b).cloned().collect())
            }
        }
    }

    pub fn without_coordination(&self) -> Self {
        let coord: BTreeSet<String> = V2_AGENT_COORDINATION_TOOLS
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        match self {
            Self::All => Self::Exclude(coord),
            Self::AllowSet(allowed) => Self::AllowSet(allowed.difference(&coord).cloned().collect()),
            Self::Exclude(excluded) => Self::Exclude(excluded.union(&coord).cloned().collect()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    PendingInit,
    Running,
    Completed,
    Errored,
    Interrupted,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentMessageMode {
    Steer,
    Queue,
    Note,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ForkTurns {
    #[default]
    All,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitBounds {
    pub min_ms: u64,
    pub default_ms: u64,
    pub max_ms: u64,
}

impl WaitBounds {
    pub const DEFAULT: Self = Self {
        min_ms: 10_000,
        default_ms: 30_000,
        max_ms: 3_600_000,
    };

    pub fn validate(&self) -> Result<(), String> {
        if self.min_ms == 0 {
            return Err("wait_bounds.min_ms must be greater than 0".into());
        }
        if self.min_ms > self.default_ms {
            return Err("wait_bounds.min_ms must not exceed default_ms".into());
        }
        if self.default_ms > self.max_ms {
            return Err("wait_bounds.default_ms must not exceed max_ms".into());
        }
        Ok(())
    }
}

impl Default for WaitBounds {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSpawnResult {
    pub task_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSendResult {
    pub accepted: bool,
    pub message_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentListRow {
    pub agent_name: String,
    pub agent_status: AgentStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentListResult {
    pub agents: Vec<AgentListRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInterruptResult {
    pub previous_status: AgentStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentWaitResult {
    pub message: String,
    pub timed_out: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSnapshotV2 {
    pub root_session_id: String,
    pub session_id: String,
    pub parent_session_id: String,
    pub canonical_path: String,
    pub task_name: String,
    pub role_name: String,
    pub status: AgentStatus,
    pub resident: bool,
    pub resumable: bool,
    pub last_turn_id: Option<String>,
    pub message: Option<String>,
    pub result_truncated: bool,
    pub session_path: Option<String>,
    pub reload_failure: Option<String>,
    #[serde(default)]
    pub task_line: Option<String>,
    #[serde(default, skip_serializing)]
    pub activity_name: Option<String>,
    #[serde(default, skip_serializing)]
    pub activity_summary: Option<String>,
    #[serde(default)]
    pub segment_started_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TreeCleanupReport {
    pub unconfirmed_agent_paths: Vec<String>,
    pub cleanup_unconfirmed_task_ids: Vec<String>,
    pub timed_out: bool,
    pub errors: Vec<(String, String)>,
}

impl TreeCleanupReport {
    pub fn is_clean(&self) -> bool {
        self.unconfirmed_agent_paths.is_empty()
            && self.cleanup_unconfirmed_task_ids.is_empty()
            && !self.timed_out
            && self.errors.is_empty()
    }

    pub fn to_shutdown_report(&self) -> ShutdownCleanupReport {
        ShutdownCleanupReport {
            cleanup_unconfirmed_task_ids: self.cleanup_unconfirmed_task_ids.clone(),
            timed_out: self.timed_out,
        }
    }
}

#[async_trait]
pub trait AgentControl: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    async fn spawn_agent(
        &self,
        task_name: &str,
        message: String,
        agent_type: Option<&str>,
        fork_turns: ForkTurns,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
        caller_turn_id: Option<&str>,
        caller_call_id: &str,
        cancel: &CancellationToken,
    ) -> Result<AgentSpawnResult, SubagentError>;

    async fn send_agent_message(
        &self,
        target: &str,
        message: String,
        mode: AgentMessageMode,
        caller_turn_id: Option<&str>,
        caller_call_id: &str,
        cancel: &CancellationToken,
    ) -> Result<AgentSendResult, SubagentError>;

    async fn interrupt_agent(
        &self,
        target: &str,
        caller_turn_id: Option<&str>,
        caller_call_id: &str,
    ) -> Result<AgentInterruptResult, SubagentError>;

    async fn list_agents(&self, path_prefix: Option<&str>)
        -> Result<AgentListResult, SubagentError>;

    async fn wait_agent(
        &self,
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> Result<AgentWaitResult, SubagentError>;

    async fn terminate_agent(&self, target_path: &str) -> Result<TreeCleanupReport, SubagentError>;

    async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError>;

    async fn snapshots(&self) -> Result<Vec<AgentSnapshotV2>, SubagentError>;

    fn has_open_agents(&self) -> bool;

    /// Child JSONL for a closed view. A symlink at any path component, a missing
    /// file, or a damaged line is an error. The error does not include the path
    /// or file bytes.
    fn read_transcript(&self, target_path: &str) -> Result<Vec<ConversationItem>, SubagentError>;

    async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError>;

    async fn read_tree_task_log_page(
        &self,
        owner_session_id: Option<&str>,
        task_id: &str,
        offset: u64,
        length: usize,
    ) -> Result<TaskLogPage, SubagentError>;

    async fn kill_tree_task(
        &self,
        owner_session_id: Option<&str>,
        task_id: &str,
    ) -> Result<KillOutcome, SubagentError>;
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnAgentArgs {
    #[schemars(
        description = "Unique lowercase task name ([a-z0-9_]+, excluding 'root') under the caller."
    )]
    pub task_name: String,
    #[schemars(
        description = "Initial task text. Must be non-blank and at most 64 KiB of UTF-8 bytes. Spaces and newlines are preserved."
    )]
    pub message: String,
    #[serde(default)]
    #[schemars(description = "Optional agent role name from the available role catalog.")]
    pub agent_type: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Optional context fork mode: 'all' (default, inherit parent prefix up to this call) or 'none' (fresh context)."
    )]
    pub fork_turns: Option<String>,
    #[serde(default)]
    #[schemars(description = "Optional model override token.")]
    pub model: Option<String>,
    #[serde(default)]
    #[schemars(description = "Optional reasoning effort override.")]
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendAgentMessageArgs {
    #[schemars(
        description = "Canonical or relative path of the target agent in this tree (for example '/root/build', 'recovery', or '/root')."
    )]
    pub target: String,
    #[schemars(
        description = "Message text. Must be non-blank and at most 64 KiB of UTF-8 bytes. Spaces and newlines are preserved."
    )]
    pub message: String,
    #[schemars(description = "Delivery mode: 'steer', 'queue', or 'note'. Required with no default.")]
    pub mode: AgentMessageMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InterruptAgentArgs {
    #[schemars(
        description = "Canonical or relative path of the non-root, non-self agent in this tree whose active turn should be interrupted."
    )]
    pub target: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListAgentsArgs {
    #[serde(default)]
    #[schemars(
        description = "Optional canonical or relative path prefix to filter resident agents (matches target and descendants by full path segment)."
    )]
    pub path_prefix: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitAgentArgs {
    #[serde(default)]
    #[schemars(
        with = "IntegerSchema",
        description = "Optional wait timeout in milliseconds."
    )]
    pub timeout_ms: Option<i64>,
}

pub struct SpawnAgentTool {
    pub(crate) control: Arc<dyn AgentControl>,
}

pub struct SendAgentMessageTool {
    pub(crate) control: Arc<dyn AgentControl>,
}

pub struct InterruptAgentTool {
    pub(crate) control: Arc<dyn AgentControl>,
}

pub struct ListAgentsTool {
    pub(crate) control: Arc<dyn AgentControl>,
}

pub struct WaitAgentTool {
    pub(crate) control: Arc<dyn AgentControl>,
    pub(crate) wait_bounds: WaitBounds,
}

impl SpawnAgentTool {
    pub fn new(control: Arc<dyn AgentControl>) -> Self {
        Self { control }
    }
}

impl SendAgentMessageTool {
    pub fn new(control: Arc<dyn AgentControl>) -> Self {
        Self { control }
    }
}

impl InterruptAgentTool {
    pub fn new(control: Arc<dyn AgentControl>) -> Self {
        Self { control }
    }
}

impl ListAgentsTool {
    pub fn new(control: Arc<dyn AgentControl>) -> Self {
        Self { control }
    }
}

impl WaitAgentTool {
    pub fn new(control: Arc<dyn AgentControl>, wait_bounds: WaitBounds) -> Self {
        Self {
            control,
            wait_bounds,
        }
    }
}

fn normalize_optional_trimmed(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn require_call_id(ctx: &ToolContext) -> Result<&str, ToolRunResult> {
    match ctx.call_id.as_deref().map(str::trim) {
        Some(id) if !id.is_empty() => Ok(id),
        _ => Err(tool_error(SubagentError::Runtime(
            "missing runtime tool call_id".to_string(),
        ))),
    }
}

#[async_trait]
impl Tool for SpawnAgentTool {
    type Args = SpawnAgentArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "spawn_agent"
    }

    fn description(&self) -> &'static str {
        "Spawn a child agent under the caller and return once its path and initial task are accepted.\n\n\
         Usage notes:\n\
         - task_name must be a unique [a-z0-9_]+ segment under the caller (not 'root').\n\
         - message must be non-blank and at most 64 KiB of UTF-8 bytes; newlines are preserved.\n\
         - fork_turns defaults to 'all' (inherit parent prefix up to this call) or can be 'none'."
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        if let Err(err) = AgentPath::validate_task_name(&args.task_name) {
            return invalid_arguments(&err.to_string());
        }
        if let Err(rejected) = validate_message(&args.message) {
            return invalid_arguments(rejected);
        }
        let agent_type = normalize_optional_trimmed(args.agent_type);
        let fork_turns = match normalize_optional_trimmed(args.fork_turns).as_deref() {
            None | Some("all") => ForkTurns::All,
            Some("none") => ForkTurns::None,
            Some(other) => {
                return invalid_arguments(&format!(
                    "invalid fork_turns '{other}'; expected 'all' or 'none'."
                ));
            }
        };
        let model = normalize_optional_trimmed(args.model);
        let reasoning_effort = normalize_optional_trimmed(args.reasoning_effort);
        let call_id = match require_call_id(ctx) {
            Ok(id) => id,
            Err(err) => return err,
        };
        match self
            .control
            .spawn_agent(
                &args.task_name,
                args.message,
                agent_type.as_deref(),
                fork_turns,
                model.as_deref(),
                reasoning_effort.as_deref(),
                ctx.turn_id.as_deref(),
                call_id,
                &ctx.cancel,
            )
            .await
        {
            Ok(result) => success_json(&result, "spawn_agent"),
            Err(err) => tool_error(err),
        }
    }
}

#[async_trait]
impl Tool for SendAgentMessageTool {
    type Args = SendAgentMessageArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "send_agent_message"
    }

    fn description(&self) -> &'static str {
        "Send a message to an agent in this tree by canonical or relative path.\n\n\
         Usage notes:\n\
         - mode is required with no default: 'steer' (inject into current turn or start one), 'queue' (start after current turn finishes, or immediately if idle), or 'note' (deliver to inbox without waking an idle recipient).\n\
         - Target '/root' accepts only 'note'. Non-path IDs return not_found.\n\
         - Returns accepted and message_id without echoing the message body."
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        match AgentPath::root().resolve(&args.target) {
            Ok(_) => {}
            Err(PathError::NonPathId) => return tool_error(SubagentError::NotFound),
            Err(PathError::InvalidPath(msg)) => return invalid_arguments(&msg),
        }
        if let Err(rejected) = validate_message(&args.message) {
            return invalid_arguments(rejected);
        }
        let call_id = match require_call_id(ctx) {
            Ok(id) => id,
            Err(err) => return err,
        };
        match self
            .control
            .send_agent_message(
                &args.target,
                args.message,
                args.mode,
                ctx.turn_id.as_deref(),
                call_id,
                &ctx.cancel,
            )
            .await
        {
            Ok(result) => success_json(&result, "send_agent_message"),
            Err(err) => tool_error(err),
        }
    }
}

#[async_trait]
impl Tool for InterruptAgentTool {
    type Args = InterruptAgentArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "interrupt_agent"
    }

    fn description(&self) -> &'static str {
        "Interrupt the active turn of another non-root agent in this tree without unloading it.\n\n\
         Usage notes:\n\
         - Pass target as a canonical or relative path. Targeting '/root' or self is invalid.\n\
         - Preserves the target agent's background Bash tasks."
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        match AgentPath::root().resolve(&args.target) {
            Ok(_) => {}
            Err(PathError::NonPathId) => return tool_error(SubagentError::NotFound),
            Err(PathError::InvalidPath(msg)) => return invalid_arguments(&msg),
        }
        let call_id = match require_call_id(ctx) {
            Ok(id) => id,
            Err(err) => return err,
        };
        match self
            .control
            .interrupt_agent(&args.target, ctx.turn_id.as_deref(), call_id)
            .await
        {
            Ok(result) => success_json(&result, "interrupt_agent"),
            Err(err) => tool_error(err),
        }
    }
}

#[async_trait]
impl Tool for ListAgentsTool {
    type Args = ListAgentsArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "list_agents"
    }

    fn description(&self) -> &'static str {
        "List resident agents in this tree, optionally filtered by a path_prefix.\n\n\
         Usage notes:\n\
         - path_prefix matches by full path segment (canonical or relative to caller).\n\
         - Returns canonical agent_name and agent_status for each resident agent."
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        if let Some(prefix) = args.path_prefix.as_deref() {
            if let Err(err) = AgentPath::root().resolve(prefix) {
                return invalid_arguments(&err.to_string());
            }
        }
        match self.control.list_agents(args.path_prefix.as_deref()).await {
            Ok(result) => match serde_json::to_string(&result) {
                Ok(text) if text.len() <= MAX_DISPLAY_BYTES => {
                    ToolRunResult::new(true, text, "list_agents")
                }
                Ok(_) => tool_error(SubagentError::ResultTooLarge(
                    "Agent list exceeds 16 KiB; retry with a narrower path_prefix.".to_string(),
                )),
                Err(_) => tool_error(SubagentError::Runtime(
                    "agent list result could not be encoded".to_string(),
                )),
            },
            Err(err) => tool_error(err),
        }
    }
}

#[async_trait]
impl Tool for WaitAgentTool {
    type Args = WaitAgentArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "wait_agent"
    }

    fn description(&self) -> &'static str {
        "Wait for incoming agent messages, subagent turn completions, or new user input.\n\n\
         Usage notes:\n\
         - Optional integer timeout_ms only; there is no target list.\n\
         - Non-negative values smaller than the minimum clamp up to the minimum, with the actual wait reported.\n\
         - Returns an activity summary and timed_out boolean without consuming message bodies."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let mut schema = crate::schema::generate_schema::<Self::Args>();
        if let Some(timeout) = schema
            .get_mut("properties")
            .and_then(|p| p.get_mut("timeout_ms"))
            .and_then(serde_json::Value::as_object_mut)
        {
            timeout.insert(
                "default".to_string(),
                serde_json::json!(self.wait_bounds.default_ms),
            );
            timeout.insert(
                "description".to_string(),
                serde_json::Value::String(format!(
                    "Optional wait timeout in milliseconds. Default {}. Minimum {} (smaller non-negative values clamp to minimum). Maximum {}.",
                    self.wait_bounds.default_ms,
                    self.wait_bounds.min_ms,
                    self.wait_bounds.max_ms
                )),
            );
        }
        schema
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let (effective_ms, clamped) = match args.timeout_ms {
            None => (self.wait_bounds.default_ms, false),
            Some(ms) if ms < 0 || (ms as u64) > self.wait_bounds.max_ms => {
                return invalid_arguments(&format!(
                    "timeout_ms must be between 0 and {} ms.",
                    self.wait_bounds.max_ms
                ));
            }
            Some(ms) if (ms as u64) < self.wait_bounds.min_ms => (self.wait_bounds.min_ms, true),
            Some(ms) => (ms as u64, false),
        };
        match self.control.wait_agent(effective_ms, &ctx.cancel).await {
            Ok(mut result) => {
                if clamped {
                    let prefix = format!("Wait timeout clamped to minimum {effective_ms} ms.");
                    result.message = if result.message.trim().is_empty() {
                        prefix
                    } else {
                        format!("{prefix} {}", result.message)
                    };
                }
                success_bounded_wait(result)
            }
            Err(err) => tool_error(err),
        }
    }
}

fn success_bounded_wait(mut result: AgentWaitResult) -> ToolRunResult {
    match serde_json::to_string(&result) {
        Ok(text) if text.len() <= MAX_DISPLAY_BYTES => {
            ToolRunResult::new(true, text, "wait_agent")
        }
        Ok(_) => {
            let empty = AgentWaitResult {
                message: String::new(),
                timed_out: result.timed_out,
            };
            let overhead = serde_json::to_string(&empty)
                .map(|s| s.len())
                .unwrap_or(64);
            let max_msg_bytes = MAX_DISPLAY_BYTES.saturating_sub(overhead + 16);
            let end = floor_char_boundary(&result.message, max_msg_bytes);
            result.message.truncate(end);
            result.message.push_str("...");
            while serde_json::to_string(&result)
                .map(|s| s.len())
                .unwrap_or(usize::MAX)
                > MAX_DISPLAY_BYTES
                && result.message.len() > 3
            {
                let cut = floor_char_boundary(&result.message, result.message.len().saturating_sub(4));
                result.message.truncate(cut);
                result.message.push_str("...");
            }
            success_json(&result, "wait_agent")
        }
        Err(_) => tool_error(SubagentError::Runtime(
            "wait result could not be encoded".to_string(),
        )),
    }
}
