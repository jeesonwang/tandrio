use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use protocol::{
    AgentMessageKind, AgentTurnStatus, ConversationItem, InvocationOutcome, InvocationPhase,
    SkillInvocationDisplay, ToolResultItem,
};
use shell::{SessionEvent, TurnOutcome};
use tools::{
    history_summary, mcp_header_summary, mcp_status_label, sanitize_display_text,
    sanitize_restored_display, sanitize_skill_display, skill_header_summary, skill_status_label,
    ListRow, SkillDisplay, ToolDisplayData, MAX_DISPLAY_BYTES, SKILL_STATUS_LOADING,
    TOOL_DISPLAY_VERSION,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

use super::tool_display::ToolProfile;
use crate::config::RunEditCards;

const TOOL_SUMMARY_COLS: usize = 80;
const TOOL_OUTPUT_BYTES: usize = 16 * 1024;
static NEXT_RENDER_REVISION: AtomicU64 = AtomicU64::new(1);

fn next_render_revision() -> u64 {
    NEXT_RENDER_REVISION.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EntryId(u64);

impl EntryId {
    pub(super) fn spinner_phase(self) -> usize {
        self.0.wrapping_mul(3) as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    AwaitingApproval,
    Denied,
    Running,
    Ok,
    Failed,
}

pub use crate::ui::SystemKind;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptEntry {
    User {
        id: EntryId,
        text: String,
        /// When replayed, the original wording before the model input was expanded.
        authored_text: Option<String>,
        time: Option<String>,
        prompt_id: Option<String>,
    },
    Assistant {
        id: EntryId,
        text: String,
        time: Option<String>,
        live: bool,
    },
    Thought {
        id: EntryId,
        text: Option<String>,
        duration: Option<Duration>,
        live: bool,
        collapsed: bool,
    },
    Tool {
        id: EntryId,
        call_id: Option<String>,
        name: String,
        summary: String,
        output: String,
        output_base_offset: u64,
        output_truncated: bool,
        collapsed: bool,
        status: ToolStatus,
        display: Option<ToolDisplayData>,
    },
    Worked {
        id: EntryId,
        duration: Duration,
    },
    System {
        id: EntryId,
        text: String,
        kind: SystemKind,
    },
    BackgroundTaskNotice {
        id: EntryId,
        notice_seq: u64,
        summary: String,
    },
    AgentMessage {
        id: EntryId,
        message_id: String,
        sender: String,
        body: String,
        report_lines: Vec<String>,
        collapsed: bool,
    },
    SubagentRow {
        id: EntryId,
        call_id: Option<String>,
        agent_id: String,
        submission_id: Option<String>,
        status: tools::AgentStatus,
        waiting_for_approval: bool,
        task_line: Option<String>,
        activity_name: Option<String>,
        activity_summary: Option<String>,
        segment_started_at: Option<String>,
        elapsed: Option<Duration>,
        follow_up: Option<tools::AgentMessageMode>,
        next_follow_up: Option<tools::AgentMessageMode>,
    },
    SubagentWait {
        id: EntryId,
        call_id: Option<String>,
        phase: SubagentWaitPhase,
    },
    /// Hidden call slot. Later parent output stays after this index.
    SubagentSlot {
        id: EntryId,
        call_id: String,
        kind: SubagentToolKind,
        agent_id: Option<String>,
        task_line: Option<String>,
        delivery: Option<tools::AgentMessageMode>,
        target_started_at: Option<String>,
        target_was_active: bool,
    },
    /// Pre-acceptance or coordination failure for a subagent tool call.
    /// Rendered in the Agent row shape (`◈ Agent "<task>" failed · <reason>`).
    SubagentFailure {
        id: EntryId,
        call_id: Option<String>,
        kind: SubagentToolKind,
        task_name: Option<String>,
        reason: String,
        detail: String,
        collapsed: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentWaitPhase {
    Waiting,
    Finished,
    TimedOut,
    Interrupted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentToolKind {
    Spawn,
    Send,
    Wait,
    Interrupt,
    List,
}

impl TranscriptEntry {
    pub fn id(&self) -> EntryId {
        match self {
            Self::User { id, .. }
            | Self::Assistant { id, .. }
            | Self::Thought { id, .. }
            | Self::Tool { id, .. }
            | Self::Worked { id, .. }
            | Self::System { id, .. }
            | Self::BackgroundTaskNotice { id, .. }
            | Self::AgentMessage { id, .. }
            | Self::SubagentRow { id, .. }
            | Self::SubagentWait { id, .. }
            | Self::SubagentSlot { id, .. }
            | Self::SubagentFailure { id, .. } => *id,
        }
    }

    pub(crate) fn is_interactive(&self) -> bool {
        matches!(
            self,
            Self::User { .. }
                | Self::Assistant { .. }
                | Self::Thought { .. }
                | Self::Tool { .. }
                | Self::AgentMessage { .. }
                | Self::SubagentRow { .. }
                | Self::SubagentWait { .. }
                | Self::SubagentFailure { .. }
        )
    }

    pub(crate) fn activity_collapsed(&self) -> Option<bool> {
        match self {
            Self::Tool { collapsed, .. }
            | Self::Thought { collapsed, .. }
            | Self::AgentMessage { collapsed, .. } => Some(*collapsed),
            Self::SubagentFailure {
                detail, collapsed, ..
            } if !detail.is_empty() => Some(*collapsed),
            _ => None,
        }
    }
}

#[derive(Debug)]
enum PendingPermission {
    Tool(EntryId),
    // The subagent lifecycle owns its row, including denial and cancellation.
    Subagent,
}

/// Child output that was displayed but never written to the conversation.
pub(super) enum MirroredEntry {
    Thought(String),
    Assistant(String, DateTime<Local>),
    BackgroundReport(std::sync::Arc<protocol::BackgroundTaskReport>),
    Error(String),
}

#[derive(Debug, Clone, Copy)]
enum PromptState {
    Idle,
    Sent(EntryId),
    Failed(EntryId),
}

#[derive(Debug)]
pub struct TranscriptModel {
    entries: Vec<TranscriptEntry>,
    cwd: PathBuf,
    next_entry_id: u64,
    content_revision: u64,
    render_revision: u64,
    turn_started: Option<Instant>,
    prompt_state: PromptState,
    live_tool_start: EntryId,
    replay_tools_in_active_turn: HashMap<String, EntryId>,
    pending_thought_started: Option<Instant>,
    thought_started: Option<Instant>,
    pending_permission: Option<PendingPermission>,
    pub(super) unseen_agent_replies: Vec<EntryId>,
    running_prompt_id: Option<String>,
    run_edit_cards: RunEditCards,
    show_timestamps: bool,
    owner_agent_path: tools::AgentPath,
    subagent_snapshots: HashMap<String, tools::AgentSnapshot>,
}

impl Default for TranscriptModel {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            cwd: PathBuf::new(),
            next_entry_id: 0,
            content_revision: 0,
            render_revision: next_render_revision(),
            turn_started: None,
            prompt_state: PromptState::Idle,
            live_tool_start: EntryId(0),
            replay_tools_in_active_turn: HashMap::new(),
            pending_thought_started: None,
            thought_started: None,
            pending_permission: None,
            unseen_agent_replies: Vec::new(),
            running_prompt_id: None,
            run_edit_cards: RunEditCards::Expanded,
            show_timestamps: true,
            owner_agent_path: tools::AgentPath::root(),
            subagent_snapshots: HashMap::new(),
        }
    }
}

impl TranscriptModel {
    pub fn set_cwd(&mut self, cwd: &Path) {
        self.cwd = cwd.to_path_buf();
    }

    pub(crate) fn set_owner_agent_path(&mut self, path: &str) {
        if let Ok(parsed) = tools::AgentPath::parse_absolute(path) {
            self.owner_agent_path = parsed;
        }
    }

    #[cfg(test)]
    pub(crate) fn subagent_status(&self, agent_path: &str) -> Option<(tools::AgentStatus, bool)> {
        self.entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                TranscriptEntry::SubagentRow {
                    agent_id,
                    status,
                    waiting_for_approval,
                    ..
                } if agent_id == agent_path => Some((*status, *waiting_for_approval)),
                _ => None,
            })
            .or_else(|| {
                self.subagent_snapshots
                    .get(agent_path)
                    .map(|s| (s.status, s.waiting_for_approval))
            })
    }

    pub fn set_run_edit_cards(&mut self, cards: RunEditCards) {
        self.run_edit_cards = cards;
    }

    pub fn set_show_timestamps(&mut self, show: bool) {
        if self.show_timestamps == show {
            return;
        }
        self.show_timestamps = show;
        self.bump_render_revision();
    }

    pub fn show_timestamps(&self) -> bool {
        self.show_timestamps
    }

    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    pub fn has_user_entry(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| matches!(entry, TranscriptEntry::User { .. }))
    }

    pub fn content_revision(&self) -> u64 {
        self.content_revision
    }

    pub fn render_revision(&self) -> u64 {
        self.render_revision
    }

    pub fn entry(&self, id: EntryId) -> Option<&TranscriptEntry> {
        self.entries.iter().find(|entry| entry.id() == id)
    }

    #[cfg(test)]
    pub fn entry_index(&self, id: EntryId) -> Option<usize> {
        self.entries.iter().position(|entry| entry.id() == id)
    }

    #[cfg(test)]
    pub fn interactive_ids(&self) -> Vec<EntryId> {
        self.entries
            .iter()
            .filter(|entry| entry.is_interactive())
            .map(TranscriptEntry::id)
            .collect()
    }

    pub fn set_collapsed(&mut self, id: EntryId, collapsed: bool) {
        let changed = match self.entry_mut(id) {
            Some(TranscriptEntry::AgentMessage {
                collapsed: flag, ..
            })
            | Some(TranscriptEntry::Thought {
                collapsed: flag, ..
            })
            | Some(TranscriptEntry::Tool {
                collapsed: flag, ..
            }) if *flag != collapsed => {
                *flag = collapsed;
                true
            }
            Some(TranscriptEntry::SubagentFailure {
                detail,
                collapsed: flag,
                ..
            }) if !detail.is_empty() && *flag != collapsed => {
                *flag = collapsed;
                true
            }
            _ => false,
        };
        if changed {
            self.bump_render_revision();
        }
    }

    pub fn toggle_collapsed(&mut self, id: EntryId) {
        let changed = match self.entry_mut(id) {
            Some(TranscriptEntry::AgentMessage { collapsed, .. })
            | Some(TranscriptEntry::Thought { collapsed, .. })
            | Some(TranscriptEntry::Tool { collapsed, .. }) => {
                *collapsed = !*collapsed;
                true
            }
            Some(TranscriptEntry::SubagentFailure {
                detail, collapsed, ..
            }) if !detail.is_empty() => {
                *collapsed = !*collapsed;
                true
            }
            _ => false,
        };
        if changed {
            self.bump_render_revision();
        }
    }

    /// Insert a User row only. Does not call `begin_turn` / does not touch `turn_started`.
    pub fn echo_user(&mut self, text: &str, now: DateTime<Local>) {
        self.finish_assistant();
        let id = self.alloc_id();
        self.prompt_state = PromptState::Sent(id);
        self.push_entry(TranscriptEntry::User {
            id,
            text: text.to_string(),
            authored_text: None,
            time: Some(format_timestamp(now)),
            prompt_id: None,
        });
    }

    pub fn echo_skill_user(
        &mut self,
        prompt_id: &str,
        name: &str,
        original_input: &str,
        now: DateTime<Local>,
    ) {
        self.prompt_state = PromptState::Idle;
        if self.user_skill_index(prompt_id).is_some() {
            if let Some(TranscriptEntry::User { text, .. }) = self.user_skill_mut(prompt_id) {
                *text = original_input.to_string();
            }
            self.upsert_user_skill_tool(prompt_id, name, None, None, None);
            self.bump_revision();
            return;
        }
        self.finish_assistant();
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::User {
            id,
            text: original_input.to_string(),
            authored_text: None,
            time: Some(format_timestamp(now)),
            prompt_id: Some(prompt_id.to_string()),
        });
        self.upsert_user_skill_tool(prompt_id, name, None, None, None);
    }

    pub fn apply_event(&mut self, event: &SessionEvent, now: DateTime<Local>, tick: Instant) {
        match event {
            // Route/permission state belongs to SessionRuntime, not transcript entries.
            SessionEvent::ConfigCommitted { .. } => {}
            SessionEvent::TextDelta { text } => {
                self.finish_thought(tick);
                self.append_assistant(text, now);
            }
            SessionEvent::ReasoningStarted => {
                if !self
                    .entries
                    .iter()
                    .any(|e| matches!(e, TranscriptEntry::Thought { live: true, .. }))
                {
                    self.pending_thought_started = Some(tick);
                }
            }
            SessionEvent::ReasoningDelta { text } => {
                self.finish_assistant();
                self.ensure_live_thought(tick);
                self.append_thought_text(text);
            }
            SessionEvent::ReasoningFinished { duration_ms } => {
                self.finish_thought_with_duration(tick, duration_ms.map(Duration::from_millis));
            }
            SessionEvent::ToolCallPrepared {
                call_id,
                name,
                summary,
                display,
            }
            | SessionEvent::ToolStarted {
                call_id,
                name,
                summary,
                display,
            } => {
                self.finish_thought(tick);
                self.finish_assistant();
                if name == "todo_write" {
                    return;
                }
                if subagent_tool(name).is_some() {
                    self.reserve_subagent_call(call_id, name, summary);
                    return;
                }
                self.tool_started(call_id, name, summary, display.clone());
            }
            SessionEvent::ToolFinished {
                call_id,
                name,
                outcome,
                summary,
                preview,
                preview_truncated,
                display,
                ..
            } => {
                if name == "todo_write" {
                    if *outcome != InvocationOutcome::Succeeded {
                        // A truncated preview is the tail. The summary keeps the error category.
                        let reason = if *preview_truncated || preview.trim().is_empty() {
                            summary
                        } else {
                            preview
                        };
                        self.system(&todo_write_failure(reason), SystemKind::Error);
                    }
                    return;
                }
                if subagent_tool(name).is_some() {
                    self.finish_subagent_call(call_id, name, *outcome, summary, preview);
                    return;
                }
                self.finish_running(
                    call_id,
                    name,
                    *outcome,
                    summary,
                    preview,
                    *preview_truncated,
                    display.clone(),
                );
            }
            SessionEvent::SkillInvocationUpdated {
                prompt_id,
                phase,
                outcome,
                display,
                error,
            } => {
                self.apply_skill_invocation_updated(
                    prompt_id,
                    *phase,
                    *outcome,
                    display.clone(),
                    error.clone(),
                );
            }
            SessionEvent::AgentMessageReceived {
                message_id,
                sender_path,
                body,
                truncated,
                is_result,
                background_tasks,
            } => {
                if !message_id.is_empty()
                    && self.entries.iter().any(|entry| {
                        matches!(entry,
                    TranscriptEntry::AgentMessage { message_id: id, .. } if id == message_id)
                    })
                {
                    return;
                }
                let report_lines = background_tasks
                    .as_ref()
                    .filter(|_| *is_result)
                    .map(|report| report.display_lines(false))
                    .unwrap_or_default();
                let entry = agent_message_entry(
                    self.alloc_id(),
                    message_id,
                    sender_path,
                    body,
                    *truncated,
                    report_lines,
                );
                let position = is_result
                    .then(|| {
                        self.entries.iter().position(|entry| match entry {
                            TranscriptEntry::SubagentRow { agent_id, .. } => {
                                agent_id == sender_path
                            }
                            TranscriptEntry::SubagentSlot {
                                kind: SubagentToolKind::Spawn,
                                agent_id: Some(target),
                                ..
                            } => target == sender_path,
                            _ => false,
                        })
                    })
                    .flatten();
                if let Some(index) = position {
                    self.unseen_agent_replies.push(entry.id());
                    self.entries.insert(index, entry);
                    self.bump_revision();
                } else {
                    self.push_entry(entry);
                }
            }
            SessionEvent::SubagentUpdated { snapshot } => {
                self.apply_subagent_snapshot(snapshot, Some(now));
            }
            SessionEvent::SubagentStatusChanged { patch } => {
                let key = if self.subagent_snapshots.contains_key(&patch.agent_id) {
                    patch.agent_id.clone()
                } else {
                    let Some(found) = self
                        .subagent_snapshots
                        .iter()
                        .find(|(_, s)| s.session_id == patch.agent_id)
                        .map(|(path, _)| path.clone())
                    else {
                        return;
                    };
                    found
                };
                let index = self.row_index(&key);
                let Some(snapshot) = self.subagent_snapshots.get_mut(&key) else {
                    return;
                };
                if snapshot.last_turn_id != patch.submission_id {
                    return;
                }
                snapshot.status = patch.status;
                if !status_is_terminal(patch.status) {
                    snapshot.segment_elapsed_ms = None;
                }
                snapshot.resident = patch.resident;
                snapshot.resumable = patch.reloadable;
                snapshot.message = patch.message.clone();
                snapshot.result_truncated = patch.result_truncated;
                if let Some(index) = index {
                    apply_snapshot_to_entry(&mut self.entries[index], snapshot, Some(now));
                    self.bump_revision();
                }
            }
            SessionEvent::ToolCallReconciled {
                call_id,
                provider_call_id,
            } => self.merge_replayed_tool_alias(call_id, provider_call_id),
            SessionEvent::ToolPhaseChanged { .. }
            | SessionEvent::ExtensionOperationUpdated { .. }
            | SessionEvent::McpServersUpdated { .. }
            | SessionEvent::TurnPreparing { .. }
            | SessionEvent::SubagentTranscript { .. } => {}
            SessionEvent::ToolOutputDelta {
                call_id,
                name,
                text,
            }
            | SessionEvent::ToolOutputBytes {
                call_id,
                name,
                text,
                ..
            } => {
                if name == "todo_write" || subagent_tool(name).is_some() {
                    return;
                }
                self.append_tool_output(call_id, name, text);
            }
            SessionEvent::PromptQueueState {
                running_prompt_id, ..
            } => {
                self.running_prompt_id = running_prompt_id.clone();
            }
            SessionEvent::StreamStarted
            | SessionEvent::DisplayStarted {
                kind: protocol::DisplayKind::Assistant,
                ..
            } => {
                self.finish_thought(tick);
                self.finish_assistant();
            }
            SessionEvent::Retrying { .. } => {
                self.settle_unfinished_tools(InvocationOutcome::Failed);
                self.live_tool_start = EntryId(self.next_entry_id);
            }
            SessionEvent::ToolCallWriting { .. } => {
                self.finish_thought(tick);
            }
            SessionEvent::RetryAttemptStarted { .. }
            | SessionEvent::PromptQueued { .. }
            | SessionEvent::PromptStarted { .. }
            | SessionEvent::PromptSteered { .. }
            | SessionEvent::PromptCompletedBeforeStart { .. }
            | SessionEvent::Usage { .. }
            | SessionEvent::OperationStarted { .. }
            | SessionEvent::OperationFinished { .. }
            | SessionEvent::CommandsChanged { .. }
            | SessionEvent::Notice { .. }
            | SessionEvent::TodosUpdated { .. }
            | SessionEvent::ImagesOmitted
            | SessionEvent::ModelWindows { .. }
            | SessionEvent::ForkBarrier { .. }
            | SessionEvent::OutputBarrier { .. }
            | SessionEvent::HistoryPosition { .. }
            | SessionEvent::DisplayStarted { .. }
            | SessionEvent::CompactionStarted { .. }
            | SessionEvent::CompactionSummary { .. }
            | SessionEvent::CompactionFinished { .. }
            | SessionEvent::CommandTerminal { .. }
            | SessionEvent::ToolTerminalAvailable { .. }
            | SessionEvent::Stopped { .. }
            | SessionEvent::TaskStarted { .. }
            | SessionEvent::TaskCompleted { .. }
            | SessionEvent::EffectivePermissionModeChanged { .. } => {}
            SessionEvent::BackgroundWakeStarted { .. } => self.prompt_state = PromptState::Idle,
            SessionEvent::CompactionCompleted {
                elapsed,
                before_tokens,
                after_tokens,
            } => {
                self.system(
                    &format!(
                        "◇ Compacted · {} → {} tokens · {}",
                        format_token_count(*before_tokens),
                        format_token_count(*after_tokens),
                        format_worked(*elapsed),
                    ),
                    SystemKind::Info,
                );
            }
            SessionEvent::Error { message } => {
                if self.turn_started.is_some() {
                    self.mark_prompt_failed();
                }
                self.system(message, SystemKind::Error);
            }
            SessionEvent::TurnEnded {
                outcome, report, ..
            } => {
                if matches!(outcome, TurnOutcome::Error { .. }) {
                    self.mark_prompt_failed();
                } else {
                    self.prompt_state = PromptState::Idle;
                }
                self.finish_thought(tick);
                self.finish_assistant();
                self.settle_unfinished_tools(match outcome {
                    TurnOutcome::Cancelled => InvocationOutcome::Cancelled,
                    _ => InvocationOutcome::Failed,
                });
                self.apply_turn_ended(outcome, tick);
                if let Some(report) = report
                    .as_deref()
                    .filter(|r| r.owner_agent_path == self.owner_agent_path.as_str())
                {
                    // A provider refusal carries its own stop cause. Its frozen
                    // report can have blockers without a background reason.
                    if let TurnOutcome::Error { message } = outcome {
                        let already_shown = matches!(self.entries.last(),
                            Some(TranscriptEntry::System { text, kind: SystemKind::Error, .. }) if text == message);
                        // ChildMirror adds its own sanitized failure exactly once.
                        if report.owner_agent_path == "/root"
                            && !already_shown
                            && (report.reason.is_some() || !report.unresolved.is_empty())
                        {
                            self.system(message, SystemKind::Error);
                        }
                    }
                    for line in report.display_lines(false) {
                        self.system(&line, SystemKind::Info);
                    }
                }
                self.turn_started = None;
                self.live_tool_start = EntryId(self.next_entry_id);
                self.replay_tools_in_active_turn.clear();
            }
            SessionEvent::InteractionOpened { .. } | SessionEvent::InteractionClosed { .. } => {}
        }
    }

    pub fn system(&mut self, text: &str, kind: SystemKind) {
        self.finish_assistant();
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::System {
            id,
            text: text.to_string(),
            kind,
        });
    }

    pub fn set_permission_ask(&mut self, name: &str, summary: &str) {
        self.upsert_permission_card(name, summary, None, None);
    }

    pub fn set_permission_preview(&mut self, name: &str, preview: &tools::PermissionPreview) {
        self.upsert_permission_card(
            name,
            &preview.summary,
            Some(preview.call_id.as_str()),
            preview.display.clone(),
        );
    }

    fn upsert_permission_card(
        &mut self,
        name: &str,
        summary: &str,
        call_id: Option<&str>,
        display: Option<ToolDisplayData>,
    ) {
        if subagent_tool(name).is_some() {
            self.pending_permission = Some(PendingPermission::Subagent);
            return;
        }
        if call_id.is_none() && name == "load_skill" {
            if let Some(prompt_id) = self.running_prompt_id.clone() {
                let skill_id = user_skill_call_id(&prompt_id);
                if let Some(index) = self.tool_index_by_call_id(&skill_id) {
                    if let TranscriptEntry::Tool {
                        id,
                        status: status @ ToolStatus::Running,
                        ..
                    } = &mut self.entries[index]
                    {
                        *status = ToolStatus::AwaitingApproval;
                        self.pending_permission = Some(PendingPermission::Tool(*id));
                        self.bump_revision();
                    }
                }
            }
            return;
        }
        if let Some(call_id) = call_id {
            if let Some(index) = self.live_tool_index(call_id) {
                let id = self.entries[index].id();
                self.pending_permission = Some(PendingPermission::Tool(id));
                if let Some(TranscriptEntry::Tool {
                    call_id: stored_call_id,
                    name: stored_name,
                    summary: stored_summary,
                    display: stored_display,
                    status,
                    ..
                }) = self.entries.get_mut(index)
                {
                    if *status == ToolStatus::Running {
                        *status = ToolStatus::AwaitingApproval;
                    }
                    *stored_call_id = Some(call_id.to_string());
                    *stored_name = name.to_string();
                    *stored_summary = summary.to_string();
                    if !keep_edit_preview(stored_display, &display)
                        && (display.is_some()
                            || !matches!(stored_display, Some(ToolDisplayData::Execute(_))))
                    {
                        *stored_display = display;
                    }
                }
                self.bump_revision();
                return;
            }
        }
        let id = self.alloc_id();
        self.pending_permission = Some(PendingPermission::Tool(id));
        self.push_entry(TranscriptEntry::Tool {
            id,
            call_id: call_id.map(str::to_string),
            name: name.to_string(),
            summary: summary.to_string(),
            output: String::new(),
            output_base_offset: 0,
            output_truncated: false,
            collapsed: default_collapsed(name, &display, self.run_edit_cards),
            status: ToolStatus::AwaitingApproval,
            display,
        });
    }

    pub fn permission_resolved(&mut self, allowed: bool) {
        self.finish_permission((!allowed).then_some(InvocationOutcome::Denied));
    }

    pub(super) fn cancel_pending_permission(&mut self) {
        self.finish_permission(Some(InvocationOutcome::Cancelled));
    }

    fn finish_permission(&mut self, rejection: Option<InvocationOutcome>) {
        // A late reply must not mark another, unrelated running call as denied.
        let Some(PendingPermission::Tool(id)) = self.pending_permission.take() else {
            return;
        };
        let Some(TranscriptEntry::Tool {
            name,
            summary,
            output,
            status: status @ ToolStatus::AwaitingApproval,
            display,
            ..
        }) = self.entry_mut(id)
        else {
            return;
        };
        if let Some(outcome) = rejection {
            *status = tool_status_from_outcome(outcome);
            if is_edit_tool(name, display) {
                let reason = if outcome == InvocationOutcome::Denied {
                    "Changes not applied."
                } else {
                    "cancelled"
                };
                record_failed_edit(summary, output, display, reason);
            }
            if let Some(header) = tool_outcome_header(display.as_ref(), outcome) {
                *summary = header;
            }
        } else {
            *status = ToolStatus::Running;
        }
        self.bump_revision();
    }

    pub fn sync_subagent_rows(&mut self, rows: &[tools::AgentSnapshot]) {
        self.subagent_snapshots.clear();
        for row in rows {
            if row.canonical_path != "/root" {
                self.apply_subagent_snapshot(row, None);
            }
        }
    }

    fn reserve_subagent_call(&mut self, call_id: &str, name: &str, summary: &str) {
        let Some(kind) = subagent_tool(name) else {
            return;
        };
        let parsed = parse_subagent_args(&self.owner_agent_path, name, summary);
        if let Some(index) = self.subagent_call_index(call_id) {
            let target_snapshot = parsed
                .agent_id
                .as_deref()
                .and_then(|id| self.subagent_snapshots.get(id))
                .cloned();
            if let Some(TranscriptEntry::SubagentSlot {
                agent_id,
                task_line,
                delivery,
                target_started_at,
                target_was_active,
                ..
            }) = self.entries.get_mut(index)
            {
                if agent_id.is_none() && parsed.agent_id.is_some() {
                    *agent_id = parsed.agent_id;
                    if let Some(snapshot) = target_snapshot.as_ref() {
                        *target_started_at = snapshot.segment_started_at.clone();
                        *target_was_active = !status_is_terminal(snapshot.status);
                    }
                }
                if task_line.is_none() && parsed.task_line.is_some() {
                    *task_line = parsed.task_line;
                }
                if delivery.is_none() && parsed.delivery.is_some() {
                    *delivery = parsed.delivery;
                }
            }
            return;
        }
        let id = self.alloc_id();
        if kind == SubagentToolKind::Wait {
            self.push_entry(TranscriptEntry::SubagentWait {
                id,
                call_id: Some(call_id.to_string()),
                phase: SubagentWaitPhase::Waiting,
            });
            return;
        }
        let target = parsed
            .agent_id
            .as_deref()
            .and_then(|id| self.subagent_snapshots.get(id));
        self.push_entry(TranscriptEntry::SubagentSlot {
            id,
            call_id: call_id.to_string(),
            kind,
            agent_id: parsed.agent_id,
            task_line: parsed.task_line,
            delivery: parsed.delivery,
            target_started_at: target.and_then(|snapshot| snapshot.segment_started_at.clone()),
            target_was_active: target.is_some_and(|snapshot| !status_is_terminal(snapshot.status)),
        });
    }

    fn finish_subagent_call(
        &mut self,
        call_id: &str,
        name: &str,
        outcome: InvocationOutcome,
        summary: &str,
        preview: &str,
    ) {
        let Some(kind) = subagent_tool(name) else {
            return;
        };
        let index = self.subagent_call_index(call_id);
        let cancelled_wait =
            kind == SubagentToolKind::Wait && outcome == InvocationOutcome::Cancelled;
        if outcome != InvocationOutcome::Succeeded && !cancelled_wait {
            self.replace_subagent_failure(index, call_id, name, summary, preview);
            return;
        }
        match kind {
            SubagentToolKind::List | SubagentToolKind::Interrupt => {
                if let Some(index) = index {
                    self.entries.remove(index);
                    self.bump_revision();
                }
            }
            SubagentToolKind::Wait => {
                let phase = wait_phase_from_preview(preview, cancelled_wait);
                if matches!(
                    phase,
                    SubagentWaitPhase::Finished | SubagentWaitPhase::TimedOut
                ) {
                    if let Some(index) = index {
                        self.entries.remove(index);
                        self.bump_revision();
                    }
                    return;
                }
                if let Some(index) = index {
                    if let TranscriptEntry::SubagentWait { phase: slot, .. } =
                        &mut self.entries[index]
                    {
                        *slot = phase;
                        self.bump_revision();
                    }
                } else {
                    let id = self.alloc_id();
                    self.push_entry(TranscriptEntry::SubagentWait {
                        id,
                        call_id: Some(call_id.to_string()),
                        phase,
                    });
                }
            }
            SubagentToolKind::Send => {
                if let Some(index) = index {
                    self.finish_subagent_send(index);
                    self.bump_revision();
                }
            }
            SubagentToolKind::Spawn => self.finish_spawn(index, call_id, summary, preview),
        }
    }

    fn finish_subagent_send(&mut self, index: usize) {
        use tools::AgentMessageMode::{Queue, Steer};

        let TranscriptEntry::SubagentSlot {
            agent_id: Some(agent_id),
            delivery: Some(mode @ (Steer | Queue)),
            target_started_at,
            target_was_active,
            ..
        } = self.entries.remove(index)
        else {
            return;
        };
        let Some(TranscriptEntry::SubagentRow {
            status,
            segment_started_at,
            follow_up,
            next_follow_up,
            ..
        }) = row_entry_mut(&mut self.entries, &agent_id)
        else {
            return;
        };

        let active = !status_is_terminal(*status);
        if active {
            *follow_up = Some(mode);
        }
        // The snapshot decides when a new turn starts and which task it shows.
        // Keep a queued delivery through the current turn, or an idle wake
        // until the first snapshot of its new turn arrives.
        let awaiting_turn = if target_was_active {
            mode == Queue
        } else {
            !active || segment_started_at.is_some()
        };
        if awaiting_turn
            && *status != tools::AgentStatus::Shutdown
            && target_started_at == *segment_started_at
        {
            *next_follow_up = Some(mode);
        }
    }

    fn finish_spawn(&mut self, index: Option<usize>, call_id: &str, summary: &str, preview: &str) {
        let parsed = serde_json::from_str::<serde_json::Value>(preview).ok();
        let agent_id = parsed.as_ref().and_then(|value| {
            value
                .get("task_name")
                .and_then(|value| value.as_str())
                .map(|raw| resolve_agent_target(&self.owner_agent_path, raw))
                .filter(|id| !id.is_empty())
        });
        let Some(agent_id) = agent_id else {
            self.replace_subagent_failure(index, call_id, "spawn_agent", summary, preview);
            return;
        };
        let submission_id = parsed.as_ref().and_then(|value| {
            value
                .get("message_id")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        });
        let status = parsed
            .as_ref()
            .and_then(|value| parse_subagent_status(value.get("status")))
            .unwrap_or(tools::AgentStatus::Running);
        let (task_line, entry_id) = match index.and_then(|index| self.entries.get(index)) {
            Some(TranscriptEntry::SubagentSlot { id, task_line, .. }) => (task_line.clone(), *id),
            _ => (None, self.alloc_id()),
        };
        let mut entry = subagent_row_entry(
            entry_id,
            Some(call_id.to_string()),
            agent_id,
            SubagentRowState {
                submission_id,
                status,
                task_line,
                follow_up: None,
                segment_started_at: None,
            },
        );
        if let Some(snapshot) =
            entry_agent_id(&entry).and_then(|id| self.subagent_snapshots.get(id).cloned())
        {
            apply_snapshot_to_entry(&mut entry, &snapshot, None);
        }
        if let Some(index) = index {
            self.entries[index] = entry;
            self.bump_revision();
        } else {
            self.push_entry(entry);
        }
    }

    fn apply_subagent_snapshot(
        &mut self,
        snapshot: &tools::AgentSnapshot,
        event_at: Option<DateTime<Local>>,
    ) {
        if snapshot.canonical_path == "/root" {
            return;
        }
        self.subagent_snapshots
            .insert(snapshot.canonical_path.clone(), snapshot.clone());
        let Some(index) = self.row_index(&snapshot.canonical_path) else {
            return;
        };
        apply_snapshot_to_entry(&mut self.entries[index], snapshot, event_at);
        self.bump_revision();
    }

    fn replace_subagent_failure(
        &mut self,
        index: Option<usize>,
        call_id: &str,
        name: &str,
        summary: &str,
        preview: &str,
    ) {
        let id = index
            .and_then(|index| self.entries.get(index).map(TranscriptEntry::id))
            .unwrap_or_else(|| self.alloc_id());
        let slot_target = match index.and_then(|index| self.entries.get(index)) {
            Some(TranscriptEntry::SubagentSlot { agent_id, .. }) => agent_id.clone(),
            _ => None,
        };
        let fallback_target = if slot_target.is_none() && summary.trim_start().starts_with('{') {
            parse_subagent_args(&self.owner_agent_path, name, summary).agent_id
        } else {
            None
        };
        let target = slot_target.or(fallback_target);
        let owner = self.owner_agent_path.clone();
        let entry = subagent_failure_entry(
            id,
            call_id,
            &owner,
            name,
            target.as_deref(),
            summary,
            preview,
        );
        if let Some(index) = index {
            self.entries[index] = entry;
            self.bump_revision();
        } else {
            self.push_entry(entry);
        }
    }

    fn subagent_call_index(&self, call_id: &str) -> Option<usize> {
        self.entries.iter().rposition(|entry| {
            entry.id() >= self.live_tool_start
                && match entry {
                    TranscriptEntry::SubagentSlot { call_id: id, .. } if id == call_id => true,
                    TranscriptEntry::SubagentWait {
                        call_id: Some(id), ..
                    } if id == call_id => true,
                    TranscriptEntry::SubagentRow {
                        call_id: Some(id), ..
                    } if id == call_id => true,
                    _ => false,
                }
        })
    }

    fn row_index(&self, agent_id: &str) -> Option<usize> {
        self.entries.iter().position(|entry| {
            matches!(
                entry,
                TranscriptEntry::SubagentRow {
                    agent_id: id,
                    ..
                } if id == agent_id
            )
        })
    }

    pub fn replace_items(&mut self, items: &[ConversationItem]) {
        self.replace_items_with_subagents(items, &[]);
    }

    pub fn replace_items_with_subagents(
        &mut self,
        items: &[ConversationItem],
        rows: &[tools::AgentSnapshot],
    ) {
        self.replace_items_with_mirror(items, rows, &HashMap::new(), HashMap::new());
    }

    pub(super) fn replace_items_with_mirror(
        &mut self,
        items: &[ConversationItem],
        rows: &[tools::AgentSnapshot],
        mirrored_reasoning: &HashMap<usize, &str>,
        mut mirrored_before: HashMap<usize, Vec<MirroredEntry>>,
    ) {
        self.pending_permission = None;
        self.unseen_agent_replies.clear();
        self.turn_started = None;
        self.prompt_state = PromptState::Idle;
        self.pending_thought_started = None;
        self.thought_started = None;
        self.running_prompt_id = None;
        self.replay_tools_in_active_turn.clear();
        self.subagent_snapshots = rows
            .iter()
            .filter(|row| row.canonical_path != "/root")
            .map(|row| (row.canonical_path.clone(), row.clone()))
            .collect();
        let now_local = Local::now();
        let mut agents: HashMap<String, AgentHist> = HashMap::new();
        let mut replies: HashMap<String, Vec<TranscriptEntry>> = HashMap::new();
        let mut seen_agent_msg_ids: HashSet<&str> = HashSet::new();

        let mut slot_results: HashMap<(usize, usize), &ToolResultItem> = HashMap::new();
        {
            let mut open_slots: HashMap<&str, std::collections::VecDeque<(usize, usize)>> =
                HashMap::new();
            let mut saw_result = false;
            for (idx, item) in items.iter().enumerate() {
                match item {
                    ConversationItem::User(_) if !item.is_environment_context() => {
                        open_slots.clear();
                        saw_result = false;
                    }
                    ConversationItem::TurnAborted(_) => {
                        open_slots.clear();
                        saw_result = false;
                    }
                    ConversationItem::Assistant(assistant) => {
                        if saw_result {
                            open_slots.clear();
                            saw_result = false;
                        }
                        for (slot, call) in assistant.tool_calls.iter().enumerate() {
                            open_slots
                                .entry(call.id.as_str())
                                .or_default()
                                .push_back((idx, slot));
                        }
                    }
                    ConversationItem::ToolResult(result) => {
                        saw_result = true;
                        if let Some(pos) = open_slots
                            .get_mut(result.tool_call_id.as_str())
                            .and_then(|queue| queue.pop_front())
                        {
                            slot_results.insert(pos, result);
                        }
                    }
                    _ => {}
                }
            }
        }

        let mut entries = Vec::new();
        // A failed sample and its diagnostic can also follow the last disk item.
        for index in 0..=items.len() {
            if let Some(extra) = mirrored_before.remove(&index) {
                for row in extra {
                    let entry = match row {
                        MirroredEntry::Thought(text) => self.history_thought(Some(text), None),
                        MirroredEntry::Assistant(text, time) => TranscriptEntry::Assistant {
                            id: self.alloc_id(),
                            text,
                            time: Some(format_timestamp(time)),
                            live: false,
                        },
                        MirroredEntry::BackgroundReport(report) => {
                            if report.owner_agent_path == self.owner_agent_path.as_str() {
                                for text in report.display_lines(false) {
                                    entries.push(TranscriptEntry::System {
                                        id: self.alloc_id(),
                                        text,
                                        kind: SystemKind::Info,
                                    });
                                }
                            }
                            continue;
                        }
                        MirroredEntry::Error(text) => TranscriptEntry::System {
                            id: self.alloc_id(),
                            text,
                            kind: SystemKind::Error,
                        },
                    };
                    entries.push(entry);
                }
            }
            let Some(item) = items.get(index) else { break };
            match item {
                ConversationItem::System(_)
                | ConversationItem::SystemReminder(_)
                | ConversationItem::BackendToolCall(_)
                | ConversationItem::ToolResult(_)
                | ConversationItem::SessionMeta(_)
                | ConversationItem::Route(_) => {}
                ConversationItem::AgentMessage(msg) => {
                    if !msg.message_id.is_empty()
                        && !seen_agent_msg_ids.insert(msg.message_id.as_str())
                    {
                        continue;
                    }
                    match msg.kind {
                        AgentMessageKind::TurnResult => {
                            let recipient =
                                resolve_agent_target(&self.owner_agent_path, &msg.recipient_path);
                            if msg.recipient_path.is_empty()
                                || recipient == self.owner_agent_path.as_str()
                            {
                                let sender =
                                    resolve_agent_target(&self.owner_agent_path, &msg.sender_path);
                                if sender.is_empty() || sender == self.owner_agent_path.as_str() {
                                    continue;
                                }
                                let report_lines = msg
                                    .background_tasks
                                    .as_ref()
                                    .map(|report| report.display_lines(false))
                                    .unwrap_or_default();
                                if !msg.body.trim().is_empty() || !report_lines.is_empty() {
                                    replies.entry(sender.clone()).or_default().push(
                                        agent_message_entry(
                                            self.alloc_id(),
                                            &msg.message_id,
                                            &sender,
                                            &msg.body,
                                            msg.truncated,
                                            report_lines,
                                        ),
                                    );
                                }
                                let turn_status = agent_turn_status_to_agent_status(msg.status);
                                let hist =
                                    agents.entry(sender.clone()).or_insert_with(AgentHist::new);
                                if !hist.placed {
                                    hist.notice_index = Some(entries.len());
                                    hist.status = turn_status;
                                } else if !hist.saw_explicit_spawn_status {
                                    hist.status = turn_status;
                                    hist.follow_up = None;
                                    if let Some(TranscriptEntry::SubagentRow {
                                        status,
                                        follow_up,
                                        ..
                                    }) = row_entry_mut(&mut entries, &sender)
                                    {
                                        *status = turn_status;
                                        *follow_up = None;
                                    }
                                }
                            }
                        }
                        AgentMessageKind::Message | AgentMessageKind::Followup => {
                            let recipient =
                                resolve_agent_target(&self.owner_agent_path, &msg.recipient_path);
                            if recipient == self.owner_agent_path.as_str() {
                                if msg.kind == AgentMessageKind::Message {
                                    if !msg.body.trim().is_empty() {
                                        entries.push(agent_message_entry(
                                            self.alloc_id(),
                                            &msg.message_id,
                                            &msg.sender_path,
                                            &msg.body,
                                            msg.truncated,
                                            Vec::new(),
                                        ));
                                    }
                                    continue;
                                }
                                let sender = sanitize_user_visible(&msg.sender_path);
                                let body = sanitize_user_visible(&msg.body);
                                let text = if body.is_empty() {
                                    format!("[task from {sender}]")
                                } else {
                                    format!("[task from {sender}] {body}")
                                };
                                entries.push(TranscriptEntry::System {
                                    id: self.alloc_id(),
                                    text,
                                    kind: SystemKind::Info,
                                });
                            }
                        }
                    }
                }
                ConversationItem::TurnAborted(aborted) => {
                    let text = format_turn_aborted(&aborted.reason);
                    let duplicate_last = matches!(
                        entries.last(),
                        Some(TranscriptEntry::System { text: prev, .. }) if prev == &text
                    );
                    if !duplicate_last {
                        entries.push(TranscriptEntry::System {
                            id: self.alloc_id(),
                            text,
                            kind: SystemKind::Info,
                        });
                    }
                }
                ConversationItem::BackgroundTaskNotice(notice) => {
                    let summary = if !notice.summary.trim().is_empty() {
                        notice.summary.trim().to_string()
                    } else {
                        let mut lines = Vec::new();
                        for entry in &notice.entries {
                            let mut parts = Vec::new();
                            parts.push(format!("Task {}", entry.task_id));
                            if !entry.label.is_empty() {
                                parts.push(format!("({})", entry.label));
                            }
                            parts.push(format!("status: {:?}", entry.status));
                            if let Some(code) = entry.exit_code {
                                parts.push(format!("exit code: {code}"));
                            }
                            if let Some(sig) = entry.signal {
                                parts.push(format!("signal: {sig}"));
                            }
                            if let Some(duration) = entry.duration_ms {
                                parts.push(format!("duration: {duration}ms"));
                            }
                            lines.push(parts.join(" "));
                        }
                        lines.join("\n")
                    };
                    entries.push(TranscriptEntry::BackgroundTaskNotice {
                        id: self.alloc_id(),
                        notice_seq: notice.notice_seq,
                        summary,
                    });
                }
                ConversationItem::User(_) if item.is_environment_context() => {}
                ConversationItem::User(user) => {
                    push_user_item(&mut entries, || self.alloc_id(), user, now_local);
                }
                ConversationItem::Reasoning(item) => {
                    let text = item
                        .display_text()
                        .map(|text| text.into_owned())
                        .or_else(|| mirrored_reasoning.get(&index).map(|&text| text.to_owned()));
                    entries.push(self.history_thought(text, item.duration_ms));
                }
                ConversationItem::Assistant(assistant) => {
                    if let Some(&text) = mirrored_reasoning.get(&index) {
                        entries.push(self.history_thought(Some(text.to_owned()), None));
                    }
                    if !assistant.content.is_empty() {
                        entries.push(TranscriptEntry::Assistant {
                            id: self.alloc_id(),
                            text: assistant.content.clone(),
                            time: assistant
                                .created_at
                                .as_deref()
                                .and_then(|raw| format_replay_clock(raw, now_local)),
                            live: false,
                        });
                    }
                    for (slot, call) in assistant.tool_calls.iter().enumerate() {
                        let result = slot_results.get(&(index, slot)).copied();
                        let (effective_name, effective_arguments) =
                            tools::resolve_persisted_tool_call(call, result);
                        if effective_name == "todo_write" {
                            if let Some(failed) = result.filter(|r| todo_write_result_failed(r)) {
                                entries.push(TranscriptEntry::System {
                                    id: self.alloc_id(),
                                    text: todo_write_failure(&failed.content),
                                    kind: SystemKind::Error,
                                });
                            }
                            continue;
                        }
                        if subagent_tool(&effective_name).is_some() {
                            let projected_call = protocol::ToolCall {
                                id: call.id.clone(),
                                name: effective_name,
                                arguments: effective_arguments,
                            };
                            self.project_history_call(
                                &mut entries,
                                &mut agents,
                                &projected_call,
                                result,
                            );
                            continue;
                        }
                        let status = match result {
                            None => ToolStatus::Failed,
                            Some(result) => tool_status_from_result(result),
                        };
                        let display = result
                            .and_then(|result| result.display.as_ref())
                            .and_then(restore_tool_display);
                        let mut output = String::new();
                        let mut output_truncated = false;
                        let mut output_base_offset = 0u64;
                        let hide_skill_body = matches!(&display, Some(ToolDisplayData::Skill(_)))
                            && status == ToolStatus::Ok;
                        if (effective_name != "read_file" || display.is_none()) && !hide_skill_body
                        {
                            if let Some(result) = result {
                                output_base_offset =
                                    output_base_offset.saturating_add(append_capped_output(
                                        &mut output,
                                        &mut output_truncated,
                                        &result.content,
                                        preserve_tool_controls(&effective_name),
                                    ));
                            }
                        }
                        let mut summary = tool_summary_from_arguments(
                            &self.cwd,
                            &effective_name,
                            &effective_arguments,
                        );
                        if let Some(ToolDisplayData::Mcp(mcp)) = &display {
                            let label = match result {
                                Some(result) => result.outcome.map(mcp_status_label).unwrap_or(
                                    mcp_status_label(if result.ok == Some(true) {
                                        InvocationOutcome::Succeeded
                                    } else {
                                        InvocationOutcome::Failed
                                    }),
                                ),
                                None => mcp_status_label(InvocationOutcome::Failed),
                            };
                            summary = mcp_header_summary(&mcp.server, &mcp.tool, label);
                        } else if let Some(ToolDisplayData::Skill(skill)) = &display {
                            let label = match result {
                                Some(result) => result.outcome.map(skill_status_label).unwrap_or(
                                    if result.ok == Some(true) {
                                        ""
                                    } else {
                                        skill_status_label(InvocationOutcome::Failed)
                                    },
                                ),
                                None => skill_status_label(InvocationOutcome::Failed),
                            };
                            summary = skill_header_summary(&skill.name, label);
                        }
                        if effective_name == "grep" && status == ToolStatus::Ok {
                            if let Some(result_summary) =
                                result.and_then(|result| grep_result_summary(&result.content))
                            {
                                append_summary_detail(&mut summary, &result_summary);
                            }
                        } else if effective_name == "grep" && status == ToolStatus::Failed {
                            if let Some(result_summary) =
                                result.and_then(|result| grep_failure_summary(&result.content))
                            {
                                append_summary_detail(&mut summary, &result_summary);
                            }
                        } else if effective_name == "list_dir" && status == ToolStatus::Ok {
                            if let Some(result_summary) =
                                result.and_then(|result| list_dir_result_summary(&result.content))
                            {
                                append_summary_detail(&mut summary, &result_summary);
                            }
                        } else if effective_name == "tool_search" && status == ToolStatus::Ok {
                            if let Some(result_summary) = result
                                .and_then(|result| tool_search_result_summary(&result.content))
                            {
                                append_summary_detail(&mut summary, &result_summary);
                            }
                        } else if matches!(effective_name.as_str(), "read_file" | "list_dir")
                            && status == ToolStatus::Failed
                        {
                            if let Some(result_summary) = result.and_then(|result| {
                                path_tool_failure_summary(
                                    &effective_name,
                                    &summary,
                                    &result.content,
                                )
                            }) {
                                append_summary_detail(&mut summary, &result_summary);
                            }
                        }
                        let collapsed =
                            default_collapsed(&effective_name, &display, self.run_edit_cards);
                        entries.push(TranscriptEntry::Tool {
                            id: self.alloc_id(),
                            call_id: Some(call.id.clone()),
                            name: effective_name,
                            summary,
                            output,
                            output_base_offset,
                            output_truncated,
                            collapsed,
                            status,
                            display,
                        });
                    }
                }
            }
        }
        let mut late = Vec::new();
        for (agent_id, hist) in agents {
            if hist.placed {
                continue;
            }
            let Some(index) = hist.notice_index else {
                continue;
            };
            late.push((index, self.history_row(agent_id, &hist)));
        }
        late.sort_by_key(|(index, _)| std::cmp::Reverse(*index));
        for (index, entry) in late {
            let index = index.min(entries.len());
            entries.insert(index, entry);
        }
        for entry in &mut entries {
            let Some(agent_id) = entry_agent_id(entry) else {
                continue;
            };
            let Some(snapshot) = self.subagent_snapshots.get(agent_id).cloned() else {
                continue;
            };
            apply_snapshot_to_entry(entry, &snapshot, None);
        }
        if !replies.is_empty() {
            // Attach results after locating spawns (or their compacted replacements).
            let mut grouped = Vec::with_capacity(entries.len() + replies.len());
            for entry in entries {
                if let Some(batch) = entry_agent_id(&entry).and_then(|id| replies.remove(id)) {
                    grouped.extend(batch);
                }
                grouped.push(entry);
            }
            entries = grouped;
        }
        self.entries = entries;
        self.live_tool_start = EntryId(self.next_entry_id);
        self.bump_revision();
    }

    fn history_thought(
        &mut self,
        text: Option<String>,
        duration_ms: Option<u64>,
    ) -> TranscriptEntry {
        TranscriptEntry::Thought {
            id: self.alloc_id(),
            text,
            duration: duration_ms.map(Duration::from_millis),
            live: false,
            collapsed: true,
        }
    }

    fn project_history_call(
        &mut self,
        entries: &mut Vec<TranscriptEntry>,
        agents: &mut HashMap<String, AgentHist>,
        call: &protocol::ToolCall,
        result: Option<&ToolResultItem>,
    ) {
        let Some(kind) = subagent_tool(&call.name) else {
            return;
        };
        let ok = match result {
            Some(result) => tool_status_from_result(result) == ToolStatus::Ok,
            None => false,
        };
        let preview = result.map(|result| result.content.as_str()).unwrap_or("");
        let parsed = parse_subagent_args(&self.owner_agent_path, &call.name, &call.arguments);
        let cancelled_wait = kind == SubagentToolKind::Wait
            && result.and_then(|r| r.outcome) == Some(InvocationOutcome::Cancelled);
        if !ok && !cancelled_wait {
            let owner = self.owner_agent_path.clone();
            entries.push(subagent_failure_entry(
                self.alloc_id(),
                &call.id,
                &owner,
                &call.name,
                parsed.agent_id.as_deref(),
                "",
                preview,
            ));
            return;
        }
        match kind {
            SubagentToolKind::List | SubagentToolKind::Interrupt => {}
            SubagentToolKind::Wait => {
                let phase = wait_phase_from_preview(preview, cancelled_wait);
                if phase == SubagentWaitPhase::Interrupted {
                    entries.push(TranscriptEntry::SubagentWait {
                        id: self.alloc_id(),
                        call_id: Some(call.id.clone()),
                        phase,
                    });
                }
            }
            SubagentToolKind::Spawn => {
                self.place_history_spawn(entries, agents, &parsed, preview, &call.id);
            }
            SubagentToolKind::Send => {
                Self::place_history_send(entries, agents, &parsed, preview);
            }
        }
    }

    fn place_history_spawn(
        &mut self,
        entries: &mut Vec<TranscriptEntry>,
        agents: &mut HashMap<String, AgentHist>,
        parsed: &ParsedSubagentArgs,
        preview: &str,
        call_id: &str,
    ) {
        let value = serde_json::from_str::<serde_json::Value>(preview).ok();
        let agent_id = value.as_ref().and_then(|value| {
            value
                .get("task_name")
                .and_then(|value| value.as_str())
                .map(|raw| resolve_agent_target(&self.owner_agent_path, raw))
                .filter(|id| !id.is_empty())
        });
        let Some(agent_id) = agent_id else {
            let owner = self.owner_agent_path.clone();
            entries.push(subagent_failure_entry(
                self.alloc_id(),
                call_id,
                &owner,
                "spawn_agent",
                parsed.agent_id.as_deref(),
                "",
                preview,
            ));
            return;
        };
        let submission_id = value.as_ref().and_then(|value| {
            value
                .get("message_id")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        });
        let explicit_status = value
            .as_ref()
            .and_then(|value| parse_subagent_status(value.get("status")));
        let status = explicit_status.unwrap_or(tools::AgentStatus::Running);
        let hist = agents
            .entry(agent_id.clone())
            .or_insert_with(AgentHist::new);
        if parsed.task_line.is_some() {
            hist.task_line = parsed.task_line.clone();
        }
        hist.status = status;
        hist.submission_id = submission_id.clone();
        hist.placed = true;
        hist.saw_explicit_spawn_status = explicit_status.is_some();
        let task_line = hist.task_line.clone();
        if row_index_in(entries, &agent_id).is_some() {
            return;
        }
        entries.push(subagent_row_entry(
            self.alloc_id(),
            Some(call_id.to_string()),
            agent_id,
            SubagentRowState {
                submission_id,
                status,
                task_line,
                follow_up: None,
                segment_started_at: None,
            },
        ));
    }

    fn place_history_send(
        entries: &mut [TranscriptEntry],
        agents: &mut HashMap<String, AgentHist>,
        parsed: &ParsedSubagentArgs,
        preview: &str,
    ) {
        if !matches!(
            parsed.delivery,
            Some(tools::AgentMessageMode::Steer | tools::AgentMessageMode::Queue)
        ) {
            return;
        }
        let Some(agent_id) = parsed.agent_id.clone() else {
            return;
        };
        let submission_id = serde_json::from_str::<serde_json::Value>(preview)
            .ok()
            .and_then(|value| {
                value
                    .get("message_id")
                    .and_then(|value| value.as_str())
                    .map(str::to_string)
            });
        let hist = agents
            .entry(agent_id.clone())
            .or_insert_with(AgentHist::new);
        let merged = match (&submission_id, hist.submission_id.as_ref()) {
            (Some(next), Some(current)) => next == current,
            _ => false,
        };
        if merged {
            hist.follow_up = parsed.delivery.or(hist.follow_up);
        } else {
            if parsed.task_line.is_some() {
                hist.task_line = parsed.task_line.clone();
            }
            hist.status = tools::AgentStatus::Running;
            hist.follow_up = parsed.delivery;
            if submission_id.is_some() {
                hist.submission_id = submission_id;
            }
        }
        let follow_up = hist.follow_up;
        let status = hist.status;
        let task_line = hist.task_line.clone();
        let stored_submission = hist.submission_id.clone();
        // A surviving send can fill the quote. Only a spawn call, or the latest
        // turn result when that call was compacted away, chooses the row position.
        let Some(entry) = row_entry_mut(entries, &agent_id) else {
            return;
        };
        if let TranscriptEntry::SubagentRow {
            task_line: quote,
            status: row_status,
            waiting_for_approval,
            follow_up: row_follow,
            submission_id: row_submission,
            activity_name,
            activity_summary,
            segment_started_at,
            elapsed,
            ..
        } = entry
        {
            *quote = task_line;
            *row_status = status;
            *row_follow = follow_up;
            *row_submission = stored_submission;
            if !merged {
                *waiting_for_approval = false;
                *activity_name = None;
                *activity_summary = None;
                *segment_started_at = None;
                *elapsed = None;
            }
        }
    }

    fn history_row(&mut self, agent_id: String, hist: &AgentHist) -> TranscriptEntry {
        subagent_row_entry(
            self.alloc_id(),
            None,
            agent_id,
            SubagentRowState {
                submission_id: hist.submission_id.clone(),
                status: hist.status,
                task_line: hist.task_line.clone(),
                follow_up: hist.follow_up,
                segment_started_at: None,
            },
        )
    }

    pub fn begin_turn(&mut self, at: Instant) {
        // Direct submissions echo before begin_turn, queued prompts after it.
        if matches!(self.prompt_state, PromptState::Failed(_)) {
            self.prompt_state = PromptState::Idle;
        }
        self.turn_started = Some(at);
    }

    fn mark_prompt_failed(&mut self) {
        if let PromptState::Sent(id) = self.prompt_state {
            self.prompt_state = PromptState::Failed(id);
        }
    }

    pub(super) fn failed_prompt(&self) -> Option<&str> {
        let PromptState::Failed(id) = self.prompt_state else {
            return None;
        };
        self.entries.iter().rev().find_map(|entry| match entry {
            TranscriptEntry::User {
                id: user_id, text, ..
            } if *user_id == id => Some(text.as_str()),
            _ => None,
        })
    }

    fn alloc_id(&mut self) -> EntryId {
        let id = EntryId(self.next_entry_id);
        self.next_entry_id = self.next_entry_id.saturating_add(1);
        id
    }

    #[cfg(test)]
    pub(crate) fn reset_next_entry_id(&mut self) {
        self.next_entry_id = 0;
    }

    #[cfg(test)]
    pub(crate) fn push_tool_entry(
        &mut self,
        call_id: &str,
        name: &str,
        summary: &str,
        display: Option<ToolDisplayData>,
        collapsed: bool,
    ) -> EntryId {
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::Tool {
            id,
            call_id: Some(call_id.to_string()),
            name: name.to_string(),
            summary: summary.to_string(),
            output: String::new(),
            output_base_offset: 0,
            output_truncated: false,
            collapsed,
            status: ToolStatus::Ok,
            display,
        });
        id
    }

    fn push_entry(&mut self, entry: TranscriptEntry) {
        self.entries.push(entry);
        self.bump_revision();
    }

    fn bump_revision(&mut self) {
        self.content_revision = self.content_revision.saturating_add(1);
        self.bump_render_revision();
    }

    fn bump_render_revision(&mut self) {
        self.render_revision = next_render_revision();
    }

    fn entry_mut(&mut self, id: EntryId) -> Option<&mut TranscriptEntry> {
        self.entries.iter_mut().find(|entry| entry.id() == id)
    }

    fn append_assistant(&mut self, text: &str, now: DateTime<Local>) {
        if let Some(TranscriptEntry::Assistant {
            text: buf,
            live: true,
            ..
        }) = self.entries.last_mut()
        {
            buf.push_str(text);
            self.bump_revision();
            return;
        }
        self.finish_assistant();
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::Assistant {
            id,
            text: text.to_string(),
            time: Some(format_timestamp(now)),
            live: true,
        });
    }

    fn finish_assistant(&mut self) {
        let mut finished = false;
        for entry in self.entries.iter_mut().rev() {
            if let TranscriptEntry::Assistant { live, .. } = entry {
                if *live {
                    *live = false;
                    finished = true;
                }
            }
        }
        if finished {
            self.bump_revision();
        }
    }

    fn ensure_live_thought(&mut self, tick: Instant) {
        if self
            .entries
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Thought { live: true, .. }))
        {
            return;
        }
        self.thought_started = Some(self.pending_thought_started.take().unwrap_or(tick));
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::Thought {
            id,
            text: Some(String::new()),
            duration: None,
            live: true,
            collapsed: true,
        });
    }

    fn append_thought_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut appended = false;
        for entry in self.entries.iter_mut().rev() {
            if let TranscriptEntry::Thought {
                live: true,
                text: buf,
                ..
            } = entry
            {
                buf.get_or_insert_with(String::new).push_str(text);
                appended = true;
                break;
            }
        }
        if appended {
            self.bump_revision();
        }
    }

    fn finish_thought(&mut self, tick: Instant) {
        self.finish_thought_with_duration(tick, None);
    }

    fn finish_thought_with_duration(&mut self, tick: Instant, override_duration: Option<Duration>) {
        self.pending_thought_started = None;
        let started = self.thought_started.take();
        let mut finished = false;
        for entry in self.entries.iter_mut().rev() {
            if let TranscriptEntry::Thought { live, duration, .. } = entry {
                if *live {
                    *live = false;
                    *duration = Some(override_duration.unwrap_or_else(|| {
                        started
                            .map(|at| tick.saturating_duration_since(at))
                            .unwrap_or(Duration::ZERO)
                    }));
                    finished = true;
                    break;
                }
            }
        }
        if finished {
            self.bump_revision();
        }
    }

    fn tool_started(
        &mut self,
        call_id: &str,
        name: &str,
        summary: &str,
        display: Option<ToolDisplayData>,
    ) {
        let mut merged = false;
        if let Some(TranscriptEntry::Tool {
            call_id: last_call_id,
            summary: last_summary,
            display: last_display,
            status,
            ..
        }) = self.upsert_tool_mut(call_id, name)
        {
            *last_call_id = Some(call_id.to_string());
            if *status == ToolStatus::Running {
                *last_summary = summary.to_string();
                if display.is_some() && !keep_edit_preview(last_display, &display) {
                    *last_display = display.clone();
                }
            }
            merged = true;
        }
        if merged {
            self.bump_revision();
            return;
        }
        let id = self.alloc_id();
        self.push_entry(TranscriptEntry::Tool {
            id,
            call_id: Some(call_id.to_string()),
            name: name.to_string(),
            summary: summary.to_string(),
            output: String::new(),
            output_base_offset: 0,
            output_truncated: false,
            collapsed: default_collapsed(name, &display, self.run_edit_cards),
            status: ToolStatus::Running,
            display,
        });
    }

    fn tool_index_by_call_id(&self, call_id: &str) -> Option<usize> {
        self.entries.iter().rposition(|entry| {
            matches!(
                entry,
                TranscriptEntry::Tool {
                    call_id: Some(id),
                    ..
                } | TranscriptEntry::SubagentFailure {
                    call_id: Some(id),
                    ..
                } if id == call_id
            )
        })
    }

    fn live_tool_index(&self, call_id: &str) -> Option<usize> {
        self.tool_index_by_call_id(call_id)
            .filter(|&index| self.entries[index].id() >= self.live_tool_start)
    }

    fn user_skill_index(&self, prompt_id: &str) -> Option<usize> {
        self.entries.iter().rposition(|entry| {
            matches!(
                entry,
                TranscriptEntry::User {
                    prompt_id: Some(id),
                    ..
                } if id == prompt_id
            )
        })
    }

    fn user_skill_mut(&mut self, prompt_id: &str) -> Option<&mut TranscriptEntry> {
        let index = self.user_skill_index(prompt_id)?;
        self.entries.get_mut(index)
    }

    pub(crate) fn set_running_prompt_id(&mut self, prompt_id: Option<String>) {
        self.running_prompt_id = prompt_id;
    }

    pub(crate) fn running_prompt_id(&self) -> Option<&str> {
        self.running_prompt_id.as_deref()
    }

    fn apply_skill_invocation_updated(
        &mut self,
        prompt_id: &str,
        _phase: Option<InvocationPhase>,
        outcome: Option<InvocationOutcome>,
        display: Option<SkillInvocationDisplay>,
        error: Option<String>,
    ) {
        if self.user_skill_index(prompt_id).is_none() {
            return;
        }
        if let Some(display) = display.as_ref() {
            if !display.original_input.is_empty() {
                if let Some(TranscriptEntry::User { text, .. }) = self.user_skill_mut(prompt_id) {
                    *text = display.original_input.clone();
                }
            }
        }
        let name = display
            .as_ref()
            .map(|d| d.name.clone())
            .filter(|name| !name.is_empty())
            .or_else(|| match self.user_skill_tool(prompt_id) {
                Some(TranscriptEntry::Tool {
                    display: Some(ToolDisplayData::Skill(skill)),
                    ..
                }) => Some(skill.name.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "skill".into());
        self.upsert_user_skill_tool(prompt_id, &name, display, outcome, error);
        self.bump_revision();
    }

    fn user_skill_tool(&self, prompt_id: &str) -> Option<&TranscriptEntry> {
        let call_id = user_skill_call_id(prompt_id);
        let index = self.tool_index_by_call_id(&call_id)?;
        self.entries.get(index)
    }

    fn upsert_user_skill_tool(
        &mut self,
        prompt_id: &str,
        name: &str,
        display: Option<SkillInvocationDisplay>,
        outcome: Option<InvocationOutcome>,
        error: Option<String>,
    ) {
        let call_id = user_skill_call_id(prompt_id);
        if let Some(index) = self.tool_index_by_call_id(&call_id) {
            let Some(TranscriptEntry::Tool {
                summary,
                status,
                display: stored_display,
                output,
                ..
            }) = self.entries.get_mut(index)
            else {
                return;
            };
            if *status == ToolStatus::Ok
                && outcome.is_some()
                && outcome != Some(InvocationOutcome::Succeeded)
            {
                return;
            }
            if let Some(display) = display {
                *stored_display = Some(ToolDisplayData::Skill(skill_display_from_invocation(
                    &restore_skill_invocation(display),
                )));
            } else if stored_display.is_none() {
                *stored_display = Some(empty_skill_display(name));
            }
            let skill_name = match stored_display {
                Some(ToolDisplayData::Skill(skill)) => skill.name.clone(),
                _ => name.to_string(),
            };
            if let Some(outcome) = outcome {
                *status = tool_status_from_outcome(outcome);
                *summary = skill_header_summary(&skill_name, skill_status_label(outcome));
            } else {
                *status = ToolStatus::Running;
                *summary = skill_header_summary(&skill_name, SKILL_STATUS_LOADING);
            }
            *output = error.unwrap_or_default();
            return;
        }
        let insert_at = self
            .user_skill_index(prompt_id)
            .map(|index| index + 1)
            .unwrap_or(self.entries.len());
        let id = self.alloc_id();
        let status = match outcome {
            None => ToolStatus::Running,
            Some(outcome) => tool_status_from_outcome(outcome),
        };
        let caption = match outcome {
            None => SKILL_STATUS_LOADING,
            Some(outcome) => skill_status_label(outcome),
        };
        let tool_display = match display {
            Some(display) => ToolDisplayData::Skill(skill_display_from_invocation(
                &restore_skill_invocation(display),
            )),
            None => empty_skill_display(name),
        };
        let skill_name = match &tool_display {
            ToolDisplayData::Skill(skill) => skill.name.clone(),
            _ => name.to_string(),
        };
        self.entries.insert(
            insert_at,
            TranscriptEntry::Tool {
                id,
                call_id: Some(call_id),
                name: "load_skill".into(),
                summary: skill_header_summary(&skill_name, caption),
                output: error.unwrap_or_default(),
                output_base_offset: 0,
                output_truncated: false,
                collapsed: true,
                status,
                display: Some(tool_display),
            },
        );
    }

    fn upsert_tool_mut(&mut self, call_id: &str, name: &str) -> Option<&mut TranscriptEntry> {
        let index = self.live_tool_index(call_id).or_else(|| {
            self.entries.iter().rposition(|entry| {
                entry.id() >= self.live_tool_start
                    && matches!(
                        entry,
                        TranscriptEntry::Tool {
                            call_id: None,
                            name: tool_name,
                            status: ToolStatus::Running | ToolStatus::AwaitingApproval,
                            ..
                        } if tool_name == name
                    )
            })
        })?;
        self.entries.get_mut(index)
    }

    pub(crate) fn is_subagent_tool_name(name: &str) -> bool {
        subagent_tool(name).is_some()
    }

    pub(crate) fn remove_placeholder_failed_tool(&mut self, call_id: &str) {
        if let Some(idx) = self.tool_index_by_call_id(call_id) {
            if matches!(
                self.entries.get(idx),
                Some(
                    TranscriptEntry::Tool {
                        status: ToolStatus::Failed,
                        ..
                    } | TranscriptEntry::SubagentFailure { .. }
                )
            ) {
                self.entries.remove(idx);
                self.bump_revision();
            }
        }
    }

    pub(crate) fn resume_inflight_tool(&mut self, persisted_id: &str, display_id: &str) {
        let Some(index) = self.tool_index_by_call_id(persisted_id) else {
            return;
        };
        if let TranscriptEntry::Tool {
            id,
            call_id,
            status: status @ ToolStatus::Failed,
            ..
        } = &mut self.entries[index]
        {
            *call_id = Some(display_id.to_string());
            *status = ToolStatus::Running;
            self.live_tool_start = self.live_tool_start.min(*id);
            self.bump_revision();
        }
    }

    pub(super) fn track_replayed_tool(&mut self, provider_call_id: &str) {
        if let Some(index) = self.tool_index_by_call_id(provider_call_id) {
            self.replay_tools_in_active_turn
                .insert(provider_call_id.to_string(), self.entries[index].id());
        }
    }

    fn merge_replayed_tool_alias(&mut self, display_id: &str, provider_call_id: &str) {
        let Some(replayed) = self.replay_tools_in_active_turn.remove(provider_call_id) else {
            return;
        };
        let Some(live_index) = self.live_tool_index(display_id) else {
            return;
        };
        if self.entries[live_index].id() != replayed {
            // The child's disk snapshot can arrive before its alias event.
            // Keep the live row so its pending output and selection survive.
            if let Some(index) = self.entries.iter().position(|entry| entry.id() == replayed) {
                self.entries.remove(index);
                self.bump_revision();
            }
        }
    }

    fn append_tool_output(&mut self, call_id: &str, name: &str, text: &str) {
        let mut found = false;
        if let Some(TranscriptEntry::Tool {
            output,
            output_base_offset,
            output_truncated,
            ..
        }) = self.tool_mut(call_id, name)
        {
            *output_base_offset = output_base_offset.saturating_add(append_capped_output(
                output,
                output_truncated,
                text,
                preserve_tool_controls(name),
            ));
            found = true;
        }
        if found {
            self.bump_revision();
        }
    }

    fn tool_mut(&mut self, call_id: &str, name: &str) -> Option<&mut TranscriptEntry> {
        let index = self.live_tool_index(call_id).or_else(|| {
            self.entries.iter().rposition(|entry| {
                entry.id() >= self.live_tool_start
                    && matches!(
                        entry,
                        TranscriptEntry::Tool {
                            call_id: None,
                            name: tool_name,
                            ..
                        } if tool_name == name
                    )
            })
        })?;
        self.entries.get_mut(index)
    }

    fn settle_unfinished_tools(&mut self, outcome: InvocationOutcome) {
        let mut changed = false;
        for entry in &mut self.entries {
            if let TranscriptEntry::Tool {
                id,
                status: status @ (ToolStatus::Running | ToolStatus::AwaitingApproval),
                summary,
                display,
                ..
            } = entry
            {
                if *id >= self.live_tool_start {
                    *status = ToolStatus::Failed;
                    if let Some(header) = tool_outcome_header(display.as_ref(), outcome) {
                        *summary = header;
                    }
                    changed = true;
                }
            }
        }
        if changed {
            self.bump_revision();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_running(
        &mut self,
        call_id: &str,
        name: &str,
        outcome: InvocationOutcome,
        final_summary: &str,
        preview: &str,
        preview_truncated: bool,
        display: Option<ToolDisplayData>,
    ) {
        if self.tool_mut(call_id, name).is_none() {
            let id = self.alloc_id();
            self.entries.push(TranscriptEntry::Tool {
                id,
                call_id: Some(call_id.to_string()),
                name: name.to_string(),
                summary: String::new(),
                output: String::new(),
                output_base_offset: 0,
                output_truncated: false,
                collapsed: default_collapsed(name, &display, self.run_edit_cards),
                status: ToolStatus::Running,
                display: None,
            });
        }
        let succeeded = outcome == InvocationOutcome::Succeeded;
        let mut found = false;
        if let Some(TranscriptEntry::Tool {
            output,
            output_base_offset,
            output_truncated,
            summary,
            status,
            display: stored_display,
            ..
        }) = self.tool_mut(call_id, name)
        {
            // Execute commands, MCP identity, and reviewed edit hunks remain
            // useful when the final result has no display.
            if !keep_edit_preview(stored_display, &display)
                && (display.is_some() || !keep_started_display(stored_display))
            {
                *stored_display = display;
            }
            if let Some(header) = tool_outcome_header(stored_display.as_ref(), outcome) {
                *summary = header;
            } else if matches!(name, "read_file" | "list_dir") && !final_summary.is_empty() {
                if succeeded || summary.is_empty() || looks_like_path_failure_summary(final_summary)
                {
                    *summary = final_summary.to_string();
                } else if final_summary != summary.as_str() {
                    let detail = match outcome {
                        InvocationOutcome::Denied => "permission denied".to_string(),
                        InvocationOutcome::Cancelled => "cancelled".to_string(),
                        InvocationOutcome::Skipped => "skipped".to_string(),
                        _ if matches!(final_summary, "read_file failed" | "list_dir failed") => {
                            path_tool_failure_summary(name, summary, preview).unwrap_or_default()
                        }
                        _ => tools::compact_failure_reason(final_summary),
                    };
                    if !detail.is_empty() {
                        append_summary_detail(summary, &detail);
                    }
                }
            } else if matches!(name, "grep" | "tool_search") && !final_summary.is_empty() {
                if succeeded {
                    append_summary_detail(summary, final_summary);
                } else {
                    let detail = if matches!(
                        outcome,
                        InvocationOutcome::Denied
                            | InvocationOutcome::Cancelled
                            | InvocationOutcome::Skipped
                    ) && (final_summary.starts_with("Tool call ")
                        || final_summary.contains('\n'))
                    {
                        match outcome {
                            InvocationOutcome::Denied => "permission denied".to_string(),
                            InvocationOutcome::Cancelled => "cancelled".to_string(),
                            InvocationOutcome::Skipped => "skipped".to_string(),
                            _ => String::new(),
                        }
                    } else if name == "grep" && final_summary == "grep failed" {
                        grep_failure_summary(preview).unwrap_or_default()
                    } else {
                        tools::compact_failure_reason(final_summary)
                    };
                    if !detail.is_empty() {
                        append_summary_detail(summary, &detail);
                    }
                }
            }
            let preview_already_present = if preview_truncated {
                output.ends_with(preview)
            } else {
                output == preview
            };
            let hide_skill_preview =
                matches!(stored_display, Some(ToolDisplayData::Skill(_))) && succeeded;
            if !preview.is_empty() && !preview_already_present && !hide_skill_preview {
                let prior_base_offset = *output_base_offset;
                output.clear();
                *output_base_offset = prior_base_offset.saturating_add(append_capped_output(
                    output,
                    output_truncated,
                    preview,
                    preserve_tool_controls(name),
                ));
            }
            *output_truncated |= preview_truncated;
            *status = tool_status_from_outcome(outcome);
            if !succeeded && is_edit_tool(name, stored_display) {
                let reason = if outcome == InvocationOutcome::Denied {
                    "Changes not applied."
                } else {
                    final_summary
                };
                record_failed_edit(summary, output, stored_display, reason);
            }
            if summary.is_empty() && !final_summary.is_empty() {
                *summary = final_summary.to_string();
            }
            found = true;
        }
        if found {
            self.bump_revision();
        }
    }

    fn apply_turn_ended(&mut self, outcome: &TurnOutcome, tick: Instant) {
        match outcome {
            TurnOutcome::Completed { .. } | TurnOutcome::Empty => {
                if let Some(started) = self.turn_started {
                    let id = self.alloc_id();
                    self.push_entry(TranscriptEntry::Worked {
                        id,
                        duration: tick.saturating_duration_since(started),
                    });
                }
            }
            TurnOutcome::Cancelled => self.system("cancelled", SystemKind::Info),
            TurnOutcome::PermissionDenied => self.system("permission denied. Review the requested action and your permission rules before retrying.", SystemKind::Info),
            // Same copy as session_ui::print_turn_outcome.
            TurnOutcome::StationarityEnded => {
                self.system(
                    "stopped after repeated identical tool calls. Try a narrower prompt or specify a different approach.",
                    SystemKind::Info,
                );
            }
            TurnOutcome::MaxTurnsReached { limit } => {
                self.system(&format!("max turns reached ({limit}). Split the task or increase --max-turns."), SystemKind::Info);
            }
            TurnOutcome::Error { .. } => {}
            TurnOutcome::Steered { .. } => {
                self.system(
                    "internal protocol error: steered outcome on turn end. Restart the session and check the last response.",
                    SystemKind::Error,
                );
            }
            TurnOutcome::WaitingUser { message, .. } => {
                self.system(
                    &format!("waiting for your reply: {message}"),
                    SystemKind::Info,
                );
            }
            TurnOutcome::RejectedInteraction { message, .. } => {
                self.system(message, SystemKind::Error);
            }
        }
    }
}

fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn preserve_tool_controls(name: &str) -> bool {
    matches!(
        ToolProfile::for_name(name),
        ToolProfile::Execute | ToolProfile::Task
    )
}

fn append_capped_output(
    output: &mut String,
    truncated: &mut bool,
    text: &str,
    preserve_controls: bool,
) -> u64 {
    if preserve_controls {
        output.push_str(text);
    } else {
        output.extend(text.chars().filter_map(|c| {
            if c == '\r' {
                Some('\n')
            } else if c == '\n' || c == '\t' || !c.is_control() {
                Some(c)
            } else {
                None
            }
        }));
    }
    if output.len() <= TOOL_OUTPUT_BYTES {
        return 0;
    }

    let mut start = output.len() - TOOL_OUTPUT_BYTES;
    while start < output.len() && !output.is_char_boundary(start) {
        start += 1;
    }
    start = output
        .grapheme_indices(true)
        .find_map(|(idx, _)| (idx >= start).then_some(idx))
        .unwrap_or(output.len());
    output.drain(..start);
    *truncated = true;
    start as u64
}

pub fn format_worked(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        0 => "<1s".into(),
        1..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!(
            "{}h {:02}m {:02}s",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        ),
    }
}

pub fn format_thought(duration: Duration) -> String {
    format_worked(duration)
}

fn format_timestamp(now: DateTime<Local>) -> String {
    now.format("%H:%M").to_string()
}

pub(super) fn format_replay_clock(created_at: &str, now_local: DateTime<Local>) -> Option<String> {
    let parsed = DateTime::parse_from_rfc3339(created_at).ok()?;
    let local = parsed.with_timezone(&Local);
    if local.date_naive() == now_local.date_naive() {
        Some(format_timestamp(local))
    } else if now_local.date_naive().pred_opt() == Some(local.date_naive()) {
        Some(local.format("Yesterday %H:%M").to_string())
    } else {
        Some(local.format("%m-%d %H:%M").to_string())
    }
}

struct AgentHist {
    task_line: Option<String>,
    status: tools::AgentStatus,
    submission_id: Option<String>,
    follow_up: Option<tools::AgentMessageMode>,
    notice_index: Option<usize>,
    placed: bool,
    saw_explicit_spawn_status: bool,
}

impl AgentHist {
    fn new() -> Self {
        Self {
            task_line: None,
            status: tools::AgentStatus::Running,
            submission_id: None,
            follow_up: None,
            notice_index: None,
            placed: false,
            saw_explicit_spawn_status: false,
        }
    }
}

fn agent_turn_status_to_agent_status(status: Option<AgentTurnStatus>) -> tools::AgentStatus {
    match status {
        Some(AgentTurnStatus::Completed) | None => tools::AgentStatus::Completed,
        Some(AgentTurnStatus::Errored) => tools::AgentStatus::Errored,
        Some(AgentTurnStatus::Interrupted) => tools::AgentStatus::Interrupted,
    }
}

fn format_turn_aborted(reason: &str) -> String {
    let clean = sanitize_user_visible(reason.trim());
    if clean.is_empty() || clean == "interrupted" || clean == "cancelled" {
        "Turn interrupted".to_string()
    } else {
        format!("Turn interrupted ({clean})")
    }
}

fn resolve_agent_target(owner: &tools::AgentPath, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(resolved) = owner.resolve(trimmed) {
        return resolved.as_str().to_string();
    }
    if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("{}/{}", owner.as_str().trim_end_matches('/'), trimmed)
    }
}

struct ParsedSubagentArgs {
    agent_id: Option<String>,
    task_line: Option<String>,
    delivery: Option<tools::AgentMessageMode>,
}

fn subagent_tool(name: &str) -> Option<SubagentToolKind> {
    match name {
        "spawn_agent" => Some(SubagentToolKind::Spawn),
        "send_agent_message" => Some(SubagentToolKind::Send),
        "wait_agent" => Some(SubagentToolKind::Wait),
        "interrupt_agent" => Some(SubagentToolKind::Interrupt),
        "list_agents" => Some(SubagentToolKind::List),
        _ => None,
    }
}

/// Only structured, validated targets are safe to display. Older summaries
/// may contain the instructions themselves or just the raw tool name.
pub(super) fn subagent_action(name: &str, summary: &str) -> Option<String> {
    subagent_action_for(None, name, summary)
}

pub(super) fn subagent_action_for(
    owner: Option<&str>,
    name: &str,
    summary: &str,
) -> Option<String> {
    let kind = subagent_tool(name)?;
    let (action, field) = match kind {
        SubagentToolKind::Spawn => ("Starting agent", "task_name"),
        SubagentToolKind::Send => ("Sending message", "target"),
        SubagentToolKind::Interrupt => ("Interrupting agent", "target"),
        SubagentToolKind::Wait => return Some("Waiting for agents".into()),
        SubagentToolKind::List => return Some("Listing agents".into()),
    };
    if summary.is_empty() {
        return Some(action.to_string());
    }
    let base = owner
        .and_then(|path| tools::AgentPath::parse_absolute(path).ok())
        .unwrap_or_else(tools::AgentPath::root);
    let target = serde_json::from_str::<serde_json::Value>(summary)
        .ok()
        .and_then(|value| {
            let raw = value.get(field)?.as_str()?;
            if kind == SubagentToolKind::Spawn {
                base.child(raw).ok()
            } else {
                base.resolve(raw).ok()
            }
        })
        .or_else(|| {
            if kind == SubagentToolKind::Spawn && summary != name && !summary.starts_with('{') {
                base.child(summary).ok()
            } else {
                None
            }
        });
    // Redact before adding presentation quotes. Diagnostic sanitization
    // treats all quoted literals as potential configuration values.
    let task = target
        .as_ref()
        .and_then(tools::AgentPath::task_name)
        .filter(|task| crate::config::sanitize_config_diagnostic(task) == *task);
    Some(match task {
        Some(task) if kind == SubagentToolKind::Send => format!(r#"{action} to "{task}""#),
        Some(task) => format!(r#"{action} "{task}""#),
        None => action.to_string(),
    })
}

fn first_task_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_string()
}

fn parse_subagent_args(owner: &tools::AgentPath, name: &str, raw: &str) -> ParsedSubagentArgs {
    let value = serde_json::from_str::<serde_json::Value>(raw).ok();
    let task_from_json = value.as_ref().and_then(|value| {
        value
            .get("message")
            .and_then(|message| message.as_str())
            .map(first_task_line)
            .filter(|line| !line.is_empty())
    });
    let task_line = task_from_json.or_else(|| {
        if name == "spawn_agent" && value.is_none() && raw != name {
            let line = first_task_line(raw);
            if line.is_empty() {
                None
            } else {
                Some(line)
            }
        } else {
            None
        }
    });
    let mut agent_id = value.as_ref().and_then(|value| {
        value
            .get("target")
            .or_else(|| value.get("task_name"))
            .and_then(|id| id.as_str())
            .map(|raw_id| resolve_agent_target(owner, raw_id))
            .filter(|id| !id.is_empty())
    });
    if agent_id.is_none() && name == "spawn_agent" && value.is_none() && raw != name {
        let line = first_task_line(raw);
        if !line.is_empty() && !line.contains(char::is_whitespace) {
            let resolved = resolve_agent_target(owner, &line);
            if !resolved.is_empty() {
                agent_id = Some(resolved);
            }
        }
    }
    let mut delivery = value.as_ref().and_then(|value| {
        value
            .get("mode")
            .and_then(|delivery| delivery.as_str())
            .and_then(parse_delivery)
    });
    if value.is_none() && name == "send_agent_message" {
        let mut tokens = raw.split_whitespace().peekable();
        if tokens.peek().copied() == Some("send_agent_message") {
            tokens.next();
        }
        for token in tokens {
            if delivery.is_none() {
                if let Some(parsed_mode) = parse_delivery(token) {
                    delivery = Some(parsed_mode);
                    continue;
                }
            }
            if agent_id.is_none() {
                let resolved = resolve_agent_target(owner, token);
                if !resolved.is_empty() {
                    agent_id = Some(resolved);
                }
            }
        }
    }
    ParsedSubagentArgs {
        agent_id,
        task_line,
        delivery,
    }
}

fn parse_delivery(raw: &str) -> Option<tools::AgentMessageMode> {
    match raw {
        "steer" => Some(tools::AgentMessageMode::Steer),
        "queue" => Some(tools::AgentMessageMode::Queue),
        "note" => Some(tools::AgentMessageMode::Note),
        _ => None,
    }
}

fn parse_subagent_status(value: Option<&serde_json::Value>) -> Option<tools::AgentStatus> {
    match value.and_then(|value| value.as_str()) {
        Some("pending_init") => Some(tools::AgentStatus::PendingInit),
        Some("running") => Some(tools::AgentStatus::Running),
        Some("completed") => Some(tools::AgentStatus::Completed),
        Some("errored") => Some(tools::AgentStatus::Errored),
        Some("shutdown") => Some(tools::AgentStatus::Shutdown),
        Some("interrupted") => Some(tools::AgentStatus::Interrupted),
        _ => None,
    }
}

pub(super) fn status_is_terminal(status: tools::AgentStatus) -> bool {
    matches!(
        status,
        tools::AgentStatus::Completed
            | tools::AgentStatus::Errored
            | tools::AgentStatus::Shutdown
            | tools::AgentStatus::Interrupted
    )
}

pub(super) fn subagent_task_name(path: &str) -> Option<&str> {
    let (_, name) = path.rsplit_once('/')?;
    tools::AgentPath::validate_task_name(name).ok()?;
    Some(name)
}

fn subagent_failure_label(owner: &tools::AgentPath, target: &str) -> Option<String> {
    if let Some(task) = subagent_task_name(target) {
        return Some(task.to_string());
    }
    let owner_prefix = format!("{}/", owner.as_str().trim_end_matches('/'));
    let raw = target
        .strip_prefix(&owner_prefix)
        .or_else(|| target.strip_prefix("/root/"))
        .unwrap_or_else(|| target.rsplit_once('/').map_or(target, |(_, tail)| tail));
    let cleaned = sanitize_user_visible(&first_task_line(raw));
    (!cleaned.is_empty()).then_some(cleaned)
}

fn subagent_error_category_label(code: &str) -> Option<&'static str> {
    match code {
        "not_resumable" => Some("not resumable"),
        "not_found" => Some("agent not found"),
        "persistence" => Some("subagent state could not be saved"),
        "capacity_exceeded" => Some("subagent limit reached"),
        "invalid_arguments" => Some("invalid arguments"),
        "cancelled" => Some("cancelled"),
        "shutting_down" => Some("subagents are shutting down"),
        "runtime" => Some("subagent runtime failed"),
        "result_too_large" => Some("result too large"),
        _ => None,
    }
}

fn normalize_subagent_shell_failure(name: &str, text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    if trimmed.starts_with("Tool call ") && trimmed.contains("output token limit") {
        return Some((
            "arguments truncated".to_string(),
            "Arguments were truncated because the response hit the output token limit.".to_string(),
        ));
    }
    if trimmed.starts_with("Tool call ") {
        if let Some((_, rest)) = trimmed.split_once("was not executed:") {
            let reason = rest.trim();
            if !reason.is_empty() {
                let first = first_task_line(reason);
                return Some((first, reason.to_string()));
            }
        }
    }
    if trimmed.starts_with("[direct deferred tool call refused]") {
        return Some((
            "not loaded".to_string(),
            "Agent coordination is not loaded in this turn.".to_string(),
        ));
    }
    if trimmed.starts_with("tool '") && trimmed.contains("is not allowed in this agent session") {
        return Some((
            "not allowed".to_string(),
            "Not allowed in this agent session.".to_string(),
        ));
    }
    if trimmed.starts_with("tool '") && trimmed.contains("is currently unavailable in this session")
    {
        return Some((
            "unavailable".to_string(),
            "Unavailable in this session.".to_string(),
        ));
    }
    if trimmed.starts_with("unknown tool:") {
        return Some((
            "unavailable".to_string(),
            "Unavailable in this session.".to_string(),
        ));
    }
    if trimmed.starts_with("Deferred tool \"") {
        if let Some((_, after)) = trimmed.split_once("rejected the arguments:") {
            let core = after
                .split(". Pass arguments matching the schema")
                .next()
                .unwrap_or(after)
                .trim();
            if !core.is_empty() {
                return Some((first_task_line(core), core.to_string()));
            }
        }
    }
    if let Some(needle) = trimmed.strip_prefix("invalid arguments for ") {
        if let Some(after) = needle
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix(':'))
        {
            let core = after.trim();
            if !core.is_empty() {
                return Some((first_task_line(core), core.to_string()));
            }
        }
    }
    None
}

fn looks_like_path_failure_summary(summary: &str) -> bool {
    !matches!(
        summary,
        "read_file failed" | "list_dir failed" | "permission denied" | "cancelled" | "skipped"
    ) && !summary.contains('\n')
        && summary.ends_with(')')
        && summary.contains(" (")
        && !summary.starts_with("Tool call ")
        && !summary.starts_with("invalid ")
        && !summary.starts_with("unsupported ")
        && !summary.starts_with("tool '")
        && !summary.starts_with("unknown tool:")
        && !summary.starts_with("[direct deferred")
}

fn subagent_failure_reason_and_detail(
    name: &str,
    preview: &str,
    fallback_summary: &str,
) -> (String, String) {
    let clean_reason = |text: &str| {
        let first = first_task_line(text);
        sanitize_user_visible(&tools::redact_sensitive_text(&first))
    };
    let clean_detail = |text: &str| {
        let (redacted, _) = tools::redact_sensitive_text_multiline(text);
        sanitize_user_visible(&redacted)
    };

    if let Ok(value) = serde_json::from_str::<serde_json::Value>(preview) {
        let error_code = value.get("error").and_then(|error| error.as_str());
        let raw_message = value
            .get("message")
            .and_then(|message| message.as_str())
            .unwrap_or_default()
            .trim();
        // Even a short reason can be clipped after a resize or when the
        // sidebar opens. Keep the full message available for expansion.
        let reason = match error_code {
            Some("not_resumable") => "not resumable",
            Some("persistence") => raw_message
                .strip_prefix("Subagent state could not be saved: ")
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .unwrap_or(raw_message),
            _ if name == "spawn_agent" && raw_message.starts_with("invalid agent path:") => {
                "task name rejected"
            }
            Some(code) if raw_message.is_empty() => {
                subagent_error_category_label(code).unwrap_or(code)
            }
            _ => raw_message,
        };
        return (
            clean_reason(reason),
            clean_detail(if raw_message.is_empty() {
                reason
            } else {
                raw_message
            }),
        );
    }

    let trimmed_preview = preview.trim();
    if !trimmed_preview.is_empty() && trimmed_preview != name {
        if let Some((reason, detail)) = normalize_subagent_shell_failure(name, trimmed_preview) {
            return (clean_reason(&reason), clean_detail(&detail));
        }
        return (clean_reason(trimmed_preview), clean_detail(trimmed_preview));
    }

    let trimmed_summary = fallback_summary.trim();
    if let Some(mapped) = subagent_error_category_label(trimmed_summary) {
        return (mapped.to_string(), mapped.to_string());
    }
    if !trimmed_summary.is_empty() && trimmed_summary != name && !trimmed_summary.starts_with('{') {
        if let Some((reason, detail)) = normalize_subagent_shell_failure(name, trimmed_summary) {
            return (clean_reason(&reason), clean_detail(&detail));
        }
        return (clean_reason(trimmed_summary), clean_detail(trimmed_summary));
    }

    (String::new(), String::new())
}

fn wait_phase_from_preview(preview: &str, cancelled: bool) -> SubagentWaitPhase {
    if cancelled {
        return SubagentWaitPhase::Interrupted;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(preview) else {
        return SubagentWaitPhase::Finished;
    };
    if value.get("timed_out").and_then(|flag| flag.as_bool()) == Some(true) {
        SubagentWaitPhase::TimedOut
    } else if value
        .get("message")
        .and_then(|msg| msg.as_str())
        .is_some_and(|msg| msg.contains("Wait interrupted by new input."))
    {
        SubagentWaitPhase::Interrupted
    } else {
        SubagentWaitPhase::Finished
    }
}

pub(super) fn elapsed_since(started: &Option<String>, now: DateTime<Local>) -> Option<Duration> {
    let raw = started.as_deref()?;
    let started = DateTime::parse_from_rfc3339(raw).ok()?;
    let now = now.with_timezone(started.offset());
    now.signed_duration_since(started).to_std().ok()
}

fn subagent_failure_entry(
    id: EntryId,
    call_id: &str,
    owner: &tools::AgentPath,
    name: &str,
    target: Option<&str>,
    fallback_summary: &str,
    preview: &str,
) -> TranscriptEntry {
    let kind = subagent_tool(name).unwrap_or(SubagentToolKind::Spawn);
    let task_name = target.and_then(|target| subagent_failure_label(owner, target));
    let (reason, detail) = subagent_failure_reason_and_detail(name, preview, fallback_summary);
    TranscriptEntry::SubagentFailure {
        id,
        call_id: Some(call_id.to_string()),
        kind,
        task_name,
        reason,
        detail,
        collapsed: true,
    }
}

fn agent_message_entry(
    id: EntryId,
    message_id: &str,
    path: &str,
    body: &str,
    truncated: bool,
    report_lines: Vec<String>,
) -> TranscriptEntry {
    let mut body = sanitize_user_visible(body.trim());
    if truncated {
        body.push_str("\n[truncated]");
    }
    TranscriptEntry::AgentMessage {
        id,
        message_id: message_id.to_string(),
        sender: sanitize_user_visible(
            path.strip_prefix("/root/")
                .unwrap_or(path.trim_start_matches('/')),
        ),
        body,
        report_lines,
        collapsed: true,
    }
}

struct SubagentRowState {
    submission_id: Option<String>,
    status: tools::AgentStatus,
    task_line: Option<String>,
    follow_up: Option<tools::AgentMessageMode>,
    segment_started_at: Option<String>,
}

fn subagent_row_entry(
    id: EntryId,
    call_id: Option<String>,
    agent_id: String,
    state: SubagentRowState,
) -> TranscriptEntry {
    let SubagentRowState {
        submission_id,
        status,
        task_line,
        follow_up,
        segment_started_at,
    } = state;
    let task_line = task_line
        .map(|line| first_task_line(&line))
        .filter(|line| !line.is_empty());
    TranscriptEntry::SubagentRow {
        id,
        call_id,
        agent_id,
        submission_id,
        status,
        task_line,
        waiting_for_approval: false,
        activity_name: None,
        activity_summary: None,
        segment_started_at,
        elapsed: None,
        follow_up,
        next_follow_up: None,
    }
}

fn entry_agent_id(entry: &TranscriptEntry) -> Option<&str> {
    match entry {
        TranscriptEntry::SubagentRow { agent_id, .. } => Some(agent_id.as_str()),
        _ => None,
    }
}

fn row_index_in(entries: &[TranscriptEntry], agent_id: &str) -> Option<usize> {
    entries.iter().position(|entry| {
        matches!(
            entry,
            TranscriptEntry::SubagentRow { agent_id: id, .. } if id == agent_id
        )
    })
}

fn row_entry_mut<'a>(
    entries: &'a mut [TranscriptEntry],
    agent_id: &str,
) -> Option<&'a mut TranscriptEntry> {
    entries.iter_mut().find(|entry| {
        matches!(
            entry,
            TranscriptEntry::SubagentRow { agent_id: id, .. } if id == agent_id
        )
    })
}

fn apply_snapshot_to_entry(
    entry: &mut TranscriptEntry,
    snapshot: &tools::AgentSnapshot,
    event_at: Option<DateTime<Local>>,
) {
    let TranscriptEntry::SubagentRow {
        status,
        waiting_for_approval,
        task_line,
        activity_name,
        activity_summary,
        segment_started_at,
        elapsed,
        follow_up,
        next_follow_up,
        submission_id,
        ..
    } = entry
    else {
        return;
    };
    let started_changed = segment_started_at.as_deref() != snapshot.segment_started_at.as_deref();
    let new_segment =
        started_changed && segment_started_at.is_some() && snapshot.segment_started_at.is_some();
    if !status_is_terminal(snapshot.status) {
        if new_segment || status_is_terminal(*status) {
            // A wake can publish Running before the child publishes its new
            // segment start time. Keep the delivery until that update arrives.
            *follow_up = if segment_started_at.is_some() && !started_changed {
                *next_follow_up
            } else {
                next_follow_up.take()
            };
        }
    } else {
        *follow_up = None;
        if new_segment || snapshot.status == tools::AgentStatus::Shutdown {
            *next_follow_up = None;
        }
    }
    // A restored snapshot only carries a start time. Only a live transition
    // can tell us when the segment ended, never a replay or a later refresh.
    if started_changed || !status_is_terminal(snapshot.status) {
        *elapsed = None;
    }
    if status_is_terminal(snapshot.status) {
        if let Some(ms) = snapshot.segment_elapsed_ms {
            *elapsed = Some(Duration::from_millis(ms));
        } else if !status_is_terminal(*status) {
            *elapsed = event_at.and_then(|end| elapsed_since(&snapshot.segment_started_at, end));
        }
    }
    *status = snapshot.status;
    *waiting_for_approval = snapshot.waiting_for_approval;
    *task_line = snapshot
        .task_line
        .as_deref()
        .map(first_task_line)
        .filter(|line| !line.is_empty());
    *activity_name = snapshot.activity_name.clone();
    *activity_summary = snapshot.activity_summary.clone();
    if snapshot.last_turn_id.is_some() {
        *submission_id = snapshot.last_turn_id.clone();
    }
    if started_changed {
        *segment_started_at = snapshot.segment_started_at.clone();
    }
}

const TODO_BRIDGE_ERROR: &str =
    "Deferred tool \"todo_write\" (called through tool_call) rejected the arguments: ";

fn todo_write_result_failed(result: &ToolResultItem) -> bool {
    if result.outcome.is_some() || result.ok.is_some() {
        return tool_status_from_result(result) != ToolStatus::Ok;
    }
    // Legacy results lack status. The task list itself can contain error text.
    let first = result
        .content
        .trim_start()
        .lines()
        .next()
        .unwrap_or_default();
    protocol::is_interrupted_tool_result(first)
        || first == "cancelled"
        || first.starts_with(TODO_BRIDGE_ERROR)
        || first.starts_with("Duplicate todo ID in request:")
        || first.starts_with("invalid arguments:")
        || first.starts_with("permission denied")
        || first.starts_with("User rejected the execution")
        || first.starts_with("Tool execution cancelled due to earlier permission rejection")
}

fn todo_write_failure(detail: &str) -> String {
    let detail = detail.trim();
    let reason = detail.strip_prefix(TODO_BRIDGE_ERROR).map_or(detail, |message| {
        message.strip_suffix(". Pass arguments matching the schema returned by tool_search for \"todo_write\".")
            .unwrap_or(message)
    });
    let mut clean = tools::redact_display_text(reason);
    // Older argument errors may have lost the '@' in URL credentials when
    // the tool clipped the text. Keep the error type and omit the URL.
    if clean.starts_with("invalid arguments:") {
        if let Some(scheme) = clean.find("://") {
            clean.truncate(scheme + 3);
            clean.push_str("[REDACTED]");
        }
    }
    let first = clean.trim().lines().next().unwrap_or_default();
    let reason = crate::extensions_ui::truncate_ellipsis(first.trim(), TOOL_SUMMARY_COLS);
    if reason.is_empty() || reason == "todos" {
        "Todo list not updated".to_string()
    } else {
        format!("Todo list not updated · {reason}")
    }
}

// These tools carry a status in the summary itself, even when no ToolFinished arrives.
fn tool_outcome_header(
    display: Option<&ToolDisplayData>,
    outcome: InvocationOutcome,
) -> Option<String> {
    match display? {
        ToolDisplayData::Mcp(mcp) => Some(mcp_header_summary(
            &mcp.server,
            &mcp.tool,
            mcp_status_label(outcome),
        )),
        ToolDisplayData::Skill(skill) => Some(skill_header_summary(
            &skill.name,
            skill_status_label(outcome),
        )),
        _ => None,
    }
}

fn tool_status_from_outcome(outcome: InvocationOutcome) -> ToolStatus {
    match outcome {
        InvocationOutcome::Succeeded => ToolStatus::Ok,
        InvocationOutcome::Denied => ToolStatus::Denied,
        _ => ToolStatus::Failed,
    }
}

fn tool_status_from_result(result: &ToolResultItem) -> ToolStatus {
    if let Some(outcome) = result.outcome {
        return tool_status_from_outcome(outcome);
    }
    if let Some(ok) = result.ok {
        return if ok {
            ToolStatus::Ok
        } else {
            ToolStatus::Failed
        };
    }
    // Older journals have neither outcome nor ok. Only the complete rejection
    // notice identifies a denial; ordinary "permission denied" can be an OS error.
    if result
        .content
        .strip_prefix("User rejected the execution for tool `")
        .and_then(|name| name.strip_suffix('`'))
        .is_some_and(|name| !name.is_empty() && !name.contains(['`', '\n', '\r']))
    {
        return ToolStatus::Denied;
    }
    if tool_result_failed(&result.content) {
        ToolStatus::Failed
    } else {
        ToolStatus::Ok
    }
}

fn tool_result_failed(content: &str) -> bool {
    protocol::is_interrupted_tool_result(content)
        || content == "cancelled"
        || content.contains("permission denied")
        || content.contains("User rejected the execution")
        || content.contains("earlier permission rejection")
}

fn readonly_tool(name: &str) -> bool {
    matches!(name, "read_file" | "list_dir" | "grep")
}

fn tool_search_result_summary(content: &str) -> Option<String> {
    if content.starts_with("No tools found matching") {
        return Some("No matches".to_string());
    }
    let count = content.matches("<function>").count();
    (count > 0).then(|| format!("Reviewed {count} tool(s)"))
}

fn default_collapsed(name: &str, display: &Option<ToolDisplayData>, cards: RunEditCards) -> bool {
    (cards == RunEditCards::Collapsed && matches!(name, "bash" | "edit_file"))
        || readonly_tool(name)
        || matches!(name, "write_file" | "tool_search")
        || matches!(
            display,
            Some(ToolDisplayData::Mcp(_)) | Some(ToolDisplayData::Skill(_))
        )
}

fn keep_started_display(stored: &Option<ToolDisplayData>) -> bool {
    matches!(
        stored,
        Some(ToolDisplayData::Execute(_))
            | Some(ToolDisplayData::Mcp(_))
            | Some(ToolDisplayData::Skill(_))
    )
}

fn displayed_user_text(user: &protocol::UserItem) -> &str {
    user.skill_invocation
        .as_ref()
        .map(|skill| skill.original_input.as_str())
        .filter(|text| !text.is_empty())
        .unwrap_or(&user.content)
}

fn without_steer_attachments(mut text: &str) -> &str {
    const OPEN: &str = "\n\n<attached_file path=\"";
    const CLOSE: &str = "\n</attached_file>";
    // The native writer escapes closing tags inside file bodies. Walk complete
    // trailing blocks backwards so earlier literal markup in the prompt survives.
    while let Some(body) = text.strip_suffix(CLOSE) {
        let start = body.rfind(CLOSE).map_or(0, |end| end + CLOSE.len());
        let Some(open) = body[start..].find(OPEN) else {
            break;
        };
        text = &body[..start + open];
    }
    text
}

pub(super) fn reusable_user_text(user: &protocol::UserItem) -> &str {
    if user.client_message.is_some() {
        // Disk history resolves legacy sidecars. A replay without a store has
        // only the flattened model input, which may contain embedded resources.
        return user.user_authored_text.as_deref().unwrap_or("");
    }
    let original = displayed_user_text(user);
    let input = if user.interjection && user.skill_invocation.is_none() {
        without_steer_attachments(original)
    } else {
        original
    };
    match user.user_authored_text.as_deref() {
        // Older native steers stored the display text verbatim. The file
        // attachments, if any, were appended after that text.
        Some(text)
            if !user.images.is_empty()
                && user.interjection
                && text.contains("[Image #")
                && (text == original || text == input) =>
        {
            ""
        }
        Some(text) => text,
        None if user.images.is_empty() => input,
        // Old rows have image references but no offsets for their labels.
        None => "",
    }
}

fn push_user_item(
    entries: &mut Vec<TranscriptEntry>,
    mut alloc_id: impl FnMut() -> EntryId,
    user: &protocol::UserItem,
    now_local: DateTime<Local>,
) {
    let time = user
        .created_at
        .as_deref()
        .and_then(|raw| format_replay_clock(raw, now_local));
    let text = displayed_user_text(user);
    let reusable = reusable_user_text(user);
    entries.push(TranscriptEntry::User {
        id: alloc_id(),
        text: text.to_owned(),
        authored_text: (reusable != text).then(|| reusable.to_owned()),
        time,
        prompt_id: None,
    });
    if let Some(invocation) = &user.skill_invocation {
        let restored = restore_skill_invocation(invocation.clone());
        let call_id = restored_skill_call_id(user, entries.len() as u64);
        entries.push(TranscriptEntry::Tool {
            id: alloc_id(),
            call_id: Some(call_id),
            name: "load_skill".into(),
            summary: skill_header_summary(&restored.name, ""),
            output: String::new(),
            output_base_offset: 0,
            output_truncated: false,
            collapsed: true,
            status: ToolStatus::Ok,
            display: Some(ToolDisplayData::Skill(skill_display_from_invocation(
                &restored,
            ))),
        });
    }
}

fn user_skill_call_id(prompt_id: &str) -> String {
    format!("skill:{prompt_id}")
}

fn restored_skill_call_id(user: &protocol::UserItem, fallback: u64) -> String {
    match user.prompt_index {
        Some(index) => format!("skill:restored:{index}"),
        None => format!("skill:restored:{fallback}"),
    }
}

fn empty_skill_display(name: &str) -> ToolDisplayData {
    ToolDisplayData::Skill(SkillDisplay {
        version: TOOL_DISPLAY_VERSION,
        name: sanitize_display_text(name),
        source: String::new(),
        base_directory: String::new(),
        args_preview: String::new(),
        body_preview: String::new(),
        body_truncated: false,
    })
}

fn restore_skill_invocation(invocation: SkillInvocationDisplay) -> SkillInvocationDisplay {
    let skill = sanitize_skill_display(SkillDisplay {
        version: invocation.version,
        name: invocation.name,
        source: invocation.source,
        base_directory: invocation.base_directory,
        args_preview: invocation.args_preview,
        body_preview: invocation.body_preview,
        body_truncated: invocation.body_truncated,
    });
    SkillInvocationDisplay {
        version: skill.version,
        name: skill.name,
        source: skill.source,
        base_directory: skill.base_directory,
        original_input: invocation.original_input,
        args_preview: skill.args_preview,
        body_preview: skill.body_preview,
        body_truncated: skill.body_truncated,
    }
}

pub(crate) fn skill_display_from_invocation(invocation: &SkillInvocationDisplay) -> SkillDisplay {
    SkillDisplay {
        version: invocation.version,
        name: invocation.name.clone(),
        source: invocation.source.clone(),
        base_directory: invocation.base_directory.clone(),
        args_preview: invocation.args_preview.clone(),
        body_preview: invocation.body_preview.clone(),
        body_truncated: invocation.body_truncated,
    }
}

pub(crate) fn sanitize_user_visible(text: &str) -> String {
    sanitize_display_text(text)
}

fn is_edit_tool(name: &str, display: &Option<ToolDisplayData>) -> bool {
    matches!(ToolProfile::for_name(name), ToolProfile::Edit)
        || matches!(display, Some(ToolDisplayData::Edit(_)))
}

fn record_failed_edit(
    summary: &mut String,
    output: &mut String,
    display: &Option<ToolDisplayData>,
    fallback_reason: &str,
) {
    if let Some(ToolDisplayData::Edit(edit)) = display {
        *summary = edit.path.clone();
    } else if let Some(first) = summary.lines().next() {
        if first.len() != summary.len() {
            *summary = first.to_string();
        }
    }
    if output.is_empty() {
        let reason = if fallback_reason.is_empty() {
            "cancelled"
        } else {
            fallback_reason
        };
        output.push_str(reason);
    }
}

fn keep_edit_preview(stored: &Option<ToolDisplayData>, incoming: &Option<ToolDisplayData>) -> bool {
    matches!(
        (stored, incoming),
        (
            Some(ToolDisplayData::Edit(old)),
            Some(ToolDisplayData::Edit(new))
        ) if !old.hunks.is_empty() && new.hunks.is_empty()
    ) || matches!(
        (stored, incoming),
        (Some(ToolDisplayData::Edit(old)), None) if !old.hunks.is_empty()
    )
}

fn append_summary_detail(summary: &mut String, detail: &str) {
    if summary.is_empty() {
        *summary = detail.to_string();
    } else {
        summary.push_str(" (");
        summary.push_str(detail);
        summary.push(')');
    }
}

fn path_tool_failure_summary(name: &str, display_path: &str, content: &str) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let extracted = if name == "read_file" {
        if trimmed.ends_with("is not a supported UTF-8 text file. Use a tool for its file format.")
        {
            "not UTF-8 text"
        } else if let Some(rest) = (!display_path.is_empty())
            .then(|| trimmed.strip_prefix(&format!("failed to read {display_path}: ")))
            .flatten()
        {
            rest
        } else if let Some(rest) = trimmed.strip_prefix("failed to read ") {
            rest.split_once(": ").map_or(trimmed, |(_, reason)| reason)
        } else {
            trimmed
        }
    } else if let Some(rest) = (!display_path.is_empty())
        .then(|| trimmed.strip_prefix(&format!("failed to list {display_path}: ")))
        .flatten()
    {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("failed to list ") {
        rest.split_once(": ").map_or(trimmed, |(_, reason)| reason)
    } else if trimmed.starts_with("not a directory: ") {
        "not a directory"
    } else if trimmed.starts_with("Path is a symlink: ") {
        "symlink"
    } else if trimmed.starts_with("Path traverses a symlink: ") {
        "traverses symlink"
    } else if let Some(reason) = trimmed.strip_prefix("Error calling tool: ") {
        reason
    } else if let Some(reason) = trimmed.strip_prefix("list_dir failed: ") {
        reason
    } else {
        trimmed
    };
    let compact = tools::compact_failure_reason(extracted);
    (!compact.is_empty()).then_some(compact)
}

fn grep_failure_summary(content: &str) -> Option<String> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let extracted = if trimmed.starts_with("path not found: ") {
        "path not found"
    } else if trimmed == "rg not found; install ripgrep" {
        "rg not found"
    } else if trimmed.starts_with("Ripgrep search timed out")
        || trimmed.starts_with("remote grep timed out")
    {
        "timed out"
    } else if trimmed == "grep cancelled" {
        "cancelled"
    } else if trimmed == "grep unavailable: unconfirmed rg cleanup limit reached" {
        "cleanup limit reached"
    } else if let Some(reason) = trimmed.strip_prefix("Error calling tool: ") {
        reason.strip_suffix(" (exit 2)").unwrap_or(reason)
    } else {
        trimmed
    };
    let compact = tools::compact_failure_reason(extracted);
    (!compact.is_empty()).then_some(compact)
}

fn grep_result_summary(content: &str) -> Option<String> {
    let first = content.lines().next()?;
    if first == "No matches found" {
        return Some("0 matches".to_string());
    }
    let count = first
        .strip_prefix("Found ")?
        .strip_suffix(" matching lines")?;
    let (count, truncated) = count
        .strip_prefix("at least ")
        .map_or((count, false), |count| (count, true));
    count.parse::<usize>().ok()?;
    Some(if truncated {
        format!("{count} matches (truncated)")
    } else {
        format!("{count} matches")
    })
}

fn list_dir_result_summary(content: &str) -> Option<String> {
    let root = content.lines().next()?;
    if !root.starts_with("- ") || !root.ends_with('/') {
        return None;
    }
    let entries = content
        .lines()
        .skip(1)
        .filter(|line| line.starts_with("  - "))
        .count();
    let noun = if entries == 1 { "entry" } else { "entries" };
    let incomplete = content.lines().any(|line| {
        line.trim_start()
            .starts_with("Note: this directory is too large to list fully.")
            || line
                .strip_prefix("Note: there are more than ")
                .and_then(|line| {
                    line.strip_suffix(" items in the directory, so not all files may be shown.")
                })
                .is_some_and(|count| count.parse::<usize>().is_ok())
    });
    Some(if incomplete {
        format!("at least {entries} {noun}")
    } else {
        format!("{entries} {noun}")
    })
}

fn tool_summary_from_arguments(cwd: &Path, name: &str, arguments: &str) -> String {
    let Ok(args) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return String::new();
    };
    if let Some(summary) = history_summary(cwd, name, &args).filter(|summary| !summary.is_empty()) {
        return summary;
    }
    let one_line = arguments.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_display(&one_line, TOOL_SUMMARY_COLS)
}

fn restore_tool_display(value: &serde_json::Value) -> Option<ToolDisplayData> {
    let display = serde_json::from_value::<ToolDisplayData>(value.clone()).ok()?;
    let display = sanitize_restored_display(display);
    let renderable = match &display {
        ToolDisplayData::Read(read) => {
            let rows = if read.content.is_empty() {
                usize::from(read.start_line > 0 && read.total_lines > 0)
            } else {
                read.content.split('\n').count()
            };
            read.start_line
                .checked_add(rows.saturating_sub(1))
                .is_some()
        }
        ToolDisplayData::List(list) => list.rows.iter().all(|row| {
            let depth = match row {
                ListRow::File { depth, .. }
                | ListRow::Directory { depth, .. }
                | ListRow::Summary { depth, .. } => *depth,
                ListRow::Notice { .. } => return true,
            };
            depth
                .checked_mul(2)
                .is_some_and(|indent_bytes| indent_bytes <= MAX_DISPLAY_BYTES)
        }),
        _ => true,
    };
    renderable.then_some(display)
}

fn truncate_display(text: &str, max_cols: usize) -> String {
    let mut out = String::new();
    let mut cols = 0usize;
    for c in text.chars() {
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if cols.saturating_add(w) > max_cols {
            break;
        }
        out.push(c);
        cols = cols.saturating_add(w);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RunEditCards;
    use crate::tui::render::render_entry;
    use chrono::TimeZone;
    use protocol::{ApiBackend, ProviderScope, ReasoningItem};
    use tools::{ExecuteDisplay, ToolDisplayData};

    fn now() -> chrono::DateTime<chrono::Local> {
        chrono::Local::now()
    }
    fn tick() -> std::time::Instant {
        std::time::Instant::now()
    }

    fn reasoning_item(text: Option<&str>) -> ConversationItem {
        ConversationItem::Reasoning(ReasoningItem {
            scope: ProviderScope::new(ApiBackend::Responses, "test", "test-model"),
            text: text.map(str::to_string),
            encrypted: Some("opaque".into()),
            id: None,
            raw: None,
            duration_ms: None,
        })
    }

    fn entry_id(entry: &TranscriptEntry) -> EntryId {
        match entry {
            TranscriptEntry::User { id, .. }
            | TranscriptEntry::Assistant { id, .. }
            | TranscriptEntry::Thought { id, .. }
            | TranscriptEntry::Tool { id, .. }
            | TranscriptEntry::Worked { id, .. }
            | TranscriptEntry::System { id, .. }
            | TranscriptEntry::BackgroundTaskNotice { id, .. }
            | TranscriptEntry::AgentMessage { id, .. }
            | TranscriptEntry::SubagentRow { id, .. }
            | TranscriptEntry::SubagentWait { id, .. }
            | TranscriptEntry::SubagentSlot { id, .. }
            | TranscriptEntry::SubagentFailure { id, .. } => *id,
        }
    }

    #[test]
    fn text_deltas_merge_then_tool_opens_new_assistant() {
        let mut t = TranscriptModel::default();
        t.apply_event(&SessionEvent::TextDelta { text: "A".into() }, now(), tick());
        t.apply_event(&SessionEvent::TextDelta { text: "B".into() }, now(), tick());
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "list_dir".into(),
                summary: ".".into(),
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(&SessionEvent::TextDelta { text: "C".into() }, now(), tick());
        match &t.entries()[0] {
            TranscriptEntry::Assistant {
                text, live: false, ..
            } => assert_eq!(text, "AB"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(t.entries()[1], TranscriptEntry::Tool { .. }));
        match &t.entries()[2] {
            TranscriptEntry::Assistant {
                text, live: true, ..
            } => assert_eq!(text, "C"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn paid_source_terminal_patch_preserves_metadata_and_before_start_keeps_foreground() {
        let mut t = TranscriptModel::default();
        let started = tick();
        t.begin_turn(started);
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "foreground".into(),
            },
            now(),
            started,
        );
        let snapshot = tools::AgentSnapshot {
            root_session_id: "root".into(),
            session_id: "child".into(),
            parent_session_id: "root".into(),
            canonical_path: "child".into(),
            task_name: "child".into(),
            role_name: "default".into(),
            status: tools::AgentStatus::Running,
            resident: true,
            resumable: false,
            last_turn_id: Some("segment".into()),
            active_turn_id: None,
            message: None,
            result_truncated: false,
            session_path: Some("child.jsonl".into()),
            reload_failure: None,
            task_line: Some("original task".into()),
            activity_name: Some("shell".into()),
            activity_summary: Some("original activity".into()),
            segment_started_at: Some(now().to_rfc3339()),
            segment_elapsed_ms: None,
            waiting_for_approval: false,
        };
        t.push_entry(subagent_row_entry(
            EntryId(99),
            None,
            "child".into(),
            SubagentRowState {
                submission_id: Some("segment".into()),
                status: tools::AgentStatus::Running,
                task_line: snapshot.task_line.clone(),
                follow_up: None,
                segment_started_at: snapshot.segment_started_at.clone(),
            },
        ));
        t.apply_event(&SessionEvent::SubagentUpdated { snapshot }, now(), started);
        t.apply_event(
            &SessionEvent::PromptCompletedBeforeStart {
                report_idle: false,
                prompt_id: "queued".into(),
                outcome: TurnOutcome::Cancelled,
            },
            now(),
            started,
        );
        assert_eq!(t.turn_started, Some(started));
        assert!(matches!(
            &t.entries[0],
            TranscriptEntry::Assistant { live: true, .. }
        ));
        t.apply_event(
            &SessionEvent::SubagentStatusChanged {
                patch: tools::SubagentStatusPatch {
                    agent_id: "child".into(),
                    submission_id: Some("segment".into()),
                    status: tools::AgentStatus::Completed,
                    resident: false,
                    reloadable: true,
                    message: Some("finished".into()),
                    result_truncated: true,
                    cancellable: false,
                },
            },
            now(),
            started,
        );
        t.apply_event(
            &SessionEvent::SubagentStatusChanged {
                patch: tools::SubagentStatusPatch {
                    agent_id: "child".into(),
                    submission_id: Some("older-segment".into()),
                    status: tools::AgentStatus::Errored,
                    resident: false,
                    reloadable: false,
                    message: Some("stale".into()),
                    result_truncated: false,
                    cancellable: false,
                },
            },
            now(),
            started,
        );
        let saved = t.subagent_snapshots.get("child").unwrap();
        assert_eq!(saved.status, tools::AgentStatus::Completed);
        assert_eq!(saved.message.as_deref(), Some("finished"));
        assert_eq!(saved.task_line.as_deref(), Some("original task"));
        assert_eq!(saved.activity_summary.as_deref(), Some("original activity"));
        assert_eq!(saved.session_path.as_deref(), Some("child.jsonl"));
        assert!(
            matches!(&t.entries[t.row_index("child").unwrap()], TranscriptEntry::SubagentRow {
            status: tools::AgentStatus::Completed, task_line: Some(task), activity_name: Some(activity), ..
        } if task == "original task" && activity == "shell")
        );
        assert_eq!(t.turn_started, Some(started));
    }

    #[test]
    fn subagent_status_changed_resolves_uuid_session_id_into_canonical_path_row() {
        let mut t = TranscriptModel::default();
        let started = tick();
        t.begin_turn(started);
        let snapshot = tools::AgentSnapshot {
            root_session_id: "root".into(),
            session_id: "uuid-child-123".into(),
            parent_session_id: "root".into(),
            canonical_path: "/root/build".into(),
            task_name: "build".into(),
            role_name: "default".into(),
            status: tools::AgentStatus::Running,
            resident: true,
            resumable: false,
            last_turn_id: Some("turn-1".into()),
            active_turn_id: None,
            message: None,
            result_truncated: false,
            session_path: Some("build.jsonl".into()),
            reload_failure: None,
            task_line: Some("run build".into()),
            activity_name: None,
            activity_summary: None,
            segment_started_at: Some(now().to_rfc3339()),
            segment_elapsed_ms: None,
            waiting_for_approval: false,
        };
        t.push_entry(subagent_row_entry(
            EntryId(101),
            None,
            "/root/build".into(),
            SubagentRowState {
                submission_id: Some("turn-1".into()),
                status: tools::AgentStatus::Running,
                task_line: snapshot.task_line.clone(),
                follow_up: None,
                segment_started_at: snapshot.segment_started_at.clone(),
            },
        ));
        t.apply_event(&SessionEvent::SubagentUpdated { snapshot }, now(), started);
        t.apply_event(
            &SessionEvent::SubagentStatusChanged {
                patch: tools::SubagentStatusPatch {
                    agent_id: "uuid-child-123".into(),
                    submission_id: Some("turn-1".into()),
                    status: tools::AgentStatus::Completed,
                    resident: false,
                    reloadable: true,
                    message: Some("done via uuid".into()),
                    result_truncated: false,
                    cancellable: false,
                },
            },
            now(),
            started,
        );
        let saved = t.subagent_snapshots.get("/root/build").unwrap();
        assert_eq!(saved.status, tools::AgentStatus::Completed);
        assert_eq!(saved.message.as_deref(), Some("done via uuid"));
        assert!(matches!(
            &t.entries[t.row_index("/root/build").unwrap()],
            TranscriptEntry::SubagentRow {
                status: tools::AgentStatus::Completed,
                ..
            }
        ));
    }

    #[test]
    fn subagent_status_changed_clears_cached_elapsed_when_reentering_running() {
        let mut t = TranscriptModel::default();
        let started = tick();
        let t0 = now();
        let snapshot = tools::AgentSnapshot {
            root_session_id: "root".into(),
            session_id: "child-1".into(),
            parent_session_id: "root".into(),
            canonical_path: "/root/build".into(),
            task_name: "build".into(),
            role_name: "default".into(),
            status: tools::AgentStatus::Completed,
            resident: true,
            resumable: true,
            last_turn_id: Some("turn-2".into()),
            active_turn_id: None,
            message: Some("done".into()),
            result_truncated: false,
            session_path: Some("build.jsonl".into()),
            reload_failure: None,
            task_line: Some("run build".into()),
            activity_name: None,
            activity_summary: None,
            segment_started_at: Some(t0.to_rfc3339()),
            segment_elapsed_ms: Some(120_000),
            waiting_for_approval: false,
        };
        t.push_entry(subagent_row_entry(
            EntryId(101),
            None,
            "/root/build".into(),
            SubagentRowState {
                submission_id: Some("turn-2".into()),
                status: tools::AgentStatus::Completed,
                task_line: snapshot.task_line.clone(),
                follow_up: None,
                segment_started_at: snapshot.segment_started_at.clone(),
            },
        ));
        t.apply_event(&SessionEvent::SubagentUpdated { snapshot }, t0, started);
        t.apply_event(
            &SessionEvent::SubagentStatusChanged {
                patch: tools::SubagentStatusPatch {
                    agent_id: "/root/build".into(),
                    submission_id: Some("turn-2".into()),
                    status: tools::AgentStatus::Running,
                    resident: true,
                    reloadable: false,
                    message: None,
                    result_truncated: false,
                    cancellable: true,
                },
            },
            t0 + chrono::Duration::seconds(121),
            started,
        );
        assert_eq!(t.subagent_snapshots["/root/build"].segment_elapsed_ms, None);
        assert!(matches!(
            &t.entries[t.row_index("/root/build").unwrap()],
            TranscriptEntry::SubagentRow {
                status: tools::AgentStatus::Running,
                elapsed: None,
                ..
            }
        ));
        t.apply_event(
            &SessionEvent::SubagentStatusChanged {
                patch: tools::SubagentStatusPatch {
                    agent_id: "/root/build".into(),
                    submission_id: Some("turn-2".into()),
                    status: tools::AgentStatus::Completed,
                    resident: true,
                    reloadable: true,
                    message: Some("done again".into()),
                    result_truncated: false,
                    cancellable: false,
                },
            },
            t0 + chrono::Duration::seconds(125),
            started,
        );
        assert!(matches!(
            &t.entries[t.row_index("/root/build").unwrap()],
            TranscriptEntry::SubagentRow {
                status: tools::AgentStatus::Completed,
                elapsed: Some(elapsed),
                ..
            } if *elapsed == Duration::from_secs(125)
        ));
    }

    #[test]
    fn assistant_live_after_text_delta() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TextDelta { text: "Hi".into() },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Assistant {
                text, live: true, ..
            } => assert_eq!(text, "Hi"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn assistant_live_clears_on_turn_ended() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TextDelta { text: "Hi".into() },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "Hi".into(),
                },
            },
            now(),
            tick(),
        );
        let assistant = t
            .entries()
            .iter()
            .find(|e| matches!(e, TranscriptEntry::Assistant { .. }))
            .expect("assistant");
        match assistant {
            TranscriptEntry::Assistant { live: false, .. } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn assistant_live_clears_when_thought_starts() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TextDelta { text: "Hi".into() },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "plan".into(),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Assistant { live: false, .. } => {}
            other => panic!("{other:?}"),
        }
        match &t.entries()[1] {
            TranscriptEntry::Thought { live: true, .. } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn assistant_live_clears_when_user_inserted_mid_stream() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TextDelta { text: "Hi".into() },
            now(),
            tick(),
        );
        t.echo_user("steer", now());
        match &t.entries()[0] {
            TranscriptEntry::Assistant { live: false, .. } => {}
            other => panic!("{other:?}"),
        }
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "more".into(),
            },
            now(),
            tick(),
        );
        let live: Vec<_> = t
            .entries()
            .iter()
            .filter(|e| matches!(e, TranscriptEntry::Assistant { live: true, .. }))
            .collect();
        assert_eq!(live.len(), 1, "{:?}", t.entries());
        match live[0] {
            TranscriptEntry::Assistant { text, .. } => assert_eq!(text, "more"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn assistant_live_clears_on_compaction_then_new_delta() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TextDelta { text: "Hi".into() },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::CompactionCompleted {
                elapsed: Duration::from_secs(1),
                before_tokens: 100,
                after_tokens: 40,
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Assistant { live: false, .. } => {}
            other => panic!("{other:?}"),
        }
        t.apply_event(
            &SessionEvent::TextDelta { text: "ok".into() },
            now(),
            tick(),
        );
        let live: Vec<_> = t
            .entries()
            .iter()
            .filter(|e| matches!(e, TranscriptEntry::Assistant { live: true, .. }))
            .collect();
        assert_eq!(live.len(), 1, "{:?}", t.entries());
    }

    #[test]
    fn tool_output_updates_matching_running_tool_and_is_bounded() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: format!("start\n{}", "x".repeat(TOOL_OUTPUT_BYTES + 32)),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "exit 0".into(),
                preview: "final output".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolOutputBytes {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "\rlater终".into(),
                bytes: "\rlater终".as_bytes().to_vec(),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                output,
                output_truncated,
                ..
            } => {
                assert!(*output_truncated);
                assert!(output.len() <= TOOL_OUTPUT_BYTES);
                assert!(output.ends_with("later终"));
                assert!(output.contains('\r'));
                assert_eq!(output, "final output\rlater终");
            }
            other => panic!("{other:?}"),
        }
    }

    fn tool_collapsed(model: &TranscriptModel, call_id: &str) -> bool {
        model
            .entries()
            .iter()
            .find_map(|entry| match entry {
                TranscriptEntry::Tool {
                    call_id: Some(id),
                    collapsed,
                    ..
                } if id == call_id => Some(*collapsed),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing tool {call_id}"))
    }

    fn start_named_tool(t: &mut TranscriptModel, call_id: &str, name: &str) {
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: call_id.into(),
                name: name.into(),
                summary: name.into(),
                display: None,
            },
            now(),
            tick(),
        );
    }

    fn tool_output(t: &TranscriptModel) -> &str {
        match &t.entries()[0] {
            TranscriptEntry::Tool { output, .. } => output,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn execute_and_task_tools_preserve_esc_and_cr() {
        for name in ["bash", "get_task_output", "kill_task"] {
            let mut t = TranscriptModel::default();
            start_named_tool(&mut t, "c1", name);
            t.apply_event(
                &SessionEvent::ToolOutputDelta {
                    call_id: "c1".into(),
                    name: name.into(),
                    text: "10%\r20%\n\x1b[31mred\x1b[0m".into(),
                },
                now(),
                tick(),
            );
            let output = tool_output(&t);
            assert!(
                output.contains('\r'),
                "{name} should keep CR, got {output:?}"
            );
            assert!(
                output.contains('\u{1b}'),
                "{name} should keep ESC, got {output:?}"
            );
            assert_eq!(output, "10%\r20%\n\x1b[31mred\x1b[0m");
        }
    }

    #[test]
    fn non_terminal_tools_still_strip_controls() {
        let mut t = TranscriptModel::default();
        start_named_tool(&mut t, "c1", "grep");
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "grep".into(),
                text: "a\rb\x1b[31mc".into(),
            },
            now(),
            tick(),
        );
        let output = tool_output(&t);
        assert!(!output.contains('\r'));
        assert!(!output.contains('\u{1b}'));
        assert_eq!(output, "a\nb[31mc");
    }

    #[test]
    fn truncated_bash_output_recovers_from_incomplete_leading_escape() {
        use crate::tui::terminal_output::{TerminalLimits, TerminalOutput};

        let mut t = TranscriptModel::default();
        start_named_tool(&mut t, "c1", "bash");
        let incomplete = "\x1b[38;2";
        let visible = "RECOVERED";
        let pad_len = TOOL_OUTPUT_BYTES - incomplete.len() - visible.len();
        let text = format!(
            "{}{incomplete}m{}{visible}",
            "x".repeat(32),
            "y".repeat(pad_len.saturating_sub(1))
        );
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text,
            },
            now(),
            tick(),
        );
        let output = tool_output(&t);
        assert!(output.len() <= TOOL_OUTPUT_BYTES);
        assert!(
            output.starts_with('\u{1b}') || output.contains('\u{1b}'),
            "kept tail should still contain an escape, got {:?}",
            &output[..output.len().min(16)]
        );
        let parsed = TerminalOutput::parse(output, TerminalLimits::production());
        assert!(
            parsed.plain_text().contains("RECOVERED"),
            "visible tail after truncated CSI must remain, got {:?}",
            parsed.plain_text()
        );
    }

    #[test]
    fn final_previews_are_attached_by_call_id_for_same_named_tools() {
        let mut t = TranscriptModel::default();
        for (call_id, summary) in [("c1", "first.rs"), ("c2", "second.rs")] {
            t.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: call_id.into(),
                    name: "list_dir".into(),
                    summary: summary.into(),
                    display: None,
                },
                now(),
                tick(),
            );
        }
        for (call_id, summary, preview) in [
            ("c2", "second.rs", "second body"),
            ("c1", "first.rs", "first body"),
        ] {
            t.apply_event(
                &SessionEvent::ToolFinished {
                    call_id: call_id.into(),
                    name: "list_dir".into(),
                    ok: true,
                    outcome: InvocationOutcome::Succeeded,
                    summary: summary.into(),
                    preview: preview.into(),
                    preview_truncated: false,
                    display: None,
                },
                now(),
                tick(),
            );
        }

        let tools: Vec<_> = t
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Tool {
                    summary, output, ..
                } => Some((summary.as_str(), output.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            tools,
            [("first.rs", "first body"), ("second.rs", "second body")]
        );
    }

    #[test]
    fn unmatched_tool_output_and_prompt_queue_metadata_do_not_add_entries() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "missing".into(),
                name: "bash".into(),
                text: "ignored".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::PromptQueued {
                prompt_id: "x".into(),
                preview: "p".into(),
            },
            now(),
            tick(),
        );
        assert!(t.entries().is_empty());
    }

    #[test]
    fn bg_contract_refusal_shows_unresolved_error_once() {
        let report: protocol::BackgroundTaskReport = serde_json::from_value(serde_json::json!({
            "owner_agent_path": "/root",
            "unresolved": [{"task_id":"b-42","status":"running"}]
        }))
        .unwrap();
        let message = "Background task verification incomplete. The model refused to continue.";
        let mut t = TranscriptModel::default();
        t.begin_turn(tick());
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: Some(std::sync::Arc::new(report)),
                prompt_id: "original".into(),
                outcome: TurnOutcome::Error {
                    message: message.into(),
                },
            },
            now(),
            tick(),
        );
        assert_eq!(
            t.entries()
                .iter()
                .filter(|entry| matches!(entry,TranscriptEntry::System{text,..} if text==message))
                .count(),
            1
        );
        assert!(t.entries().iter().any(
            |entry| matches!(entry,TranscriptEntry::System{text,..} if text.contains("b-42"))
        ));
    }

    #[test]
    fn bg_contract_headless_and_root_report_use_same_frozen_reason() {
        let mut t = TranscriptModel::default();
        t.begin_turn(tick());
        let report = protocol::BackgroundTaskReport {
            owner_agent_path: "/root".into(),
            reason: Some(protocol::BackgroundReportReason::MissingReport),
            ..Default::default()
        };
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: Some(std::sync::Arc::new(report)),
                prompt_id: "original".into(),
                outcome: TurnOutcome::Error {
                    message: "Background task verification incomplete. No new report was provided after reassessment.".into(),
                },
            },
            now(),
            tick(),
        );
        let count = |needle: &str| {
            t.entries().iter().filter(|entry| matches!(entry,TranscriptEntry::System{text,..} if text.contains(needle))).count()
        };
        assert_eq!(count("missing_report"), 1);
        assert_eq!(count("Background task verification incomplete."), 1);
    }

    #[test]
    fn completed_adds_worked_cancelled_does_not() {
        let mut t = TranscriptModel::default();
        t.begin_turn(tick());
        t.echo_user("hi", now());
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "x".into(),
                },
            },
            now(),
            tick(),
        );
        assert!(t
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Worked { .. })));

        let mut t = TranscriptModel::default();
        t.begin_turn(tick());
        t.echo_user("hi", now());
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: TurnOutcome::Cancelled,
            },
            now(),
            tick(),
        );
        assert!(!t
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Worked { .. })));
        assert!(t
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::System { text, .. } if text == "cancelled")));
    }

    fn permission_edit_preview() -> tools::PermissionPreview {
        tools::PermissionPreview {
            requirement: Default::default(),
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: None,
            source_session_id: None,
            classifier_reason: None,
            call_id: "edit-1".into(),
            summary: "docs/CHANGELOG.md".into(),
            display: Some(ToolDisplayData::Edit(tools::EditDisplay {
                path: "docs/CHANGELOG.md".into(),
                kind: tools::EditKind::Update,
                prior_existence_unknown: false,
                hunks: vec![tools::DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![
                        tools::DiffLine {
                            old_line: Some(1),
                            new_line: None,
                            kind: tools::DiffLineKind::Delete,
                            text: "old_value".into(),
                        },
                        tools::DiffLine {
                            old_line: None,
                            new_line: Some(1),
                            kind: tools::DiffLineKind::Insert,
                            text: "new_value".into(),
                        },
                    ],
                }],
                additions: 1,
                deletions: 1,
                line_count: None,
                preview: None,
            })),
        }
    }

    #[test]
    fn permission_resolved_does_not_overwrite_cancelled_tool() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "docs__echo".into(),
                ok: false,
                outcome: InvocationOutcome::Cancelled,
                summary: "MCP · docs / echo · cancelled".into(),
                preview: "cancelled".into(),
                preview_truncated: false,
                display: None,
            },
            Local::now(),
            Instant::now(),
        );
        t.permission_resolved(false);
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                status, summary, ..
            } => {
                assert_eq!(*status, ToolStatus::Failed);
                assert!(
                    !summary.contains("denied"),
                    "cancel must not be painted as deny: {summary}"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn permission_preview_then_deny_marks_denied_without_tool_started() {
        let mut t = TranscriptModel::default();
        t.set_permission_ask("edit_file", "--- a\n+++ b\n");
        t.permission_resolved(false);
        match t.entries() {
            [TranscriptEntry::Tool {
                name,
                summary,
                status: ToolStatus::Denied,
                collapsed: false,
                output,
                ..
            }] => {
                assert_eq!(name, "edit_file");
                assert_eq!(summary, "--- a");
                assert_eq!(output, "Changes not applied.");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn permission_edit_preview_cancel_keeps_expansion_without_dropping_hunks() {
        let mut t = TranscriptModel::default();
        t.set_permission_preview("edit_file", &permission_edit_preview());
        t.cancel_pending_permission();
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                name,
                summary,
                status: ToolStatus::Failed,
                collapsed: false,
                output,
                display: Some(ToolDisplayData::Edit(edit)),
                ..
            } => {
                assert_eq!(name, "edit_file");
                assert_eq!(summary, "docs/CHANGELOG.md");
                assert_eq!(output, "cancelled");
                assert!(!edit.hunks.is_empty());
                assert_eq!((edit.additions, edit.deletions), (1, 1));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn structured_permission_preview_merges_by_call_id() {
        let mut t = TranscriptModel::default();
        let preview = tools::PermissionPreview {
            requirement: Default::default(),
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: None,
            source_session_id: None,
            classifier_reason: None,
            call_id: "edit-1".into(),
            summary: "src/main.rs".into(),
            display: Some(ToolDisplayData::Edit(tools::EditDisplay {
                path: "src/main.rs".into(),
                kind: tools::EditKind::Update,
                prior_existence_unknown: false,
                hunks: vec![tools::DiffHunk {
                    header: "@@ -1 +1 @@".into(),
                    lines: vec![],
                }],
                additions: 1,
                deletions: 1,
                line_count: None,
                preview: None,
            })),
        };
        t.set_permission_preview("edit_file", &preview);
        assert!(matches!(
            &t.entries()[0],
            TranscriptEntry::Tool {
                display: Some(ToolDisplayData::Edit(_)),
                ..
            }
        ));
        t.permission_resolved(true);
        t.tool_started("edit-1", "edit_file", "src/main.rs", tools::started_display("edit_file", &serde_json::json!({"file_path":"src/main.rs","old_string":"old","new_string":"new"})));
        assert_eq!(t.entries().len(), 1);
        assert!(
            matches!(&t.entries()[0], TranscriptEntry::Tool {display:Some(ToolDisplayData::Edit(edit)),..} if !edit.hunks.is_empty())
        );
        // A duplicate reply after approval cannot reject an already running call.
        t.permission_resolved(false);
        assert!(matches!(
            &t.entries()[0],
            TranscriptEntry::Tool {
                status: ToolStatus::Running,
                ..
            }
        ));
    }

    #[test]
    fn finish_running_keeps_permission_edit_hunks_when_result_has_no_display() {
        let mut t = TranscriptModel::default();
        t.set_permission_preview(
            "edit_file",
            &tools::PermissionPreview {
                requirement: Default::default(),
                source_agent_id: None,
                execution_owner: None,
                source_agent_path: None,
                source_session_id: None,
                classifier_reason: None,
                call_id: "edit-1".into(),
                summary: "src/main.rs".into(),
                display: Some(ToolDisplayData::Edit(tools::EditDisplay {
                    path: "src/main.rs".into(),
                    kind: tools::EditKind::Update,
                    prior_existence_unknown: false,
                    hunks: vec![tools::DiffHunk {
                        header: "@@ -1 +1 @@".into(),
                        lines: vec![],
                    }],
                    additions: 1,
                    deletions: 1,
                    line_count: None,
                    preview: None,
                })),
            },
        );
        t.permission_resolved(true);
        t.tool_started(
            "edit-1",
            "edit_file",
            "src/main.rs",
            tools::started_display(
                "edit_file",
                &serde_json::json!({
                    "file_path": "src/main.rs",
                    "old_string": "old",
                    "new_string": "new"
                }),
            ),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "edit-1".into(),
                name: "edit_file".into(),
                ok: false,
                outcome: InvocationOutcome::Failed,
                summary: "old_string not found in src/main.rs".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                status: ToolStatus::Failed,
                collapsed: false,
                output,
                display: Some(ToolDisplayData::Edit(edit)),
                ..
            } => {
                assert!(
                    !edit.hunks.is_empty(),
                    "failed edit_file must keep the reviewed hunks"
                );
                assert_eq!(output, "old_string not found in src/main.rs");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn tool_started_prefers_exact_call_id_over_later_nameless_running() {
        let mut t = TranscriptModel::default();
        t.set_permission_preview(
            "edit_file",
            &tools::PermissionPreview {
                requirement: Default::default(),
                source_agent_id: None,
                execution_owner: None,
                source_agent_path: None,
                source_session_id: None,
                classifier_reason: None,
                call_id: "edit-1".into(),
                summary: "src/main.rs".into(),
                display: Some(ToolDisplayData::Edit(tools::EditDisplay {
                    path: "src/main.rs".into(),
                    kind: tools::EditKind::Update,
                    prior_existence_unknown: false,
                    hunks: vec![tools::DiffHunk {
                        header: "@@ -1 +1 @@".into(),
                        lines: vec![],
                    }],
                    additions: 1,
                    deletions: 1,
                    line_count: None,
                    preview: None,
                })),
            },
        );
        t.set_permission_ask("edit_file", "other.rs");
        t.tool_started(
            "edit-1",
            "edit_file",
            "src/main.rs",
            tools::started_display(
                "edit_file",
                &serde_json::json!({
                    "file_path": "src/main.rs",
                    "old_string": "old",
                    "new_string": "new"
                }),
            ),
        );
        assert_eq!(t.entries().len(), 2);
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                call_id: Some(id),
                display: Some(ToolDisplayData::Edit(edit)),
                ..
            } => {
                assert_eq!(id, "edit-1");
                assert!(
                    !edit.hunks.is_empty(),
                    "exact call_id must keep the permission hunks"
                );
            }
            other => panic!("first entry stolen: {other:?}"),
        }
        assert!(
            matches!(&t.entries()[1], TranscriptEntry::Tool { call_id: None, .. }),
            "later nameless running entry must not absorb ToolStarted"
        );
    }

    #[test]
    fn denying_permission_does_not_fail_another_running_call() {
        let mut t = TranscriptModel::default();
        t.set_permission_ask("edit_file", "src/main.rs");
        t.tool_started("other", "bash", "echo", None);
        t.permission_resolved(false);
        assert!(matches!(
            &t.entries()[0],
            TranscriptEntry::Tool {
                status: ToolStatus::Denied,
                ..
            }
        ));
        assert!(matches!(
            &t.entries()[1],
            TranscriptEntry::Tool {
                status: ToolStatus::Running,
                ..
            }
        ));
    }

    #[test]
    fn allow_then_same_tool_started_does_not_duplicate() {
        let mut t = TranscriptModel::default();
        t.set_permission_ask("write_file", "a.rs (1 lines)");
        t.permission_resolved(true);
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "write_file".into(),
                summary: "a.rs (1 lines)".into(),
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "write_file".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "1 lines".into(),
                preview: "wrote a.rs".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
        assert_eq!(t.entries().len(), 1);
        assert!(matches!(
            t.entries()[0],
            TranscriptEntry::Tool {
                status: ToolStatus::Ok,
                ..
            }
        ));
    }

    #[test]
    fn allow_then_user_then_same_tool_started_does_not_duplicate() {
        let mut t = TranscriptModel::default();
        t.set_permission_ask("write_file", "a.rs (1 lines)");
        t.permission_resolved(true);
        t.echo_user("queued while waiting", now());
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "write_file".into(),
                summary: "a.rs (1 lines)".into(),
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "write_file".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "1 lines".into(),
                preview: "wrote a.rs".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
        let tools: Vec<_> = t
            .entries()
            .iter()
            .filter(|e| matches!(e, TranscriptEntry::Tool { .. }))
            .collect();
        assert_eq!(
            tools.len(),
            1,
            "preview must merge across a User row: {tools:?}"
        );
        assert!(matches!(
            tools[0],
            TranscriptEntry::Tool {
                status: ToolStatus::Ok,
                ..
            }
        ));
    }

    #[test]
    fn replay_skips_system_and_maps_tools() {
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("q"),
            ConversationItem::assistant(
                "ans",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "list_dir".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", "ok files"),
            ConversationItem::system_reminder("nudge"),
        ];
        let mut t = TranscriptModel::default();
        t.replace_items(&items);
        assert!(t
            .entries()
            .iter()
            .all(|e| !matches!(e, TranscriptEntry::System { .. })));
        assert!(matches!(t.entries()[0], TranscriptEntry::User { .. }));
        assert!(matches!(t.entries()[1], TranscriptEntry::Assistant { .. }));
        assert!(matches!(
            &t.entries()[2],
            TranscriptEntry::Tool {
                call_id: Some(call_id),
                output,
                status: ToolStatus::Ok,
                ..
            } if call_id == "c1" && output == "ok files"
        ));
    }

    #[test]
    fn legacy_user_rejection_replays_as_denied() {
        let items = vec![
            ConversationItem::assistant(
                "checking",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"git status"}"#.into(),
                }],
            ),
            ConversationItem::tool_result("c1", "User rejected the execution for tool `bash`"),
        ];
        let mut t = TranscriptModel::default();
        t.replace_items(&items);
        assert!(matches!(
            t.entries()
                .iter()
                .find(|e| matches!(e, TranscriptEntry::Tool { .. })),
            Some(TranscriptEntry::Tool {
                status: ToolStatus::Denied,
                ..
            })
        ));
    }

    #[test]
    fn empty_assistant_still_replays_tools() {
        let items = vec![
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "list_dir".into(),
                    arguments: r#"{"file_path":"."}"#.into(),
                }],
            ),
            ConversationItem::tool_result("c1", "permission denied: no"),
        ];
        let mut t = TranscriptModel::default();
        t.replace_items(&items);
        assert!(t
            .entries()
            .iter()
            .all(|e| !matches!(e, TranscriptEntry::Assistant { .. })));
        assert!(matches!(
            t.entries()[0],
            TranscriptEntry::Tool {
                status: ToolStatus::Failed,
                ..
            }
        ));
    }

    #[test]
    fn queued_user_does_not_reset_worked_clock() {
        let mut t = TranscriptModel::default();
        let start = std::time::Instant::now() - std::time::Duration::from_millis(80);
        t.begin_turn(start);
        t.echo_user("first", now());
        t.echo_user("queued", now());
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "x".into(),
                },
            },
            now(),
            std::time::Instant::now(),
        );
        match t
            .entries()
            .iter()
            .find(|e| matches!(e, TranscriptEntry::Worked { .. }))
        {
            Some(TranscriptEntry::Worked { duration, .. }) => {
                assert!(*duration >= std::time::Duration::from_millis(50));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn reasoning_delta_inserts_live_thought_then_text_closes_it() {
        let mut t = TranscriptModel::default();
        let start = Instant::now();
        t.apply_event(
            &SessionEvent::ReasoningDelta { text: "sec".into() },
            now(),
            start,
        );
        t.apply_event(
            &SessionEvent::ReasoningDelta { text: "ret".into() },
            now(),
            start,
        );
        match &t.entries()[0] {
            TranscriptEntry::Thought {
                text,
                live: true,
                duration: None,
                collapsed: true,
                ..
            } => {
                assert_eq!(text.as_deref(), Some("secret"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(t.entries().len(), 1);
        assert_eq!(render_entry(&t.entries()[0], 80), ["◆ Thinking…"]);

        let later = start + Duration::from_millis(3200);
        t.apply_event(&SessionEvent::TextDelta { text: "hi".into() }, now(), later);
        match &t.entries()[0] {
            TranscriptEntry::Thought {
                text,
                live: false,
                duration: Some(d),
                collapsed: true,
                ..
            } => {
                assert_eq!(*d, Duration::from_millis(3200));
                assert_eq!(text.as_deref(), Some("secret"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(render_entry(&t.entries()[0], 80), ["◆ Thought for 3s"]);
        match &t.entries()[1] {
            TranscriptEntry::Assistant { text, .. } => assert_eq!(text, "hi"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn replay_reasoning_text_none_and_empty_are_unavailable() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[
            reasoning_item(Some("visible thought")),
            reasoning_item(None),
            reasoning_item(Some("")),
        ]);
        assert_eq!(t.entries().len(), 3);

        match &t.entries()[0] {
            TranscriptEntry::Thought {
                text,
                live: false,
                duration: None,
                collapsed: true,
                ..
            } => assert_eq!(text.as_deref(), Some("visible thought")),
            other => panic!("{other:?}"),
        }
        match &t.entries()[1] {
            TranscriptEntry::Thought {
                text: None,
                live: false,
                duration: None,
                collapsed: true,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
        match &t.entries()[2] {
            TranscriptEntry::Thought {
                text: None,
                live: false,
                duration: None,
                collapsed: true,
                ..
            } => {}
            other => panic!("{other:?}"),
        }

        let mut timed = reasoning_item(Some("visible thought"));
        if let ConversationItem::Reasoning(reasoning) = &mut timed {
            reasoning.duration_ms = Some(3200);
        }
        let mut replay = TranscriptModel::default();
        replay.replace_items(&[timed]);
        match &replay.entries()[0] {
            TranscriptEntry::Thought {
                duration: Some(d),
                live: false,
                ..
            } => assert_eq!(*d, Duration::from_millis(3200)),
            other => panic!("{other:?}"),
        }
        assert_eq!(render_entry(&replay.entries()[0], 80), ["◆ Thought for 3s"]);

        let empty_id = entry_id(&t.entries()[1]);
        t.toggle_collapsed(empty_id);
        assert_eq!(
            render_entry(&t.entries()[1], 80),
            ["◆ Thought", "│", "│ Thought details unavailable"]
        );
    }

    fn apply_prepared(t: &mut TranscriptModel, call_id: &str, name: &str, summary: &str) {
        t.apply_event(
            &SessionEvent::ToolCallPrepared {
                call_id: call_id.into(),
                name: name.into(),
                summary: summary.into(),
                display: None,
            },
            now(),
            tick(),
        );
    }

    fn apply_finished(
        t: &mut TranscriptModel,
        call_id: &str,
        name: &str,
        ok: bool,
        outcome: InvocationOutcome,
        summary: &str,
        preview: &str,
    ) {
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: call_id.into(),
                name: name.into(),
                ok,
                outcome,
                summary: summary.into(),
                preview: preview.into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
    }

    fn bash_permission_preview(call_id: &str, summary: &str) -> tools::PermissionPreview {
        tools::PermissionPreview {
            requirement: Default::default(),
            source_agent_id: None,
            execution_owner: None,
            source_agent_path: None,
            source_session_id: None,
            classifier_reason: None,
            call_id: call_id.into(),
            summary: summary.into(),
            display: Some(ToolDisplayData::Execute(ExecuteDisplay {
                command: summary.into(),
                task_id: None,
                terminal_id: None,
            })),
        }
    }

    fn only_tool(t: &TranscriptModel) -> &TranscriptEntry {
        match t.entries() {
            [entry @ TranscriptEntry::Tool { .. }] => entry,
            other => panic!("expected one tool card, got {other:?}"),
        }
    }

    #[test]
    fn prepared_then_permission_preview_is_one_card() {
        let mut t = TranscriptModel::default();
        apply_prepared(&mut t, "c1", "bash", "echo hi");
        let id = only_tool(&t).id();
        t.set_permission_preview("bash", &bash_permission_preview("c1", "echo hi"));
        match only_tool(&t) {
            TranscriptEntry::Tool {
                id: card_id,
                call_id: Some(call_id),
                name,
                summary,
                status: ToolStatus::AwaitingApproval,
                display: Some(ToolDisplayData::Execute(display)),
                ..
            } => {
                assert_eq!(*card_id, id);
                assert_eq!(call_id, "c1");
                assert_eq!(name, "bash");
                assert_eq!(summary, "echo hi");
                assert_eq!(display.command, "echo hi");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn legacy_bash_ask_without_prepared_is_one_card() {
        let mut t = TranscriptModel::default();
        t.set_permission_ask("bash", "echo hi");
        match only_tool(&t) {
            TranscriptEntry::Tool {
                call_id: None,
                name,
                summary,
                status: ToolStatus::AwaitingApproval,
                ..
            } => {
                assert_eq!(name, "bash");
                assert_eq!(summary, "echo hi");
            }
            other => panic!("{other:?}"),
        }
        t.permission_resolved(false);
        match only_tool(&t) {
            TranscriptEntry::Tool {
                call_id: None,
                status: ToolStatus::Denied,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn reject_updates_original_prepared_entry() {
        let mut t = TranscriptModel::default();
        apply_prepared(&mut t, "edit-1", "edit_file", "src/main.rs");
        let id = only_tool(&t).id();
        t.set_permission_preview("edit_file", &permission_edit_preview());
        t.permission_resolved(false);
        match only_tool(&t) {
            TranscriptEntry::Tool {
                id: card_id,
                call_id: Some(call_id),
                status: ToolStatus::Denied,
                display: Some(ToolDisplayData::Edit(edit)),
                ..
            } => {
                assert_eq!(*card_id, id);
                assert_eq!(call_id, "edit-1");
                assert!(!edit.hunks.is_empty());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn prepared_started_and_finished_upsert_the_same_card() {
        let mut t = TranscriptModel::default();
        apply_prepared(&mut t, "c1", "bash", "echo hi");
        let id = only_tool(&t).id();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "echo hi".into(),
                display: Some(ToolDisplayData::Execute(ExecuteDisplay {
                    command: "echo hi".into(),
                    task_id: None,
                    terminal_id: None,
                })),
            },
            now(),
            tick(),
        );
        apply_finished(
            &mut t,
            "c1",
            "bash",
            true,
            InvocationOutcome::Succeeded,
            "exit 0",
            "hi",
        );
        match only_tool(&t) {
            TranscriptEntry::Tool {
                id: card_id,
                call_id: Some(call_id),
                status: ToolStatus::Ok,
                output,
                ..
            } => {
                assert_eq!(*card_id, id);
                assert_eq!(call_id, "c1");
                assert_eq!(output, "hi");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn tool_finished_without_started_creates_terminal_card() {
        let mut t = TranscriptModel::default();
        apply_finished(
            &mut t,
            "missing",
            "bash",
            true,
            InvocationOutcome::Succeeded,
            "exit 0",
            "done",
        );
        match only_tool(&t) {
            TranscriptEntry::Tool {
                call_id: Some(call_id),
                name,
                summary,
                output,
                status: ToolStatus::Ok,
                ..
            } => {
                assert_eq!(call_id, "missing");
                assert_eq!(name, "bash");
                assert_eq!(summary, "exit 0");
                assert_eq!(output, "done");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn duplicate_finished_keeps_one_terminal_card() {
        let mut t = TranscriptModel::default();
        apply_prepared(&mut t, "c1", "bash", "echo hi");
        apply_finished(
            &mut t,
            "c1",
            "bash",
            false,
            InvocationOutcome::Failed,
            "exit 1",
            "err",
        );
        let id = only_tool(&t).id();
        apply_finished(
            &mut t,
            "c1",
            "bash",
            true,
            InvocationOutcome::Succeeded,
            "exit 0",
            "later",
        );
        match only_tool(&t) {
            TranscriptEntry::Tool {
                id: card_id,
                status: ToolStatus::Ok,
                output,
                ..
            } => {
                assert_eq!(*card_id, id);
                assert_eq!(output, "later");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn late_phase_started_and_output_after_finished_do_not_revert_to_running() {
        let mut t = TranscriptModel::default();
        apply_finished(
            &mut t,
            "c1",
            "bash",
            false,
            InvocationOutcome::Denied,
            "denied",
            "no",
        );
        let id = only_tool(&t).id();
        t.apply_event(
            &SessionEvent::ToolPhaseChanged {
                call_id: "c1".into(),
                phase: protocol::InvocationPhase::Running,
            },
            now(),
            tick(),
        );
        apply_prepared(&mut t, "c1", "bash", "echo hi");
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "echo hi".into(),
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "tail".into(),
            },
            now(),
            tick(),
        );
        match only_tool(&t) {
            TranscriptEntry::Tool {
                id: card_id,
                status: ToolStatus::Denied,
                output,
                ..
            } => {
                assert_eq!(*card_id, id);
                assert!(output.contains("tail"), "{output}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn live_card_status_prefers_outcome_over_ok() {
        let mut t = TranscriptModel::default();
        apply_finished(
            &mut t,
            "c1",
            "bash",
            true,
            InvocationOutcome::Denied,
            "denied",
            "no",
        );
        assert!(matches!(
            only_tool(&t),
            TranscriptEntry::Tool {
                status: ToolStatus::Denied,
                ..
            }
        ));

        let mut t = TranscriptModel::default();
        apply_finished(
            &mut t,
            "c1",
            "bash",
            false,
            InvocationOutcome::Succeeded,
            "exit 0",
            "ok",
        );
        assert!(matches!(
            only_tool(&t),
            TranscriptEntry::Tool {
                status: ToolStatus::Ok,
                ..
            }
        ));
    }

    #[test]
    fn replay_prefers_outcome_and_falls_back_to_ok() {
        for (outcome, ok, expected) in [
            (Some("denied"), Some(true), ToolStatus::Denied),
            (Some("succeeded"), Some(false), ToolStatus::Ok),
            (None, Some(false), ToolStatus::Failed),
            (None, Some(true), ToolStatus::Ok),
        ] {
            let mut result = serde_json::json!({
                "type": "tool_result",
                "tool_call_id": "c1",
                "content": "permission denied is a message in this file",
                "ok": ok,
            });
            if let Some(outcome) = outcome {
                result["outcome"] = serde_json::json!(outcome);
            }
            let result = serde_json::from_value(result).unwrap();
            let mut t = TranscriptModel::default();
            t.replace_items(&[
                ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "c1".into(),
                        name: "bash".into(),
                        arguments: r#"{"command":"echo"}"#.into(),
                    }],
                ),
                result,
            ]);
            assert!(
                matches!(
                    &t.entries()[0],
                    TranscriptEntry::Tool { status, .. } if *status == expected
                ),
                "outcome={outcome:?} ok={ok:?}"
            );
        }
    }

    #[test]
    fn worked_and_thought_copy() {
        assert_eq!(format_worked(Duration::from_secs(3)), "3s");
        assert_eq!(format_worked(Duration::from_secs(59)), "59s");
        assert_eq!(format_worked(Duration::from_secs(88)), "1m 28s");
        assert_eq!(format_thought(Duration::from_millis(800)), "<1s");
        assert_eq!(format_thought(Duration::from_secs(2)), "2s");
        assert_eq!(format_thought(Duration::from_millis(3200)), "3s");
    }

    #[test]
    fn subsecond_turn_does_not_render_worked_zero() {
        assert_eq!(format_worked(Duration::from_millis(800)), "<1s");
        assert_eq!(format_worked(Duration::from_millis(80)), "<1s");

        let mut t = TranscriptModel::default();
        let start = Instant::now() - Duration::from_millis(800);
        t.begin_turn(start);
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "x".into(),
                },
            },
            now(),
            Instant::now(),
        );
        match t
            .entries()
            .iter()
            .find(|e| matches!(e, TranscriptEntry::Worked { .. }))
        {
            Some(TranscriptEntry::Worked { duration, .. }) => {
                assert!(*duration >= Duration::from_millis(700));
                let text = format_worked(*duration);
                assert_ne!(
                    text, "0s",
                    "sub-second work must not collapse to 0s ({duration:?})"
                );
                assert!(text.ends_with('s'), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn turn_ended_copies_error_skips_row_and_ignores_usage() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: TurnOutcome::StationarityEnded,
            },
            now(),
            tick(),
        );
        assert!(t.entries().iter().any(|e| matches!(
            e,
            TranscriptEntry::System { text, kind: SystemKind::Info, .. }
                if text == "stopped after repeated identical tool calls. Try a narrower prompt or specify a different approach."
        )));

        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: TurnOutcome::MaxTurnsReached { limit: 3 },
            },
            now(),
            tick(),
        );
        assert!(t.entries().iter().any(
            |e| matches!(e, TranscriptEntry::System { text, .. } if text == "max turns reached (3). Split the task or increase --max-turns.")
        ));

        let mut t = TranscriptModel::default();
        t.begin_turn(tick());
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: TurnOutcome::Error {
                    message: "nope".into(),
                },
            },
            now(),
            tick(),
        );
        assert!(t.entries().is_empty());

        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::Error {
                message: "boom".into(),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::System {
                text,
                kind: SystemKind::Error,
                ..
            } => assert_eq!(text, "boom"),
            other => panic!("{other:?}"),
        }

        let mut t = TranscriptModel::default();
        t.apply_event(
            &shell::CacheUsageSnapshot::default().event(9),
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::PromptQueueState {
                running_prompt_id: None,
                running_key: None,
                queued: vec![],
            },
            now(),
            tick(),
        );
        assert!(t.entries().is_empty());
    }

    #[test]
    fn compaction_completed_adds_elapsed_and_token_summary() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::CompactionCompleted {
                elapsed: Duration::from_secs(42),
                before_tokens: 249_200,
                after_tokens: 12_600,
            },
            now(),
            tick(),
        );

        assert!(matches!(
            t.entries(),
            [TranscriptEntry::System {
                text,
                kind: SystemKind::Info,
                ..
            }] if text == "◇ Compacted · 249.2k → 12.6k tokens · 42s"
        ));
    }

    #[test]
    fn empty_outcome_adds_worked_missing_clock_does_not() {
        let mut t = TranscriptModel::default();
        t.begin_turn(tick());
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: TurnOutcome::Empty,
            },
            now(),
            tick(),
        );
        assert!(t
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Worked { .. })));

        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "x".into(),
                },
            },
            now(),
            tick(),
        );
        assert!(!t
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Worked { .. })));
    }

    #[test]
    fn replay_failed_without_result_and_interrupted() {
        let items = vec![
            ConversationItem::assistant(
                "a",
                vec![
                    protocol::ToolCall {
                        id: "m".into(),
                        name: "bash".into(),
                        arguments: "{}".into(),
                    },
                    protocol::ToolCall {
                        id: "i".into(),
                        name: "bash".into(),
                        arguments: "{}".into(),
                    },
                ],
            ),
            ConversationItem::tool_result("i", "interrupted"),
        ];
        let mut t = TranscriptModel::default();
        t.replace_items(&items);
        match &t.entries()[1] {
            TranscriptEntry::Tool {
                status: ToolStatus::Failed,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
        match &t.entries()[2] {
            TranscriptEntry::Tool {
                status: ToolStatus::Failed,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn replay_flattens_and_truncates_tool_summary() {
        let long = format!("{{\"x\":\"{}\"}}", "a".repeat(200));
        let items = vec![
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "write_file".into(),
                    arguments: "{\n  \"file_path\": \".\"\n}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", "ok"),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c2".into(),
                    name: "bash".into(),
                    arguments: long,
                }],
            ),
            ConversationItem::tool_result("c2", "ok"),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c3".into(),
                    name: "bash".into(),
                    arguments: "not-json".into(),
                }],
            ),
            ConversationItem::tool_result("c3", "ok"),
        ];
        let mut t = TranscriptModel::default();
        t.replace_items(&items);
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                summary,
                status: ToolStatus::Ok,
                ..
            } => {
                assert_eq!(summary, ". (0 lines)");
                assert!(!summary.contains('\n'));
            }
            other => panic!("{other:?}"),
        }
        match &t.entries()[1] {
            TranscriptEntry::Tool { summary, .. } => {
                assert!(unicode_width::UnicodeWidthStr::width(summary.as_str()) <= 80);
                assert!(!summary.is_empty());
            }
            other => panic!("{other:?}"),
        }
        match &t.entries()[2] {
            TranscriptEntry::Tool { summary, .. } => assert_eq!(summary, ""),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn settings_run_edit_collapsed_applies_to_new_and_replay_only() {
        let mut live = TranscriptModel::default();
        start_named_tool(&mut live, "bash-open", "bash");
        live.set_run_edit_cards(RunEditCards::Collapsed);
        assert!(matches!(
            &live.entries()[0],
            TranscriptEntry::Tool { name, collapsed: false, .. } if name == "bash"
        ));
        start_named_tool(&mut live, "bash-new", "bash");
        start_named_tool(&mut live, "edit-new", "edit_file");
        start_named_tool(&mut live, "write-new", "write_file");
        start_named_tool(&mut live, "read-new", "read_file");
        assert!(tool_collapsed(&live, "bash-new"));
        assert!(tool_collapsed(&live, "edit-new"));
        assert!(tool_collapsed(&live, "write-new"));
        assert!(tool_collapsed(&live, "read-new"));
        assert!(!tool_collapsed(&live, "bash-open"));

        let mut replay = TranscriptModel::default();
        replay.set_run_edit_cards(RunEditCards::Collapsed);
        replay.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "replay-bash".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("replay-bash", "ok"),
        ]);
        assert!(tool_collapsed(&replay, "replay-bash"));
    }

    #[test]
    fn bash_running_and_replay_tools_default_expanded() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
                display: None,
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                collapsed: false,
                output_base_offset: 0,
                status: ToolStatus::Running,
                ..
            } => {}
            other => panic!("{other:?}"),
        }

        let mut replay = TranscriptModel::default();
        replay.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", "ok files"),
        ]);
        match &replay.entries()[0] {
            TranscriptEntry::Tool {
                collapsed: false,
                status: ToolStatus::Ok,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn readonly_tools_default_collapsed() {
        for name in ["read_file", "list_dir", "grep"] {
            let mut live = TranscriptModel::default();
            live.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: "live".into(),
                    name: name.into(),
                    summary: "summary".into(),
                    display: None,
                },
                now(),
                tick(),
            );
            assert!(
                matches!(
                    live.entries()[0],
                    TranscriptEntry::Tool {
                        collapsed: true,
                        ..
                    }
                ),
                "live {name} should be collapsed"
            );

            let mut replay = TranscriptModel::default();
            replay.replace_items(&[
                ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "replay".into(),
                        name: name.into(),
                        arguments: "{}".into(),
                    }],
                ),
                ConversationItem::tool_result("replay", "ok"),
            ]);
            assert!(
                matches!(
                    replay.entries()[0],
                    TranscriptEntry::Tool {
                        collapsed: true,
                        ..
                    }
                ),
                "replayed {name} should be collapsed"
            );
        }
    }

    #[test]
    fn activity_defaults_cover_live_tools() {
        for (name, expected) in [
            ("bash", false),
            ("write_file", true),
            ("edit_file", false),
            ("read_file", true),
            ("list_dir", true),
            ("grep", true),
        ] {
            let mut model = TranscriptModel::default();
            model.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: "c".into(),
                    name: name.into(),
                    summary: "example".into(),
                    display: None,
                },
                now(),
                tick(),
            );
            assert!(matches!(
                &model.entries()[0],
                TranscriptEntry::Tool { collapsed, .. } if *collapsed == expected
            ));
        }
    }

    #[test]
    fn activity_defaults_cover_replayed_tools() {
        for (name, expected) in [
            ("bash", false),
            ("write_file", true),
            ("edit_file", false),
            ("read_file", true),
            ("list_dir", true),
            ("grep", true),
        ] {
            let mut model = TranscriptModel::default();
            model.replace_items(&[
                ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "c".into(),
                        name: name.into(),
                        arguments: "{}".into(),
                    }],
                ),
                ConversationItem::tool_result("c", "ok"),
            ]);
            assert!(
                matches!(
                    &model.entries()[0],
                    TranscriptEntry::Tool { collapsed, .. } if *collapsed == expected
                ),
                "replayed {name}"
            );
        }
    }

    #[test]
    fn activity_denied_edit_keeps_expansion() {
        let mut model = TranscriptModel::default();
        model.set_permission_preview("edit_file", &permission_edit_preview());
        let id = model.entries()[0].id();
        model.set_collapsed(id, false);
        model.permission_resolved(false);
        assert!(matches!(
            model.entry(id),
            Some(TranscriptEntry::Tool {
                collapsed: false,
                status: ToolStatus::Denied,
                ..
            })
        ));
    }

    #[test]
    fn activity_user_collapse_survives_output_and_failed_finish() {
        for want_collapsed in [false, true] {
            for name in [
                "bash",
                "write_file",
                "edit_file",
                "read_file",
                "list_dir",
                "grep",
            ] {
                let mut model = TranscriptModel::default();
                model.apply_event(
                    &SessionEvent::ToolStarted {
                        call_id: "c".into(),
                        name: name.into(),
                        summary: "example".into(),
                        display: None,
                    },
                    now(),
                    tick(),
                );
                let id = model.entries()[0].id();
                model.set_collapsed(id, want_collapsed);
                model.apply_event(
                    &SessionEvent::ToolOutputDelta {
                        call_id: "c".into(),
                        name: name.into(),
                        text: "chunk".into(),
                    },
                    now(),
                    tick(),
                );
                assert!(
                    matches!(
                        model.entry(id),
                        Some(TranscriptEntry::Tool { collapsed, .. }) if *collapsed == want_collapsed
                    ),
                    "{name} collapsed={want_collapsed} after output"
                );
                model.apply_event(
                    &SessionEvent::ToolFinished {
                        call_id: "c".into(),
                        name: name.into(),
                        ok: false,
                        outcome: InvocationOutcome::Failed,
                        summary: "failed".into(),
                        preview: "err".into(),
                        preview_truncated: false,
                        display: None,
                    },
                    now(),
                    tick(),
                );
                assert!(
                    matches!(
                        model.entry(id),
                        Some(TranscriptEntry::Tool {
                            collapsed,
                            status: ToolStatus::Failed,
                            ..
                        }) if *collapsed == want_collapsed
                    ),
                    "{name} collapsed={want_collapsed} after failed finish"
                );
            }
        }
    }

    #[test]
    fn replayed_list_restores_direct_entry_count() {
        for (content, expected) in [
            ("- ./", ". (0 entries)"),
            ("- ./\n  - a.rs\n  - src/\n    - nested.rs", ". (2 entries)"),
            (
                "- ./\n  - src/\n    [400 files in subtree: 400 *.rs]",
                ". (1 entry)",
            ),
            (
                "- ./\n  - a.rs\n    ...\n\nNote: this directory is too large to list fully. Try list_dir on a narrower path, or use grep / bash.",
                ". (at least 1 entry)",
            ),
            (
                "- ./\n  - not all files may be shown.txt",
                ". (1 entry)",
            ),
        ] {
            let mut replay = TranscriptModel::default();
            replay.replace_items(&[
                ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "list".into(),
                        name: "list_dir".into(),
                        arguments: r#"{"file_path":"."}"#.into(),
                    }],
                ),
                ConversationItem::tool_result("list", content),
            ]);

            assert!(matches!(
                &replay.entries()[0],
                TranscriptEntry::Tool { summary, .. } if summary == expected
            ));
        }
    }

    #[test]
    fn completed_search_appends_match_count_to_summary() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "grep".into(),
                summary: r#""fn rgb" in src/tui"#.into(),
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "grep".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "3 matches".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );

        match &t.entries()[0] {
            TranscriptEntry::Tool { summary, .. } => {
                assert_eq!(summary, r#""fn rgb" in src/tui (3 matches)"#)
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn finish_keeps_user_fold_and_output_base_offset() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
                display: None,
            },
            now(),
            tick(),
        );
        let emoji = "👨‍👩‍👧‍👦";
        let prefix = "x".repeat(50);
        let suffix = "y".repeat(TOOL_OUTPUT_BYTES - 10);
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: format!("{prefix}{emoji}{suffix}"),
            },
            now(),
            tick(),
        );

        let (id, offset_before) = match &t.entries()[0] {
            TranscriptEntry::Tool {
                id,
                output,
                output_base_offset,
                output_truncated: true,
                collapsed: false,
                ..
            } => {
                assert!(
                    output.chars().all(|c| c == 'y'),
                    "eviction must land on a grapheme boundary, got {output:?}"
                );
                assert_eq!(
                    *output_base_offset,
                    (prefix.len() + emoji.len()) as u64,
                    "output_base_offset should count the evicted normalized prefix"
                );
                (*id, *output_base_offset)
            }
            other => panic!("{other:?}"),
        };

        let revision = t.content_revision();
        t.set_collapsed(id, true);
        assert_eq!(t.content_revision(), revision);

        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "exit 0".into(),
                preview: "final output".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                collapsed: true,
                output_base_offset,
                status: ToolStatus::Ok,
                ..
            } => {
                assert_eq!(*output_base_offset, offset_before);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(render_entry(&t.entries()[0], 80).len(), 1);
    }

    #[test]
    fn concurrent_same_name_tools_finish_by_call_id_without_clobbering_fold() {
        let mut t = TranscriptModel::default();
        for (call_id, summary) in [("c1", "first"), ("c2", "second")] {
            t.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: call_id.into(),
                    name: "bash".into(),
                    summary: summary.into(),
                    display: None,
                },
                now(),
                tick(),
            );
        }
        let first_id = entry_id(&t.entries()[0]);
        t.set_collapsed(first_id, true);

        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c2".into(),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "second".into(),
                preview: "second body".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: false,
                outcome: InvocationOutcome::Failed,
                summary: "first".into(),
                preview: "first body".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );

        match &t.entries()[0] {
            TranscriptEntry::Tool {
                call_id: Some(call_id),
                collapsed: true,
                status: ToolStatus::Failed,
                output,
                ..
            } => {
                assert_eq!(call_id, "c1");
                assert_eq!(output, "first body");
            }
            other => panic!("{other:?}"),
        }
        match &t.entries()[1] {
            TranscriptEntry::Tool {
                call_id: Some(call_id),
                collapsed: false,
                status: ToolStatus::Ok,
                output,
                ..
            } => {
                assert_eq!(call_id, "c2");
                assert_eq!(output, "second body");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn finish_thought_does_not_overwrite_user_collapsed() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "plan".into(),
            },
            now(),
            tick(),
        );
        let id = entry_id(&t.entries()[0]);
        t.toggle_collapsed(id);
        match &t.entries()[0] {
            TranscriptEntry::Thought {
                collapsed: false, ..
            } => {}
            other => panic!("{other:?}"),
        }
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "done".into(),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Thought {
                live: false,
                collapsed: false,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
        let lines = render_entry(&t.entries()[0], 80);
        assert!(lines.iter().any(|line| line.contains("plan")));
    }

    #[test]
    fn replace_items_ignores_environment_context() {
        let mut t = TranscriptModel::default();
        let env = ConversationItem::user(format!(
            "{}\n<cwd>/repo</cwd>\n{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        ));
        t.replace_items(&[
            ConversationItem::system("sys"),
            env,
            ConversationItem::user("real prompt"),
            ConversationItem::assistant("ok", vec![]),
        ]);
        assert_eq!(t.entries().len(), 2);
        assert!(
            matches!(&t.entries()[0], TranscriptEntry::User { text, .. } if text == "real prompt")
        );
        assert!(matches!(
            &t.entries()[1],
            TranscriptEntry::Assistant { text, .. } if text == "ok"
        ));
        let dumped = format!("{:?}", t.entries());
        assert!(!dumped.contains("<environment_context>"));
        assert!(!dumped.contains("<cwd>"));
    }

    #[test]
    fn replace_items_ignores_session_meta() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[
            ConversationItem::system("sys"),
            ConversationItem::user("hi"),
            ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("Fix picker wrap".into()),
                manual: true,
                creation_source: None,
            }),
            ConversationItem::assistant("ok", vec![]),
        ]);
        assert_eq!(t.entries().len(), 2);
        assert!(matches!(&t.entries()[0], TranscriptEntry::User { text, .. } if text == "hi"));
        assert!(matches!(
            &t.entries()[1],
            TranscriptEntry::Assistant { text, .. } if text == "ok"
        ));
        let dumped = format!("{:?}", t.entries());
        assert!(!dumped.contains("Fix picker wrap"));
    }

    #[test]
    fn replace_items_does_not_reuse_ids_and_revision_is_monotonic() {
        let mut t = TranscriptModel::default();
        t.echo_user("first", now());
        let old_id = entry_id(&t.entries()[0]);
        let after_echo = t.content_revision();
        assert!(after_echo > 0);

        t.replace_items(&[ConversationItem::user("second")]);
        let new_id = entry_id(&t.entries()[0]);
        assert_ne!(old_id, new_id);
        assert!(t.entry(old_id).is_none());
        assert_eq!(t.entry_index(new_id), Some(0));
        let after_replace = t.content_revision();
        assert!(after_replace > after_echo);

        t.replace_items(&[ConversationItem::user("third")]);
        let newer_id = entry_id(&t.entries()[0]);
        assert_ne!(newer_id, new_id);
        assert_ne!(newer_id, old_id);
        assert!(t.content_revision() > after_replace);
    }

    #[test]
    fn fold_lookups_do_not_bump_revision() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ReasoningDelta { text: "hmm".into() },
            now(),
            tick(),
        );
        let revision = t.content_revision();
        let ids = t.interactive_ids();
        assert_eq!(ids.len(), 2);
        assert_eq!(t.content_revision(), revision);
        assert!(t.entry(ids[0]).is_some());
        assert_eq!(t.entry_index(ids[0]), Some(0));
        assert_eq!(t.entry_index(ids[1]), Some(1));

        t.set_collapsed(ids[0], true);
        t.toggle_collapsed(ids[1]);
        t.set_collapsed(EntryId(u64::MAX), true);
        t.toggle_collapsed(EntryId(u64::MAX));
        assert_eq!(t.content_revision(), revision);

        t.apply_event(&SessionEvent::TextDelta { text: "A".into() }, now(), tick());
        let after_text = t.content_revision();
        assert!(after_text > revision);
        t.apply_event(&SessionEvent::TextDelta { text: "B".into() }, now(), tick());
        assert!(t.content_revision() > after_text);
    }

    #[test]
    fn finish_replaces_partial_stream_with_authoritative_truncated_preview() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "build".into(),
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "partial prefix\n".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "exit 0".into(),
                preview: "authoritative tail\n".into(),
                preview_truncated: true,
                display: None,
            },
            now(),
            tick(),
        );

        let (output, truncated) = match &t.entries()[0] {
            TranscriptEntry::Tool {
                output,
                output_truncated,
                ..
            } => (output.as_str(), *output_truncated),
            other => panic!("{other:?}"),
        };
        assert_eq!(output, "authoritative tail\n");
        assert!(truncated);
    }

    #[test]
    fn tool_display_keeps_finished_execute_data() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "printf hello".into(),
                display: Some(ToolDisplayData::Execute(ExecuteDisplay {
                    command: "printf hello".into(),
                    task_id: None,
                    terminal_id: None,
                })),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "exit 0".into(),
                preview: "hello".into(),
                preview_truncated: false,
                display: Some(ToolDisplayData::Execute(ExecuteDisplay {
                    command: "printf hello".into(),
                    task_id: Some("task-1".into()),
                    terminal_id: None,
                })),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                display: Some(ToolDisplayData::Execute(display)),
                ..
            } => {
                assert_eq!(display.command, "printf hello");
                assert_eq!(display.task_id.as_deref(), Some("task-1"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn tool_display_keeps_started_when_finished_is_none() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "bash".into(),
                summary: "printf hello".into(),
                display: Some(ToolDisplayData::Execute(ExecuteDisplay {
                    command: "printf hello".into(),
                    task_id: None,
                    terminal_id: None,
                })),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "bash".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "exit 0".into(),
                preview: "hello".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                display: Some(ToolDisplayData::Execute(display)),
                ..
            } => {
                assert_eq!(display.command, "printf hello");
                assert!(display.task_id.is_none());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn tool_display_replace_items_restores_persisted_snapshot() {
        let mut t = TranscriptModel::default();
        let result: ConversationItem = serde_json::from_value(serde_json::json!({
            "type": "tool_result",
            "tool_call_id": "c1",
            "content": "Updated /workspace/docs/progress.md",
            "display": {
                "type": "edit",
                "data": {
                    "path": "/workspace/docs/progress.md",
                    "kind": "update",
                    "hunks": [{
                        "header": "@@ -1 +1 @@",
                        "lines": [
                            { "old_line": 1, "new_line": null, "kind": "delete", "text": "old" },
                            { "old_line": null, "new_line": 1, "kind": "insert", "text": "new" }
                        ]
                    }],
                    "additions": 1,
                    "deletions": 1,
                    "line_count": null,
                    "preview": null
                }
            }
        }))
        .unwrap();
        t.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "edit_file".into(),
                    arguments: r#"{"file_path":"/workspace/docs/progress.md","old_string":"old","new_string":"new"}"#.into(),
                }],
            ),
            result,
        ]);
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                display: Some(ToolDisplayData::Edit(display)),
                ..
            } => {
                assert_eq!(display.path, "/workspace/docs/progress.md");
                assert_eq!(display.additions, 1);
                assert_eq!(display.deletions, 1);
                assert_eq!(display.hunks.len(), 1);
            }
            other => panic!("{other:?}"),
        }
        let text = crate::tui::render::render_entry(&t.entries()[0], 80).join("\n");
        assert!(text.contains("old") && text.contains("new"), "{text}");
    }

    #[test]
    fn replayed_legacy_edit_uses_path_instead_of_argument_json() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "edit_file".into(),
                    arguments: r#"{"file_path":"/workspace/docs/progress.md","old_string":"old","new_string":"new"}"#.into(),
                }],
            ),
            ConversationItem::tool_result("c1", "Updated /workspace/docs/progress.md"),
        ]);

        match &t.entries()[0] {
            TranscriptEntry::Tool { summary, .. } => {
                assert_eq!(summary, "/workspace/docs/progress.md")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn replayed_legacy_read_keeps_its_result_body() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"file_path":"src/main.rs"}"#.into(),
                }],
            ),
            ConversationItem::tool_result("c1", "1|fn main() {}"),
        ]);
        let id = t
            .entries()
            .iter()
            .find_map(|entry| match entry {
                TranscriptEntry::Tool { id, .. } => Some(*id),
                _ => None,
            })
            .expect("tool");
        t.set_collapsed(id, false);

        let mut cache = crate::tui::scrollback::ScrollbackCache::new();
        cache.sync(&t, 80);
        let text = cache
            .visible_painted(0, 100)
            .iter()
            .map(|line| line.visual_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("fn main() {}"), "{text}");
    }

    #[test]
    fn replay_respects_persisted_status_instead_of_output_words() {
        for (ok, content) in [
            (false, "old_string not found in a.rs"),
            (true, "permission denied is a message in this file"),
        ] {
            let result = serde_json::from_value(serde_json::json!({
                "type": "tool_result", "tool_call_id": "c1", "content": content, "ok": ok
            }))
            .unwrap();
            let mut t = TranscriptModel::default();
            t.replace_items(&[
                ConversationItem::assistant(
                    "",
                    vec![protocol::ToolCall {
                        id: "c1".into(),
                        name: "edit_file".into(),
                        arguments: r#"{"file_path":"a.rs"}"#.into(),
                    }],
                ),
                result,
            ]);
            assert!(
                matches!(&t.entries()[0], TranscriptEntry::Tool { status, .. } if *status == if ok { ToolStatus::Ok } else { ToolStatus::Failed })
            );
        }
    }

    #[test]
    fn replayed_groups_keep_legacy_and_structured_member_bodies() {
        for name in ["list_dir", "read_file"] {
            for structured in [false, true] {
                let display = if !structured {
                    serde_json::Value::Null
                } else if name == "read_file" {
                    serde_json::json!({"type":"read", "data":{"path":"second.rs", "start_line":1, "total_lines":1, "content":"SECOND_BODY", "truncated":false}})
                } else {
                    serde_json::json!({"type":"list", "data":{"root":"second", "rows":[{"type":"notice", "text":"SECOND_BODY"}], "entry_count":1, "truncated":false}})
                };
                let mut t = TranscriptModel::default();
                t.replace_items(&[
                    ConversationItem::assistant("", ["c1", "c2"].into_iter().map(|id| protocol::ToolCall {
                        id: id.into(), name: name.into(), arguments: r#"{"file_path":"first.rs"}"#.into(),
                    }).collect()),
                    ConversationItem::tool_result("c1", "FIRST_BODY"),
                    serde_json::from_value(serde_json::json!({"type":"tool_result", "tool_call_id":"c2", "content":"SECOND_BODY", "display":display})).unwrap(),
                ]);
                for id in t.interactive_ids() {
                    t.set_collapsed(id, false);
                }
                let units = crate::tui::activity::scan_activity(t.entries());
                let mut state = crate::tui::activity::ActivityState::default();
                if let crate::tui::activity::ActivityUnit::Group(run) = &units[0] {
                    state.set_expanded(run.group_id, true);
                }
                let mut cache = crate::tui::scrollback::ScrollbackCache::new();
                cache.sync_activity(&t, 80, None, &units, &state, 1);
                let lines = cache
                    .visible_painted(0, 100)
                    .iter()
                    .map(|line| line.visual_text())
                    .collect::<Vec<_>>();
                let first_body = lines
                    .iter()
                    .position(|line| line.contains("FIRST_BODY"))
                    .expect("first tool output");
                assert_eq!(lines[first_body - 1], "│", "{name}: {lines:?}");
                assert!(lines[first_body - 2].starts_with('◆'), "{name}: {lines:?}");
                assert!(lines[first_body + 1].is_empty(), "{name}: {lines:?}");
                assert!(lines[first_body + 2].starts_with('◆'), "{name}: {lines:?}");
                assert_eq!(lines[first_body + 3], "│", "{name}: {lines:?}");
                assert!(
                    lines[first_body + 4..]
                        .iter()
                        .any(|line| line.contains("SECOND_BODY")),
                    "{name} structured={structured}: {lines:?}"
                );
            }
        }
    }

    #[test]
    fn malformed_persisted_display_falls_back_to_plain_history() {
        let result: ConversationItem = serde_json::from_value(serde_json::json!({
            "type": "tool_result",
            "tool_call_id": "c1",
            "content": "hello",
            "display": { "type": "future_display", "data": {} }
        }))
        .unwrap();
        let mut t = TranscriptModel::default();
        t.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "bash".into(),
                    arguments: r#"{"command":"printf hello"}"#.into(),
                }],
            ),
            result,
        ]);

        match &t.entries()[0] {
            TranscriptEntry::Tool {
                summary,
                output,
                display: None,
                ..
            } => {
                assert_eq!(summary, "printf hello");
                assert_eq!(output, "hello");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn persisted_list_with_unrenderable_depth_falls_back() {
        let result: ConversationItem = serde_json::from_value(serde_json::json!({
            "type": "tool_result",
            "tool_call_id": "c1",
            "content": "- x",
            "display": {
                "type": "list",
                "data": {
                    "root": ".",
                    "rows": [{ "type": "file", "path": "x", "depth": usize::MAX }],
                    "entry_count": 1,
                    "truncated": false
                }
            }
        }))
        .unwrap();
        let mut t = TranscriptModel::default();
        t.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "list_dir".into(),
                    arguments: r#"{"file_path":"."}"#.into(),
                }],
            ),
            result,
        ]);
        let id = t.interactive_ids()[0];
        t.set_collapsed(id, false);

        assert!(matches!(
            &t.entries()[0],
            TranscriptEntry::Tool { display: None, .. }
        ));
        assert!(render_entry(&t.entries()[0], 80).join("\n").contains("- x"));
    }

    #[test]
    fn persisted_read_with_overflowing_line_range_falls_back() {
        let result: ConversationItem = serde_json::from_value(serde_json::json!({
            "type": "tool_result",
            "tool_call_id": "c1",
            "content": "a\nb",
            "display": {
                "type": "read",
                "data": {
                    "path": "a.rs",
                    "start_line": usize::MAX,
                    "total_lines": usize::MAX,
                    "content": "a\nb",
                    "truncated": false
                }
            }
        }))
        .unwrap();
        let mut t = TranscriptModel::default();
        t.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"file_path":"a.rs"}"#.into(),
                }],
            ),
            result,
        ]);
        let id = t.interactive_ids()[0];
        t.set_collapsed(id, false);

        assert!(matches!(
            &t.entries()[0],
            TranscriptEntry::Tool { display: None, .. }
        ));
        assert!(render_entry(&t.entries()[0], 80)
            .join("\n")
            .contains("Read  a.rs"));
    }

    fn mcp_display(
        server: &str,
        tool: &str,
        args: &str,
        result: &str,
        unknown: bool,
    ) -> ToolDisplayData {
        ToolDisplayData::Mcp(tools::McpDisplay {
            version: 1,
            server: server.into(),
            tool: tool.into(),
            arguments_preview: args.into(),
            arguments_truncated: false,
            result_preview: result.into(),
            result_truncated: false,
            result_unknown: unknown,
        })
    }

    #[test]
    fn unfinished_mcp_and_skill_summaries_follow_retry_and_turn_end() {
        for (event, expected) in [
            (
                SessionEvent::Retrying {
                    request_id: "req".into(),
                    attempt: 1,
                    max_retries: 2,
                    delay: Duration::from_secs(1),
                    reason: sampler::RetryReasonKind::TransientError,
                },
                "failed",
            ),
            (
                SessionEvent::TurnEnded {
                    report: None,
                    prompt_id: "p".into(),
                    outcome: TurnOutcome::Cancelled,
                },
                "cancelled",
            ),
            (
                SessionEvent::TurnEnded {
                    report: None,
                    prompt_id: "p".into(),
                    outcome: TurnOutcome::Empty,
                },
                "failed",
            ),
        ] {
            let mut t = TranscriptModel::default();
            t.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: "c".into(),
                    name: "docs__search".into(),
                    summary: "MCP · docs / search · running".into(),
                    display: Some(mcp_display("docs", "search", "{}", "", false)),
                },
                now(),
                tick(),
            );
            t.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: "s".into(),
                    name: "load_skill".into(),
                    summary: "Skill review  loading".into(),
                    display: Some(empty_skill_display("review")),
                },
                now(),
                tick(),
            );
            t.apply_event(&event, now(), tick());
            let TranscriptEntry::Tool {
                status, summary, ..
            } = &t.entries()[0]
            else {
                panic!("missing tool")
            };
            assert_eq!(*status, ToolStatus::Failed);
            assert_eq!(summary, &format!("MCP · docs / search · {expected}"));
            let TranscriptEntry::Tool { summary, .. } = &t.entries()[1] else {
                panic!("missing skill")
            };
            assert_eq!(summary, &format!("Skill review  {expected}"));
        }
    }

    #[test]
    fn mcp_started_to_finished_refreshes_summary_and_keeps_fold() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "docs__search".into(),
                summary: "MCP · docs / search · running".into(),
                display: Some(mcp_display("docs", "search", r#"{"q":"rust"}"#, "", false)),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                collapsed: true,
                summary,
                status: ToolStatus::Running,
                ..
            } => assert_eq!(summary, "MCP · docs / search · running"),
            other => panic!("{other:?}"),
        }
        let id = t.entries()[0].id();
        t.set_collapsed(id, false);
        for (outcome, label) in [
            (InvocationOutcome::Succeeded, "succeeded"),
            (InvocationOutcome::Denied, "denied"),
            (InvocationOutcome::Cancelled, "cancelled"),
            (InvocationOutcome::TimedOut, "timed out"),
            (InvocationOutcome::Failed, "failed"),
        ] {
            let mut t = TranscriptModel::default();
            t.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: "c1".into(),
                    name: "docs__search".into(),
                    summary: "MCP · docs / search · running".into(),
                    display: Some(mcp_display("docs", "search", "{}", "", false)),
                },
                now(),
                tick(),
            );
            let id = t.entries()[0].id();
            t.set_collapsed(id, false);
            t.apply_event(
                &SessionEvent::ToolFinished {
                    call_id: "c1".into(),
                    name: "docs__search".into(),
                    ok: outcome == InvocationOutcome::Succeeded,
                    outcome,
                    summary: "ignored builtin whitelist".into(),
                    preview: "hits".into(),
                    preview_truncated: false,
                    display: Some(mcp_display("docs", "search", "{}", "hits", false)),
                },
                now(),
                tick(),
            );
            match &t.entries()[0] {
                TranscriptEntry::Tool {
                    id: finished_id,
                    collapsed: false,
                    summary,
                    ..
                } => {
                    assert_eq!(*finished_id, id);
                    assert_eq!(summary, &format!("MCP · docs / search · {label}"));
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn mcp_permission_denial_updates_the_same_call_id() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolCallPrepared {
                call_id: "c1".into(),
                name: "docs__search".into(),
                summary: "MCP · docs / search · running".into(),
                display: Some(mcp_display("docs", "search", "{}", "", false)),
            },
            now(),
            tick(),
        );
        let id = only_tool(&t).id();
        t.set_permission_preview(
            "docs / search",
            &tools::PermissionPreview {
                requirement: Default::default(),
                source_agent_id: None,
                execution_owner: None,
                source_agent_path: None,
                source_session_id: None,
                classifier_reason: None,
                call_id: "c1".into(),
                summary: "MCP · docs / search · running".into(),
                display: Some(mcp_display("docs", "search", "{}", "", false)),
            },
        );
        assert_eq!(t.entries().len(), 1);
        t.permission_resolved(false);
        match only_tool(&t) {
            TranscriptEntry::Tool {
                id: card_id,
                call_id: Some(call_id),
                status: ToolStatus::Denied,
                summary,
                ..
            } => {
                assert_eq!(*card_id, id);
                assert_eq!(call_id, "c1");
                assert_eq!(summary, "MCP · docs / search · denied");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mcp_same_name_different_call_ids_do_not_mix() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "a".into(),
                name: "docs__search".into(),
                summary: "MCP · docs / search · running".into(),
                display: Some(mcp_display("docs", "search", r#"{"q":"a"}"#, "", false)),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "b".into(),
                name: "files__search".into(),
                summary: "MCP · files / search · running".into(),
                display: Some(mcp_display("files", "search", r#"{"q":"b"}"#, "", false)),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "b".into(),
                name: "files__search".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: String::new(),
                preview: "from-files".into(),
                preview_truncated: false,
                display: Some(mcp_display(
                    "files",
                    "search",
                    r#"{"q":"b"}"#,
                    "from-files",
                    false,
                )),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                call_id: Some(id),
                status: ToolStatus::Running,
                display: Some(ToolDisplayData::Mcp(mcp)),
                ..
            } => {
                assert_eq!(id, "a");
                assert_eq!(mcp.server, "docs");
                assert!(mcp.result_preview.is_empty());
            }
            other => panic!("{other:?}"),
        }
        match &t.entries()[1] {
            TranscriptEntry::Tool {
                call_id: Some(id),
                status: ToolStatus::Ok,
                display: Some(ToolDisplayData::Mcp(mcp)),
                ..
            } => {
                assert_eq!(id, "b");
                assert_eq!(mcp.server, "files");
                assert_eq!(mcp.result_preview, "from-files");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mcp_live_and_restore_share_identity_outcome_and_preview() {
        let display = mcp_display("docs", "search", r#"{"q":"中文"}"#, "hits", false);
        let mut live = TranscriptModel::default();
        live.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "docs__search".into(),
                summary: "MCP · docs / search · running".into(),
                display: Some(display.clone()),
            },
            now(),
            tick(),
        );
        live.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "docs__search".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: String::new(),
                preview: "hits".into(),
                preview_truncated: false,
                display: Some(display.clone()),
            },
            now(),
            tick(),
        );

        let mut replay = TranscriptModel::default();
        replay.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "docs__search".into(),
                    arguments: r#"{"q":"中文"}"#.into(),
                }],
            ),
            ConversationItem::ToolResult(protocol::ToolResultItem {
                tool_call_id: "c1".into(),
                content: "hits".into(),
                images: Vec::new(),
                ok: Some(true),
                display: Some(serde_json::to_value(&display).unwrap()),
                outcome: Some(InvocationOutcome::Succeeded),
                control: None,
            }),
        ]);

        let live_tool = only_tool(&live);
        let replay_tool = only_tool(&replay);
        match (live_tool, replay_tool) {
            (
                TranscriptEntry::Tool {
                    name: live_name,
                    summary: live_summary,
                    status: live_status,
                    display: live_display,
                    collapsed: live_collapsed,
                    ..
                },
                TranscriptEntry::Tool {
                    name: replay_name,
                    summary: replay_summary,
                    status: replay_status,
                    display: replay_display,
                    collapsed: replay_collapsed,
                    ..
                },
            ) => {
                assert_eq!(live_name, replay_name);
                assert_eq!(live_summary, replay_summary);
                assert_eq!(live_summary, "MCP · docs / search · succeeded");
                assert_eq!(live_status, replay_status);
                assert_eq!(live_display, replay_display);
                assert!(*live_collapsed && *replay_collapsed);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mcp_restore_strips_controls_and_unknown_version_falls_back() {
        let dirty = serde_json::json!({
            "type": "mcp",
            "data": {
                "version": 1,
                "server": "docs\u{001b}[31m",
                "tool": "search",
                "arguments_preview": "{\u{001b}]8;;x\u{0007}\"q\":\"a\"}",
                "arguments_truncated": false,
                "result_preview": "ok",
                "result_truncated": false,
                "result_unknown": false
            }
        });
        let mut t = TranscriptModel::default();
        t.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "docs__search".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::ToolResult(protocol::ToolResultItem {
                tool_call_id: "c1".into(),
                content: "ok".into(),
                images: Vec::new(),
                ok: Some(true),
                display: Some(dirty),
                outcome: Some(InvocationOutcome::Succeeded),
                control: None,
            }),
        ]);
        match only_tool(&t) {
            TranscriptEntry::Tool {
                display: Some(ToolDisplayData::Mcp(mcp)),
                summary,
                ..
            } => {
                assert_eq!(mcp.server, "docs");
                assert!(!mcp.arguments_preview.contains('\u{1b}'));
                assert_eq!(summary, "MCP · docs / search · succeeded");
            }
            other => panic!("{other:?}"),
        }

        let mut generic = TranscriptModel::default();
        generic.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "old".into(),
                    name: "docs__search".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("old", "legacy"),
        ]);
        match only_tool(&generic) {
            TranscriptEntry::Tool { display: None, .. } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mcp_unknown_result_keeps_remote_unknown_note_on_cancel() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "docs__search".into(),
                ok: false,
                outcome: InvocationOutcome::Cancelled,
                summary: String::new(),
                preview: "cancelled".into(),
                preview_truncated: false,
                display: Some(mcp_display("docs", "search", "{}", "cancelled", true)),
            },
            now(),
            tick(),
        );
        match only_tool(&t) {
            TranscriptEntry::Tool {
                summary,
                display: Some(ToolDisplayData::Mcp(mcp)),
                ..
            } => {
                assert_eq!(summary, "MCP · docs / search · cancelled");
                assert!(mcp.result_unknown);
            }
            other => panic!("{other:?}"),
        }
        let id = t.entries()[0].id();
        t.set_collapsed(id, false);
        let rendered = render_entry(&t.entries()[0], 80).join("\n");
        assert!(rendered.contains(tools::MCP_UNKNOWN_RESULT), "{rendered}");
        assert!(rendered.contains(tools::MCP_REWIND_NOTE), "{rendered}");
    }

    fn skill_invocation(body_preview: &str, truncated: bool) -> SkillInvocationDisplay {
        SkillInvocationDisplay {
            version: 1,
            name: "review".into(),
            source: "project".into(),
            base_directory: "/repo/.tandrio/skills/review".into(),
            original_input: "/review src".into(),
            args_preview: "src".into(),
            body_preview: body_preview.into(),
            body_truncated: truncated,
        }
    }

    fn skill_tool_display(args: &str, body: &str, truncated: bool) -> ToolDisplayData {
        ToolDisplayData::Skill(tools::SkillDisplay {
            version: 1,
            name: "review".into(),
            source: "project".into(),
            base_directory: "/repo/.tandrio/skills/review".into(),
            args_preview: args.into(),
            body_preview: body.into(),
            body_truncated: truncated,
        })
    }

    fn user_skill_item(content: String, invocation: SkillInvocationDisplay) -> ConversationItem {
        ConversationItem::User(protocol::UserItem {
            client_message: None,
            content,
            images: Vec::new(),
            prompt_index: Some(1),
            skill_invocation: Some(invocation),
            created_at: None,
            interjection: false,
            user_authored_text: None,
        })
    }

    #[test]
    fn user_skill_defaults_to_original_command_and_loaded_summary_not_body() {
        let body = "B".repeat(200 * 1024);
        let preview = "P".repeat(MAX_DISPLAY_BYTES);
        let invocation = skill_invocation(&preview, true);
        let item = user_skill_item(format!("Skill: review\n\n{body}"), invocation.clone());

        let mut first = TranscriptModel::default();
        first.echo_skill_user("p1", "review", "/review src", now());
        first.apply_event(
            &SessionEvent::SkillInvocationUpdated {
                prompt_id: "p1".into(),
                phase: None,
                outcome: Some(InvocationOutcome::Succeeded),
                display: Some(invocation),
                error: None,
            },
            now(),
            tick(),
        );
        assert_eq!(first.entries().len(), 2);
        let live_user = render_entry(&first.entries()[0], 80).join("\n");
        let live_skill = render_entry(&first.entries()[1], 80).join("\n");
        assert!(live_user.contains("/review src"), "{live_user}");
        assert!(!live_user.contains("Skill review"), "{live_user}");
        assert!(live_skill.contains("Skill  review"), "{live_skill}");
        assert!(!live_skill.contains("已加载"), "{live_skill}");
        assert!(
            !live_skill.contains(&body),
            "200 KiB body leaked on first show"
        );
        assert!(
            !live_skill.contains(&preview),
            "collapsed showed body preview"
        );

        let mut replay = TranscriptModel::default();
        replay.replace_items(&[item]);
        assert_eq!(replay.entries().len(), 2);
        let restored_user = render_entry(&replay.entries()[0], 80).join("\n");
        let restored_skill = render_entry(&replay.entries()[1], 80).join("\n");
        assert!(restored_user.contains("/review src"), "{restored_user}");
        assert!(restored_skill.contains("Skill  review"), "{restored_skill}");
        assert!(
            !restored_skill.contains(&body),
            "200 KiB body leaked after replace_items"
        );
        assert!(
            !restored_skill.contains(&preview),
            "collapsed replay showed body"
        );
        replay.set_collapsed(replay.entries()[1].id(), false);
        let expanded = render_entry(&replay.entries()[1], 80).join("\n");
        assert!(expanded.contains("… truncated"), "{expanded}");
        let preview_chars = expanded.matches('P').count();
        assert!(
            preview_chars <= MAX_DISPLAY_BYTES,
            "expanded preview {preview_chars} exceeded 16 KiB"
        );
        assert!(!expanded.contains(&body), "expanded dumped stored body");
    }

    #[test]
    fn old_user_item_without_skill_metadata_is_shown_as_is() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[ConversationItem::user("plain user text")]);
        match &t.entries()[0] {
            TranscriptEntry::User { text, .. } => assert_eq!(text, "plain user text"),
            other => panic!("{other:?}"),
        }
        let rendered = render_entry(&t.entries()[0], 80).join("\n");
        assert!(rendered.contains("plain user text"), "{rendered}");
        assert!(!rendered.contains("Skill "), "{rendered}");
    }

    #[test]
    fn compact_summary_without_metadata_does_not_recover_old_skill_body() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[user_skill_item(
            "FULL_BODY".into(),
            skill_invocation("OLD_PREVIEW", false),
        )]);
        t.replace_items(&[ConversationItem::user("summarized user turn")]);
        let rendered = render_entry(&t.entries()[0], 80).join("\n");
        assert!(rendered.contains("summarized user turn"), "{rendered}");
        assert!(!rendered.contains("OLD_PREVIEW"), "{rendered}");
        assert!(!rendered.contains("FULL_BODY"), "{rendered}");
        assert!(!rendered.contains("/review src"), "{rendered}");
    }

    #[test]
    fn model_skill_card_uses_loaded_status_and_stays_independent() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "load_skill".into(),
                summary: "Skill review  loading".into(),
                display: Some(skill_tool_display("src", "", false)),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                collapsed: true,
                summary,
                status: ToolStatus::Running,
                ..
            } => assert_eq!(summary, "Skill review  loading"),
            other => panic!("{other:?}"),
        }
        let id = t.entries()[0].id();
        t.set_collapsed(id, false);
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "load_skill".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "ignored whitelist".into(),
                preview: "body".into(),
                preview_truncated: false,
                display: Some(skill_tool_display("src", "Check the diff.", false)),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                id: finished_id,
                collapsed: false,
                summary,
                status: ToolStatus::Ok,
                ..
            } => {
                assert_eq!(*finished_id, id);
                assert_eq!(summary, "Skill review");
            }
            other => panic!("{other:?}"),
        }
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c2".into(),
                name: "bash".into(),
                summary: "echo later".into(),
                display: None,
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::Error {
                message: "model failed later".into(),
            },
            now(),
            tick(),
        );
        match &t.entries()[0] {
            TranscriptEntry::Tool {
                summary, status, ..
            } => {
                assert_eq!(summary, "Skill review");
                assert_eq!(*status, ToolStatus::Ok);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(t.entries().len(), 3);
        let rendered = render_entry(&t.entries()[0], 80).join("\n");
        assert!(rendered.contains("Check the diff."), "{rendered}");
        assert!(!rendered.contains("来源"), "{rendered}");
        assert!(!rendered.contains("model failed later"), "{rendered}");
    }

    #[test]
    fn skill_live_and_restore_share_identity_and_do_not_touch_deleted_file() {
        let display = skill_tool_display(r#"a  "b c""#, "OLD_BODY preview", false);
        let mut live = TranscriptModel::default();
        live.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "load_skill".into(),
                summary: "Skill review  loading".into(),
                display: Some(display.clone()),
            },
            now(),
            tick(),
        );
        live.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "load_skill".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: String::new(),
                preview: "OLD_BODY preview".into(),
                preview_truncated: false,
                display: Some(display.clone()),
            },
            now(),
            tick(),
        );

        let mut replay = TranscriptModel::default();
        replay.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "load_skill".into(),
                    arguments: r#"{"name":"review","args":"a  \"b c\""}"#.into(),
                }],
            ),
            ConversationItem::ToolResult(protocol::ToolResultItem {
                tool_call_id: "c1".into(),
                content: "FULL_CONTENT should stay for the model".into(),
                images: Vec::new(),
                ok: Some(true),
                display: Some(serde_json::to_value(&display).unwrap()),
                outcome: Some(InvocationOutcome::Succeeded),
                control: None,
            }),
        ]);
        match (only_tool(&live), only_tool(&replay)) {
            (
                TranscriptEntry::Tool {
                    summary: live_summary,
                    display: live_display,
                    collapsed: live_collapsed,
                    ..
                },
                TranscriptEntry::Tool {
                    summary: replay_summary,
                    display: replay_display,
                    collapsed: replay_collapsed,
                    ..
                },
            ) => {
                assert_eq!(live_summary, replay_summary);
                assert_eq!(live_summary, "Skill review");
                assert_eq!(live_display, replay_display);
                assert!(*live_collapsed && *replay_collapsed);
            }
            other => panic!("{other:?}"),
        }
        replay.set_collapsed(replay.entries()[0].id(), false);
        let rendered = render_entry(&replay.entries()[0], 80).join("\n");
        assert!(rendered.contains("OLD_BODY preview"), "{rendered}");
        assert!(
            !rendered.contains("FULL_CONTENT should stay for the model"),
            "{rendered}"
        );
    }

    #[test]
    fn user_skill_updates_same_prompt_id_and_queue_cancel_clears_spinner() {
        let mut t = TranscriptModel::default();
        t.echo_skill_user("p1", "review", "/review src", now());
        t.apply_event(
            &SessionEvent::SkillInvocationUpdated {
                prompt_id: "p1".into(),
                phase: Some(InvocationPhase::Preparing),
                outcome: None,
                display: None,
                error: None,
            },
            now(),
            tick(),
        );
        assert_eq!(t.entries().len(), 2);
        let rendered = render_entry(&t.entries()[1], 80).join("\n");
        assert!(rendered.contains("loading"), "{rendered}");
        t.apply_event(
            &SessionEvent::SkillInvocationUpdated {
                prompt_id: "p1".into(),
                phase: None,
                outcome: Some(InvocationOutcome::Cancelled),
                display: None,
                error: Some("cancelled".into()),
            },
            now(),
            tick(),
        );
        assert_eq!(t.entries().len(), 2);
        let cancelled = render_entry(&t.entries()[1], 80).join("\n");
        assert!(cancelled.contains("cancelled"), "{cancelled}");
        assert!(!cancelled.contains("loading"), "{cancelled}");
        t.apply_event(
            &SessionEvent::Error {
                message: "later model failure".into(),
            },
            now(),
            tick(),
        );
        match &t.entries()[1] {
            TranscriptEntry::Tool {
                status: ToolStatus::Failed,
                summary,
                ..
            } => assert!(summary.contains("cancelled"), "{summary}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn ui_strips_controls_from_skill_display_without_changing_stored_command() {
        let mut invocation = skill_invocation("ok", false);
        invocation.original_input = "/review src\u{0007}".into();
        invocation.name = "review\u{001b}[31m".into();
        invocation.body_preview = "body\u{001b}[0m".into();
        let mut t = TranscriptModel::default();
        t.replace_items(&[user_skill_item("STORED_BODY\u{0001}".into(), invocation)]);
        match t.entries() {
            [TranscriptEntry::User { text, .. }, TranscriptEntry::Tool { display, .. }] => {
                assert_eq!(text, "/review src\u{0007}");
                match display {
                    Some(ToolDisplayData::Skill(skill)) => {
                        assert_eq!(skill.name, "review");
                        assert!(!skill.body_preview.contains('\u{1b}'));
                    }
                    other => panic!("{other:?}"),
                }
            }
            other => panic!("{other:?}"),
        }
        let rendered = render_entry(&t.entries()[0], 80).join("\n");
        assert!(rendered.contains("/review src"), "{rendered}");
        assert!(!rendered.contains('\u{7}'), "{rendered}");
        assert!(!rendered.contains("STORED_BODY"), "{rendered}");
    }

    #[test]
    fn user_skill_ask_binds_to_running_prompt_not_later_skill() {
        let mut t = TranscriptModel::default();
        t.echo_skill_user("pA", "alpha", "/skill alpha", now());
        t.apply_event(
            &SessionEvent::PromptQueueState {
                running_prompt_id: Some("pA".into()),
                running_key: None,
                queued: vec![],
            },
            now(),
            tick(),
        );
        t.echo_skill_user("pB", "beta", "/skill beta", now());
        assert_eq!(t.entries().len(), 4);

        t.set_permission_ask("load_skill", "Read skill alpha");
        assert_eq!(
            t.entries().len(),
            4,
            "Ask must bind the running skill card, not push another Tool"
        );
        match t.entries() {
            [TranscriptEntry::User {
                prompt_id: Some(a_id),
                text: a_text,
                ..
            }, TranscriptEntry::Tool {
                status: status_a,
                call_id: Some(call_a),
                ..
            }, TranscriptEntry::User {
                prompt_id: Some(b_id),
                ..
            }, TranscriptEntry::Tool {
                status: status_b, ..
            }] => {
                assert_eq!(a_id, "pA");
                assert_eq!(b_id, "pB");
                assert_eq!(a_text, "/skill alpha");
                assert_eq!(call_a, "skill:pA");
                assert_eq!(*status_a, ToolStatus::AwaitingApproval);
                assert_eq!(*status_b, ToolStatus::Running);
            }
            other => panic!("{other:?}"),
        }
        let rendered_a = render_entry(&t.entries()[0], 80).join("\n");
        let rendered_b = render_entry(&t.entries()[2], 80).join("\n");
        assert!(rendered_a.contains("/skill alpha"), "{rendered_a}");
        assert_eq!(
            rendered_a.matches("/skill alpha").count(),
            1,
            "Ask must not duplicate the original command: {rendered_a}"
        );
        assert!(!rendered_a.contains("/skill beta"), "{rendered_a}");
        assert!(rendered_b.contains("/skill beta"), "{rendered_b}");
        assert!(!rendered_a.contains("load_skill"), "{rendered_a}");
        assert!(!rendered_b.contains("load_skill"), "{rendered_b}");

        t.permission_resolved(false);
        assert_eq!(
            t.entries().len(),
            4,
            "deny must keep the user+skill pairs and not add another Tool"
        );
        match t.entries() {
            [TranscriptEntry::User {
                prompt_id: Some(a_id),
                ..
            }, TranscriptEntry::Tool {
                status: status_a,
                summary: summary_a,
                ..
            }, TranscriptEntry::User {
                prompt_id: Some(b_id),
                ..
            }, TranscriptEntry::Tool {
                status: status_b, ..
            }] => {
                assert_eq!(a_id, "pA");
                assert_eq!(b_id, "pB");
                assert_eq!(*status_a, ToolStatus::Denied);
                assert!(summary_a.contains("denied"), "{summary_a}");
                assert_eq!(*status_b, ToolStatus::Running);
            }
            other => panic!("{other:?}"),
        }

        let mut only = TranscriptModel::default();
        only.echo_skill_user("pA", "alpha", "/skill alpha", now());
        only.apply_event(
            &SessionEvent::PromptQueueState {
                running_prompt_id: Some("pA".into()),
                running_key: None,
                queued: vec![],
            },
            now(),
            tick(),
        );
        only.set_permission_ask("load_skill", "Read skill alpha");
        assert_eq!(only.entries().len(), 2);
        only.permission_resolved(false);
        assert_eq!(
            only.entries().len(),
            2,
            "deny/cancel must not push an extra load_skill Tool card"
        );
        match &only.entries()[1] {
            TranscriptEntry::Tool {
                status: ToolStatus::Denied,
                summary,
                ..
            } => assert!(summary.contains("denied"), "{summary}"),
            other => panic!("{other:?}"),
        }
        let denied_user = render_entry(&only.entries()[0], 80).join("\n");
        assert!(denied_user.contains("/skill alpha"), "{denied_user}");
        assert_eq!(
            denied_user.matches("/skill alpha").count(),
            1,
            "{denied_user}"
        );
        assert!(!denied_user.contains("load_skill"), "{denied_user}");

        let mut empty = TranscriptModel::default();
        empty.set_permission_ask("load_skill", "Read skill missing");
        assert!(
            empty.entries().is_empty(),
            "load_skill Ask without a current User skill must not fake a Tool card"
        );
        empty.permission_resolved(false);
        assert!(empty.entries().is_empty());
    }

    #[test]
    fn replay_clock_today_is_hh_mm() {
        let now = chrono::Local
            .with_ymd_and_hms(2026, 9, 11, 15, 4, 0)
            .unwrap();
        let raw = now
            .with_timezone(&chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let shown = format_replay_clock(&raw, now).unwrap();
        assert_eq!(shown, "15:04");
        assert_eq!(shown, format_timestamp(now));
        assert!(!shown.contains('-'));
    }

    #[test]
    fn replay_clock_yesterday_uses_local_calendar_date() {
        let now = Local.with_ymd_and_hms(2026, 1, 1, 0, 3, 0).unwrap();
        let raw = (now - chrono::TimeDelta::minutes(4)).to_rfc3339();
        assert_eq!(
            format_replay_clock(&raw, now).as_deref(),
            Some("Yesterday 23:59")
        );
    }

    #[test]
    fn replay_clock_other_day_is_mm_dd_hh_mm() {
        let now = chrono::Local
            .with_ymd_and_hms(2026, 9, 11, 15, 4, 0)
            .unwrap();
        let earlier = now - chrono::TimeDelta::hours(60);
        let raw = earlier
            .with_timezone(&chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let shown = format_replay_clock(&raw, now).unwrap();
        assert!(shown.contains('-'), "{shown}");
    }

    #[test]
    fn replay_clock_none_or_junk_is_none() {
        let now = chrono::Local::now();
        assert_eq!(format_replay_clock("not-a-time", now), None);
    }

    #[test]
    fn replay_clock_renders_on_user_header() {
        let now = chrono::Local::now();
        let raw = now
            .with_timezone(&chrono::Utc)
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        let mut with_clock = TranscriptModel::default();
        with_clock.replace_items(&[
            ConversationItem::User(protocol::UserItem {
                client_message: None,
                content: "hello".into(),
                images: Vec::new(),
                prompt_index: None,
                skill_invocation: None,
                created_at: Some(raw.clone()),
                interjection: false,
                user_authored_text: None,
            }),
            ConversationItem::Assistant(protocol::AssistantItem {
                content: "hello".into(),
                tool_calls: Vec::new(),
                created_at: Some(raw),
                display: None,
                phase: None,
                responses_tool_ids_paired: None,
            }),
        ]);
        let clock = match &with_clock.entries()[0] {
            TranscriptEntry::User {
                time: Some(time), ..
            } => time.clone(),
            other => panic!("{other:?}"),
        };
        match &with_clock.entries()[1] {
            TranscriptEntry::Assistant {
                time: Some(time), ..
            } => assert_eq!(time, &clock),
            other => panic!("{other:?}"),
        }
        let header = render_entry(&with_clock.entries()[0], 80);
        assert!(
            header[0].contains(&clock),
            "header must contain replay clock {clock}: {header:?}"
        );
        let assistant_header = render_entry(&with_clock.entries()[1], 80);
        assert!(
            assistant_header.iter().all(|line| !line.contains(&clock)),
            "assistant text has no replay clock {clock}: {assistant_header:?}"
        );
        let narrow = render_entry(&with_clock.entries()[0], 20);
        assert!(
            !narrow.iter().any(|line| line.contains(&clock)),
            "narrow row must drop clock rather than wrap: {narrow:?}"
        );

        let mut without = TranscriptModel::default();
        without.replace_items(&[ConversationItem::user("hello")]);
        match &without.entries()[0] {
            TranscriptEntry::User { time: None, .. } => {}
            other => panic!("{other:?}"),
        }
        let none_header = render_entry(&without.entries()[0], 80);
        assert_eq!(none_header, vec!["› hello".to_string()]);
        assert!(
            !none_header[0].contains(&clock),
            "None created_at must match today's layout with no extra clock token: {none_header:?}"
        );
    }

    #[test]
    fn todo_write_does_not_insert_a_card_and_closes_live_assistant() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ReasoningDelta { text: "hmm".into() },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolCallPrepared {
                call_id: "c1".into(),
                name: "todo_write".into(),
                summary: "todos".into(),
                display: None,
            },
            now(),
            tick(),
        );
        assert!(t
            .entries()
            .iter()
            .all(|entry| !matches!(entry, TranscriptEntry::Tool { .. })));
        assert!(matches!(
            t.entries().last(),
            Some(TranscriptEntry::Thought { live: false, .. })
        ));
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "working".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "c1".into(),
                name: "todo_write".into(),
                summary: "todos".into(),
                display: None,
            },
            now(),
            tick(),
        );
        assert!(t
            .entries()
            .iter()
            .all(|entry| !matches!(entry, TranscriptEntry::Tool { .. })));
        assert!(matches!(
            t.entries().last(),
            Some(TranscriptEntry::Assistant { live: false, .. })
        ));
        t.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "c1".into(),
                name: "todo_write".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "todos".into(),
                preview: String::new(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
        assert!(t
            .entries()
            .iter()
            .all(|entry| !matches!(entry, TranscriptEntry::Tool { .. })));
    }

    #[test]
    fn todo_write_between_reads_leaves_them_adjacent() {
        let mut t = TranscriptModel::default();
        for (id, name) in [
            ("r1", "read_file"),
            ("c1", "todo_write"),
            ("r2", "read_file"),
        ] {
            t.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: id.into(),
                    name: name.into(),
                    summary: name.into(),
                    display: None,
                },
                now(),
                tick(),
            );
            t.apply_event(
                &SessionEvent::ToolFinished {
                    call_id: id.into(),
                    name: name.into(),
                    ok: true,
                    outcome: InvocationOutcome::Succeeded,
                    summary: name.into(),
                    preview: String::new(),
                    preview_truncated: false,
                    display: None,
                },
                now(),
                tick(),
            );
        }
        let names: Vec<_> = t
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Tool { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, ["read_file", "read_file"]);
    }

    #[test]
    fn failed_todo_write_uses_a_short_redacted_summary_when_preview_is_empty() {
        let mut t = TranscriptModel::default();
        apply_finished(
            &mut t,
            "bad",
            "todo_write",
            false,
            InvocationOutcome::Failed,
            &format!(
                "\x1b[31minvalid arguments\x1b[0m: Bearer sk-abcdef123456 {}\nnext line",
                "x".repeat(120)
            ),
            "",
        );
        let [TranscriptEntry::System {
            text,
            kind: SystemKind::Error,
            ..
        }] = t.entries()
        else {
            panic!("expected one todo error: {:?}", t.entries());
        };
        assert!(
            text.contains("invalid arguments") && text.ends_with('…'),
            "{text}"
        );
        assert!(
            !text.contains("sk-abcdef123456") && !text.contains("[31m"),
            "{text}"
        );
        assert!(!text.contains("next line"), "{text}");
    }

    fn replayed_todo_error(detail: &str) -> String {
        let mut t = TranscriptModel::default();
        t.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "bad".into(),
                    name: "tool_call".into(),
                    arguments: r#"{"name":"todo_write","arguments":{}}"#.into(),
                }],
            ),
            ConversationItem::tool_result("bad", detail),
        ]);
        let [TranscriptEntry::System {
            text,
            kind: SystemKind::Error,
            ..
        }] = t.entries()
        else {
            panic!("expected a single replayed todo error: {:?}", t.entries());
        };
        text.clone()
    }

    #[test]
    fn todo_write_replay_hides_legacy_clipped_url_credentials() {
        let value = format!("https://u:PRIVATE_MARKER{}@example.test", "x".repeat(600));
        let error = serde_json::from_value::<tools::implementations::todo::TodoWriteArgs>(
            serde_json::json!({"todos":[{"id":"a","status":value}]}),
        )
        .unwrap_err()
        .to_string();
        let detail = format!("invalid arguments: {}", &error[..512]);
        for message in [
            detail.clone(),
            tools::describe_bridged_argument_error("todo_write", &detail),
        ] {
            let line = replayed_todo_error(&message);
            assert!(line.contains("unknown variant"));
            assert!(line.contains("[REDACTED]"));
            assert!(!line.contains("PRIVATE_MARKER"));
        }
    }

    #[test]
    fn todo_write_bridge_reports_the_underlying_argument_error() {
        for reason in [
            "missing field 'todos'",
            "invalid type: map, expected a sequence",
            "duplicate field 'todos'",
        ] {
            let detail = tools::describe_bridged_argument_error(
                "todo_write",
                &format!("invalid arguments: {reason}"),
            );
            let line = replayed_todo_error(&detail);
            assert!(line.contains(reason), "{line}");
            assert!(
                !line.contains("tool_call") && !line.contains("tool_search"),
                "{line}"
            );
        }
    }

    #[test]
    fn todo_write_truncated_preview_matches_the_replayed_reason() {
        let detail = format!(
            "Duplicate todo ID in request: \"{}\". Each todo item must have a unique ID.",
            "x".repeat(17_200)
        );
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::tool_finished(
                "bad",
                "todo_write",
                InvocationOutcome::Failed,
                &detail,
                &detail[detail.len() - 16 * 1024..],
                true,
                None,
            ),
            now(),
            tick(),
        );
        let [TranscriptEntry::System { text, .. }] = t.entries() else {
            panic!("expected one todo error");
        };
        assert_eq!(text, &replayed_todo_error(&detail));
        assert!(
            text.contains("Duplicate todo ID") && text.ends_with('…'),
            "{text}"
        );
    }

    #[test]
    fn todo_write_legacy_result_only_recognizes_error_prefixes() {
        for (content, failed) in [
            (r#"Created 1 tasks, starting "Investigate permission denied"."#, false),
            (r#"1/2 · starting "User rejected the execution"."#, false),
            ("permission denied: workspace", true),
            ("Tool execution cancelled due to earlier permission rejection for tool 'todo_write'", true),
            ("User rejected the execution for tool 'todo_write'", true),
            ("interrupted", true),
            (protocol::INTERRUPTED_TOOL_RESULT, true),
            ("cancelled", true),
        ] {
            let ConversationItem::ToolResult(result) = ConversationItem::tool_result("id", content) else {
                unreachable!()
            };
            assert_eq!(todo_write_result_failed(&result), failed, "{content}");
            if matches!(content, "interrupted" | protocol::INTERRUPTED_TOOL_RESULT) {
                assert_eq!(tool_status_from_result(&result), ToolStatus::Failed);
            }
        }
    }

    #[test]
    fn failed_todo_write_replays_only_the_error_for_direct_and_bridged_calls() {
        let args = r#"{"todos":[{"id":"b"},{"id":"b"}]}"#;
        for (name, arguments, outcome, ok) in [
            (
                "todo_write",
                args.to_owned(),
                Some(InvocationOutcome::Failed),
                Some(false),
            ),
            (
                "tool_call",
                format!(r#"{{"name":"todo_write","arguments":{args}}}"#),
                None,
                Some(false),
            ),
            ("todo_write", args.to_owned(), None, None),
        ] {
            let mut t = TranscriptModel::default();
            t.replace_items(&[
                ConversationItem::assistant(
                    "",
                    vec![
                        protocol::ToolCall {
                            id: "first".into(),
                            name: "todo_write".into(),
                            arguments: r#"{"todos":[{"id":"a","content":"Review changes"}]}"#.into(),
                        },
                        protocol::ToolCall {
                            id: "bad".into(),
                            name: name.into(),
                            arguments,
                        },
                    ],
                ),
                ConversationItem::tool_result(
                    "first",
                    "Created 1 tasks.\n- [ ] Investigate permission denied",
                ),
                ConversationItem::ToolResult(ToolResultItem {
                    tool_call_id: "bad".into(),
                    content: r#"Duplicate todo ID in request: "b". Each todo item must have a unique ID."#
                        .into(),
                    images: vec![],
                    ok,
                    outcome,
                    display: None,
                    control: None,
                }),
            ]);
            assert!(
                matches!(
                    t.entries(),
                    [TranscriptEntry::System { kind: SystemKind::Error, text, .. }]
                        if text.contains("not updated") && text.contains("Duplicate todo ID")
                ),
                "{name}: {:?}",
                t.entries()
            );
        }
    }

    #[test]
    fn todo_write_replay_skips_the_card() {
        let mut t = TranscriptModel::default();
        t.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "todo_write".into(),
                    arguments: r#"{"todos":[]}"#.into(),
                }],
            ),
            ConversationItem::tool_result("c1", "No tasks currently tracked."),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c2".into(),
                    name: "read_file".into(),
                    arguments: r#"{"file_path":"a.rs"}"#.into(),
                }],
            ),
            ConversationItem::tool_result("c2", "fn main() {}"),
        ]);
        assert!(t.entries().iter().all(|entry| !matches!(
            entry,
            TranscriptEntry::Tool { name, .. } if name == "todo_write"
        )));
        assert!(t.entries().iter().any(|entry| matches!(
            entry,
            TranscriptEntry::Tool { name, .. } if name == "read_file"
        )));
    }

    #[test]
    fn stream_started_seals_previous_assistant_for_pause_turn_resampling() {
        let mut t = TranscriptModel::default();
        t.apply_event(&SessionEvent::StreamStarted, now(), tick());
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "Scanning...".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(&SessionEvent::StreamStarted, now(), tick());
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "All done.".into(),
            },
            now(),
            tick(),
        );
        let assistants: Vec<(&str, bool)> = t
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Assistant { text, live, .. } => Some((text.as_str(), *live)),
                _ => None,
            })
            .collect();
        assert_eq!(
            assistants,
            vec![("Scanning...", false), ("All done.", true)]
        );
    }

    #[test]
    fn zero_output_retry_stream_started_does_not_create_empty_bubble() {
        let mut t = TranscriptModel::default();
        t.apply_event(&SessionEvent::StreamStarted, now(), tick());
        t.apply_event(
            &SessionEvent::Retrying {
                request_id: "req-1".into(),
                attempt: 1,
                max_retries: 2,
                delay: std::time::Duration::from_secs(1),
                reason: sampler::RetryReasonKind::TransientError,
            },
            now(),
            tick(),
        );
        t.apply_event(&SessionEvent::StreamStarted, now(), tick());
        t.apply_event(
            &SessionEvent::TextDelta { text: "ok".into() },
            now(),
            tick(),
        );
        let assistants: Vec<(&str, bool)> = t
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Assistant { text, live, .. } => Some((text.as_str(), *live)),
                _ => None,
            })
            .collect();
        assert_eq!(assistants, vec![("ok", true)]);
    }

    #[test]
    fn stream_started_seals_open_thought_and_sealed_assistant_is_not_merged() {
        let mut t = TranscriptModel::default();
        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "think 1".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(&SessionEvent::StreamStarted, now(), tick());
        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "think 2".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "part 1".into(),
            },
            now(),
            tick(),
        );
        t.apply_event(&SessionEvent::StreamStarted, now(), tick());
        t.apply_event(
            &SessionEvent::Retrying {
                request_id: "req-1".into(),
                attempt: 1,
                max_retries: 2,
                delay: std::time::Duration::from_secs(1),
                reason: sampler::RetryReasonKind::TransientError,
            },
            now(),
            tick(),
        );
        t.apply_event(&SessionEvent::StreamStarted, now(), tick());
        t.apply_event(
            &SessionEvent::TextDelta {
                text: "part 2".into(),
            },
            now(),
            tick(),
        );

        let thoughts: Vec<(Option<&str>, bool)> = t
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Thought { text, live, .. } => Some((text.as_deref(), *live)),
                _ => None,
            })
            .collect();
        assert_eq!(
            thoughts,
            vec![(Some("think 1"), false), (Some("think 2"), false)]
        );
        let assistants: Vec<(&str, bool)> = t
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                TranscriptEntry::Assistant { text, live, .. } => Some((text.as_str(), *live)),
                _ => None,
            })
            .collect();
        assert_eq!(assistants, vec![("part 1", false), ("part 2", true)]);
    }

    #[test]
    fn replace_items_unwraps_bridged_todo_write_and_spawn_agent() {
        let mut t = TranscriptModel::default();
        let items = vec![
            ConversationItem::user("go"),
            ConversationItem::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: "c-todo".into(),
                        name: "tool_call".into(),
                        arguments: serde_json::json!({
                            "name": "todo_write",
                            "arguments": {"todos": [{"id": "1", "content": "a", "status": "pending"}]}
                        })
                        .to_string(),
                    },
                    protocol::ToolCall {
                        id: "c-spawn".into(),
                        name: "tool_call".into(),
                        arguments: serde_json::json!({
                            "name": "spawn_agent",
                            "arguments": {"task_name": "worker_a", "message": "check logs"}
                        })
                        .to_string(),
                    },
                ],
            ),
            ConversationItem::ToolResult(ToolResultItem {
                tool_call_id: "c-todo".into(),
                content: "Created 1 tasks.".into(),
                images: vec![],
                ok: Some(true),
                outcome: Some(InvocationOutcome::Succeeded),
                display: Some(serde_json::json!({
                    "executed_tool": {"version": 1, "name": "todo_write", "origin": "builtin", "bridged": true}
                })),
                control: None,
            }),
            ConversationItem::ToolResult(ToolResultItem {
                tool_call_id: "c-spawn".into(),
                content: serde_json::json!({"task_name": "worker_a", "status": "running"}).to_string(),
                images: vec![],
                ok: Some(true),
                outcome: Some(InvocationOutcome::Succeeded),
                display: Some(serde_json::json!({
                    "executed_tool": {"version": 1, "name": "spawn_agent", "origin": "builtin", "bridged": true}
                })),
                control: None,
            }),
        ];
        t.replace_items(&items);
        assert!(
            !t.entries().iter().any(|entry| matches!(entry, TranscriptEntry::Tool { name, .. } if name == "tool_call" || name == "todo_write")),
            "bridged todo_write and spawn_agent must not render generic tool cards: {:?}",
            t.entries()
        );
        assert!(
            t.entries().iter().any(|entry| matches!(
                entry,
                TranscriptEntry::SubagentRow { agent_id, task_line, .. }
                    if agent_id == "/root/worker_a" && task_line.as_deref() == Some("check logs")
            )),
            "bridged spawn_agent must reconstruct SubagentRow: {:?}",
            t.entries()
        );
    }

    #[test]
    fn refused_bridged_todo_write_empty_ids_and_tool_search_collapse_and_summary() {
        let mut live = TranscriptModel::default();
        live.apply_event(
            &SessionEvent::ToolCallPrepared {
                call_id: "s1".into(),
                name: "tool_search".into(),
                summary: "select:edit_file".into(),
                display: None,
            },
            now(),
            tick(),
        );
        live.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "s1".into(),
                name: "tool_search".into(),
                ok: true,
                outcome: InvocationOutcome::Succeeded,
                summary: "Reviewed 1 tool(s)".into(),
                preview: "<functions><function>...</function></functions>".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            tick(),
        );
        assert!(matches!(
            &live.entries()[0],
            TranscriptEntry::Tool {
                name,
                summary,
                collapsed: true,
                ..
            } if name == "tool_search"
                && summary == "select:edit_file (Reviewed 1 tool(s))"
        ));
        assert_eq!(crate::tui::render::tool_label("tool_search"), "Tool Search");
        assert_eq!(crate::tui::render::tool_label("tool_call"), "Tool Call");

        let mut t = TranscriptModel::default();
        t.replace_items(&[
            ConversationItem::user("turn 1"),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: String::new(),
                    name: "tool_call".into(),
                    arguments: serde_json::json!({
                        "name": "todo_write",
                        "arguments": {"todos": []}
                    })
                    .to_string(),
                }],
            ),
            ConversationItem::ToolResult(ToolResultItem {
                tool_call_id: String::new(),
                content: "[tool_call bridge refused] Deferred tool \"todo_write\" has no verified schema review.".into(),
                images: vec![],
                ok: Some(false),
                outcome: Some(InvocationOutcome::Failed),
                display: None,
                control: None,
            }),
            ConversationItem::user("turn 2"),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "dup".into(),
                    name: "tool_search".into(),
                    arguments: r#"{"query":"select:edit_file"}"#.into(),
                }],
            ),
            ConversationItem::ToolResult(ToolResultItem {
                tool_call_id: "dup".into(),
                content: r#"<functions><function>{"name":"edit_file","description":"edit","parameters":{"type":"object"}}</function></functions>"#.into(),
                images: vec![],
                ok: Some(true),
                outcome: Some(InvocationOutcome::Succeeded),
                display: None,
                control: None,
            }),
        ]);
        assert!(t.entries().iter().any(|entry| matches!(
            entry,
            TranscriptEntry::Tool {
                name,
                status: ToolStatus::Failed,
                ..
            } if name == "tool_call"
        )));
        assert!(t.entries().iter().any(|entry| matches!(
            entry,
            TranscriptEntry::Tool {
                name,
                summary,
                collapsed: true,
                status: ToolStatus::Ok,
                ..
            } if name == "tool_search" && summary == "select:edit_file (Reviewed 1 tool(s))"
        )));
    }

    #[test]
    fn reasoning_started_preserves_silent_duration_and_wait_agent_renders_full_seconds() {
        let mut t = TranscriptModel::default();
        let start = Instant::now();
        t.apply_event(&SessionEvent::ReasoningStarted, now(), start);
        assert!(t.entries().is_empty());

        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "wait".into(),
            },
            now(),
            start + Duration::from_millis(8000),
        );
        t.apply_event(
            &SessionEvent::ReasoningFinished {
                duration_ms: Some(8200),
            },
            now(),
            start + Duration::from_millis(8200),
        );
        t.apply_event(
            &SessionEvent::ToolCallPrepared {
                call_id: "c1".into(),
                name: "wait_agent".into(),
                summary: r#"{"wait":true}"#.into(),
                display: None,
            },
            now(),
            start + Duration::from_millis(8250),
        );
        assert!(matches!(
            &t.entries()[0],
            TranscriptEntry::Thought {
                live: false,
                duration: Some(d),
                ..
            } if *d == Duration::from_millis(8200)
        ));
        assert_eq!(render_entry(&t.entries()[0], 80), ["◆ Thought for 8s"]);
    }

    #[test]
    fn reasoning_finished_override_duration_handles_redacted_thinking_burst() {
        let mut t = TranscriptModel::default();
        let start = Instant::now();
        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "[Reasoning redacted]".into(),
            },
            now(),
            start + Duration::from_millis(6000),
        );
        t.apply_event(
            &SessionEvent::ReasoningFinished {
                duration_ms: Some(6000),
            },
            now(),
            start + Duration::from_millis(6001),
        );
        assert_eq!(render_entry(&t.entries()[0], 80), ["◆ Thought for 6s"]);
    }

    #[test]
    fn unstreamed_reasoning_started_and_finished_creates_no_entry_and_does_not_leak_start() {
        let mut t = TranscriptModel::default();
        let start = Instant::now();
        t.apply_event(&SessionEvent::ReasoningStarted, now(), start);
        t.apply_event(
            &SessionEvent::ReasoningFinished { duration_ms: None },
            now(),
            start + Duration::from_millis(5000),
        );
        assert!(t.entries().is_empty());

        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "real".into(),
            },
            now(),
            start + Duration::from_millis(10_000),
        );
        t.apply_event(
            &SessionEvent::TextDelta { text: "hi".into() },
            now(),
            start + Duration::from_millis(12_000),
        );
        let thoughts: Vec<_> = t
            .entries()
            .iter()
            .filter(|e| matches!(e, TranscriptEntry::Thought { .. }))
            .collect();
        assert_eq!(thoughts.len(), 1);
        assert!(matches!(
            thoughts[0],
            TranscriptEntry::Thought {
                duration: Some(d),
                ..
            } if *d == Duration::from_millis(2000)
        ));
    }

    #[test]
    fn tool_call_writing_seals_live_thought() {
        let mut t = TranscriptModel::default();
        let start = Instant::now();
        t.apply_event(
            &SessionEvent::ReasoningDelta {
                text: "plan".into(),
            },
            now(),
            start,
        );
        t.apply_event(
            &SessionEvent::ToolCallWriting {
                tool_index: 0,
                name: Some("write_file".into()),
            },
            now(),
            start + Duration::from_millis(3000),
        );
        t.apply_event(
            &SessionEvent::ToolCallPrepared {
                call_id: "c1".into(),
                name: "write_file".into(),
                summary: "a.rs".into(),
                display: None,
            },
            now(),
            start + Duration::from_millis(12_000),
        );
        assert!(matches!(
            &t.entries()[0],
            TranscriptEntry::Thought {
                live: false,
                duration: Some(d),
                ..
            } if *d == Duration::from_millis(3000)
        ));
    }

    #[test]
    fn failed_read_and_list_preserve_path_reason_and_body_live_and_on_replay() {
        let mut live = TranscriptModel::default();
        let t0 = Instant::now();
        live.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "r-missing".into(),
                name: "read_file".into(),
                summary: "src/missing.rs".into(),
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "r-missing".into(),
                name: "read_file".into(),
                ok: false,
                outcome: InvocationOutcome::Failed,
                summary: "src/missing.rs (No such file or directory)".into(),
                preview: "failed to read src/missing.rs: No such file or directory (os error 2)"
                    .into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "r-denied".into(),
                name: "read_file".into(),
                summary: "src/secret.env".into(),
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "r-denied".into(),
                name: "read_file".into(),
                ok: false,
                outcome: InvocationOutcome::Denied,
                summary: "permission denied".into(),
                preview: "permission denied".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "r-legacy".into(),
                name: "read_file".into(),
                summary: "bin.dat".into(),
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "r-legacy".into(),
                name: "read_file".into(),
                ok: false,
                outcome: InvocationOutcome::Failed,
                summary: "read_file failed".into(),
                preview: "\"bin.dat\" is not a supported UTF-8 text file. Use a tool for its file format.".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "l-fail".into(),
                name: "list_dir".into(),
                summary: "src/nope".into(),
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "l-fail".into(),
                name: "list_dir".into(),
                ok: false,
                outcome: InvocationOutcome::Failed,
                summary: "src/nope (not a directory)".into(),
                preview: "not a directory: src/nope".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            t0,
        );

        assert!(matches!(
            &live.entries()[0],
            TranscriptEntry::Tool { summary, output, status: ToolStatus::Failed, .. }
                if summary == "src/missing.rs (No such file or directory)"
                    && output.contains("No such file or directory")
        ));
        assert!(matches!(
            &live.entries()[1],
            TranscriptEntry::Tool { summary, output, status: ToolStatus::Denied, .. }
                if summary == "src/secret.env (permission denied)"
                    && output == "permission denied"
        ));
        assert!(matches!(
            &live.entries()[2],
            TranscriptEntry::Tool { summary, output, status: ToolStatus::Failed, .. }
                if summary == "bin.dat (not UTF-8 text)"
                    && output.contains("not a supported UTF-8 text file")
        ));
        assert!(matches!(
            &live.entries()[3],
            TranscriptEntry::Tool { summary, output, status: ToolStatus::Failed, .. }
                if summary == "src/nope (not a directory)"
                    && output == "not a directory: src/nope"
        ));

        let mut r_missing = ConversationItem::tool_result(
            "c1",
            "failed to read src/missing.rs: No such file or directory (os error 2)",
        );
        if let ConversationItem::ToolResult(res) = &mut r_missing {
            res.ok = Some(false);
            res.outcome = Some(InvocationOutcome::Failed);
        }
        let mut l_fail = ConversationItem::tool_result("c2", "not a directory: src/nope");
        if let ConversationItem::ToolResult(res) = &mut l_fail {
            res.ok = Some(false);
            res.outcome = Some(InvocationOutcome::Failed);
        }
        let mut replay = TranscriptModel::default();
        replay.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: r#"{"file_path":"src/missing.rs"}"#.into(),
                    },
                    protocol::ToolCall {
                        id: "c2".into(),
                        name: "list_dir".into(),
                        arguments: r#"{"file_path":"src/nope"}"#.into(),
                    },
                ],
            ),
            r_missing,
            l_fail,
        ]);
        assert!(matches!(
            &replay.entries()[0],
            TranscriptEntry::Tool { summary, output, status: ToolStatus::Failed, .. }
                if summary == "src/missing.rs (No such file or directory)"
                    && output.contains("No such file or directory")
        ));
        assert!(matches!(
            &replay.entries()[1],
            TranscriptEntry::Tool { summary, output, status: ToolStatus::Failed, .. }
                if summary == "src/nope (not a directory)"
                    && output == "not a directory: src/nope"
        ));
    }

    #[test]
    fn failed_grep_and_colon_read_preserve_reason_live_and_on_replay() {
        let mut live = TranscriptModel::default();
        let t0 = Instant::now();
        live.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "g-missing".into(),
                name: "grep".into(),
                summary: r#""foo" in src"#.into(),
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "g-missing".into(),
                name: "grep".into(),
                ok: false,
                outcome: InvocationOutcome::Failed,
                summary: "path not found".into(),
                preview: "path not found: src".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "g-denied".into(),
                name: "grep".into(),
                summary: r#""secret" in .env"#.into(),
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "g-denied".into(),
                name: "grep".into(),
                ok: false,
                outcome: InvocationOutcome::Denied,
                summary: "Tool call \"grep\" was not executed: denied\nextra".into(),
                preview: "permission denied".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolStarted {
                call_id: "r-colon".into(),
                name: "read_file".into(),
                summary: "a: b.txt".into(),
                display: None,
            },
            now(),
            t0,
        );
        live.apply_event(
            &SessionEvent::ToolFinished {
                call_id: "r-colon".into(),
                name: "read_file".into(),
                ok: false,
                outcome: InvocationOutcome::Failed,
                summary: "read_file failed".into(),
                preview: "failed to read a: b.txt: permission refused".into(),
                preview_truncated: false,
                display: None,
            },
            now(),
            t0,
        );

        assert!(matches!(
            &live.entries()[0],
            TranscriptEntry::Tool { summary, status: ToolStatus::Failed, .. }
                if summary == r#""foo" in src (path not found)"#
        ));
        assert!(matches!(
            &live.entries()[1],
            TranscriptEntry::Tool { summary, status: ToolStatus::Denied, .. }
                if summary == r#""secret" in .env (permission denied)"#
        ));
        assert!(matches!(
            &live.entries()[2],
            TranscriptEntry::Tool { summary, status: ToolStatus::Failed, .. }
                if summary == "a: b.txt (permission refused)"
        ));

        let mut g_replay = ConversationItem::tool_result("c1", "path not found: src");
        if let ConversationItem::ToolResult(res) = &mut g_replay {
            res.ok = Some(false);
            res.outcome = Some(InvocationOutcome::Failed);
        }
        let mut replay = TranscriptModel::default();
        replay.replace_items(&[
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c1".into(),
                    name: "grep".into(),
                    arguments: r#"{"pattern":"foo","path":"src"}"#.into(),
                }],
            ),
            g_replay,
        ]);
        assert!(matches!(
            &replay.entries()[0],
            TranscriptEntry::Tool { summary, output, status: ToolStatus::Failed, .. }
                if summary == r#""foo" in src (path not found)"#
                    && output == "path not found: src"
        ));
    }

    #[test]
    fn subagent_shell_failures_redact_raw_tool_names_and_read_list_keep_paths() {
        let t0 = Instant::now();

        let mut live = TranscriptModel::default();
        for (id, outcome, text) in [
            (
                "s-tok",
                InvocationOutcome::Failed,
                "Tool call \"spawn_agent\" was not executed: the response hit the output token limit, so its arguments may be truncated.",
            ),
            (
                "s-scope",
                InvocationOutcome::Denied,
                "tool 'spawn_agent' is not allowed in this agent session",
            ),
            (
                "s-def",
                InvocationOutcome::Denied,
                "[direct deferred tool call refused] Tool \"spawn_agent\" is deferred and hidden.",
            ),
        ] {
            live.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: id.into(),
                    name: "spawn_agent".into(),
                    summary: "spawn_agent".into(),
                    display: None,
                },
                now(),
                t0,
            );
            live.apply_event(
                &SessionEvent::ToolFinished {
                    call_id: id.into(),
                    name: "spawn_agent".into(),
                    ok: false,
                    outcome,
                    summary: text.into(),
                    preview: text.into(),
                    preview_truncated: false,
                    display: None,
                },
                now(),
                t0,
            );
        }

        for (idx, expected_reason) in [
            (0, "arguments truncated"),
            (1, "not allowed"),
            (2, "not loaded"),
        ] {
            match &live.entries()[idx] {
                TranscriptEntry::SubagentFailure { reason, detail, .. } => {
                    assert_eq!(reason, expected_reason);
                    assert!(!reason.contains("spawn_agent"), "{reason}");
                    assert!(!detail.contains("spawn_agent"), "{detail}");
                }
                other => panic!("expected SubagentFailure at {idx}, got {other:?}"),
            }
        }

        // read_file and list_dir keep path on shell-level Failed terminal results in live mode.
        let mut path_live = TranscriptModel::default();
        for (id, name, started, msg) in [
            (
                "r-bad",
                "read_file",
                "src/lib.rs",
                "invalid tool arguments: unknown field",
            ),
            (
                "l-unavail",
                "list_dir",
                "src/dir",
                "tool 'list_dir' is currently unavailable in this session",
            ),
        ] {
            path_live.apply_event(
                &SessionEvent::ToolStarted {
                    call_id: id.into(),
                    name: name.into(),
                    summary: started.into(),
                    display: None,
                },
                now(),
                t0,
            );
            path_live.apply_event(
                &SessionEvent::ToolFinished {
                    call_id: id.into(),
                    name: name.into(),
                    ok: false,
                    outcome: InvocationOutcome::Failed,
                    summary: msg.into(),
                    preview: msg.into(),
                    preview_truncated: false,
                    display: None,
                },
                now(),
                t0,
            );
        }
        assert!(matches!(
            &path_live.entries()[0],
            TranscriptEntry::Tool { summary, status: ToolStatus::Failed, .. }
                if summary == "src/lib.rs (invalid tool arguments: unknown field)"
        ));
        assert!(matches!(
            &path_live.entries()[1],
            TranscriptEntry::Tool { summary, status: ToolStatus::Failed, .. }
                if summary == "src/dir (tool 'list_dir' is currently unavailable in this session)"
        ));
    }

    #[test]
    fn format_turn_aborted_unifies_cancelled_and_reload_renders_partial_once() {
        assert_eq!(format_turn_aborted("cancelled"), "Turn interrupted");
        assert_eq!(format_turn_aborted("interrupted"), "Turn interrupted");
        assert_eq!(format_turn_aborted(""), "Turn interrupted");
        assert_eq!(
            format_turn_aborted("fork_boundary"),
            "Turn interrupted (fork_boundary)"
        );

        let mut model = TranscriptModel::default();
        let items = vec![
            ConversationItem::user("write a plan"),
            ConversationItem::Assistant(protocol::AssistantItem {
                content: "Step 1: partial".into(),
                tool_calls: vec![],
                created_at: None,
                display: None,
                phase: Some(protocol::AssistantPhase::PartialAnswer),
                responses_tool_ids_paired: None,
            }),
            ConversationItem::TurnAborted(protocol::TurnAbortedItem {
                reason: "cancelled".into(),
            }),
        ];
        model.replace_items(&items);
        let assistants: Vec<&str> = model
            .entries()
            .iter()
            .filter_map(|e| match e {
                TranscriptEntry::Assistant { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(assistants, vec!["Step 1: partial"]);
        let aborted: Vec<&str> = model
            .entries()
            .iter()
            .filter_map(|e| match e {
                TranscriptEntry::System { text, .. } if text.contains("Turn interrupted") => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(aborted, vec!["Turn interrupted"]);
    }
}
