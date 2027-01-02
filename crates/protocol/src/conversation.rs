use std::borrow::Cow;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::client_content::ClientMessageMeta;
use crate::image::ImageRef;
use crate::{
    normalize_prompt_cache_key, resolve_openai_options, ApiBackend, PromptCacheBreakpoint,
    PromptCacheMode, PromptCacheWireOptions,
};

pub mod chat_completions;
pub mod messages;
pub mod responses;

pub use chat_completions::encode_chat_completions;

#[cfg(test)]
mod notice_encode_tests;

pub const MAX_PROVIDER_ITEM_BYTES: usize = 1024 * 1024;
pub const MAX_PROVIDER_STATE_PER_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
pub const CONTINUATION_PREFIX: &str =
    "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationItem {
    System(SystemItem),
    User(UserItem),
    Assistant(AssistantItem),
    ToolResult(ToolResultItem),
    SystemReminder(SystemReminderItem),
    Reasoning(ReasoningItem),
    BackendToolCall(BackendToolCallItem),
    SessionMeta(SessionMetaItem),
    Route(RouteItem),
    #[serde(rename = "background_task_notice")]
    BackgroundTaskNotice(BackgroundTaskNoticeItem),
    #[serde(rename = "agent_message")]
    AgentMessage(AgentMessageItem),
    #[serde(rename = "turn_aborted")]
    TurnAborted(TurnAbortedItem),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentMessageKind {
    Message,
    Followup,
    TurnResult,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentTurnStatus {
    Completed,
    Errored,
    Interrupted,
}

/// Why the host could not complete verification or obtain a fresh report.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundReportReason {
    ReminderLimit,
    MaxTurns,
    Stationarity,
    ContextLimit,
    DeliveryError,
    MissingReport,
}

/// Frozen task state, separate from the outcome of the agent turn.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundReportStatus {
    Running,
    Completed,
    Failed,
    TimedOut,
    StoppedByUser,
    StoppedByModel,
    SessionClosed,
    InterruptedOnRestart,
    Unknown,
}

/// Exact lifecycle phase at the time the host froze a task report.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundReportPhase {
    Starting,
    Running,
    Draining,
    Terminal,
}

/// Stop source without raw wait errors or command output.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundReportTermination {
    Exited,
    Signaled,
    TimedOut,
    UserStopped,
    ModelStopped,
    SessionClosed,
    InterruptedOnRestart,
    WaitError,
    Unknown,
}

/// One task from a host snapshot. Use background_command_summary for commands.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackgroundTaskReportEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_agent_path: Option<String>,
    pub task_id: String,
    pub status: BackgroundReportStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<BackgroundReportPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_reason: Option<BackgroundReportTermination>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub cleanup_unconfirmed: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub output_drain_incomplete: bool,
}

/// Only committed transfers are published. A running task has no exit result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransferReceipt {
    pub commit_id: String,
    pub previous_session_id: String,
    pub owner_session_id: String,
    pub task: BackgroundTaskReportEntry,
}

/// Host-owned verification result, also usable by a root session.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackgroundTaskReport {
    pub owner_agent_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<BackgroundReportReason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detached_running: Vec<BackgroundTaskReportEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub detached_finished: Vec<BackgroundTaskReportEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<BackgroundTaskReportEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handoffs: Vec<TransferReceipt>,
    /// Confirmed by this root reply. Retained tasks remain unresolved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retained_task_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_error: Option<String>,
}

impl BackgroundTaskReport {
    /// Plain host diagnostics for human displays. Recheck summaries on replay.
    pub fn display_lines(&self, closing: bool) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(reason) = self.reason {
            lines.push(format!(
                "Background verification: {}",
                json!(reason).as_str().unwrap_or("unknown")
            ));
        }
        if let Some(reason) = &self.handoff_error {
            lines.push(format!("Task handoff declined · {reason}"));
        }
        for receipt in &self.handoffs {
            let id: String = receipt
                .task
                .task_id
                .chars()
                .filter(|c| !c.is_control())
                .collect();
            lines.push(format!("Task handed to parent · {id} · running, verification pending · get_task_output / kill_task"));
        }
        for (label, tasks) in [
            ("Unresolved", &self.unresolved),
            (
                if closing {
                    "Detached, will stop when this session closes"
                } else {
                    "Detached, still running"
                },
                &self.detached_running,
            ),
            (
                "Detached, finished but not yet observed",
                &self.detached_finished,
            ),
        ] {
            for task in tasks {
                let id: String = task.task_id.chars().filter(|c| !c.is_control()).collect();
                let label = if self.retained_task_ids.contains(&task.task_id) {
                    "Retained · unresolved"
                } else {
                    label
                };
                let mut line = format!("{label} · {id} · {:?}", task.status);
                if let Some(reason) = task.termination_reason {
                    line.push_str(&format!(" ({reason:?})"));
                }
                if let Some(code) = task.exit_code {
                    line.push_str(&format!(" exit {code}"));
                }
                if let Some(signal) = task.signal {
                    line.push_str(&format!(" signal {signal}"));
                }
                if task.cleanup_unconfirmed {
                    line.push_str(" · cleanup unconfirmed");
                }
                if task.output_drain_incomplete {
                    line.push_str(" · output drain incomplete");
                }
                if let Some(summary) = &task.command_summary {
                    line.push_str(" · ");
                    line.push_str(&background_command_summary(summary));
                }
                lines.push(line);
            }
        }
        lines
    }

    /// Bind the reporting owner while preserving each task's creation identity. Prefer blocking evidence and finished services
    /// over stale running entries if a snapshot repeats an ID.
    pub fn for_owner(mut self, path: &str) -> Option<Self> {
        let mut seen = std::collections::HashSet::new();
        for group in [
            &mut self.unresolved,
            &mut self.detached_finished,
            &mut self.detached_running,
        ] {
            group.sort_by(|a, b| a.task_id.cmp(&b.task_id));
            group.retain_mut(|entry| {
                if !seen.insert(entry.task_id.clone()) {
                    return false;
                }
                if let Some(summary) = &mut entry.command_summary {
                    *summary = background_command_summary(summary);
                }
                true
            });
        }
        self.handoffs
            .retain(|r| seen.insert(r.task.task_id.clone()));
        if seen.is_empty() && self.reason.is_none() {
            return None;
        }
        self.owner_agent_path = path.to_owned();
        Some(self)
    }
}

impl AgentMessageDraft {
    /// Only host turn results may carry reports. Never derive them from body text.
    pub fn with_background_tasks(mut self, report: Option<BackgroundTaskReport>) -> Self {
        self.background_tasks = match self.kind {
            AgentMessageKind::TurnResult => report.and_then(|r| r.for_owner(&self.sender_path)),
            AgentMessageKind::Message | AgentMessageKind::Followup => None,
        };
        self
    }
}

/// Summarize a registered shell command using only known public words.
/// Never echo arbitrary executable names, environment assignments or arguments.
pub fn background_command_summary(command: &str) -> String {
    let mut words = command.split_ascii_whitespace();
    let program = words.next().unwrap_or_default();
    let summary = match (program, words.next()) {
        ("cargo", Some(action @ ("test" | "check" | "build" | "run" | "clippy" | "fmt"))) => {
            format!("cargo {action}")
        }
        ("npm" | "pnpm" | "yarn", Some("run")) => match words.next() {
            Some(script @ ("dev" | "watch" | "test" | "build" | "start")) => {
                format!("{program} run {script}")
            }
            _ => program.to_owned(),
        },
        (
            "npm" | "pnpm" | "yarn" | "cargo" | "python" | "python3" | "pytest" | "node" | "rustc"
            | "go" | "make" | "bash" | "sh" | "zsh" | "sleep" | "curl" | "git" | "docker" | "uv",
            _,
        ) => program.to_owned(),
        _ => "[redacted]".to_owned(),
    };
    // The vocabulary above is ASCII and each allowed combination fits in 128 bytes.
    debug_assert!(summary.len() <= 128);
    summary
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentMessageItem {
    pub notice_seq: u64,
    pub message_id: String,
    pub sender_session_id: String,
    pub sender_path: String,
    pub recipient_session_id: String,
    pub recipient_path: String,
    pub kind: AgentMessageKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<AgentTurnStatus>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_tasks: Option<BackgroundTaskReport>,
    #[serde(default)]
    pub truncated: bool,
}

/// Content-bound acknowledgement of one host report in the recipient history.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResultReceipt {
    pub recipient_session_id: String,
    pub message_id: String,
    pub sender_session_id: String,
    pub turn_id: String,
    pub status: AgentTurnStatus,
    pub notice_seq: u64,
    pub version: u32,
    pub digest: String,
}

impl AgentMessageItem {
    /// Version one hashes the ordered serde struct, including both paths and the complete report.
    pub fn result_receipt(&self) -> Option<ResultReceipt> {
        use sha2::{Digest, Sha256};
        if self.kind != AgentMessageKind::TurnResult || self.notice_seq == 0 {
            return None;
        }
        self.background_tasks.as_ref()?;
        let version = 1u32;
        let digest = Sha256::digest(serde_json::to_vec(&(version, self)).ok()?);
        Some(ResultReceipt {
            recipient_session_id: self.recipient_session_id.clone(),
            message_id: self.message_id.clone(),
            sender_session_id: self.sender_session_id.clone(),
            turn_id: self.turn_id.clone()?,
            status: self.status?,
            notice_seq: self.notice_seq,
            version,
            digest: format!("{digest:x}"),
        })
    }
}

impl AgentMessageDraft {
    /// Bind the exact transport version to the recipient's history sequence.
    pub fn into_item(self, notice_seq: u64) -> AgentMessageItem {
        AgentMessageItem {
            notice_seq,
            message_id: self.message_id,
            sender_session_id: self.sender_session_id,
            sender_path: self.sender_path,
            recipient_session_id: self.recipient_session_id,
            recipient_path: self.recipient_path,
            kind: self.kind,
            turn_id: self.turn_id,
            status: self.status,
            body: self.body,
            background_tasks: self.background_tasks,
            truncated: self.truncated,
        }
    }
}

/// Agent message fields before the recipient chat actor assigns `notice_seq`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentMessageDraft {
    pub message_id: String,
    pub sender_session_id: String,
    pub sender_path: String,
    pub recipient_session_id: String,
    pub recipient_path: String,
    pub kind: AgentMessageKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<AgentTurnStatus>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_tasks: Option<BackgroundTaskReport>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentMessageReceipt {
    pub notice_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TurnAbortedItem {
    pub reason: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundTaskNoticeStatus {
    Completed,
    Failed,
    TimedOut,
    StoppedByUser,
    StoppedByModel,
    SessionClosed,
    InterruptedOnRestart,
    WaitError,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackgroundTaskNoticeEntry {
    pub task_id: String,
    pub status: BackgroundTaskNoticeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_note: Option<String>,
    #[serde(default)]
    pub cleanup_unconfirmed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackgroundTaskNoticeItem {
    pub notice_seq: u64,
    pub delivery_id: String,
    pub entries: Vec<BackgroundTaskNoticeEntry>,
    #[serde(default)]
    pub remaining_pending: usize,
    pub summary: String,
}

/// An actual agent-message allocation in transit. It is moved, never cloned. The
/// content claim follows its strings into native history; the workspace is
/// only additional prepaid processing space on that same ledger.
pub struct AgentMessagePayload {
    pub draft: AgentMessageDraft,
    pub content: Option<crate::ContentReservation>,
    pub workspace: Option<std::sync::Arc<crate::ContentWorkspace>>,
}
impl From<AgentMessageDraft> for AgentMessagePayload {
    fn from(draft: AgentMessageDraft) -> Self {
        Self {
            draft,
            content: None,
            workspace: None,
        }
    }
}

/// Notice fields before the parent chat actor assigns `notice_seq`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackgroundTaskNoticeDraft {
    pub delivery_id: String,
    pub entries: Vec<BackgroundTaskNoticeEntry>,
    pub remaining_pending: usize,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackgroundTaskNoticeReceipt {
    pub delivery_id: String,
    pub task_ids: Vec<String>,
    pub notice_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SystemItem {
    pub content: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InvocationPhase {
    Preparing,
    AwaitingPermission,
    WaitingForExecution,
    Running,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InvocationOutcome {
    Succeeded,
    Denied,
    Cancelled,
    TimedOut,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillInvocationDisplay {
    pub version: u32,
    pub name: String,
    pub source: String,
    pub base_directory: String,
    pub original_input: String,
    pub args_preview: String,
    pub body_preview: String,
    pub body_truncated: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserItem {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_invocation: Option<SkillInvocationDisplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub interjection: bool,
    /// Stable client identity and private content pointer. Not model input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_message: Option<ClientMessageMeta>,
    /// Original user-authored text (e.g. slash command invocation) before expansion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_authored_text: Option<String>,
}

/// Source of a host-authored assistant row. Absent in older histories.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NativeFallbackKind {
    /// Display copy of the retained compaction reminder.
    CompactionSummary,
    /// Other chat notices, including unsuccessful compaction terminals.
    Notice,
}

/// Durable presentation identity of this exact native row. Never model input.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeAssistantDisplay {
    pub id: String,
    pub source: crate::DisplaySource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<NativeFallbackKind>,
    /// Position of this row's body when one live message spans multiple native rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<AssistantStreamSpan>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssistantStreamSpan {
    pub message_id: String,
    pub byte_offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistantPhase {
    Commentary,
    PartialAnswer,
    FinalAnswer,
    Other(String),
}

impl AssistantPhase {
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.trim().is_empty() {
            return None;
        }
        Some(match raw {
            "commentary" => Self::Commentary,
            "partial_answer" => Self::PartialAnswer,
            "final_answer" => Self::FinalAnswer,
            other => Self::Other(other.to_string()),
        })
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Commentary => "commentary",
            Self::PartialAnswer => "partial_answer",
            Self::FinalAnswer => "final_answer",
            Self::Other(other) => other.as_str(),
        }
    }

    pub fn is_known(&self) -> bool {
        !matches!(self, Self::Other(_))
    }

    pub fn is_commentary(&self) -> bool {
        matches!(self, Self::Commentary)
    }
}

impl Serialize for AssistantPhase {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AssistantPhase {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw)
            .ok_or_else(|| serde::de::Error::custom("assistant phase must not be empty"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AssistantItem {
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<NativeAssistantDisplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<AssistantPhase>,
    /// Whether this Responses sample contained an earlier reasoning item with an ID.
    /// Absent on legacy history and on messages without Responses function calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses_tool_ids_paired: Option<bool>,
}

/// Synthetic result for a call whose execution outcome was never recorded.
pub const INTERRUPTED_TOOL_RESULT: &str = "Tool result unavailable: the session was interrupted before this call's outcome was recorded. \
    The call may or may not have executed, and side effects may already have occurred. \
    Before retrying, verify the current state (e.g. git history, file contents, or remote state). Do not repeat the call blindly.";

/// Recovery evidence proves that dispatch was still gated by approval.
pub const INTERRUPTED_APPROVAL_RESULT: &str = "The session was interrupted while awaiting approval. This call did not execute. Request approval again if the action is still needed.";

/// A question was open and no answer was recorded.
pub const INTERRUPTED_QUESTION_RESULT: &str = "The session was interrupted while asking the user a question. No answer was recorded. Do not infer an answer. Ask again if the information is still needed.";

/// Recognize legacy and phase-specific synthetic results.
pub fn is_interrupted_tool_result(content: &str) -> bool {
    matches!(
        content,
        "interrupted"
            | INTERRUPTED_TOOL_RESULT
            | INTERRUPTED_APPROVAL_RESULT
            | INTERRUPTED_QUESTION_RESULT
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolResultItem {
    pub tool_call_id: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
    /// None denotes a legacy result whose execution status was not recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<InvocationOutcome>,
    /// Durable follow-up marker. Absent on ordinary results. Not a user answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<WaitingUserControl>,
}

/// Versioned record that a turn stopped to wait for the user.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WaitingUserControl {
    pub version: u32,
    pub question_id: String,
    pub call_id: String,
    pub message: String,
    #[serde(default)]
    pub consumed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SystemReminderItem {
    pub content: String,
    /// Set only on the summary slot this compaction assembly inserted.
    /// Absent on ordinary reminders, including user text that copies the prefix.
    #[serde(default, skip_serializing_if = "is_false")]
    pub compaction_summary: bool,
    /// Local-only, sparse membership filter at a full fork boundary. This
    /// can require a fresh read, never authorize access or supply file text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fork_file_invalidations: Vec<(u16, u64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

pub type ToolDefinition = ToolSpec;

/// Defines the replay boundary for opaque provider state. `provider_id` must be a
/// stable, non-sensitive identifier and must not be placed in keys, headers, or
/// URLs containing a query or userinfo. `model` is part of the scope to prevent
/// replaying private state across models from the same provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ProviderScope {
    pub backend: ApiBackend,
    pub provider_id: String,
    pub model: String,
}

impl ProviderScope {
    pub fn new(
        backend: ApiBackend,
        provider_id: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        let provider_id = provider_id.into();
        debug_assert!(
            !provider_id.trim().is_empty(),
            "provider_id must not be empty"
        );
        Self {
            backend,
            provider_id,
            model: model.into(),
        }
    }
}

/// Reasoning state returned by a provider. `text` is displayable; `encrypted` is
/// opaque state (Messages thinking signature / Responses encrypted_content).
/// `raw` contains the provider's original output item as a JSON fragment and
/// must not be cleaned or normalized during capture or persistence.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String", into = "String")]
pub struct ProviderRawItem {
    json: String,
}

impl ProviderRawItem {
    pub fn new(json: String) -> Result<Self, ProviderStateError> {
        let raw: &serde_json::value::RawValue =
            serde_json::from_str(&json).map_err(|_| ProviderStateError::InvalidRawItem {
                kind: "unknown",
                id: None,
            })?;
        let value: serde_json::Value =
            serde_json::from_str(raw.get()).map_err(|_| ProviderStateError::InvalidRawItem {
                kind: "unknown",
                id: None,
            })?;
        if !value.is_object() {
            return Err(ProviderStateError::InvalidRawItem {
                kind: "unknown",
                id: None,
            });
        }
        Ok(Self { json })
    }

    pub fn as_json_str(&self) -> &str {
        &self.json
    }

    /// Capacity of the actual opaque JSON string, for storage ownership.
    pub fn storage_capacity(&self) -> usize {
        self.json.capacity()
    }

    pub fn byte_len(&self) -> usize {
        self.json.len()
    }

    pub fn parse_wire_copy(&self) -> Result<serde_json::Value, ProviderStateError> {
        serde_json::from_str(&self.json).map_err(|_| ProviderStateError::InvalidRawItem {
            kind: "unknown",
            id: None,
        })
    }
}

impl TryFrom<String> for ProviderRawItem {
    type Error = ProviderStateError;
    fn try_from(json: String) -> Result<Self, Self::Error> {
        Self::new(json)
    }
}

impl From<ProviderRawItem> for String {
    fn from(raw: ProviderRawItem) -> Self {
        raw.json
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReasoningItem {
    pub scope: ProviderScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<ProviderRawItem>,
    /// Wall-clock milliseconds from reasoning block start (or first reasoning
    /// delta / prior stream boundary for `redacted_thinking`) until the
    /// reasoning block ends, visible text starts, tool calling starts, or the
    /// response is assembled. Absent on items saved before durations were
    /// recorded, and on unstreamed reasoning items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

impl ReasoningItem {
    /// Return saved display text, or recover it from an older Responses item.
    pub fn display_text(&self) -> Option<Cow<'_, str>> {
        if let Some(text) = self.text.as_deref().filter(|text| !text.is_empty()) {
            return Some(Cow::Borrowed(text));
        }
        if self.scope.backend != ApiBackend::Responses {
            return None;
        }
        let raw = self.raw.as_ref()?.parse_wire_copy().ok()?;
        responses::reasoning_display_text(&raw).map(Cow::Owned)
    }

    pub fn is_empty(&self) -> bool {
        self.text.as_deref().unwrap_or("").is_empty()
            && self.encrypted.as_deref().unwrap_or("").is_empty()
            && self.raw.is_none()
    }
}

/// A tool item already executed by the provider (for example, web search or
/// code interpreter). `raw` preserves the provider's original item and sends it
/// unchanged to the corresponding backend during replay; it is never executed
/// by local tools.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackendToolCallItem {
    pub scope: ProviderScope,
    pub id: String,
    pub name: String,
    pub raw: ProviderRawItem,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// Source entrypoint that originally created a root session.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionCreationSource {
    Interactive,
    Headless,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionMetaItem {
    pub title: Option<String>,
    #[serde(default)]
    pub manual: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_source: Option<SessionCreationSource>,
}

impl SessionMetaItem {
    /// Returns `true` when this metadata entry only tags creation source
    /// without setting or resetting the session title.
    pub fn is_creation_source_only(&self) -> bool {
        self.creation_source.is_some() && self.title.is_none() && !self.manual
    }
}

/// Session route. Not a model message and not a user turn.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteItem {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<crate::thinking::ThinkingLevel>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UsageCompleteness {
    #[default]
    Missing,
    Partial,
    Complete,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenUsage {
    /// Local evidence for cache diagnostics. Messages may synthesize a partial
    /// input total from cache counters when the ordinary input field is absent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub input_tokens_synthesized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default)]
    pub completeness: UsageCompleteness,
}

impl TokenUsage {
    /// Cache ratios need the original input reading, even if the output
    /// reading is missing. Never use a cache-only subtotal as the denominator.
    pub fn measured_input(&self) -> Option<u64> {
        self.input_tokens.filter(|_| {
            !self.input_tokens_synthesized && self.completeness != UsageCompleteness::Missing
        })
    }

    /// Establishes an authoritative context baseline only when the adapter
    /// explicitly marks the usage as complete.
    pub fn authoritative_context_total(&self) -> Option<u64> {
        if self.completeness != UsageCompleteness::Complete {
            return None;
        }
        let total = self
            .total_tokens
            .or_else(|| Some(self.input_tokens?.saturating_add(self.output_tokens?)))?;
        (total > 0).then_some(total)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    /// Require the declared function and disable parallel tool calls.
    Named(String),
}

/// Caller-resolved wire value. Encoders write it and do not choose a level.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum ReasoningRequest {
    #[default]
    Omit,
    Effort(String),
    MessagesAdaptive {
        effort: String,
    },
    MessagesDisabled,
}

/// Validated sampling temperature in `0.0..=2.0`, stored as IEEE-754 bits
/// (with `-0.0` normalized to `+0.0`) so `ConversationRequest` retains `Eq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Temperature(u32);

impl Temperature {
    pub const ZERO: Self = Self(0);

    pub fn new(value: f32) -> Option<Self> {
        if value.is_finite() && (0.0..=2.0).contains(&value) {
            let normalized = if value == 0.0 { 0.0 } else { value };
            Some(Self(normalized.to_bits()))
        } else {
            None
        }
    }

    pub const fn as_f32(self) -> f32 {
        f32::from_bits(self.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationRequest {
    pub items: Vec<ConversationItem>,
    pub tools: Vec<ToolSpec>,
    pub model: String,
    pub provider_scope: ProviderScope,
    /// Sticky routing key for prompt-cache reuse on supported endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    /// Per-request identity for a configured session header.
    #[serde(default, skip_serializing, skip_deserializing)]
    pub prompt_cache_session_id: Option<String>,
    /// Provider body controls set by the calling application.
    #[serde(default, skip_serializing, skip_deserializing)]
    pub prompt_cache_options: Option<PromptCacheWireOptions>,
    /// Live turns use Auto, compaction uses None, and named requests require a specific function.
    #[serde(default, skip_serializing, skip_deserializing)]
    pub tool_choice: ToolChoice,
    /// Directory of on-disk image bytes for this session. Not part of the provider body.
    #[serde(default, skip_serializing, skip_deserializing)]
    pub image_root: Option<PathBuf>,
    /// Caller-resolved wire value. Not part of persisted JSONL.
    #[serde(default, skip_serializing)]
    pub reasoning: ReasoningRequest,
    /// Caller-requested parallel tool call execution. Not part of persisted JSONL.
    #[serde(default, skip_serializing, skip_deserializing)]
    pub parallel_tool_calls: Option<bool>,
    /// Caller-requested sampling temperature. Not part of persisted JSONL.
    #[serde(default, skip_serializing, skip_deserializing)]
    pub temperature: Option<Temperature>,
    /// Optional per-request output token cap. Not part of persisted JSONL.
    #[serde(default, skip_serializing, skip_deserializing)]
    pub max_output_tokens: Option<u32>,
}

impl ConversationRequest {
    pub fn new(
        provider_scope: ProviderScope,
        mut items: Vec<ConversationItem>,
        tools: Vec<ToolSpec>,
    ) -> Self {
        for item in &mut items {
            match item {
                ConversationItem::Assistant(a) => a.display = None,
                ConversationItem::SystemReminder(r) => r.fork_file_invalidations = Vec::new(),
                _ => {}
            }
        }
        debug_assert!(
            !provider_scope.provider_id.trim().is_empty(),
            "provider_id must not be empty"
        );
        Self {
            items,
            tools,
            model: provider_scope.model.clone(),
            provider_scope,
            prompt_cache_key: None,
            prompt_cache_session_id: None,
            prompt_cache_options: None,
            tool_choice: ToolChoice::Auto,
            image_root: None,
            reasoning: ReasoningRequest::Omit,
            parallel_tool_calls: None,
            temperature: None,
            max_output_tokens: None,
        }
    }

    pub fn with_parallel_tool_calls(mut self, parallel: bool) -> Self {
        self.parallel_tool_calls = Some(parallel);
        self
    }

    /// A named tool must have a nonempty name and exactly one matching declaration.
    pub fn validate_tool_choice(&self) -> Result<(), ProviderStateError> {
        let ToolChoice::Named(name) = &self.tool_choice else {
            return Ok(());
        };
        let mut matching = self.tools.iter().filter(|tool| tool.name == *name);
        if name.trim().is_empty() || matching.next().is_none() || matching.next().is_some() {
            return Err(ProviderStateError::InvalidToolChoice {
                reason: "named tool must be declared exactly once",
            });
        }
        Ok(())
    }

    pub fn with_prompt_cache_key(mut self, key: impl Into<String>) -> Self {
        let key = key.into();
        self.prompt_cache_key = (!key.is_empty()).then_some(key);
        self
    }

    pub fn with_reasoning(mut self, reasoning: ReasoningRequest) -> Self {
        self.reasoning = reasoning;
        self
    }

    pub fn with_temperature(mut self, temperature: Temperature) -> Self {
        self.temperature = Some(temperature);
        self
    }
}

// A concrete OpenAI option set already implies breakpoint support. Revalidate
// its mode and TTL against the encoder the caller actually selected.
fn apply_openai_prompt_cache(
    req: &ConversationRequest,
    backend: ApiBackend,
    body: &mut Value,
) -> Result<bool, ProviderStateError> {
    let (send_key, openai) = match req.prompt_cache_options {
        Some(wire) => {
            let openai = match wire.openai_breakpoints {
                Some(options) => resolve_openai_options(
                    backend,
                    true,
                    Some(options.mode),
                    Some(options.ttl),
                    Some(options.breakpoint),
                )?,
                None => None,
            };
            if !wire.enabled {
                return Ok(false);
            }
            (wire.send_prompt_cache_key, openai)
        }
        None => (
            backend.forwards_prompt_cache_key()
                && req.provider_scope.backend.forwards_prompt_cache_key(),
            None,
        ),
    };
    if send_key {
        if let Some(key) = req
            .prompt_cache_key
            .as_deref()
            .and_then(normalize_prompt_cache_key)
        {
            body["prompt_cache_key"] = Value::String(key);
        }
    }
    let Some(openai) = openai else {
        return Ok(false);
    };
    body["prompt_cache_options"] = json!({"mode": openai.mode, "ttl": openai.ttl});
    Ok(
        openai.mode == PromptCacheMode::Explicit
            && openai.breakpoint == PromptCacheBreakpoint::Auto,
    )
}

// Retain every eligible boundary in replayed history so earlier cache entries
// stay discoverable. The provider applies its own per-request write limit.
fn mark_prompt_cache_breakpoint(
    content: &mut Value,
    text_type: Option<&str>,
    cacheable_types: &[&str],
) {
    if let Some(text_type) = text_type.filter(|_| content.is_string()) {
        let mut block = json!({"type": text_type});
        block["text"] = content.take();
        *content = Value::Array(vec![block]);
    }
    let last = content.as_array_mut().and_then(|parts| {
        parts.iter_mut().rev().find(|part| {
            part.get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| cacheable_types.contains(&kind))
        })
    });
    if let Some(block) = last {
        block["prompt_cache_breakpoint"] = json!({"mode": PromptCacheMode::Explicit});
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Stop,
    PauseTurn,
    ToolCalls,
    MaxTokens,
    ModelContextWindowExceeded,
    /// The provider refused this turn. Not a client cancel and not stationarity.
    ProviderRefusal,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationResponse {
    pub items: Vec<ConversationItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
}

/// The deliverable part of one assistant response. An unknown phase can
/// still carry visible output, but cannot attest to a completed handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistantAnswer {
    Final(String),
    Unclassified(String),
}

impl ConversationResponse {
    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            items: vec![ConversationItem::assistant(content, tool_calls)],
            usage: None,
            stop_reason: None,
        }
    }

    pub fn with_items(items: Vec<ConversationItem>) -> Self {
        Self {
            items,
            usage: None,
            stop_reason: None,
        }
    }

    pub fn text(&self) -> String {
        self.items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::Assistant(a) if !a.content.is_empty() => Some(a.content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    /// Concatenate assistant text eligible as a final answer, excluding items
    /// explicitly tagged as `AssistantPhase::Commentary`.
    pub fn answer_text(&self) -> String {
        self.items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::Assistant(a)
                    if !a.content.is_empty()
                        && !a.phase.as_ref().is_some_and(AssistantPhase::is_commentary) =>
                {
                    Some(a.content.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    /// Prefer the explicit final channel. Without one, accept only unphased
    /// text after the last draft. A trailing partial invalidates earlier text.
    /// The caller still checks the transport stop reason and tool calls.
    pub fn assistant_answer(&self) -> Option<AssistantAnswer> {
        let explicit = self.items.iter().any(|item| {
            matches!(item, ConversationItem::Assistant(a)
                if a.phase == Some(AssistantPhase::FinalAnswer))
        });
        let mut text = String::new();
        let mut unknown_only = !explicit;
        for item in &self.items {
            let ConversationItem::Assistant(a) = item else {
                continue;
            };
            match a.phase {
                Some(AssistantPhase::Commentary) => continue,
                Some(AssistantPhase::Other(_)) => {
                    // Future side channels cannot revoke an explicit final.
                    if !explicit && !a.content.trim().is_empty() {
                        text.clear();
                    }
                }
                Some(AssistantPhase::PartialAnswer) => {
                    if !a.content.trim().is_empty() {
                        unknown_only = false;
                        text.clear();
                    }
                }
                Some(AssistantPhase::FinalAnswer) => text.push_str(&a.content),
                None if !explicit => {
                    unknown_only &= a.content.trim().is_empty();
                    text.push_str(&a.content);
                }
                None => {}
            }
        }
        if unknown_only {
            text.clear();
            for item in &self.items {
                if let ConversationItem::Assistant(a) = item {
                    if matches!(a.phase, Some(AssistantPhase::Other(_))) {
                        text.push_str(&a.content);
                    }
                }
            }
        }
        let trimmed = text.trim();
        // A dangling tool delimiter is not a completed answer. Leave inline
        // examples, ordinary prose and code blocks untouched.
        let unfinished_call = trimmed.strip_prefix("<tool_call>").is_some_and(|body| {
            let body = body.trim_start();
            body.is_empty() || (body.starts_with(['{', '[', '<']) && !body.contains("</tool_call>"))
        });
        if trimmed.is_empty() || unfinished_call {
            return None;
        }
        Some(if unknown_only {
            AssistantAnswer::Unclassified(text)
        } else {
            AssistantAnswer::Final(text)
        })
    }

    /// Only a final channel may supply a summary, including truncated recovery.
    pub fn final_answer_text(&self) -> Option<String> {
        match self.assistant_answer()? {
            AssistantAnswer::Final(text) => Some(text),
            AssistantAnswer::Unclassified(_) => None,
        }
    }

    pub fn tool_calls(&self) -> Vec<ToolCall> {
        self.items
            .iter()
            .flat_map(|item| match item {
                ConversationItem::Assistant(a) => a.tool_calls.clone(),
                _ => Vec::new(),
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderStateError {
    InvalidRawItem {
        kind: &'static str,
        id: Option<String>,
    },
    ItemTooLarge {
        kind: &'static str,
        id: Option<String>,
        bytes: usize,
        limit: usize,
    },
    ResponseTooLarge {
        bytes: usize,
        limit: usize,
    },
    BudgetExceeded {
        bytes: usize,
        limit: usize,
    },
    /// The encoded JSON length cannot be represented as a `usize`.
    EncodedValueSizeOverflow,
    UnsupportedImageUrl,
    InvalidPromptCacheOptions {
        reason: &'static str,
    },
    InvalidToolChoice {
        reason: &'static str,
    },
    UnfinishedToolGroup {
        missing_call_ids: Vec<String>,
    },
}

impl fmt::Display for ProviderStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRawItem { kind, id } => match id {
                Some(id) => write!(f, "invalid provider raw item ({kind} id={id})"),
                None => write!(f, "invalid provider raw item ({kind})"),
            },
            Self::ItemTooLarge {
                kind,
                id,
                bytes,
                limit,
            } => match id {
                Some(id) => write!(
                    f,
                    "provider item too large ({kind} id={id}): {bytes} bytes exceeds {limit}"
                ),
                None => write!(
                    f,
                    "provider item too large ({kind}): {bytes} bytes exceeds {limit}"
                ),
            },
            Self::ResponseTooLarge { bytes, limit } => {
                write!(
                    f,
                    "provider state in response too large: {bytes} bytes exceeds {limit}"
                )
            }
            Self::BudgetExceeded { bytes, limit } => {
                write!(f, "content budget exceeded: {bytes} bytes exceeds {limit}")
            }
            Self::EncodedValueSizeOverflow => {
                write!(f, "encoded JSON length exceeds usize::MAX")
            }
            Self::UnsupportedImageUrl => write!(f, "unsupported image URL"),
            Self::InvalidPromptCacheOptions { reason } => {
                write!(f, "invalid prompt cache options: {reason}")
            }
            Self::InvalidToolChoice { reason } => write!(f, "invalid tool choice: {reason}"),
            Self::UnfinishedToolGroup { missing_call_ids } => {
                write!(
                    f,
                    "unfinished tool group; missing results for {}",
                    missing_call_ids.join(", ")
                )
            }
        }
    }
}

pub mod notice;

pub use notice::{
    agent_message_fragment, background_task_notice_fragment, escape_closing_tag, escape_xml_attr,
    is_steer_system_reminder, normalize_notices, sanitize_notice_inline, turn_aborted_fragment,
    HOST_SECURITY_INVARIANTS,
};

#[derive(Default)]
struct EncodedSizeCounter {
    bytes: usize,
    overflowed: bool,
}

impl std::io::Write for EncodedSizeCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // Keep serializing after overflow so a later serializer error cannot
        // hide an unrepresentable length behind the ordinary zero fallback.
        match self.bytes.checked_add(buf.len()) {
            Some(bytes) => self.bytes = bytes,
            None => self.overflowed = true,
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl EncodedSizeCounter {
    fn finish(self, result: serde_json::Result<()>) -> Result<usize, ProviderStateError> {
        if self.overflowed {
            return Err(ProviderStateError::EncodedValueSizeOverflow);
        }
        Ok(result.map(|()| self.bytes).unwrap_or(0))
    }
}

fn encoded_value_size(value: &impl Serialize) -> Result<usize, ProviderStateError> {
    let mut counter = EncodedSizeCounter::default();
    let result = serde_json::to_writer(&mut counter, value);
    counter.finish(result)
}

pub(crate) fn charge_encoded_value(body: &serde_json::Value) -> Result<(), ProviderStateError> {
    let bytes = encoded_value_size(body)?;
    crate::charge_copy(bytes).map_err(|error| ProviderStateError::BudgetExceeded {
        bytes: error.requested_bytes,
        limit: error.max_bytes,
    })
}

#[cfg(test)]
mod encoded_size_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn encoded_size_matches_compact_json_bytes() {
        for value in [
            serde_json::json!(null),
            serde_json::json!(42),
            serde_json::json!("中文 🦀\n\t\"\\\u{0001}"),
            serde_json::json!({"nested": [true, null, {"键": "值\n"}], "empty": {}}),
        ] {
            assert_eq!(
                encoded_value_size(&value).unwrap(),
                serde_json::to_vec(&value).unwrap().len()
            );
        }
    }

    #[test]
    fn encoded_size_overflow_cannot_be_zero_fallback() {
        struct Fails;
        impl Serialize for Fails {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeSeq;

                let mut seq = serializer.serialize_seq(Some(2))?;
                seq.serialize_element(&"written before failure")?;
                Err(serde::ser::Error::custom("serialization failed"))
            }
        }
        assert_eq!(encoded_value_size(&Fails).unwrap(), 0);

        let mut counter = EncodedSizeCounter {
            bytes: usize::MAX - 1,
            overflowed: false,
        };
        assert_eq!(counter.write(b"ab").unwrap(), 2);
        assert_eq!(counter.write(b"c").unwrap(), 1);
        let error = serde_json::Error::io(std::io::Error::other("serialization failed"));
        assert_eq!(
            counter.finish(Err(error)),
            Err(ProviderStateError::EncodedValueSizeOverflow)
        );
        let counter = EncodedSizeCounter {
            bytes: usize::MAX,
            overflowed: true,
        };
        assert_eq!(
            counter.finish(Ok(())),
            Err(ProviderStateError::EncodedValueSizeOverflow)
        );
        assert_eq!(
            ProviderStateError::EncodedValueSizeOverflow.to_string(),
            "encoded JSON length exceeds usize::MAX"
        );
    }

    #[test]
    fn encoded_charge_is_atomic_and_held_until_guard_drop() {
        let body = serde_json::json!({"text": "中\n\""});
        let bytes = serde_json::to_vec(&body).unwrap().len();

        crate::enter_encode_budget(None);
        charge_encoded_value(&body).unwrap();
        assert!(crate::take_encode_charges().unwrap().is_empty());

        let exact = crate::ContentBudget::new(1, bytes);
        crate::enter_encode_budget(Some(exact.clone()));
        charge_encoded_value(&body).unwrap();
        let paid = exact.snapshot();
        assert_eq!((paid.items, paid.bytes), (1, bytes));
        let guards = crate::take_encode_charges().unwrap();
        assert_eq!(guards.len(), 1);
        assert_eq!((guards[0].items(), guards[0].bytes()), (1, bytes));
        assert_eq!(exact.snapshot(), paid);
        drop(guards);
        assert_eq!((exact.snapshot().items, exact.snapshot().bytes), (0, 0));

        let short = crate::ContentBudget::new(1, bytes - 1);
        let before = short.snapshot();
        crate::enter_encode_budget(Some(short.clone()));
        assert!(
            matches!(charge_encoded_value(&body), Err(ProviderStateError::BudgetExceeded { bytes: n, limit }) if n == bytes && limit == bytes - 1)
        );
        assert_eq!(short.snapshot(), before);
        assert!(crate::take_encode_charges().unwrap().is_empty());

        // Keep enough byte quota for two copies so the second failure is solely
        // due to the item limit, independent of the exact-byte boundary above.
        let item_limited = crate::ContentBudget::new(1, 2 * bytes);
        crate::enter_encode_budget(Some(item_limited.clone()));
        charge_encoded_value(&body).unwrap();
        let paid = item_limited.snapshot();
        assert!(
            matches!(charge_encoded_value(&body), Err(ProviderStateError::BudgetExceeded { bytes: n, limit }) if n == bytes && limit == 2 * bytes)
        );
        assert_eq!(item_limited.snapshot(), paid);
        let guards = crate::take_encode_charges().unwrap();
        assert_eq!(guards.len(), 1);
        drop(guards);
        assert_eq!(
            (item_limited.snapshot().items, item_limited.snapshot().bytes),
            (0, 0)
        );
    }

    #[test]
    fn encoded_charge_uses_and_recycles_prepaid_workspace() {
        let body = serde_json::json!({"text": "workspace"});
        let bytes = serde_json::to_vec(&body).unwrap().len();
        let budget = crate::ContentBudget::new(2, 4096);
        let workspace = crate::ContentWorkspace::reserve_with_items(&budget, 1, bytes).unwrap();
        let reserved = budget.snapshot();
        let pressure = budget
            .try_reserve(1, reserved.max_bytes - reserved.bytes)
            .unwrap();
        let full = budget.snapshot();

        crate::enter_encode_budget(Some(budget.clone()));
        crate::with_content_workspace_sync(Some(&workspace), || charge_encoded_value(&body))
            .unwrap();
        assert_eq!(budget.snapshot(), full);
        let guards = crate::take_encode_charges().unwrap();
        assert_eq!(guards.len(), 1);
        assert_eq!((guards[0].items(), guards[0].bytes()), (1, bytes));
        assert!(workspace.take(1, bytes).is_err());
        drop(guards);
        let recycled = workspace.take(1, bytes).unwrap();
        drop(recycled);
        drop((pressure, workspace));
        assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    }
}

pub(crate) fn prepared_image(
    image: &ImageRef,
) -> Result<crate::image::PreparedImageUrl<'_>, ProviderStateError> {
    let ImageRef::Url { url } = image else {
        return Err(ProviderStateError::UnsupportedImageUrl);
    };
    crate::image::prepared_image_url(url).map_err(|_| ProviderStateError::UnsupportedImageUrl)
}

pub(crate) fn require_image_url(image: &ImageRef) -> Result<&str, ProviderStateError> {
    match image {
        ImageRef::Url { url } => {
            crate::image::prepared_image_url(url)
                .map_err(|_| ProviderStateError::UnsupportedImageUrl)?;
            Ok(url)
        }
        ImageRef::Path { .. } => Err(ProviderStateError::UnsupportedImageUrl),
    }
}

impl std::error::Error for ProviderStateError {}

pub fn provider_state_size_bytes(item: &ConversationItem) -> usize {
    match item {
        ConversationItem::Reasoning(item) => match &item.raw {
            Some(raw) => raw.byte_len(),
            None => item.encrypted.as_ref().map(String::len).unwrap_or(0),
        },
        ConversationItem::BackendToolCall(item) => item.raw.byte_len(),
        _ => 0,
    }
}

pub fn validate_provider_item_limits(item: &ConversationItem) -> Result<(), ProviderStateError> {
    let bytes = provider_state_size_bytes(item);
    if bytes > MAX_PROVIDER_ITEM_BYTES {
        let (kind, id) = provider_state_meta(item);
        return Err(ProviderStateError::ItemTooLarge {
            kind,
            id,
            bytes,
            limit: MAX_PROVIDER_ITEM_BYTES,
        });
    }
    Ok(())
}

pub fn validate_provider_state_limits(
    items: &[ConversationItem],
) -> Result<(), ProviderStateError> {
    let mut total = 0usize;
    for item in items {
        validate_provider_item_limits(item)?;
        total = total.saturating_add(provider_state_size_bytes(item));
        if total > MAX_PROVIDER_STATE_PER_RESPONSE_BYTES {
            return Err(ProviderStateError::ResponseTooLarge {
                bytes: total,
                limit: MAX_PROVIDER_STATE_PER_RESPONSE_BYTES,
            });
        }
    }
    Ok(())
}

fn provider_state_meta(item: &ConversationItem) -> (&'static str, Option<String>) {
    match item {
        ConversationItem::Reasoning(item) => ("reasoning", item.id.clone()),
        ConversationItem::BackendToolCall(item) => ("backend_tool_call", Some(item.id.clone())),
        _ => ("unknown", None),
    }
}

pub const ENVIRONMENT_CONTEXT_OPEN_TAG: &str = "<environment_context>";
pub const ENVIRONMENT_CONTEXT_CLOSE_TAG: &str = "</environment_context>";

/// A Responses function call split into the provider `call_id` and an optional `fc_…` item id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResponsesToolId<'a> {
    pub call_id: &'a str,
    pub item_id: Option<&'a str>,
}

/// Store a Responses function-call identity in [`ToolCall::id`].
///
/// Official replay pairs an `fc_…` item id with an earlier `rs_…` reasoning item.
/// The call id stays the match key. Only `fc_…` item ids are retained. Call ids
/// containing `|` use `|<byte length>:<call id>|<item id>` (with an empty item id
/// when absent), so a provider id cannot be mistaken for the legacy packed form.
pub fn pack_responses_tool_id(call_id: &str, item_id: Option<&str>) -> String {
    if call_id.is_empty() {
        return call_id.to_string();
    }
    let item_id = item_id.filter(|id| id.starts_with("fc_"));
    if call_id.contains('|') {
        return format!("|{}:{call_id}|{}", call_id.len(), item_id.unwrap_or(""));
    }
    let Some(item_id) = item_id else {
        return call_id.to_string();
    };
    format!("{call_id}|{item_id}")
}

/// Split a stored tool id into the provider call id and an `fc_…` item id.
/// Also accepts the legacy `call_id|fc_…` form used for ordinary call ids.
pub fn unpack_responses_tool_id(stored: &str) -> ResponsesToolId<'_> {
    if let Some((length, payload)) = stored.strip_prefix('|').and_then(|id| id.split_once(':')) {
        if let Ok(length) = length.parse::<usize>() {
            if let (Some(call_id), Some(suffix)) = (payload.get(..length), payload.get(length..)) {
                if let Some(item_id) = suffix.strip_prefix('|') {
                    if call_id.contains('|') && (item_id.is_empty() || item_id.starts_with("fc_")) {
                        return ResponsesToolId {
                            call_id,
                            item_id: (!item_id.is_empty()).then_some(item_id),
                        };
                    }
                }
            }
        }
    }
    if let Some((call_id, item_id)) = stored.split_once('|') {
        if !call_id.is_empty() && item_id.starts_with("fc_") {
            return ResponsesToolId {
                call_id,
                item_id: Some(item_id),
            };
        }
    }
    ResponsesToolId {
        call_id: stored,
        item_id: None,
    }
}

pub fn wrap_system_reminder(content: &str) -> String {
    if content.starts_with("<fork_context ") && content.ends_with("</fork_context>") {
        // Apply the handoff at encoding so persisted fork boundaries also get it.
        format!(
            "<system-reminder>\n\
             You are the child agent named in this fork context. Earlier agent identities and tasks belong to the inherited conversation.\n\
             Carry out your own assigned task. Your final response is delivered to your parent automatically. You do not need to send a separate message or wait to deliver it.\n\n\
             {content}\n</system-reminder>"
        )
    } else if content.contains("<system-reminder>") {
        content.to_string()
    } else {
        format!("<system-reminder>\n{content}\n</system-reminder>")
    }
}

/// Providers that validate `function.arguments` reject the whole request.
/// Control characters inside strings are escaped first. Text that is still
/// not a JSON object becomes `{}` on the wire.
pub fn sanitize_tool_arguments(_id: &str, _name: &str, arguments: &str) -> String {
    repaired_tool_arguments(arguments).unwrap_or_else(|| "{}".to_string())
}

/// Argument text to run and replay when it is a JSON object.
///
/// Valid text is returned unchanged. Repair only escapes raw control
/// characters and invalid backslashes inside strings. It does not close a
/// truncated value or turn a non-object into an object.
pub fn repaired_tool_arguments(arguments: &str) -> Option<String> {
    if json_text_is_object(arguments) {
        return Some(arguments.to_string());
    }
    let repaired = repair_json(arguments);
    if repaired != arguments && json_text_is_object(&repaired) {
        Some(repaired)
    } else {
        None
    }
}

/// Rewrite assistant tool-call arguments that repair into a JSON object.
/// Truncated and non-object arguments stay as stored.
pub fn repair_assistant_tool_arguments(items: &mut [ConversationItem]) {
    for item in items {
        let ConversationItem::Assistant(assistant) = item else {
            continue;
        };
        for call in &mut assistant.tool_calls {
            if let Some(repaired) = repaired_tool_arguments(&call.arguments) {
                if repaired != call.arguments {
                    call.arguments = repaired;
                }
            }
        }
    }
}

fn json_text_is_object(arguments: &str) -> bool {
    matches!(
        serde_json::from_str::<serde_json::Value>(arguments),
        Ok(value) if value.is_object()
    )
}

fn is_json_escape(ch: char) -> bool {
    matches!(ch, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' | 'u')
}

fn is_json_control(ch: char) -> bool {
    (ch as u32) <= 0x1F
}

fn escape_json_control(ch: char) -> String {
    match ch {
        '\u{0008}' => "\\b".to_string(),
        '\u{000c}' => "\\f".to_string(),
        '\n' => "\\n".to_string(),
        '\r' => "\\r".to_string(),
        '\t' => "\\t".to_string(),
        other => format!("\\u{code:04x}", code = other as u32),
    }
}

/// Escape raw controls and invalid backslash escapes inside JSON strings.
fn repair_json(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut repaired = String::with_capacity(input.len());
    let mut changed = false;
    let mut in_string = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if !in_string {
            repaired.push(ch);
            if ch == '"' {
                in_string = true;
            }
            index += 1;
            continue;
        }
        if ch == '"' {
            repaired.push(ch);
            in_string = false;
            index += 1;
            continue;
        }
        if ch == '\\' {
            let Some(next) = chars.get(index + 1).copied() else {
                repaired.push_str("\\\\");
                changed = true;
                index += 1;
                continue;
            };
            if next == 'u' {
                let digits: String = chars.iter().skip(index + 2).take(4).collect();
                if digits.len() == 4 && digits.chars().all(|digit| digit.is_ascii_hexdigit()) {
                    repaired.push('\\');
                    repaired.push('u');
                    repaired.push_str(&digits);
                    index += 6;
                    continue;
                }
            }
            if is_json_escape(next) {
                repaired.push('\\');
                repaired.push(next);
                index += 2;
                continue;
            }
            repaired.push_str("\\\\");
            changed = true;
            index += 1;
            continue;
        }
        if is_json_control(ch) {
            repaired.push_str(&escape_json_control(ch));
            changed = true;
            index += 1;
            continue;
        }
        repaired.push(ch);
        index += 1;
    }
    if changed {
        repaired
    } else {
        input.to_string()
    }
}

impl ConversationItem {
    pub fn system(content: impl Into<String>) -> Self {
        Self::System(SystemItem {
            content: content.into(),
        })
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: content.into(),
            images: Vec::new(),
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: false,
            client_message: None,
            user_authored_text: None,
        })
    }
    pub fn indexed_user(content: impl Into<String>, prompt_index: u64) -> Self {
        Self::User(UserItem {
            content: content.into(),
            images: Vec::new(),
            prompt_index: Some(prompt_index),
            skill_invocation: None,
            created_at: None,
            interjection: false,
            client_message: None,
            user_authored_text: None,
        })
    }
    pub fn interjection_user(content: impl Into<String>) -> Self {
        Self::User(UserItem {
            content: content.into(),
            images: Vec::new(),
            prompt_index: None,
            skill_invocation: None,
            created_at: None,
            interjection: true,
            client_message: None,
            user_authored_text: None,
        })
    }
    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self::assistant_with_phase(content, tool_calls, None)
    }
    pub fn assistant_with_phase(
        content: impl Into<String>,
        tool_calls: Vec<ToolCall>,
        phase: Option<AssistantPhase>,
    ) -> Self {
        Self::Assistant(AssistantItem {
            content: content.into(),
            tool_calls,
            created_at: None,
            display: None,
            phase,
            responses_tool_ids_paired: None,
        })
    }
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::ToolResult(ToolResultItem {
            ok: None,
            tool_call_id: tool_call_id.into(),
            content: content.into(),
            images: Vec::new(),
            display: None,
            outcome: None,
            control: None,
        })
    }
    pub fn system_reminder(content: impl Into<String>) -> Self {
        Self::SystemReminder(SystemReminderItem {
            content: content.into(),
            compaction_summary: false,
            fork_file_invalidations: Vec::new(),
        })
    }

    pub fn is_environment_context(&self) -> bool {
        match self {
            Self::User(user) => user
                .content
                .trim_start()
                .starts_with(ENVIRONMENT_CONTEXT_OPEN_TAG),
            _ => false,
        }
    }

    pub fn notice_seq(&self) -> Option<u64> {
        match self {
            Self::BackgroundTaskNotice(notice) => Some(notice.notice_seq),
            Self::AgentMessage(msg) => Some(msg.notice_seq),
            _ => None,
        }
    }

    pub fn is_notice(&self) -> bool {
        matches!(self, Self::BackgroundTaskNotice(_) | Self::AgentMessage(_))
    }
}

/// Insert or replace the harness-owned `<environment_context>` user message
/// immediately after the first system item.
pub fn apply_environment_context(items: &mut Vec<ConversationItem>, environment: String) -> bool {
    let insert_at = items
        .iter()
        .position(|item| matches!(item, ConversationItem::System(_)))
        .map(|idx| idx + 1)
        .unwrap_or(0);
    if let Some(idx) = items
        .iter()
        .position(ConversationItem::is_environment_context)
    {
        let same = match &items[idx] {
            ConversationItem::User(user) => user.content == environment,
            _ => false,
        };
        if same && idx == insert_at {
            return false;
        }
        items.remove(idx);
        let at = if idx < insert_at {
            insert_at.saturating_sub(1)
        } else {
            insert_at
        };
        items.insert(at, ConversationItem::user(environment));
        true
    } else {
        items.insert(insert_at, ConversationItem::user(environment));
        true
    }
}

const USER_IMAGE_OMITTED: &str = "(image omitted: model does not support images)";
const TOOL_IMAGE_OMITTED: &str = "(tool image omitted: model does not support images)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageFilter {
    pub items: Vec<ConversationItem>,
    pub omitted: bool,
}

/// Capability snapshot for one model request. Does not mutate `items` or write JSONL.
pub fn filter_images_for_model(items: &[ConversationItem], accepts_images: bool) -> ImageFilter {
    if accepts_images {
        return ImageFilter {
            items: items.to_vec(),
            omitted: false,
        };
    }
    let mut omitted = false;
    let mut filtered = Vec::with_capacity(items.len());
    for item in items {
        filtered.push(omit_unsupported_images(item, &mut omitted));
    }
    ImageFilter {
        items: filtered,
        omitted,
    }
}

fn omit_unsupported_images(item: &ConversationItem, omitted: &mut bool) -> ConversationItem {
    match item {
        ConversationItem::User(user) if !user.images.is_empty() => {
            *omitted = true;
            let mut user = user.clone();
            user.content = append_omission_line(&user.content, USER_IMAGE_OMITTED);
            user.images.clear();
            ConversationItem::User(user)
        }
        ConversationItem::ToolResult(result) if !result.images.is_empty() => {
            *omitted = true;
            let mut result = result.clone();
            result.content = append_omission_line(&result.content, TOOL_IMAGE_OMITTED);
            result.images.clear();
            ConversationItem::ToolResult(result)
        }
        other => other.clone(),
    }
}

fn append_omission_line(content: &str, line: &str) -> String {
    if content.is_empty() {
        line.to_string()
    } else {
        format!("{content}\n{line}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ApiBackend;

    fn scope(backend: ApiBackend, provider_id: &str, model: &str) -> ProviderScope {
        ProviderScope {
            backend,
            provider_id: provider_id.to_string(),
            model: model.to_string(),
        }
    }

    fn raw(json: &str) -> ProviderRawItem {
        ProviderRawItem::new(json.to_owned()).unwrap()
    }

    #[test]
    fn environment_context_user_is_detected_and_system_is_not() {
        let env = ConversationItem::user(format!(
            "{ENVIRONMENT_CONTEXT_OPEN_TAG}\n<cwd>/repo</cwd>\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
        ));
        assert!(env.is_environment_context());
        assert!(!ConversationItem::user("please fix the bug").is_environment_context());
        assert!(!ConversationItem::system(
            "<environment_context>\n<cwd>/repo</cwd>\n</environment_context>"
        )
        .is_environment_context());
    }

    #[test]
    fn apply_environment_context_inserts_after_system_and_is_idempotent() {
        let mut items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hello"),
        ];
        let env = format!(
            "{ENVIRONMENT_CONTEXT_OPEN_TAG}\n<os>macos</os>\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
        );
        assert!(apply_environment_context(&mut items, env.clone()));
        assert!(items[1].is_environment_context());
        assert!(!apply_environment_context(&mut items, env.clone()));
        assert_eq!(items.len(), 3);
        assert!(apply_environment_context(
            &mut items,
            format!(
                "{ENVIRONMENT_CONTEXT_OPEN_TAG}\n<os>linux</os>\n{ENVIRONMENT_CONTEXT_CLOSE_TAG}"
            )
        ));
        match &items[1] {
            ConversationItem::User(user) => assert!(user.content.contains("<os>linux</os>")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn session_meta_jsonl_roundtrip_includes_null_title() {
        let named = ConversationItem::SessionMeta(SessionMetaItem {
            title: Some("Fix picker wrap".into()),
            manual: true,
            creation_source: None,
        });
        let named_line = serde_json::to_string(&named).unwrap();
        assert_eq!(
            named_line,
            r#"{"type":"session_meta","title":"Fix picker wrap","manual":true}"#
        );
        assert_eq!(
            serde_json::from_str::<ConversationItem>(&named_line).unwrap(),
            named
        );

        let reset = ConversationItem::SessionMeta(SessionMetaItem {
            title: None,
            manual: false,
            creation_source: None,
        });
        let reset_line = serde_json::to_string(&reset).unwrap();
        assert_eq!(
            reset_line,
            r#"{"type":"session_meta","title":null,"manual":false}"#
        );
        assert_eq!(
            serde_json::from_str::<ConversationItem>(&reset_line).unwrap(),
            reset
        );
        let parsed_null: ConversationItem =
            serde_json::from_str(r#"{"type":"session_meta","title":null,"manual":false}"#).unwrap();
        assert_eq!(parsed_null, reset);

        let interactive = ConversationItem::SessionMeta(SessionMetaItem {
            title: None,
            manual: false,
            creation_source: Some(SessionCreationSource::Interactive),
        });
        let interactive_line = serde_json::to_string(&interactive).unwrap();
        assert_eq!(
            interactive_line,
            r#"{"type":"session_meta","title":null,"manual":false,"creation_source":"interactive"}"#
        );
        assert_eq!(
            serde_json::from_str::<ConversationItem>(&interactive_line).unwrap(),
            interactive
        );

        let headless = ConversationItem::SessionMeta(SessionMetaItem {
            title: None,
            manual: false,
            creation_source: Some(SessionCreationSource::Headless),
        });
        let headless_line = serde_json::to_string(&headless).unwrap();
        assert_eq!(
            headless_line,
            r#"{"type":"session_meta","title":null,"manual":false,"creation_source":"headless"}"#
        );
        assert_eq!(
            serde_json::from_str::<ConversationItem>(&headless_line).unwrap(),
            headless
        );
    }

    #[test]
    fn fork_file_invalidations_stay_in_local_history() {
        let mut item = ConversationItem::system_reminder("<fork_context>");
        let legacy = serde_json::to_string(&item).unwrap();
        assert!(!legacy.contains("fork_file_invalidations"));
        assert_eq!(
            serde_json::from_str::<ConversationItem>(&legacy).unwrap(),
            item
        );
        if let ConversationItem::SystemReminder(r) = &mut item {
            r.fork_file_invalidations.push((7, 123));
        }
        let stored = serde_json::to_string(&item).unwrap();
        assert!(stored.contains("fork_file_invalidations"));
        assert_eq!(
            serde_json::from_str::<ConversationItem>(&stored).unwrap(),
            item
        );
        let request = ConversationRequest::new(
            ProviderScope::new(crate::ApiBackend::ChatCompletions, "test", "model"),
            vec![item],
            vec![],
        );
        assert!(!serde_json::to_string(&request)
            .unwrap()
            .contains("fork_file_invalidations"));
    }

    #[test]
    fn native_identity_metadata_roundtrips_but_all_provider_encoders_omit_it() {
        let mut item = ConversationItem::assistant("public body", vec![]);
        if let ConversationItem::Assistant(a) = &mut item {
            a.display = Some(NativeAssistantDisplay {
                fallback: None,
                stream: None,
                id: "private-native-display-sentinel".into(),
                source: crate::DisplaySource {
                    owner: crate::ExecutionOwner {
                        session_id: "private-session-sentinel".into(),
                        executor_id: Some("private-executor-sentinel".into()),
                        turn_id: Some("private-turn-sentinel".into()),
                    },
                    history_epoch: 19,
                },
            });
        }
        let encoded = serde_json::to_string(&item).unwrap();
        assert!(encoded.contains("private-native-display-sentinel"));
        assert_eq!(
            serde_json::from_str::<ConversationItem>(&encoded).unwrap(),
            item
        );
        let legacy: ConversationItem =
            serde_json::from_str(r#"{"type":"assistant","content":"legacy"}"#).unwrap();
        assert!(matches!(
            legacy,
            ConversationItem::Assistant(AssistantItem { display: None, .. })
        ));
        for backend in [
            crate::ApiBackend::ChatCompletions,
            crate::ApiBackend::Messages,
            crate::ApiBackend::Responses,
        ] {
            let mut request = ConversationRequest::new(
                ProviderScope::new(backend, "test", "model"),
                vec![ConversationItem::user("question"), item.clone()],
                vec![],
            );
            assert!(
                !serde_json::to_string(&request)
                    .unwrap()
                    .contains("sentinel"),
                "sampler requests must not retain native presentation metadata"
            );
            request.items[1] = item.clone(); // Independently verify each actual provider conversion too.
            let body = match backend {
                crate::ApiBackend::ChatCompletions => {
                    chat_completions::encode_chat_completions(&request)
                }
                crate::ApiBackend::Messages => messages::encode_messages(&request),
                crate::ApiBackend::Responses => responses::encode_responses(&request),
            }
            .unwrap()
            .to_string();
            assert!(body.contains("public body"));
            assert!(
                !body.contains("sentinel") && !body.contains("history_epoch"),
                "{body}"
            );
        }
    }

    #[test]
    fn jsonl_tagged_roundtrip() {
        let items = [
            ConversationItem::System(SystemItem {
                content: "sys".into(),
            }),
            ConversationItem::user("hi"),
            ConversationItem::Assistant(AssistantItem {
                content: "ok".into(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"file_path":"a.rs"}"#.into(),
                }],
                created_at: None,
                display: None,
                phase: None,
                responses_tool_ids_paired: None,
            }),
            ConversationItem::ToolResult(ToolResultItem {
                ok: None,
                tool_call_id: "c1".into(),
                content: "fn main() {}".into(),
                images: Vec::new(),
                display: None,
                outcome: None,
                control: None,
            }),
            ConversationItem::SystemReminder(SystemReminderItem {
                content: "stop looping".into(),
                compaction_summary: false,
                fork_file_invalidations: Vec::new(),
            }),
        ];
        let line = serde_json::to_string(&items[2]).unwrap();
        assert!(line.contains(r#""type":"assistant""#));
        assert!(line.contains(r#""name":"read_file""#));
        let back: ConversationItem = serde_json::from_str(&line).unwrap();
        match back {
            ConversationItem::Assistant(a) => {
                assert_eq!(a.tool_calls[0].arguments, r#"{"file_path":"a.rs"}"#);
            }
            other => panic!("{other:?}"),
        }
        let reminder_line = serde_json::to_string(&items[4]).unwrap();
        assert!(reminder_line.contains(r#""type":"system_reminder""#));
        let reminder_back: ConversationItem = serde_json::from_str(&reminder_line).unwrap();
        assert_eq!(
            reminder_back,
            ConversationItem::system_reminder("stop looping")
        );
    }

    #[test]
    fn tool_result_preserves_optional_display_snapshot() {
        let line = r#"{"type":"tool_result","tool_call_id":"c1","content":"ok","display":{"type":"execute","data":{"command":"printf hello","task_id":null}}}"#;
        let item: ConversationItem = serde_json::from_str(line).unwrap();
        let encoded = serde_json::to_value(item).unwrap();

        assert_eq!(
            encoded.get("display"),
            Some(&serde_json::json!({
                "type": "execute",
                "data": { "command": "printf hello", "task_id": null }
            }))
        );
    }

    #[test]
    fn legacy_tool_result_without_display_still_loads() {
        let line = r#"{"type":"tool_result","tool_call_id":"c1","content":"ok"}"#;
        let item: ConversationItem = serde_json::from_str(line).unwrap();

        match item {
            ConversationItem::ToolResult(result) => assert!(result.display.is_none()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn wrap_system_reminder_is_idempotent() {
        let wrapped = wrap_system_reminder("stop looping");
        assert!(wrapped.contains("<system-reminder>"));
        assert!(wrapped.contains("stop looping"));
        assert_eq!(wrap_system_reminder(&wrapped), wrapped);
    }

    #[test]
    fn sanitize_invalid_arguments_becomes_empty_object() {
        assert_eq!(sanitize_tool_arguments("c1", "bash", "not-json"), "{}");
        assert_eq!(
            sanitize_tool_arguments("c1", "bash", r#"{"command":"ls"}"#),
            r#"{"command":"ls"}"#
        );
        for non_object in ["null", "[]", "\"text\"", "42"] {
            assert_eq!(sanitize_tool_arguments("c1", "bash", non_object), "{}");
        }
    }

    #[test]
    fn repaired_tool_arguments_escape_controls_and_leave_truncated_text() {
        let pretty = "{\n  \"command\": \"ls\"\n}";
        assert_eq!(repaired_tool_arguments(pretty).as_deref(), Some(pretty));

        let mut raw_newline = r#"{"command":"echo hello"#.to_string();
        raw_newline.push('\n');
        raw_newline.push_str(r#"world"}"#);
        let repaired = repaired_tool_arguments(&raw_newline).unwrap();
        let value: serde_json::Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(value["command"], "echo hello\nworld");
        assert_eq!(
            sanitize_tool_arguments("c1", "bash", &raw_newline),
            repaired
        );

        let mut raw_controls = r#"{"command":"a"#.to_string();
        raw_controls.push('\t');
        raw_controls.push('\r');
        raw_controls.push('\u{0001}');
        raw_controls.push_str(r#"b"}"#);
        let repaired = repaired_tool_arguments(&raw_controls).unwrap();
        let value: serde_json::Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(value["command"], "a\t\r\u{0001}b");
        assert!(repaired.contains(r"\u0001"));

        let invalid_escape = r#"{"command":"foo\x"}"#;
        let repaired = repaired_tool_arguments(invalid_escape).unwrap();
        let value: serde_json::Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(value["command"], r"foo\x");

        let truncated = r#"{"command":"echo hello"#;
        assert!(repaired_tool_arguments(truncated).is_none());
        assert_eq!(sanitize_tool_arguments("c1", "bash", truncated), "{}");

        let mut items = vec![ConversationItem::assistant(
            "",
            vec![
                ToolCall {
                    id: "c1".into(),
                    name: "bash".into(),
                    arguments: raw_newline,
                },
                ToolCall {
                    id: "c2".into(),
                    name: "bash".into(),
                    arguments: truncated.into(),
                },
                ToolCall {
                    id: "c3".into(),
                    name: "bash".into(),
                    arguments: "[]".into(),
                },
            ],
        )];
        repair_assistant_tool_arguments(&mut items);
        let ConversationItem::Assistant(assistant) = &items[0] else {
            panic!("assistant");
        };
        let kept: serde_json::Value =
            serde_json::from_str(&assistant.tool_calls[0].arguments).unwrap();
        assert_eq!(kept["command"], "echo hello\nworld");
        assert_eq!(assistant.tool_calls[1].arguments, truncated);
        assert_eq!(assistant.tool_calls[2].arguments, "[]");
    }

    #[test]
    fn reasoning_and_backend_tool_call_roundtrip() {
        let reasoning = ConversationItem::Reasoning(ReasoningItem {
            scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
            text: Some("let me think".into()),
            encrypted: Some("sig-abc".into()),
            id: None,
            raw: None,
            duration_ms: None,
        });
        let line = serde_json::to_string(&reasoning).unwrap();
        assert!(line.contains(r#""type":"reasoning""#));
        assert!(!line.contains("duration_ms"), "{line}");
        assert_eq!(
            serde_json::from_str::<ConversationItem>(&line).unwrap(),
            reasoning
        );

        let old = r#"{"type":"reasoning","scope":{"backend":"messages","provider_id":"anthropic","model":"claude-test"},"text":"let me think","encrypted":"sig-abc"}"#;
        let loaded: ConversationItem = serde_json::from_str(old).unwrap();
        match &loaded {
            ConversationItem::Reasoning(item) => assert_eq!(item.duration_ms, None),
            other => panic!("{other:?}"),
        }
        let mut timed = reasoning.clone();
        if let ConversationItem::Reasoning(item) = &mut timed {
            item.duration_ms = Some(3200);
        }
        let timed_line = serde_json::to_string(&timed).unwrap();
        assert!(timed_line.contains(r#""duration_ms":3200"#), "{timed_line}");
        assert_eq!(
            serde_json::from_str::<ConversationItem>(&timed_line).unwrap(),
            timed
        );

        let btc = ConversationItem::BackendToolCall(BackendToolCallItem {
            scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
            id: "ws_1".into(),
            name: "web_search_call".into(),
            raw: raw(r#"{"type":"web_search_call","status":"completed"}"#),
            summary: Some("searched for rust".into()),
        });
        let line = serde_json::to_string(&btc).unwrap();
        assert_eq!(
            serde_json::from_str::<ConversationItem>(&line).unwrap(),
            btc
        );
    }

    #[test]
    fn provider_state_size_limit_rejects_without_truncating() {
        // The limit is measured in bytes of the original UTF-8 JSON fragment;
        // do not parse and serialize it before measuring.
        // Derive the padding from the constructed JSON so one item stays within
        // the limit and the other exceeds it.
        let prefix = r#"{"type":"web_search_call","pad":""#;
        let suffix = r#""}"#;
        let wrapper_len = prefix.len() + suffix.len();
        let ok_pad = MAX_PROVIDER_ITEM_BYTES.saturating_sub(wrapper_len);
        let ok_raw = raw(&format!("{prefix}{}{suffix}", "x".repeat(ok_pad)));
        assert!(ok_raw.byte_len() <= MAX_PROVIDER_ITEM_BYTES);
        let item = ConversationItem::BackendToolCall(BackendToolCallItem {
            scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
            id: "ws_1".into(),
            name: "web_search_call".into(),
            raw: ok_raw,
            summary: None,
        });
        assert!(validate_provider_state_limits(std::slice::from_ref(&item)).is_ok());

        let over_pad = MAX_PROVIDER_ITEM_BYTES.saturating_sub(wrapper_len) + 1;
        let original = raw(&format!("{prefix}{}{suffix}", "x".repeat(over_pad)));
        assert!(original.byte_len() > MAX_PROVIDER_ITEM_BYTES);
        let oversized = ConversationItem::BackendToolCall(BackendToolCallItem {
            scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
            id: "ws_2".into(),
            name: "web_search_call".into(),
            raw: original.clone(),
            summary: None,
        });
        let error = validate_provider_state_limits(std::slice::from_ref(&oversized)).unwrap_err();
        assert!(matches!(error, ProviderStateError::ItemTooLarge { .. }));
        match oversized {
            ConversationItem::BackendToolCall(b) => {
                assert_eq!(b.raw.as_json_str(), original.as_json_str())
            }
            other => panic!("{other:?}"),
        }
        assert!(!error.to_string().contains("pad"));
    }

    #[test]
    fn provider_raw_item_is_byte_stable_through_jsonl() {
        let original = r#"{ "type":"reasoning", "n":1e+02, "z":0, "a":1 }"#;
        let item = ConversationItem::Reasoning(ReasoningItem {
            scope: scope(ApiBackend::Responses, "openai", "gpt-test"),
            text: None,
            encrypted: None,
            id: None,
            raw: Some(raw(original)),
            duration_ms: None,
        });
        let line = serde_json::to_string(&item).unwrap();
        let loaded: ConversationItem = serde_json::from_str(&line).unwrap();
        match loaded {
            ConversationItem::Reasoning(r) => {
                assert_eq!(r.raw.unwrap().as_json_str().as_bytes(), original.as_bytes());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn provider_raw_item_deserialize_revalidates_object_without_echoing_payload() {
        let not_object_sentinel = "not-an-object";
        let not_object = ProviderRawItem::new(format!("\"{not_object_sentinel}\""));
        let not_object_err = not_object.expect_err("JSON string is not an object");
        assert!(matches!(
            not_object_err,
            ProviderStateError::InvalidRawItem { .. }
        ));
        assert!(!not_object_err.to_string().contains(not_object_sentinel));

        let array_sentinel = "ARRAY-SENTINEL";
        let array_err = ProviderRawItem::new(format!(r#"["{array_sentinel}"]"#))
            .expect_err("JSON array is not an object");
        assert!(matches!(
            array_err,
            ProviderStateError::InvalidRawItem { .. }
        ));
        assert!(!array_err.to_string().contains(array_sentinel));

        let corrupt_sentinel = "CORRUPT-JSON-SENTINEL";
        let corrupt_err = ProviderRawItem::new(format!("{{ {corrupt_sentinel}"))
            .expect_err("corrupt JSON is not an object");
        assert!(matches!(
            corrupt_err,
            ProviderStateError::InvalidRawItem { .. }
        ));
        assert!(!corrupt_err.to_string().contains(corrupt_sentinel));

        let line = serde_json::json!({
            "type": "reasoning",
            "scope": {
                "backend": "responses",
                "provider_id": "openai",
                "model": "gpt-test"
            },
            "raw": format!("\"{not_object_sentinel}\""),
        })
        .to_string();
        let deser_err = serde_json::from_str::<ConversationItem>(&line).unwrap_err();
        assert!(!deser_err.to_string().contains(not_object_sentinel));

        let corrupt_line = serde_json::json!({
            "type": "reasoning",
            "scope": {
                "backend": "responses",
                "provider_id": "openai",
                "model": "gpt-test"
            },
            "raw": format!("{{ {corrupt_sentinel}"),
        })
        .to_string();
        let deser_corrupt = serde_json::from_str::<ConversationItem>(&corrupt_line).unwrap_err();
        assert!(!deser_corrupt.to_string().contains(corrupt_sentinel));
    }

    #[test]
    fn user_item_deserializes_legacy_and_new_jsonl_lines() {
        // Legacy format: content is a string and images is absent.
        let legacy: ConversationItem =
            serde_json::from_str(r#"{"type":"user","content":"hi"}"#).unwrap();
        assert_eq!(legacy, ConversationItem::user("hi"));
        // New format with images.
        let with_image: ConversationItem = serde_json::from_str(
            r#"{"type":"user","content":"look","images":["https://x/i.png"]}"#,
        )
        .unwrap();
        match with_image {
            ConversationItem::User(u) => {
                assert_eq!(u.content, "look");
                assert_eq!(
                    u.images,
                    vec![crate::image::ImageRef::remote("https://x/i.png").unwrap()]
                );
            }
            other => panic!("{other:?}"),
        }
        // Empty images are omitted during serialization to keep legacy lines stable.
        let line = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
        assert!(!line.contains("images"));
        assert!(!line.contains("prompt_index"));
        assert!(
            !line.contains("interjection"),
            "false interjection must be omitted: {line}"
        );
        match legacy {
            ConversationItem::User(u) => {
                assert_eq!(u.prompt_index, None);
                assert!(!u.interjection);
            }
            other => panic!("{other:?}"),
        }
        let steered = ConversationItem::interjection_user("steer");
        let steered_line = serde_json::to_string(&steered).unwrap();
        assert!(
            steered_line.contains(r#""interjection":true"#),
            "{steered_line}"
        );
        let steered_back: ConversationItem = serde_json::from_str(&steered_line).unwrap();
        match steered_back {
            ConversationItem::User(u) => {
                assert!(u.interjection);
                assert_eq!(u.content, "steer");
                assert_eq!(u.prompt_index, None);
            }
            other => panic!("{other:?}"),
        }
        let explicit: ConversationItem =
            serde_json::from_str(r#"{"type":"user","content":"x","interjection":true}"#).unwrap();
        match explicit {
            ConversationItem::User(u) => assert!(u.interjection),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn token_usage_authoritative_total_normalization() {
        let none = TokenUsage::default();
        assert_eq!(none.authoritative_context_total(), None);
        let partial = TokenUsage {
            input_tokens: Some(10),
            completeness: UsageCompleteness::Partial,
            ..Default::default()
        };
        assert_eq!(partial.authoritative_context_total(), None);
        let complete_without_total = TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        };
        assert_eq!(
            complete_without_total.authoritative_context_total(),
            Some(15)
        );
        let explicit = TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(5),
            total_tokens: Some(42),
            completeness: UsageCompleteness::Complete,
            ..Default::default()
        };
        assert_eq!(explicit.authoritative_context_total(), Some(42));
    }

    #[test]
    fn conversation_response_accessors() {
        let response = ConversationResponse::with_items(vec![
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope(ApiBackend::Messages, "anthropic", "claude-test"),
                text: Some("thinking".into()),
                encrypted: None,
                id: None,
                raw: None,
                duration_ms: None,
            }),
            ConversationItem::assistant(
                "done",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
        ]);
        assert_eq!(response.text(), "done");
        assert_eq!(response.tool_calls().len(), 1);
    }

    #[test]
    fn conversation_request_model_matches_provider_scope() {
        let provider_scope = scope(ApiBackend::Messages, "anthropic", "claude-test");
        let req = ConversationRequest::new(provider_scope.clone(), vec![], vec![]);
        assert_eq!(req.model, provider_scope.model);
        assert_eq!(req.provider_scope, provider_scope);
    }

    #[test]
    fn conversation_request_reasoning_defaults_and_is_not_serialized() {
        let line = r#"{"items":[],"tools":[],"model":"m","provider_scope":{"backend":"messages","provider_id":"anthropic","model":"m"}}"#;
        let req: ConversationRequest = serde_json::from_str(line).unwrap();
        assert_eq!(req.reasoning, ReasoningRequest::Omit);

        let encoded =
            serde_json::to_value(req.with_reasoning(ReasoningRequest::Effort("low".into())))
                .unwrap();
        assert!(encoded.get("reasoning").is_none());
    }

    #[test]
    fn responses_tool_id_packs_only_an_fc_item_id() {
        assert_eq!(pack_responses_tool_id("c1", Some("fc_abc")), "c1|fc_abc");
        assert_eq!(pack_responses_tool_id("c1", Some("msg_1")), "c1");
        assert_eq!(pack_responses_tool_id("c1", None), "c1");
        assert_eq!(pack_responses_tool_id("", Some("fc_abc")), "");
        assert_eq!(
            pack_responses_tool_id("a|b", Some("fc_abc")),
            "|3:a|b|fc_abc"
        );

        let packed = unpack_responses_tool_id("c1|fc_abc");
        assert_eq!(packed.call_id, "c1");
        assert_eq!(packed.item_id, Some("fc_abc"));
        assert_eq!(unpack_responses_tool_id("c1").call_id, "c1");
        assert_eq!(unpack_responses_tool_id("c1").item_id, None);
        let plain_pipe = unpack_responses_tool_id("c1|msg_1");
        assert_eq!(plain_pipe.call_id, "c1|msg_1");
        assert_eq!(plain_pipe.item_id, None);
        let empty_call = unpack_responses_tool_id("|fc_abc");
        assert_eq!(empty_call.call_id, "|fc_abc");
        assert_eq!(empty_call.item_id, None);
    }

    #[test]
    fn responses_tool_id_round_trips_call_ids_containing_pipes() {
        let call_ids = [
            "a|fc_one",
            "a|fc_two",
            "a|b",
            "|fc_abc",
            "调用|fc_one",
            "|8:a|fc_one|",
        ];
        for call_id in call_ids {
            for item_id in [None, Some("fc_actual"), Some("msg_1")] {
                let stored = pack_responses_tool_id(call_id, item_id);
                let decoded = unpack_responses_tool_id(&stored);
                assert_eq!(decoded.call_id, call_id, "stored={stored}");
                assert_eq!(decoded.item_id, item_id.filter(|id| id.starts_with("fc_")));
            }
        }
        assert_ne!(
            pack_responses_tool_id("a|fc_one", None),
            pack_responses_tool_id("a", Some("fc_one"))
        );
    }

    #[test]
    fn responses_tool_id_keeps_malformed_length_prefixes_as_plain_ids() {
        for stored in [
            "|2:调用|fc_actual",
            "|999:a|b|fc_actual",
            "|184467440737095516160:a|b|fc_actual",
            "|3:a|b",
            "|3:a|b|msg_1",
            "|0:|fc_actual",
        ] {
            let ids = unpack_responses_tool_id(stored);
            assert_eq!(ids.call_id, stored);
            assert_eq!(ids.item_id, None);
        }
    }

    #[test]
    fn temperature_validation_bounds_and_negative_zero() {
        assert_eq!(Temperature::new(0.0), Some(Temperature::ZERO));
        assert_eq!(Temperature::new(-0.0), Some(Temperature::ZERO));
        assert_eq!(Temperature::ZERO.as_f32(), 0.0);
        assert!(Temperature::new(2.0).is_some());
        assert_eq!(Temperature::new(2.0).unwrap().as_f32(), 2.0);
        assert!(Temperature::new(-0.1).is_none());
        assert!(Temperature::new(2.1).is_none());
        assert!(Temperature::new(f32::NAN).is_none());
        assert!(Temperature::new(f32::INFINITY).is_none());
        assert!(Temperature::new(f32::NEG_INFINITY).is_none());
    }

    #[test]
    fn user_item_user_authored_text_is_backward_compatible() {
        let legacy: UserItem = serde_json::from_str(r#"{"content":"hi"}"#).unwrap();
        assert_eq!(legacy.user_authored_text, None);

        let serialized = serde_json::to_string(&legacy).unwrap();
        assert!(
            !serialized.contains("user_authored_text"),
            "None user_authored_text must be omitted: {serialized}"
        );

        let with_text: UserItem =
            serde_json::from_str(r#"{"content":"expanded","user_authored_text":"/review"}"#)
                .unwrap();
        assert_eq!(with_text.user_authored_text.as_deref(), Some("/review"));
        let roundtrip = serde_json::to_value(&with_text).unwrap();
        assert_eq!(roundtrip["user_authored_text"], "/review");
    }

    #[test]
    fn conversation_request_temperature_defaults_and_is_not_serialized() {
        let line = r#"{"items":[],"tools":[],"model":"m","provider_scope":{"backend":"messages","provider_id":"anthropic","model":"m"}}"#;
        let req: ConversationRequest = serde_json::from_str(line).unwrap();
        assert_eq!(req.temperature, None);

        let encoded = serde_json::to_value(req.with_temperature(Temperature::ZERO)).unwrap();
        assert!(encoded.get("temperature").is_none());
    }
}

#[cfg(test)]
mod lifecycle_020 {
    use super::*;
    #[test]
    fn bg_p1_report_retention_legacy_receipt_is_history_only() {
        let old = r#"{"owner_agent_path":"/root/worker","handoffs":[{"commit_id":"01a2ca9d-8e9a-79e3-9e3f-efc2e3f8486a","previous_session_id":"01a2ca9d-5320-78e2-9f84-19b33c88e098","owner_session_id":"01a2ca9d-30ac-77b3-91ca-d9fadeff4c04","task":{"origin_session_id":"01a2ca9d-5320-78e2-9f84-19b33c88e098","origin_agent_path":"/root/worker","task_id":"b-01a2ca9d-61d9-77c2-bc53-dcd6d51b0d1f","status":"running","phase":"running","command_summary":"python3"}}]}"#;
        let mut value: serde_json::Value = serde_json::from_str(old).unwrap();
        let receipt: BackgroundTaskReport = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(receipt.handoffs.len(), 1);
        assert_eq!(serde_json::to_value(&receipt).unwrap(), value);
        let task = value["handoffs"][0]["task"].clone();
        value.as_object_mut().unwrap().remove("handoffs");
        value["unresolved"] = serde_json::json!([task]);
        value["service_grants"] = serde_json::json!({"revoked":false});
        let mut legacy: BackgroundTaskReport = serde_json::from_value(value).unwrap();
        assert!(legacy.handoffs.is_empty() && legacy.retained_task_ids.is_empty());
        assert_eq!(legacy.unresolved.len(), 1);
        let plain = serde_json::to_value(&legacy).unwrap();
        assert!(plain.get("retained_task_ids").is_none() && plain.get("service_grants").is_none());
        legacy
            .retained_task_ids
            .push(legacy.unresolved[0].task_id.clone());
        let recovered: BackgroundTaskReport =
            serde_json::from_value(serde_json::to_value(&legacy).unwrap()).unwrap();
        assert_eq!(recovered, legacy);
        assert!(recovered.display_lines(false)[0].contains("Retained"));
    }
}
