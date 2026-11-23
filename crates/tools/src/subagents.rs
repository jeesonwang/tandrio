use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use protocol::{ConversationItem, InvocationOutcome};

use crate::presentation::MAX_DISPLAY_BYTES;
use crate::schema::IntegerSchema;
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

impl SubagentSnapshot {
    /// Actual in-memory clone footprint, including non-serialized live fields.
    pub fn projection_bytes(&self, minimal: bool) -> usize {
        let bytes = |s: &Option<String>| s.as_ref().map_or(0, String::len);
        std::mem::size_of::<Self>()
            + self.agent_id.len()
            + bytes(&self.submission_id)
            + bytes(&self.message)
            + bytes(&self.session_path)
            + bytes(&self.reload_failure)
            + if minimal {
                0
            } else {
                bytes(&self.task_line)
                    + bytes(&self.activity_name)
                    + bytes(&self.activity_summary)
                    + bytes(&self.segment_started_at)
            }
    }
    pub fn clone_for_projection(&self, minimal: bool) -> Self {
        if !minimal {
            return self.clone();
        }
        Self {
            agent_id: self.agent_id.clone(),
            submission_id: self.submission_id.clone(),
            status: self.status,
            resident: self.resident,
            reloadable: self.reloadable,
            message: self.message.clone(),
            result_truncated: self.result_truncated,
            session_path: self.session_path.clone(),
            reload_failure: self.reload_failure.clone(),
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            follow_up: None,
        }
    }
}

/// A committed status change. Absent presentation fields are deliberately not
/// represented: applying this patch must preserve the known task and activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentStatusPatch {
    pub agent_id: String,
    pub submission_id: Option<String>,
    pub status: SubagentStatus,
    pub resident: bool,
    pub reloadable: bool,
    pub message: Option<String>,
    pub result_truncated: bool,
    pub cancellable: bool,
}

impl SubagentStatusPatch {
    pub fn allocation_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.agent_id.len()
            + self.submission_id.as_ref().map_or(0, String::len)
            + self.message.as_ref().map_or(0, String::len)
    }
}

/// Authoritative read-only association; presentation snapshots do not confer authority.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentAssociation {
    pub parent_history_path: std::path::PathBuf,
    pub parent_native_id: String,
    pub agent_id: String,
    pub native_id: Option<String>,
    pub history_path: Option<std::path::PathBuf>,
    pub history_only: bool,
    pub cancellable: bool,
    pub active_turn_id: Option<String>,
    pub snapshot: SubagentSnapshot,
}
pub struct SubagentAssociations {
    pub entries: Vec<SubagentAssociation>,
    pub reservations: Vec<protocol::ContentReservation>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubagentError {
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),
    #[error("subagent not found")]
    NotFound,
    #[error("subagent is not resumable")]
    NotResumable,
    #[error("subagent capacity exceeded")]
    CapacityExceeded,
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
    /// Actual detached stop workers still owning their result/diagnostic state.
    #[doc(hidden)]
    fn stop_workers_for_test(&self) -> usize {
        0
    }

    /// The parent is the root or an already verified ancestor history. This
    /// returns only the target; it must never fall back to a complete tree read.
    async fn association(
        &self,
        _parent: &std::path::Path,
        _agent_id: &str,
        _minimal: bool,
        _budget: Arc<protocol::ContentBudget>,
    ) -> Result<SubagentAssociations, SubagentError> {
        Err(SubagentError::NotFound)
    }
    async fn associations(
        &self,
        _budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<SubagentAssociations, SubagentError> {
        Ok(SubagentAssociations {
            entries: Vec::new(),
            reservations: Vec::new(),
        })
    }

    fn association_transcript(
        &self,
        _association: &SubagentAssociation,
        _budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        Err(SubagentError::NotFound)
    }

    /// Replay an association after this load has validated the complete tree.
    /// Implementations must still verify the selected child's current disk ownership.
    fn replay_association_transcript(
        &self,
        association: &SubagentAssociation,
        budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        self.association_transcript(association, budget)
    }

    async fn freeze_for_fork(
        &self,
        _budget: Option<std::sync::Arc<protocol::ContentBudget>>,
    ) -> Result<protocol::ForkTree, SubagentError> {
        Err(SubagentError::Runtime(
            "subagent snapshot is unavailable".into(),
        ))
    }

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
    /// Connected callers preserve the original paid cleanup receipt. Defaults
    /// keep source compatibility for existing native/third-party controls.
    async fn send_message_owned(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
        cancel: &CancellationToken,
    ) -> crate::OwnedSubagentResult<String> {
        self.send_message(id, message, delivery, cancel)
            .await
            .map_err(crate::OwnedSubagentError::from_native)
    }
    async fn spawn_owned(
        &self,
        message: String,
        cancel: &CancellationToken,
    ) -> crate::OwnedSubagentResult<SubagentSpawnResult> {
        self.spawn(message, cancel)
            .await
            .map_err(crate::OwnedSubagentError::from_native)
    }
    async fn close_all_owned(&self) -> crate::OwnedSubagentResult<()> {
        self.close_all()
            .await
            .map_err(crate::OwnedSubagentError::from_native)
    }
    async fn shutdown_owned(&self) -> crate::OwnedSubagentResult<()> {
        self.shutdown()
            .await
            .map_err(crate::OwnedSubagentError::from_native)
    }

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
        match self.control.spawn_owned(args.message, &ctx.cancel).await {
            Ok(result) => success_json(&result, "spawn_subagent"),
            Err(err) => tool_error_owned(err),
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
            .send_message_owned(&args.id, args.message, args.delivery, &ctx.cancel)
            .await
        {
            Ok(submission_id) => success_json(
                &AcceptedSubmission { submission_id },
                "send_subagent_message",
            ),
            Err(err) => tool_error_owned(err),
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

fn tool_error_owned(error: crate::OwnedSubagentError) -> ToolRunResult {
    let (category, message) = match &error {
        crate::OwnedSubagentError::Known(_)
        | crate::OwnedSubagentError::StaticInvalidArguments(_) => {
            return tool_error(error.into_native())
        }
        crate::OwnedSubagentError::Persistence(_) => {
            ("persistence", "Subagent state could not be saved.")
        }
        crate::OwnedSubagentError::Native(error) => match &error.error {
            SubagentError::InvalidArguments(_) => {
                ("invalid_arguments", "Invalid subagent arguments.")
            }
            SubagentError::Persistence(_) => ("persistence", "Subagent state could not be saved."),
            _ => ("runtime", "The subagent runtime failed."),
        },
        _ => ("runtime", "The subagent runtime failed."),
    };
    let result = ToolRunResult::new(false, error_json(category, message), category);
    // The original paid source remains alive through the safe output conversion.
    drop(error);
    result
}

fn tool_error(err: SubagentError) -> ToolRunResult {
    let (category, message) = match &err {
        SubagentError::InvalidArguments(detail) => ("invalid_arguments", detail.clone()),
        SubagentError::NotFound => (
            "not_found",
            "No subagent with that id exists in this session.".to_string(),
        ),
        SubagentError::NotResumable => (
            "not_resumable",
            "That subagent cannot be resumed.".to_string(),
        ),
        SubagentError::CapacityExceeded => (
            "capacity_exceeded",
            "The subagent limit has been reached.".to_string(),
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
