use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use protocol::{ConversationItem, InvocationOutcome};

use crate::agent_path::{AgentPath, PathError};
use crate::presentation::MAX_DISPLAY_BYTES;
use crate::schema::IntegerSchema;
use crate::task_logs::TaskLogPage;
use crate::tasks::{KillOutcome, ShutdownCleanupReport, TaskRecordSnapshot};
use crate::tool::{ClassifierProjection, Tool, ToolContext, ToolRunResult};

pub(crate) const MAX_MESSAGE_BYTES: usize = 64 * 1024;
pub const LIST_AGENTS_MAX_MESSAGE_BYTES: usize = 32 * 1024;
pub const LIST_AGENTS_MAX_RESPONSE_BYTES: usize = 64 * 1024;
pub const LIST_AGENTS_TRUNCATION_PREFIX: &str = "[truncated, keeping last 32 KiB]";

/// Bounds a single ended turn's last assistant message for `list_agents` to at most
/// `LIST_AGENTS_MAX_MESSAGE_BYTES` (32 KiB) of UTF-8 bytes, keeping the trailing portion
/// preceded by `LIST_AGENTS_TRUNCATION_PREFIX` when truncated.
pub fn cap_list_agent_message_tail(text: &str) -> (String, bool) {
    if text.len() <= LIST_AGENTS_MAX_MESSAGE_BYTES {
        return (text.to_string(), false);
    }
    let max_tail =
        LIST_AGENTS_MAX_MESSAGE_BYTES.saturating_sub(LIST_AGENTS_TRUNCATION_PREFIX.len());
    let mut start = text.len().saturating_sub(max_tail);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    let mut out = String::with_capacity(LIST_AGENTS_TRUNCATION_PREFIX.len() + (text.len() - start));
    out.push_str(LIST_AGENTS_TRUNCATION_PREFIX);
    out.push_str(&text[start..]);
    (out, true)
}

impl AgentSnapshot {
    /// Actual in-memory clone footprint, including non-serialized live fields.
    pub fn projection_bytes(&self, minimal: bool) -> usize {
        let bytes = |s: &Option<String>| s.as_ref().map_or(0, String::len);
        std::mem::size_of::<Self>()
            + self.root_session_id.len()
            + self.session_id.len()
            + self.parent_session_id.len()
            + self.canonical_path.len()
            + self.task_name.len()
            + self.role_name.len()
            + bytes(&self.last_turn_id)
            + bytes(&self.active_turn_id)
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
            root_session_id: self.root_session_id.clone(),
            session_id: self.session_id.clone(),
            parent_session_id: self.parent_session_id.clone(),
            canonical_path: self.canonical_path.clone(),
            task_name: self.task_name.clone(),
            role_name: self.role_name.clone(),
            status: self.status,
            resident: self.resident,
            resumable: self.resumable,
            last_turn_id: self.last_turn_id.clone(),
            active_turn_id: self.active_turn_id.clone(),
            message: self.message.clone(),
            result_truncated: self.result_truncated,
            session_path: self.session_path.clone(),
            waiting_for_approval: self.waiting_for_approval,
            reload_failure: self.reload_failure.clone(),
            task_line: None,
            activity_name: None,
            activity_summary: None,
            segment_started_at: None,
            segment_elapsed_ms: None,
        }
    }
}

/// A committed status change. Absent presentation fields are deliberately not
/// represented: applying this patch must preserve the known task and activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentStatusPatch {
    pub agent_id: String,
    pub submission_id: Option<String>,
    pub status: AgentStatus,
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
    pub snapshot: AgentSnapshot,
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
    /// Persistence failure with diagnostic detail (validation rule, I/O error,
    /// and affected local path). Surfaced to logs, model tool results, and TUI.
    #[error(
        "subagent persistence failed: {}",
        crate::classifier_input::redact_sensitive_text(.0.trim())
    )]
    Persistence(String),
    /// Stored for callers. Display and model text omit the raw string so a
    /// runtime failure cannot echo credentials.
    #[error("subagent runtime failed")]
    Runtime(String),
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

fn project_agent_message(message: &str) -> ClassifierProjection {
    // Review the whole task or message within the execution limit.
    if message.len() > MAX_MESSAGE_BYTES {
        return ClassifierProjection {
            text: "[omitted: message exceeds 64 KiB]".into(),
            truncated: true,
        };
    }
    ClassifierProjection {
        text: crate::classifier_input::redact_sensitive_text_multiline(message).0,
        truncated: false,
    }
}

fn invalid_arguments(message: &str) -> ToolRunResult {
    let text = error_json("invalid_arguments", message);
    ToolRunResult::new(false, text, "invalid_arguments")
}

fn tool_error(err: SubagentError) -> ToolRunResult {
    tool_error_for("subagent", err)
}

fn tool_error_for(tool: &str, err: SubagentError) -> ToolRunResult {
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
                "Result exceeded 64 KiB; retry with a narrower path_prefix.".to_string()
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
        SubagentError::Persistence(detail) => {
            let trimmed = crate::classifier_input::redact_sensitive_text(detail.trim());
            let message = if trimmed.is_empty() {
                "Subagent state could not be saved.".to_string()
            } else {
                format!("Subagent state could not be saved: {trimmed}")
            };
            tracing::warn!(
                tool,
                category = "persistence",
                reason = trimmed.as_str(),
                "{message}"
            );
            ("persistence", message)
        }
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

fn cap_message_to_json_budget<F>(message: &mut String, max_bytes: usize, mut render: F)
where
    F: FnMut(&str) -> Result<String, serde_json::Error>,
{
    if render(message).is_ok_and(|s| s.len() <= max_bytes) {
        return;
    }
    let suffix = "...";
    let mut bounds = vec![0usize];
    bounds.extend(message.char_indices().skip(1).map(|(i, _)| i));
    bounds.push(message.len());
    let mut lo = 0usize;
    let mut hi = bounds.len() - 1;
    let mut best_end = 0usize;
    let mut candidate = String::new();
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let end = bounds[mid];
        candidate.clear();
        candidate.push_str(&message[..end]);
        candidate.push_str(suffix);
        if render(&candidate).is_ok_and(|s| s.len() <= max_bytes) {
            best_end = end;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    if best_end > 0 || render(suffix).is_ok_and(|s| s.len() <= max_bytes) {
        message.truncate(best_end);
        message.push_str(suffix);
    } else {
        message.clear();
    }
}

fn error_json(category: &str, message: &str) -> String {
    let mut bounded = message.to_string();
    cap_message_to_json_budget(&mut bounded, MAX_DISPLAY_BYTES, |msg| {
        serde_json::to_string(&serde_json::json!({
            "error": category,
            "message": msg,
        }))
    });
    match serde_json::to_string(&serde_json::json!({
        "error": category,
        "message": bounded,
    })) {
        Ok(text) if text.len() <= MAX_DISPLAY_BYTES => text,
        _ => serde_json::to_string(&serde_json::json!({
            "error": category,
        }))
        .unwrap_or_else(|_| "{\"error\":\"internal\"}".to_string()),
    }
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

// --- Multi-Agent coordination contracts and 5 model tools ---

pub const AGENT_COORDINATION_TOOLS: &[&str] = &[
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
            (Self::Exclude(a), Self::Exclude(b)) => Self::Exclude(a.union(b).cloned().collect()),
        }
    }

    pub fn without_tool(&self, name: &str) -> Self {
        self.intersect(&Self::Exclude(BTreeSet::from([name.to_string()])))
    }

    pub fn without_coordination(&self) -> Self {
        let coord: BTreeSet<String> = AGENT_COORDINATION_TOOLS
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        match self {
            Self::All => Self::Exclude(coord),
            Self::AllowSet(allowed) => {
                Self::AllowSet(allowed.difference(&coord).cloned().collect())
            }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentListResult {
    pub agents: Vec<AgentListRow>,
    /// Exact path requested by the caller, if unloaded and eligible for a follow-up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumable_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInterruptResult {
    pub previous_status: AgentStatus,
    /// Number of accepted follow-ups cancelled before delivery, excluding the running turn.
    #[serde(default)]
    pub dropped_followups: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentWaitResult {
    pub message: String,
    pub timed_out: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostCancelOutcome {
    Confirmed,
    StaleOrIdle,
    TimedOut,
    Failed(String),
}

#[derive(Debug)]
pub struct SubagentSkillInput {
    pub name: String,
    pub args: String,
    pub original_input: String,
    pub image_spans: Vec<protocol::ImageSpan>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubagentUserSubmitOutcome {
    StartedTurn { turn_id: String },
    SteeredTurn { turn_id: String },
    ReloadedAndStarted { session_id: String, turn_id: String },
    Rejected(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSnapshot {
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
    #[serde(default, skip_serializing)]
    pub active_turn_id: Option<String>,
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
    /// Measured runtime of the last finished segment, absent in legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segment_elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing)]
    pub waiting_for_approval: bool,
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
        fork_turns: Option<ForkTurns>,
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
        cancel: &CancellationToken,
    ) -> Result<AgentInterruptResult, SubagentError>;

    /// Host/UI cancellation bypassing LLM-tool parent checkpoint taint.
    async fn cancel_agent(&self, _target: &str) -> Result<AgentInterruptResult, SubagentError> {
        Err(SubagentError::Runtime("unsupported".into()))
    }

    async fn cancel_subagent_turn(
        &self,
        _root_session_id: &str,
        _target_session_id: &str,
        _expected_turn_id: Option<&str>,
    ) -> Result<HostCancelOutcome, SubagentError> {
        Err(SubagentError::Runtime("unsupported".into()))
    }

    async fn submit_subagent_user_message(
        &self,
        _root_session_id: &str,
        _target_session_id: &str,
        _text: String,
        _image_spans: Vec<protocol::ImageSpan>,
        _expected_turn_id: Option<&str>,
    ) -> Result<SubagentUserSubmitOutcome, SubagentError> {
        Err(SubagentError::Runtime("unsupported".into()))
    }

    async fn submit_subagent_user_skill(
        &self,
        _root_session_id: &str,
        _target_session_id: &str,
        _skill_name: &str,
        _args: String,
        _original_input: String,
        _expected_turn_id: Option<&str>,
    ) -> Result<SubagentUserSubmitOutcome, SubagentError> {
        Err(SubagentError::Runtime("unsupported".into()))
    }

    async fn submit_subagent_skill_input(
        &self,
        root_session_id: &str,
        target_session_id: &str,
        input: SubagentSkillInput,
        expected_turn_id: Option<&str>,
    ) -> Result<SubagentUserSubmitOutcome, SubagentError> {
        if !input.image_spans.is_empty() {
            return Ok(SubagentUserSubmitOutcome::Rejected(
                "this host does not support skill images".into(),
            ));
        }
        self.submit_subagent_user_skill(
            root_session_id,
            target_session_id,
            &input.name,
            input.args,
            input.original_input,
            expected_turn_id,
        )
        .await
    }

    async fn list_agents(
        &self,
        path_prefix: Option<&str>,
    ) -> Result<AgentListResult, SubagentError>;

    async fn wait_agent(
        &self,
        timeout_ms: u64,
        cancel: &CancellationToken,
    ) -> Result<AgentWaitResult, SubagentError>;

    async fn terminate_agent(&self, target_path: &str) -> Result<TreeCleanupReport, SubagentError>;

    async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError>;

    async fn snapshots(&self) -> Result<Vec<AgentSnapshot>, SubagentError>;

    fn has_open_agents(&self) -> bool;

    /// Child JSONL for a closed view. A symlink at any path component, a missing
    /// file, or a damaged line is an error. The error does not include the path
    /// or file bytes.
    fn read_transcript(&self, target_path: &str) -> Result<Vec<ConversationItem>, SubagentError>;

    /// Host display only. Require the same path, child session and last turn
    /// as the row selected by the user.
    fn last_turn_background_report(
        &self,
        _target_path: &str,
        _session_id: &str,
        _turn_id: &str,
    ) -> Option<protocol::BackgroundTaskReport> {
        None
    }

    fn agent_cwd(&self, _target_path: &str) -> Option<std::path::PathBuf> {
        None
    }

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

    async fn association(
        &self,
        _parent: &std::path::Path,
        _agent_id: &str,
        _minimal: bool,
        _budget: Arc<protocol::ContentBudget>,
    ) -> Result<SubagentAssociations, SubagentError> {
        Err(SubagentError::Runtime("unsupported".into()))
    }

    async fn associations(
        &self,
        _budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<SubagentAssociations, SubagentError> {
        Err(SubagentError::Runtime("unsupported".into()))
    }

    fn association_transcript(
        &self,
        _association: &SubagentAssociation,
        _budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        Err(SubagentError::Runtime("unsupported".into()))
    }

    fn replay_association_transcript(
        &self,
        _association: &SubagentAssociation,
        _budget: &Arc<protocol::ContentBudget>,
    ) -> Result<(Vec<ConversationItem>, protocol::ContentReservation), SubagentError> {
        Err(SubagentError::Runtime("unsupported".into()))
    }

    async fn freeze_for_fork(
        &self,
        _budget: Option<Arc<protocol::ContentBudget>>,
    ) -> Result<protocol::ForkTree, SubagentError> {
        Err(SubagentError::Runtime("unsupported".into()))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnAgentArgs {
    #[schemars(description = "Use [a-z0-9_]+(-[a-z0-9_]+)*, excluding 'root' and agent IDs.")]
    pub task_name: String,
    #[schemars(description = "Non-blank task instructions, at most 64 KiB of UTF-8.")]
    pub message: String,
    #[serde(default)]
    #[schemars(description = "Role from the current catalog.")]
    pub agent_type: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Omit for role defaults. Choose 'none' (no parent history) for a self-contained task or a different model. Choose 'all' when the child needs the conversation history. It inherits the model and forbids a model argument."
    )]
    pub fork_turns: Option<String>,
    #[serde(default)]
    #[schemars(skip)]
    pub model: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Optional reasoning effort override; omit to use role or parent default. Must be supported by the target model."
    )]
    pub reasoning_effort: Option<String>,
}

impl SpawnAgentArgs {
    /// Validate request-local constraints before prompting and before dispatch.
    pub fn validate_request(&self) -> Result<Option<ForkTurns>, String> {
        AgentPath::validate_task_name(&self.task_name).map_err(|err| err.to_string())?;
        validate_message(&self.message)?;
        match self.fork_turns.as_deref().map(str::trim) {
            Some("all") if self.model.is_some() => {
                Err("model cannot be passed when fork_turns is 'all'. Omit model or use fork_turns='none' for a fresh context.".into())
            }
            Some("all") => Ok(Some(ForkTurns::All)),
            Some("none") => Ok(Some(ForkTurns::None)),
            None => Ok(None),
            Some(other) => Err(format!(
                "invalid fork_turns '{other}'; expected 'all' or 'none'."
            )),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendAgentMessageArgs {
    #[schemars(description = "Agent path, e.g. '/root/build' or 'build'.")]
    pub target: String,
    #[schemars(description = "Non-blank message, at most 64 KiB of UTF-8.")]
    pub message: String,
    pub mode: AgentMessageMode,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InterruptAgentArgs {
    #[schemars(
        description = "Your direct child's relative or canonical path, excluding yourself and '/root'."
    )]
    pub target: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListAgentsArgs {
    #[serde(default)]
    #[schemars(description = "Relative or canonical agent path, including descendants.")]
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
    pub(crate) model_grades: bool,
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
    /// Rendered once in the system prompt whenever spawning is available.
    pub const DELEGATION_POLICY: &str = include_str!("../templates/delegation_policy.md");

    /// Guidance shared by current and inherited declarations.
    pub const DESCRIPTION: &str =
        "Spawn a child and use its returned path. Active names are reserved and reused names get a suffix. \
         Omit fork_turns and model to follow the role. If the user names a model, \
         set fork_turns='none' and let the host resolve it. Never pass a real model name.";

    /// Apply the current session's model grades even to inherited tool declarations.
    pub fn set_model_grades(schema: &mut serde_json::Value, enabled: bool) {
        if let Some(properties) = schema
            .get_mut("properties")
            .and_then(serde_json::Value::as_object_mut)
        {
            if enabled {
                properties.insert("model".into(), serde_json::json!({
                    "type": "string",
                    "enum": ["small", "default"],
                    "description": "Only valid with fork_turns='none'. Omit for any role with a configured model or grade. For an unbound role, 'small' uses the configured small model and 'default' inherits the parent model."
                }));
            } else {
                properties.remove("model");
            }
        }
    }

    pub fn new(control: Arc<dyn AgentControl>) -> Self {
        Self {
            control,
            model_grades: false,
        }
    }
}

impl SendAgentMessageTool {
    pub fn new(control: Arc<dyn AgentControl>) -> Self {
        Self { control }
    }
}

impl InterruptAgentTool {
    /// Shared by the tool declaration and the agent coordination prompt.
    pub const DESCRIPTION: &str = "Only a direct parent may interrupt a child's turn. \
         This call fails if the child has active commands. \
         It cannot stop the child's tasks or transfer ownership. \
         It drops pending `queue` and `steer` messages, keeps notes and state, \
         and returns `previous_status` and `dropped_followups`.";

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
    /// Guidance shared by current and inherited tool declarations.
    pub const DESCRIPTION: &str =
        "Wait for direct child activity. New input can interrupt /root only. Prefer a longer wait over polling. \
         A timeout does not mean the child finished. This does not wait for background Bash. The owner diagnoses stalls and verifies its own commands.";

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

#[allow(clippy::result_large_err)]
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

    fn search_hint(&self) -> &'static str {
        "spawn create start delegate subagent child agent"
    }

    fn description(&self) -> &'static str {
        Self::DESCRIPTION
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        let task_name = crate::classifier_input::redact_and_bound(
            &args.task_name,
            crate::classifier_input::MAX_NAME_CHARS,
        );
        let message = project_agent_message(&args.message);
        let mut truncated = task_name.truncated || message.truncated;
        let mut obj = serde_json::Map::new();
        if let Some(agent_type) = args
            .agent_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let role = crate::classifier_input::redact_and_bound(
                agent_type,
                crate::classifier_input::MAX_NAME_CHARS,
            );
            truncated |= role.truncated;
            obj.insert("agent_type".into(), serde_json::Value::String(role.text));
        }
        if let Some(raw) = args
            .fork_turns
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let bound = crate::classifier_input::redact_and_bound(
                raw,
                crate::classifier_input::MAX_NAME_CHARS,
            );
            truncated |= bound.truncated;
            obj.insert("fork_turns".into(), serde_json::Value::String(bound.text));
        }
        if let Some(model) = args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let bound = crate::classifier_input::redact_and_bound(
                model,
                crate::classifier_input::MAX_NAME_CHARS,
            );
            truncated |= bound.truncated;
            obj.insert("model".into(), serde_json::Value::String(bound.text));
        }
        if let Some(effort) = args
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let bound = crate::classifier_input::redact_and_bound(
                effort,
                crate::classifier_input::MAX_NAME_CHARS,
            );
            truncated |= bound.truncated;
            obj.insert(
                "reasoning_effort".into(),
                serde_json::Value::String(bound.text),
            );
        }
        obj.insert(
            "task_name".into(),
            serde_json::Value::String(task_name.text),
        );
        obj.insert("message".into(), serde_json::Value::String(message.text));
        ClassifierProjection {
            text: serde_json::Value::Object(obj).to_string(),
            truncated,
        }
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let mut schema = crate::schema::generate_schema::<Self::Args>();
        if let Some(fork_turns) = schema
            .get_mut("properties")
            .and_then(|p| p.get_mut("fork_turns"))
            .and_then(serde_json::Value::as_object_mut)
        {
            fork_turns.insert("type".to_string(), serde_json::json!("string"));
            fork_turns.insert("enum".to_string(), serde_json::json!(["all", "none"]));
        }
        if let Some(effort) = schema
            .get_mut("properties")
            .and_then(|p| p.get_mut("reasoning_effort"))
            .and_then(serde_json::Value::as_object_mut)
        {
            let levels: Vec<&str> = protocol::ThinkingLevel::ORDER
                .iter()
                .map(|level| level.as_str())
                .collect();
            effort.insert("type".to_string(), serde_json::json!("string"));
            effort.insert("enum".to_string(), serde_json::json!(levels));
        }
        Self::set_model_grades(&mut schema, self.model_grades);
        schema
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let fork_turns = match args.validate_request() {
            Ok(turns) => turns,
            Err(reason) => return invalid_arguments(&reason),
        };
        let agent_type = normalize_optional_trimmed(args.agent_type);
        let model = args.model.as_deref();
        if let Some(grade) = model {
            if !self.model_grades {
                return invalid_arguments(
                    "No small model configured (model grades unavailable). Omit model, or configure one with /model --small <model>.",
                );
            }
            if !matches!(grade, "small" | "default") {
                return invalid_arguments(
                    "unknown model grade. Use 'small', 'default', or omit model.",
                );
            }
        }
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
                model,
                reasoning_effort.as_deref(),
                ctx.turn_id.as_deref(),
                call_id,
                &ctx.cancel,
            )
            .await
        {
            Ok(result) => success_json(&result, "spawn_agent"),
            Err(err) => tool_error_for(self.id(), err),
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

    fn search_hint(&self) -> &'static str {
        "send message steer queue note subagent agent"
    }

    fn description(&self) -> &'static str {
        "Message an agent by path.\n\
         Use 'queue' for the next task, 'steer' to redirect work or start a turn, \
         or 'note' to inform without waking. Only 'note' can target '/root'. Returns accepted and message_id. \
         Queued messages can share one turn. Check the result for all requested work."
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        let target = crate::classifier_input::redact_and_bound(
            &args.target,
            crate::classifier_input::MAX_NAME_CHARS,
        );
        let message = project_agent_message(&args.message);
        let text = serde_json::json!({
            "target": target.text,
            "mode": args.mode,
            "message": message.text,
        })
        .to_string();
        ClassifierProjection {
            text,
            truncated: target.truncated || message.truncated,
        }
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        match AgentPath::root().resolve(&args.target) {
            Ok(_) => {}
            Err(PathError::NonPathId) => return tool_error_for(self.id(), SubagentError::NotFound),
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
            Err(err) => tool_error_for(self.id(), err),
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
        Self::DESCRIPTION
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &'static str {
        "interrupt cancel stop subagent agent turn"
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        match AgentPath::root().resolve(&args.target) {
            Ok(_) => {}
            Err(PathError::NonPathId) => return tool_error_for(self.id(), SubagentError::NotFound),
            Err(PathError::InvalidPath(msg)) => return invalid_arguments(&msg),
        }
        let call_id = match require_call_id(ctx) {
            Ok(id) => id,
            Err(err) => return err,
        };
        match self
            .control
            .interrupt_agent(&args.target, ctx.turn_id.as_deref(), call_id, &ctx.cancel)
            .await
        {
            Ok(result) => success_json(&result, "interrupt_agent"),
            Err(err) => tool_error_for(self.id(), err),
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
        "List resident agents. An absent row can be unloaded. For a known path, use path_prefix to check it. \
         A resumable_path can receive send_agent_message directly, subject to current permissions and model restrictions.\n\
         Avoid polling. Use path_prefix after a truncated notice or to fit the 64 KiB limit. \
         Finished turns include last_turn_id and, when available, last_message (last 32 KiB) with truncated."
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &'static str {
        "list inspect status resident subagents agents"
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        if let Some(prefix) = args.path_prefix.as_deref() {
            match AgentPath::root().resolve(prefix) {
                Ok(_) => {}
                Err(PathError::NonPathId) => {
                    return tool_error_for(self.id(), SubagentError::NotFound)
                }
                Err(PathError::InvalidPath(msg)) => return invalid_arguments(&msg),
            }
        }
        match self.control.list_agents(args.path_prefix.as_deref()).await {
            Ok(result) => match serde_json::to_string(&result) {
                Ok(text) if text.len() <= LIST_AGENTS_MAX_RESPONSE_BYTES => {
                    ToolRunResult::new(true, text, "list_agents")
                }
                Ok(_) => tool_error_for(
                    self.id(),
                    SubagentError::ResultTooLarge(
                        "Agent list exceeds 64 KiB; retry with a narrower path_prefix.".to_string(),
                    ),
                ),
                Err(_) => tool_error_for(
                    self.id(),
                    SubagentError::Runtime("agent list result could not be encoded".to_string()),
                ),
            },
            Err(err) => tool_error_for(self.id(), err),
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

    fn search_hint(&self) -> &'static str {
        "wait poll join subagent agent completion"
    }

    fn description(&self) -> &'static str {
        Self::DESCRIPTION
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
                    "Milliseconds. Default {}. Minimum {} (smaller non-negative values clamp). Maximum {}.",
                    self.wait_bounds.default_ms, self.wait_bounds.min_ms, self.wait_bounds.max_ms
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
            Err(err) => tool_error_for(self.id(), err),
        }
    }
}

fn success_bounded_wait(mut result: AgentWaitResult) -> ToolRunResult {
    match serde_json::to_string(&result) {
        Ok(text) if text.len() <= MAX_DISPLAY_BYTES => ToolRunResult::new(true, text, "wait_agent"),
        Ok(_) => {
            let timed_out = result.timed_out;
            cap_message_to_json_budget(&mut result.message, MAX_DISPLAY_BYTES, |msg| {
                serde_json::to_string(&AgentWaitResult {
                    message: msg.to_string(),
                    timed_out,
                })
            });
            success_json(&result, "wait_agent")
        }
        Err(_) => tool_error(SubagentError::Runtime(
            "wait result could not be encoded".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockListControl {
        rows: Vec<AgentListRow>,
    }

    #[async_trait]
    impl AgentControl for MockListControl {
        async fn spawn_agent(
            &self,
            _: &str,
            _: String,
            _: Option<&str>,
            _: Option<ForkTurns>,
            _: Option<&str>,
            _: Option<&str>,
            _: Option<&str>,
            _: &str,
            _: &CancellationToken,
        ) -> Result<AgentSpawnResult, SubagentError> {
            Err(SubagentError::Runtime("unused".into()))
        }

        async fn send_agent_message(
            &self,
            _: &str,
            _: String,
            _: AgentMessageMode,
            _: Option<&str>,
            _: &str,
            _: &CancellationToken,
        ) -> Result<AgentSendResult, SubagentError> {
            Err(SubagentError::Runtime("unused".into()))
        }

        async fn interrupt_agent(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: &CancellationToken,
        ) -> Result<AgentInterruptResult, SubagentError> {
            Err(SubagentError::Runtime("unused".into()))
        }

        async fn list_agents(&self, _: Option<&str>) -> Result<AgentListResult, SubagentError> {
            Ok(AgentListResult {
                agents: self.rows.clone(),
                resumable_path: None,
            })
        }

        async fn wait_agent(
            &self,
            _: u64,
            _: &CancellationToken,
        ) -> Result<AgentWaitResult, SubagentError> {
            Err(SubagentError::Runtime("unused".into()))
        }

        async fn terminate_agent(&self, _: &str) -> Result<TreeCleanupReport, SubagentError> {
            Err(SubagentError::Runtime("unused".into()))
        }

        async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError> {
            Err(SubagentError::Runtime("unused".into()))
        }

        async fn snapshots(&self) -> Result<Vec<AgentSnapshot>, SubagentError> {
            Ok(Vec::new())
        }

        fn has_open_agents(&self) -> bool {
            false
        }

        fn read_transcript(&self, _: &str) -> Result<Vec<ConversationItem>, SubagentError> {
            Err(SubagentError::NotFound)
        }

        async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError> {
            Ok(Vec::new())
        }

        async fn read_tree_task_log_page(
            &self,
            _: Option<&str>,
            _: &str,
            _: u64,
            _: usize,
        ) -> Result<TaskLogPage, SubagentError> {
            Err(SubagentError::NotFound)
        }

        async fn kill_tree_task(
            &self,
            _: Option<&str>,
            _: &str,
        ) -> Result<KillOutcome, SubagentError> {
            Ok(KillOutcome::NotFound)
        }
    }

    #[test]
    fn cap_list_agent_message_tail_preserves_utf8_tail_and_prefix() {
        let exact_ascii = "a".repeat(32 * 1024);
        let (msg, truncated) = cap_list_agent_message_tail(&exact_ascii);
        assert!(!truncated);
        assert_eq!(msg.len(), 32_768);
        assert_eq!(msg, exact_ascii);

        let over_ascii = format!("HEAD_{}_{}_TAIL", "a".repeat(32 * 1024), "b".repeat(128));
        let (msg, truncated) = cap_list_agent_message_tail(&over_ascii);
        assert!(truncated);
        assert!(msg.len() <= 32_768);
        assert_eq!(msg.len(), 32_768);
        assert!(msg.starts_with("[truncated, keeping last 32 KiB]"));
        assert!(msg.ends_with("_TAIL"));
        assert!(!msg.contains("HEAD_"));

        for pad in 0..4 {
            let text = format!(
                "{}HEAD_{}_TAIL_结尾🦀",
                "x".repeat(pad),
                "🦀中".repeat(6_000)
            );
            assert!(text.len() > 32_768);
            let (msg, truncated) = cap_list_agent_message_tail(&text);
            assert!(truncated);
            assert!(msg.len() <= 32_768, "pad={pad} len={}", msg.len());
            let tail = msg
                .strip_prefix("[truncated, keeping last 32 KiB]")
                .expect("truncation prefix");
            assert!(text.ends_with(tail), "tail mismatch for pad={pad}");
            assert!(msg.ends_with("_TAIL_结尾🦀"));
            assert!(!msg.contains("HEAD_"));
        }
    }

    #[tokio::test]
    async fn list_agents_enforces_64kib_response_cap_with_result_too_large() {
        let ctx = ToolContext::new(std::path::PathBuf::from("."), CancellationToken::new());

        // > 16 KiB and <= 64 KiB must succeed cleanly under the 64 KiB response cap.
        let within_cap_rows = vec![
            AgentListRow {
                agent_name: "/root/a".into(),
                agent_status: AgentStatus::Completed,
                last_turn_id: Some("turn-a".into()),
                last_message: Some("a".repeat(20 * 1024)),
                truncated: Some(false),
            },
            AgentListRow {
                agent_name: "/root/b".into(),
                agent_status: AgentStatus::Completed,
                last_turn_id: Some("turn-b".into()),
                last_message: Some("b".repeat(20 * 1024)),
                truncated: Some(false),
            },
        ];
        let tool_ok = ListAgentsTool::new(Arc::new(MockListControl {
            rows: within_cap_rows,
        }));
        let res_ok = tool_ok
            .run(&ctx, ListAgentsArgs { path_prefix: None })
            .await;
        assert!(res_ok.ok, "{}", res_ok.prompt_text);
        assert!(res_ok.prompt_text.len() > MAX_DISPLAY_BYTES);
        assert!(res_ok.prompt_text.len() <= 64 * 1024);

        // > 64 KiB must fail with result_too_large and narrower path_prefix hint.
        let over_cap_rows = vec![
            AgentListRow {
                agent_name: "/root/a".into(),
                agent_status: AgentStatus::Completed,
                last_turn_id: Some("turn-a".into()),
                last_message: Some("a".repeat(25 * 1024)),
                truncated: Some(false),
            },
            AgentListRow {
                agent_name: "/root/b".into(),
                agent_status: AgentStatus::Completed,
                last_turn_id: Some("turn-b".into()),
                last_message: Some("b".repeat(25 * 1024)),
                truncated: Some(false),
            },
            AgentListRow {
                agent_name: "/root/c".into(),
                agent_status: AgentStatus::Completed,
                last_turn_id: Some("turn-c".into()),
                last_message: Some("c".repeat(25 * 1024)),
                truncated: Some(false),
            },
        ];
        let tool_big = ListAgentsTool::new(Arc::new(MockListControl {
            rows: over_cap_rows,
        }));
        let res_big = tool_big
            .run(&ctx, ListAgentsArgs { path_prefix: None })
            .await;
        assert!(!res_big.ok);
        assert_eq!(res_big.summary, "result_too_large");
        let err_json: serde_json::Value =
            serde_json::from_str(&res_big.prompt_text).expect("valid error json");
        assert_eq!(err_json["error"], "result_too_large");
        let msg = err_json["message"].as_str().expect("error message");
        assert!(msg.contains("path_prefix"), "{msg}");
        assert!(msg.contains("64 KiB"), "{msg}");
    }

    struct CaptureVisitor(String);

    impl tracing::field::Visit for CaptureVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(&format!("{}={value:?}", field.name()));
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(&format!("{}={value}", field.name()));
        }
    }

    struct CaptureSubscriber(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl tracing::Subscriber for CaptureSubscriber {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut visitor = CaptureVisitor(String::new());
            event.record(&mut visitor);
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(visitor.0);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    struct MockPersistenceFailControl(String);

    #[async_trait]
    impl AgentControl for MockPersistenceFailControl {
        async fn spawn_agent(
            &self,
            _: &str,
            _: String,
            _: Option<&str>,
            _: Option<ForkTurns>,
            _: Option<&str>,
            _: Option<&str>,
            _: Option<&str>,
            _: &str,
            _: &CancellationToken,
        ) -> Result<AgentSpawnResult, SubagentError> {
            Err(SubagentError::Persistence(self.0.clone()))
        }

        async fn send_agent_message(
            &self,
            _: &str,
            _: String,
            _: AgentMessageMode,
            _: Option<&str>,
            _: &str,
            _: &CancellationToken,
        ) -> Result<AgentSendResult, SubagentError> {
            Err(SubagentError::Persistence(self.0.clone()))
        }

        async fn interrupt_agent(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: &CancellationToken,
        ) -> Result<AgentInterruptResult, SubagentError> {
            Err(SubagentError::Persistence(self.0.clone()))
        }

        async fn list_agents(&self, _: Option<&str>) -> Result<AgentListResult, SubagentError> {
            Err(SubagentError::Persistence(self.0.clone()))
        }

        async fn wait_agent(
            &self,
            _: u64,
            _: &CancellationToken,
        ) -> Result<AgentWaitResult, SubagentError> {
            Err(SubagentError::Persistence(self.0.clone()))
        }

        async fn terminate_agent(&self, _: &str) -> Result<TreeCleanupReport, SubagentError> {
            Err(SubagentError::Runtime("unused".into()))
        }

        async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError> {
            Err(SubagentError::Runtime("unused".into()))
        }

        async fn snapshots(&self) -> Result<Vec<AgentSnapshot>, SubagentError> {
            Ok(Vec::new())
        }

        fn has_open_agents(&self) -> bool {
            false
        }

        fn read_transcript(&self, _: &str) -> Result<Vec<ConversationItem>, SubagentError> {
            Err(SubagentError::NotFound)
        }

        async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError> {
            Ok(Vec::new())
        }

        async fn read_tree_task_log_page(
            &self,
            _: Option<&str>,
            _: &str,
            _: u64,
            _: usize,
        ) -> Result<TaskLogPage, SubagentError> {
            Err(SubagentError::NotFound)
        }

        async fn kill_tree_task(
            &self,
            _: Option<&str>,
            _: &str,
        ) -> Result<KillOutcome, SubagentError> {
            Ok(KillOutcome::NotFound)
        }
    }

    #[test]
    fn persistence_error_surfaces_detail_in_tool_result_and_tracing_log() {
        let detail = "cannot create subagents directory /tmp/demo/subagents: Permission denied";
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = CaptureSubscriber(std::sync::Arc::clone(&logs));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let res = tracing::subscriber::with_default(subscriber, || {
            rt.block_on(async {
                let tool =
                    SpawnAgentTool::new(Arc::new(MockPersistenceFailControl(detail.to_string())));
                let ctx = ToolContext::new(std::path::PathBuf::from("."), CancellationToken::new())
                    .with_call_id("call-persist-1");
                tool.run(
                    &ctx,
                    SpawnAgentArgs {
                        task_name: "explorer".into(),
                        message: "inspect repository".into(),
                        agent_type: Some("explorer".into()),
                        fork_turns: None,
                        model: None,
                        reasoning_effort: None,
                    },
                )
                .await
            })
        });

        assert!(!res.ok);
        assert_eq!(res.summary, "persistence");
        let err_json: serde_json::Value =
            serde_json::from_str(&res.prompt_text).expect("valid error json");
        assert_eq!(err_json["error"], "persistence");
        let message = err_json["message"].as_str().expect("error message");
        assert!(message.contains(detail), "{message}");
        assert!(
            message.starts_with("Subagent state could not be saved: "),
            "{message}"
        );

        let recorded = logs.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            recorded
                .iter()
                .any(|entry| entry.contains(detail) && entry.contains("spawn_agent")),
            "expected tracing::warn! with detail `{detail}`, got: {recorded:?}"
        );
    }

    #[test]
    fn persistence_error_redacts_secrets_across_tool_result_display_and_log() {
        let raw_detail =
            "cannot write /tmp/demo/subagents/a.meta.json: Authorization: Bearer sk-proj-secret123456";
        let err = SubagentError::Persistence(raw_detail.to_string());
        let displayed = err.to_string();
        assert!(!displayed.contains("sk-proj-secret123456"), "{displayed}");
        assert!(
            displayed.contains("/tmp/demo/subagents/a.meta.json"),
            "{displayed}"
        );
        assert!(displayed.contains("[REDACTED]"), "{displayed}");

        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = CaptureSubscriber(std::sync::Arc::clone(&logs));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let res = tracing::subscriber::with_default(subscriber, || {
            rt.block_on(async {
                let tool = SpawnAgentTool::new(Arc::new(MockPersistenceFailControl(
                    raw_detail.to_string(),
                )));
                let ctx = ToolContext::new(std::path::PathBuf::from("."), CancellationToken::new())
                    .with_call_id("call-persist-redact");
                tool.run(
                    &ctx,
                    SpawnAgentArgs {
                        task_name: "explorer".into(),
                        message: "inspect repository".into(),
                        agent_type: Some("explorer".into()),
                        fork_turns: None,
                        model: None,
                        reasoning_effort: None,
                    },
                )
                .await
            })
        });

        let err_json: serde_json::Value =
            serde_json::from_str(&res.prompt_text).expect("valid error json");
        let message = err_json["message"].as_str().expect("error message");
        assert!(!message.contains("sk-proj-secret123456"), "{message}");
        assert!(
            message.contains("/tmp/demo/subagents/a.meta.json"),
            "{message}"
        );
        assert!(message.contains("[REDACTED]"), "{message}");

        let recorded = logs.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            recorded
                .iter()
                .all(|entry| !entry.contains("sk-proj-secret123456")),
            "secret leaked to tracing log: {recorded:?}"
        );
        assert!(
            recorded.iter().any(|entry| entry.contains("[REDACTED]")
                && entry.contains("/tmp/demo/subagents/a.meta.json")),
            "expected redacted reason with local path in tracing log: {recorded:?}"
        );
    }

    #[test]
    fn spawn_agent_schema_exposes_reasoning_effort_enum() {
        let tool = SpawnAgentTool::new(Arc::new(MockPersistenceFailControl(String::new())));
        let schema = tool.parameters_schema();
        assert_eq!(
            schema["properties"]["reasoning_effort"]["enum"],
            serde_json::json!(["off", "minimal", "low", "medium", "high", "xhigh", "max"])
        );
    }
}
