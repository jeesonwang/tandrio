//! Map shell session events onto v2 session updates.
//!
//! Message upserts, tool updates, plan entries, diff changes, and terminal
//! bytes stay on the v2 shapes. Foreground state is idle, running, or
//! requires_action, and background output does not leave idle.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use agent_client_protocol::schema::v2;
use agent_client_protocol_schema::MaybeUndefined;
use base64::Engine;
use protocol::{InvocationOutcome, InvocationPhase};
use shell::{CompactionSummaryOp, CompactionTerminal, SessionEvent, StopCause, TurnOutcome};

use crate::observability::{
    CompactionEffect, CompactionPhase, CompactionProjection, ErrorPatch, SessionObservability,
    SummaryPatch, UsageRecord,
};
use tools::{
    DiffHunk, DiffLineKind, EditKind, ListRow, TodoStatus, ToolDisplayData, ToolDisplayStatus,
};

use crate::error::{AcpResult, ProtocolError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Running,
    RequiresAction,
}

/// Remembers foreground phase and how many interactions are still blocking it.
#[derive(Debug)]
pub(crate) struct V2ForegroundState {
    phase: Phase,
    pending: HashSet<String>,
    elicitations: HashSet<String>,
    idle_sent: bool,
    turn_open: bool,
}

impl Default for V2ForegroundState {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            pending: HashSet::new(),
            elicitations: HashSet::new(),
            idle_sent: false,
            turn_open: false,
        }
    }
}

impl V2ForegroundState {
    fn set(&mut self, phase: Phase) -> Option<v2::SessionUpdate> {
        if self.phase == phase {
            return None;
        }
        self.phase = phase;
        Some(state_update(phase))
    }

    fn hold(&mut self, id: String) -> Option<v2::SessionUpdate> {
        if self.idle_sent {
            return None;
        }
        self.pending.insert(id);
        self.set(Phase::RequiresAction)
    }

    fn release(&mut self, id: &str) -> Option<v2::SessionUpdate> {
        if !self.pending.remove(id)
            || !self.pending.is_empty()
            || !self.elicitations.is_empty()
            || self.idle_sent
        {
            return None;
        }
        self.set(Phase::Running)
    }

    fn open_elicitation(&mut self, id: String) -> Option<v2::SessionUpdate> {
        self.elicitations.insert(id);
        self.set(Phase::RequiresAction)
    }

    fn close_elicitation(&mut self, id: &str) -> Option<v2::SessionUpdate> {
        if !self.elicitations.remove(id) {
            return None;
        }
        if !self.elicitations.is_empty() || !self.pending.is_empty() {
            return None;
        }
        if self.turn_open && !self.idle_sent {
            self.set(Phase::Running)
        } else {
            self.idle_sent = true;
            self.turn_open = false;
            self.phase = Phase::Idle;
            Some(v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(
                v2::IdleStateUpdate::new(),
            )))
        }
    }

    fn start_phase(&self) -> Phase {
        if self.elicitations.is_empty() {
            Phase::Running
        } else {
            Phase::RequiresAction
        }
    }

    fn begin_turn(&mut self) -> Option<v2::SessionUpdate> {
        self.pending.clear();
        self.idle_sent = false;
        self.turn_open = true;
        self.set(self.start_phase())
    }

    fn end_turn(&mut self, reason: v2::StopReason) -> Option<v2::SessionUpdate> {
        self.pending.clear();
        self.turn_open = false;
        if !self.elicitations.is_empty() {
            self.idle_sent = false;
            return self.set(Phase::RequiresAction);
        }
        if self.idle_sent {
            return None;
        }
        self.idle_sent = true;
        self.phase = Phase::Idle;
        Some(v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(
            v2::IdleStateUpdate::new().stop_reason(reason),
        )))
    }
}

/// New owned allocations in the translator, excluding output SDK objects.
/// The current retained footprint separately covers capacity growth of old data.
pub(crate) fn retained_growth(event: &SessionEvent) -> Option<usize> {
    let hash_entry = 3usize * 128; // initial HashMap/HashSet capacity
    let local_id = "assistant-".len() + 20; // u64 local counter
    Some(match event {
        SessionEvent::TextDelta { .. } | SessionEvent::ReasoningDelta { .. } => local_id,
        SessionEvent::DisplayStarted { id, .. } => id.len(),
        SessionEvent::ToolPhaseChanged { call_id, .. } => hash_entry.saturating_add(call_id.len()),
        SessionEvent::InteractionOpened { key } => hash_entry
            .saturating_add("elicitation:".len())
            .saturating_add(key.len()),
        SessionEvent::ToolCallPrepared {
            call_id,
            display: Some(ToolDisplayData::Execute(_)),
            ..
        }
        | SessionEvent::ToolStarted {
            call_id,
            display: Some(ToolDisplayData::Execute(_)),
            ..
        } => hash_entry
            .saturating_add(call_id.len().saturating_mul(2))
            .saturating_add("agent-owned:".len()),
        SessionEvent::ToolOutputDelta { call_id, text, .. }
        | SessionEvent::ToolOutputBytes { call_id, text, .. } => {
            let terminal_bytes = match event {
                SessionEvent::ToolOutputBytes { bytes, .. } => bytes.len(),
                _ => text.len(),
            };
            // Terminals key/value, logs key/display id, and capacity for the
            // log bytes and chunk boundary.
            hash_entry
                .saturating_mul(2)
                .saturating_add(call_id.len().saturating_mul(4))
                .saturating_add("agent-owned:".len().saturating_mul(2))
                .saturating_add(terminal_bytes.max(8).saturating_mul(2))
                .saturating_add(4 * std::mem::size_of::<usize>())
                .saturating_add(std::mem::size_of::<crate::client_terminal::TerminalDisplay>())
        }
        SessionEvent::CompactionStarted { id, .. } | SessionEvent::CompactionSummary { id, .. } => {
            hash_entry.saturating_add(id.len())
        }
        _ => return None,
    })
}

fn state_update(phase: Phase) -> v2::SessionUpdate {
    let state = match phase {
        Phase::Idle => v2::StateUpdate::Idle(v2::IdleStateUpdate::new()),
        Phase::Running => v2::StateUpdate::Running(v2::RunningStateUpdate::new()),
        Phase::RequiresAction => {
            v2::StateUpdate::RequiresAction(v2::RequiresActionStateUpdate::new())
        }
    };
    v2::SessionUpdate::StateUpdate(state)
}

#[derive(Clone, Debug)]
struct OpenText {
    id: String,
    fresh: bool,
}

/// Translates one session's events. Message ids come from projection when the
/// shell reserved them, and from a local counter when a thought reopens.
#[derive(Debug, Default)]
pub(crate) struct V2Events {
    processing_retained: shell::EventRetainedOwner,
    foreground: V2ForegroundState,
    cwd: PathBuf,
    assistant: Option<OpenText>,
    thought: Option<OpenText>,
    local_ids: u64,
    cause: Option<StopCause>,
    observability: SessionObservability,
    compaction: CompactionProjection,
    terminals: HashMap<String, String>,
    logs: HashMap<String, crate::client_terminal::TerminalDisplay>,
}

impl V2Events {
    pub(crate) fn retained_bytes(&self) -> usize {
        let strings = self
            .foreground
            .pending
            .iter()
            .chain(self.foreground.elicitations.iter())
            .map(String::capacity)
            .sum::<usize>()
            .saturating_add(
                self.terminals
                    .iter()
                    .map(|(key, value)| key.capacity().saturating_add(value.capacity()))
                    .sum::<usize>(),
            );
        std::mem::size_of::<Self>()
            .saturating_add(self.cwd.as_os_str().len())
            .saturating_add(self.assistant.as_ref().map_or(0, |s| s.id.capacity()))
            .saturating_add(self.thought.as_ref().map_or(0, |s| s.id.capacity()))
            .saturating_add(strings)
            .saturating_add(self.compaction.retained_bytes())
            .saturating_add(crate::observability::hash_storage::<String, ()>(
                self.foreground.pending.capacity(),
            ))
            .saturating_add(crate::observability::hash_storage::<String, ()>(
                self.foreground.elicitations.capacity(),
            ))
            .saturating_add(crate::observability::hash_storage::<String, String>(
                self.terminals.capacity(),
            ))
            .saturating_add(crate::observability::hash_storage::<
                String,
                crate::client_terminal::TerminalDisplay,
            >(self.logs.capacity()))
            .saturating_add(
                self.logs
                    .iter()
                    .map(|(key, value)| key.capacity().saturating_add(value.retained_bytes()))
                    .sum::<usize>(),
            )
    }

    /// Existing state actually copied into this event's output. Finishing a
    /// turn or a tool never repeats the terminal log.
    pub(crate) fn retained_output_bound(&self, event: &SessionEvent) -> usize {
        match event {
            SessionEvent::TextDelta { .. } => self.assistant.as_ref().map_or(0, |open| {
                crate::processing::retained_json_bound(open.id.len())
            }),
            SessionEvent::ReasoningDelta { .. } => self.thought.as_ref().map_or(0, |open| {
                crate::processing::retained_json_bound(open.id.len())
            }),
            SessionEvent::ToolOutputDelta { call_id, .. }
            | SessionEvent::ToolOutputBytes { call_id, .. } => {
                self.logs.get(call_id).map_or(0, |log| {
                    crate::processing::retained_json_bound(log.snapshot_bytes().len())
                })
            }
            SessionEvent::CompactionFinished { .. } => {
                crate::processing::retained_json_bound(self.compaction.retained_bytes())
            }
            _ => 0,
        }
    }

    /// Root conversion funds this snapshot four times. Child conversion uses
    /// `retained_output_bound` because it has a different ownership peak.
    pub(crate) fn retained_root_output_bound(&self, event: &SessionEvent) -> usize {
        match event {
            SessionEvent::ToolOutputDelta { call_id, .. }
            | SessionEvent::ToolOutputBytes { call_id, .. } => {
                self.logs.get(call_id).map_or(0, |log| {
                    log.snapshot_bytes().len().div_ceil(3).saturating_mul(4)
                })
            }
            _ => self.retained_output_bound(event),
        }
    }

    pub(crate) fn set_cwd(&mut self, cwd: PathBuf) {
        self.cwd = cwd;
    }

    pub(crate) fn bind_processing(
        &mut self,
        admission: Option<std::sync::Arc<shell::EventProcessingAdmission>>,
    ) {
        self.processing_retained = shell::EventRetainedOwner::new(admission);
        self.processing_retained.replace(self.retained_bytes());
    }

    pub(crate) fn compaction_is_terminal(&self, id: &str) -> bool {
        self.compaction.is_terminal(id)
    }

    pub(crate) fn prepare_route_usage(
        &self,
        event: &SessionEvent,
        origin: shell::session::RouteUsageOrigin,
    ) -> AcpResult<Vec<v2::SessionUpdate>> {
        let mut next = self.observability;
        Ok(usage_record(next.observe_route(event, origin)?))
    }

    pub(crate) fn commit_usage(
        &mut self,
        event: &SessionEvent,
        origin: Option<shell::session::RouteUsageOrigin>,
    ) {
        self.observability.commit_usage(event, origin);
    }

    pub(crate) fn usage_snapshot(&self) -> SessionObservability {
        self.observability
    }

    pub(crate) fn prepare_translation(&mut self, event: &SessionEvent) -> AcpResult<()> {
        if let Some(growth) = retained_growth(event) {
            // Existing hash/vector capacity can double once for this insertion;
            // strings/chunks and initial three hash slots are counted below.
            let bound = self
                .retained_bytes()
                .saturating_mul(2)
                .saturating_add(growth);
            self.processing_retained
                .prepare_storage(bound)
                .map_err(|_| ProtocolError::internal("retained projection budget exhausted"))?;
        }
        Ok(())
    }
    pub(crate) fn translate(&mut self, event: &SessionEvent) -> AcpResult<Vec<v2::SessionUpdate>> {
        self.prepare_translation(event)?;
        self.translate_prepared(event)
    }
    /// The successful preflight above is the only fallible step before mutation.
    pub(crate) fn translate_prepared(
        &mut self,
        event: &SessionEvent,
    ) -> AcpResult<Vec<v2::SessionUpdate>> {
        let translated = self.translate_inner(event);
        // Publish even on a partially applied translation error. The source
        // growth claim is retired only after this actual owner was updated.
        self.processing_retained.replace(self.retained_bytes());
        translated
    }

    fn translate_inner(&mut self, event: &SessionEvent) -> AcpResult<Vec<v2::SessionUpdate>> {
        let mut updates = Vec::new();
        if let Some((title, details)) = super::background_report_text(event) {
            // Emit before the idle transition, without touching the open sample.
            updates.push(v2::SessionUpdate::Notice(
                v2::Notice::new(v2::NoticeSeverity::Info, title).description(details),
            ));
        }
        match event {
            SessionEvent::ConfigCommitted { config } => {
                let view =
                    crate::ConfigView::from_runtime(config, crate::ConfigCapabilities::default());
                updates.push(v2::SessionUpdate::ConfigOptionUpdate(
                    v2::ConfigOptionUpdate::new(view.v2_options),
                ));
            }

            SessionEvent::DisplayStarted { id, kind, .. } => match kind {
                protocol::DisplayKind::Assistant => {
                    self.thought = None;
                    self.assistant = Some(OpenText {
                        id: id.clone(),
                        fresh: true,
                    });
                }
                protocol::DisplayKind::Thought => {
                    self.thought = Some(OpenText {
                        id: id.clone(),
                        fresh: true,
                    });
                }
                _ => {}
            },
            SessionEvent::TextDelta { text } => {
                self.thought = None;
                updates.push(self.message_update(false, text));
            }
            SessionEvent::ReasoningDelta { text } => {
                updates.push(self.message_update(true, text));
            }
            SessionEvent::PromptStarted {
                prompt_id, text, ..
            } => {
                if let Some(state) = self.foreground.begin_turn() {
                    updates.push(user_message(prompt_id, text));
                    updates.push(state);
                } else {
                    updates.push(user_message(prompt_id, text));
                }
            }
            SessionEvent::BackgroundWakeStarted { .. } => {
                updates.extend(self.foreground.begin_turn());
            }
            SessionEvent::ToolPhaseChanged { call_id, phase } => {
                if let Some(state) = self.phase_interaction(call_id, *phase) {
                    updates.push(state);
                }
                updates.push(tool_status(call_id, phase_status(*phase)));
            }
            SessionEvent::ToolCallPrepared {
                call_id,
                name,
                summary,
                display,
            } => updates.push(self.tool_update(
                call_id,
                name,
                summary,
                display.as_ref(),
                v2::ToolCallStatus::Pending,
                None,
            )),
            SessionEvent::ToolStarted {
                call_id,
                name,
                summary,
                display,
            } => {
                if let Some(state) = self.foreground.release(call_id) {
                    updates.push(state);
                }
                self.note_terminal(call_id, display.as_ref(), &mut updates);
                updates.push(self.tool_update(
                    call_id,
                    name,
                    summary,
                    display.as_ref(),
                    v2::ToolCallStatus::InProgress,
                    None,
                ));
            }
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
                let terminal_bytes = match event {
                    SessionEvent::ToolOutputBytes { bytes, .. } => bytes.as_slice(),
                    _ => text.as_bytes(),
                };
                if self.terminals.contains_key(call_id) || is_terminal_tool(name) {
                    let terminal_id = self
                        .terminals
                        .entry(call_id.clone())
                        .or_insert_with(|| agent_owned_id(call_id))
                        .clone();
                    let display = self.logs.entry(call_id.clone()).or_insert_with(|| {
                        crate::client_terminal::TerminalDisplay::agent_owned(terminal_id.clone())
                    });
                    if display.record_private(terminal_bytes) {
                        updates.push(v2::SessionUpdate::TerminalOutputChunk(
                            v2::TerminalOutputChunk::new(
                                terminal_id.clone(),
                                encode_bytes(terminal_bytes),
                            ),
                        ));
                        updates.push(v2::SessionUpdate::TerminalUpdate(
                            v2::TerminalUpdate::new(terminal_id).output(v2::TerminalOutput::new(
                                encode_bytes(display.snapshot_bytes()),
                            )),
                        ));
                    }
                }
                updates.push(v2::SessionUpdate::ToolCallContentChunk(
                    v2::ToolCallContentChunk::new(call_id.clone(), text_tool(text)),
                ));
            }
            SessionEvent::ToolFinished {
                call_id,
                name,
                outcome,
                summary,
                preview,
                display,
                ..
            } => {
                if let Some(state) = self.foreground.release(call_id) {
                    updates.push(state);
                }
                let reason = failure_reason(*outcome, summary, preview);
                let status = outcome_status(*outcome);
                updates.push(self.tool_update(
                    call_id,
                    name,
                    summary,
                    display.as_ref(),
                    status,
                    reason.as_deref(),
                ));
            }
            SessionEvent::TodosUpdated { items, .. } => {
                updates.push(v2::SessionUpdate::PlanUpdate(v2::PlanUpdate::new(
                    v2::PlanUpdateContent::items(
                        "plan",
                        items
                            .iter()
                            .map(|item| {
                                let (status, priority) = match item.status {
                                    TodoStatus::InProgress => (
                                        v2::PlanEntryStatus::InProgress,
                                        v2::PlanEntryPriority::High,
                                    ),
                                    TodoStatus::Completed => (
                                        v2::PlanEntryStatus::Completed,
                                        v2::PlanEntryPriority::Medium,
                                    ),
                                    TodoStatus::Pending => (
                                        v2::PlanEntryStatus::Pending,
                                        v2::PlanEntryPriority::Medium,
                                    ),
                                    TodoStatus::Cancelled => (
                                        v2::PlanEntryStatus::Cancelled,
                                        v2::PlanEntryPriority::Medium,
                                    ),
                                };
                                v2::PlanEntry::new(item.content.clone(), priority, status)
                            })
                            .collect(),
                    ),
                )));
            }
            SessionEvent::Usage { .. } | SessionEvent::ModelWindows { .. } => {
                updates.extend(usage_record(self.observability.observe_event(event)));
            }
            SessionEvent::CommandsChanged { commands } => {
                updates.push(v2::SessionUpdate::AvailableCommandsUpdate(
                    v2::AvailableCommandsUpdate::new(crate::commands::v2_catalog_commands(
                        commands,
                    )),
                ));
            }
            SessionEvent::Notice { text } => {
                updates.extend(notice(v2::NoticeSeverity::Info, text, None))
            }
            SessionEvent::Error { message } => {
                updates.extend(notice(v2::NoticeSeverity::Error, "Error", Some(message)));
            }
            SessionEvent::Retrying { attempt, .. } => updates.extend(notice(
                v2::NoticeSeverity::Info,
                "Retrying",
                Some(&format!("attempt {attempt}")),
            )),
            SessionEvent::ImagesOmitted => {
                updates.extend(notice(v2::NoticeSeverity::Warning, "Images omitted", None));
            }
            SessionEvent::Stopped { cause, .. } => {
                self.cause = Some(cause.clone());
            }
            SessionEvent::InteractionOpened { key } => {
                if let Some(state) = self
                    .foreground
                    .open_elicitation(format!("elicitation:{key}"))
                {
                    updates.push(state);
                }
            }
            SessionEvent::InteractionClosed { key } => {
                if let Some(state) = self
                    .foreground
                    .close_elicitation(&format!("elicitation:{key}"))
                {
                    updates.push(state);
                }
            }
            SessionEvent::PromptCompletedBeforeStart {
                prompt_id,
                outcome,
                report_idle: true,
            } => {
                if self.foreground.turn_open
                    || !self.foreground.pending.is_empty()
                    || !self.foreground.elicitations.is_empty()
                {
                    return Err(ProtocolError::internal(
                        "cannot report an idle failure while another turn is active",
                    ));
                }
                // The accepted message ID is sufficient for the ACP upsert;
                // the client already owns the original submitted content.
                updates.push(v2::SessionUpdate::UserMessage(v2::UserMessage::new(
                    prompt_id.clone(),
                )));
                self.foreground.phase = Phase::Idle;
                self.foreground.idle_sent = true;
                updates.push(v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(
                    v2::IdleStateUpdate::new().stop_reason(stop_reason(outcome, None)),
                )));
            }
            SessionEvent::TurnEnded { outcome, .. } => {
                let reason = stop_reason(outcome, self.cause.as_ref());
                self.cause = None;
                if let Some(state) = self.foreground.end_turn(reason) {
                    updates.push(state);
                }
            }
            SessionEvent::CommandTerminal { id, name, ok } => {
                let display = crate::client_terminal::TerminalDisplay::agent_owned(format!(
                    "agent-owned:{id}"
                ));
                let mut update =
                    v2::TerminalUpdate::new(display.reference_id()).command(name.clone());
                if *ok {
                    update = update.exit_status(v2::TerminalExitStatus::new().exit_code(0));
                }
                updates.push(v2::SessionUpdate::TerminalUpdate(update));
            }
            SessionEvent::SkillInvocationUpdated {
                prompt_id,
                phase,
                outcome,
                display,
                error,
            } => {
                if let Some(state) = match phase {
                    Some(InvocationPhase::AwaitingPermission) => {
                        self.foreground.hold(prompt_id.clone())
                    }
                    Some(_) | None => self.foreground.release(prompt_id),
                } {
                    updates.push(state);
                }
                let name = display
                    .as_ref()
                    .map(|skill| skill.name.clone())
                    .unwrap_or_else(|| "skill".into());
                let status = match outcome {
                    Some(outcome) => outcome_status(*outcome),
                    None => phase_status(phase.unwrap_or(InvocationPhase::Preparing)),
                };
                updates.push(self.tool_update(
                    prompt_id,
                    &name,
                    error.as_deref().unwrap_or(&name),
                    None,
                    status,
                    error.as_deref(),
                ));
            }
            SessionEvent::CompactionStarted { id, .. } => {
                updates.extend(map_v2(
                    self.compaction.start(id.clone()).unwrap_or_default(),
                ));
            }
            SessionEvent::CompactionFinished {
                id, status, error, ..
            } => {
                updates.extend(map_v2(
                    self.compaction
                        .finish(id, phase(*status), error.clone())
                        .unwrap_or_default(),
                ));
            }
            SessionEvent::CompactionSummary { id, text, op, .. } => {
                let effects = match op {
                    CompactionSummaryOp::Append => self.compaction.append_summary(id, text),
                    CompactionSummaryOp::Replace => self.compaction.publish_retained(id, text),
                    CompactionSummaryOp::Clear => self.compaction.clear_summary(id),
                };
                updates.extend(map_v2(effects.unwrap_or_default()));
            }
            SessionEvent::StreamStarted => {
                self.thought = None;
                self.assistant = None;
            }
            SessionEvent::ToolCallWriting { .. }
            | SessionEvent::ReasoningStarted
            | SessionEvent::ReasoningFinished { .. }
            | SessionEvent::RetryAttemptStarted { .. }
            | SessionEvent::PromptQueued { .. }
            | SessionEvent::PromptQueueState { .. }
            | SessionEvent::PromptSteered { .. }
            | SessionEvent::TurnPreparing { .. }
            | SessionEvent::OperationStarted { .. }
            | SessionEvent::OperationFinished { .. }
            | SessionEvent::CompactionCompleted { .. }
            | SessionEvent::ExtensionOperationUpdated { .. }
            | SessionEvent::McpServersUpdated { .. }
            | SessionEvent::SubagentUpdated { .. }
            | SessionEvent::AgentMessageReceived { .. }
            | SessionEvent::SubagentStatusChanged { .. }
            | SessionEvent::PromptCompletedBeforeStart {
                report_idle: false, ..
            }
            | SessionEvent::ToolTerminalAvailable { .. }
            | SessionEvent::ForkBarrier { .. }
            | SessionEvent::OutputBarrier { .. }
            | SessionEvent::HistoryPosition { .. }
            | SessionEvent::ToolCallReconciled { .. }
            | SessionEvent::SubagentTranscript { .. }
            | SessionEvent::TaskStarted { .. }
            | SessionEvent::TaskCompleted { .. }
            | SessionEvent::EffectivePermissionModeChanged { .. } => {}
        }
        Ok(updates)
    }

    /// Preview the echo and phase change without opening a foreground turn.
    pub(crate) fn preview_prompt_start(&self, id: &str, text: &str) -> Vec<v2::SessionUpdate> {
        let phase = self.foreground.start_phase();
        let mut updates = vec![user_message(id, text)];
        if self.foreground.phase != phase {
            updates.push(state_update(phase));
        }
        updates
    }

    /// Size the next text update without advancing the actual stream or id counter.
    pub(crate) fn preview_assistant_text(&self, text: &str) -> v2::SessionUpdate {
        let mut preview = Self {
            assistant: self.assistant.clone(),
            local_ids: self.local_ids,
            ..Self::default()
        };
        preview.message_update(false, text)
    }

    fn message_update(&mut self, thought: bool, text: &str) -> v2::SessionUpdate {
        let open = if thought {
            if self.thought.is_none() {
                self.local_ids = self.local_ids.saturating_add(1);
                self.thought = Some(OpenText {
                    id: format!("thought-{}", self.local_ids),
                    fresh: true,
                });
            }
            self.thought.as_mut().expect("thought")
        } else {
            if self.assistant.is_none() {
                self.local_ids = self.local_ids.saturating_add(1);
                self.assistant = Some(OpenText {
                    id: format!("assistant-{}", self.local_ids),
                    fresh: true,
                });
            }
            self.assistant.as_mut().expect("assistant")
        };
        let id = open.id.clone();
        if text.is_empty() {
            open.fresh = false;
            return message_upsert(thought, id, MaybeUndefined::Null);
        }
        if open.fresh {
            open.fresh = false;
            let block = v2::ContentBlock::Text(v2::TextContent::new(text.to_string()));
            return message_upsert(thought, id, MaybeUndefined::Value(vec![block]));
        }
        let chunk = v2::ContentChunk::new(
            v2::ContentBlock::Text(v2::TextContent::new(text.to_string())),
            id,
        );
        if thought {
            v2::SessionUpdate::AgentThoughtChunk(chunk)
        } else {
            v2::SessionUpdate::AgentMessageChunk(chunk)
        }
    }

    fn phase_interaction(
        &mut self,
        call_id: &str,
        phase: InvocationPhase,
    ) -> Option<v2::SessionUpdate> {
        if phase == InvocationPhase::AwaitingPermission {
            self.foreground.hold(call_id.to_string())
        } else {
            self.foreground.release(call_id)
        }
    }

    fn tool_update(
        &self,
        call_id: &str,
        name: &str,
        summary: &str,
        display: Option<&ToolDisplayData>,
        status: v2::ToolCallStatus,
        reason: Option<&str>,
    ) -> v2::SessionUpdate {
        let stage = match status {
            v2::ToolCallStatus::Pending | v2::ToolCallStatus::InProgress => {
                super::DisplayStage::Preview
            }
            _ => super::DisplayStage::Result,
        };
        let (kind, locations, mut content) =
            display_parts(&self.cwd, call_id, name, display, stage);
        if let Some(reason) = reason {
            content.insert(0, text_tool(reason));
        }
        v2::SessionUpdate::ToolCallUpdate(
            v2::ToolCallUpdate::new(call_id)
                .title(summary_or(summary, name))
                .name(name.to_string())
                .kind(kind)
                .status(status)
                .locations(locations)
                .content(content),
        )
    }

    fn note_terminal(
        &mut self,
        call_id: &str,
        display: Option<&ToolDisplayData>,
        updates: &mut Vec<v2::SessionUpdate>,
    ) {
        let Some(ToolDisplayData::Execute(execute)) = display else {
            return;
        };
        let terminal_id = agent_owned_id(call_id);
        self.terminals
            .insert(call_id.to_string(), terminal_id.clone());
        updates.push(v2::SessionUpdate::TerminalUpdate(
            v2::TerminalUpdate::new(terminal_id).command(execute.command.clone()),
        ));
    }
}

fn usage_record(record: Option<UsageRecord>) -> Vec<v2::SessionUpdate> {
    let Some(record) = record else {
        return Vec::new();
    };

    let mut update = v2::UsageUpdate::new(record.used, record.size);
    if let Some(cost) = record.cost {
        update = update.cost(v2::Cost::new(cost.amount, cost.currency));
    }
    vec![v2::SessionUpdate::UsageUpdate(update)]
}

fn phase(status: CompactionTerminal) -> CompactionPhase {
    match status {
        CompactionTerminal::Completed => CompactionPhase::Completed,
        CompactionTerminal::Failed => CompactionPhase::Failed,
        CompactionTerminal::Cancelled => CompactionPhase::Cancelled,
    }
}

fn v2_status(status: CompactionPhase) -> v2::CompactionStatus {
    match status {
        CompactionPhase::InProgress => v2::CompactionStatus::InProgress,
        CompactionPhase::Completed => v2::CompactionStatus::Completed,
        CompactionPhase::Failed => v2::CompactionStatus::Failed,
        CompactionPhase::Cancelled => v2::CompactionStatus::Cancelled,
    }
}

fn map_v2(effects: Vec<CompactionEffect>) -> Vec<v2::SessionUpdate> {
    effects
        .into_iter()
        .map(|effect| match effect {
            CompactionEffect::Chunk { id, text } => {
                v2::SessionUpdate::CompactionSummaryChunk(v2::CompactionSummaryChunk::new(
                    id,
                    v2::ContentBlock::Text(v2::TextContent::new(text)),
                ))
            }
            CompactionEffect::Update {
                id,
                status,
                summary,
                error,
            } => {
                let mut update = v2::CompactionUpdate::new(id, v2_status(status));
                update = match summary {
                    SummaryPatch::Unchanged => update,
                    SummaryPatch::Clear => update.summary(MaybeUndefined::Null),
                    SummaryPatch::Replace(text) => {
                        update.summary(vec![v2::ContentBlock::Text(v2::TextContent::new(text))])
                    }
                };
                update = match error {
                    ErrorPatch::Unchanged => update,
                    ErrorPatch::Clear => update.error(MaybeUndefined::Null),
                    ErrorPatch::Set(message) => update.error(message),
                };
                v2::SessionUpdate::CompactionUpdate(update)
            }
        })
        .collect()
}

fn user_message(id: &str, text: &str) -> v2::SessionUpdate {
    v2::SessionUpdate::UserMessage(
        v2::UserMessage::new(id).content(vec![v2::ContentBlock::Text(v2::TextContent::new(
            text.to_string(),
        ))]),
    )
}

fn message_upsert(
    thought: bool,
    id: String,
    content: MaybeUndefined<Vec<v2::ContentBlock>>,
) -> v2::SessionUpdate {
    if thought {
        v2::SessionUpdate::AgentThought(v2::AgentThought::new(id).content(content))
    } else {
        v2::SessionUpdate::AgentMessage(v2::AgentMessage::new(id).content(content))
    }
}

fn encode_bytes(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub(crate) fn is_terminal_tool(name: &str) -> bool {
    matches!(name, "bash" | "get_task_output" | "kill_task")
}

fn tool_status(call_id: &str, status: v2::ToolCallStatus) -> v2::SessionUpdate {
    v2::SessionUpdate::ToolCallUpdate(v2::ToolCallUpdate::new(call_id).status(status))
}

fn notice(
    severity: v2::NoticeSeverity,
    title: &str,
    description: Option<&str>,
) -> Vec<v2::SessionUpdate> {
    let title = title.trim();
    if title.is_empty() {
        return Vec::new();
    }
    let mut notice = v2::Notice::new(severity, title.to_string());
    if let Some(description) = description.map(str::trim).filter(|text| !text.is_empty()) {
        notice = notice.description(description.to_string());
    }
    vec![v2::SessionUpdate::Notice(notice)]
}

fn outcome_status(outcome: InvocationOutcome) -> v2::ToolCallStatus {
    match outcome {
        InvocationOutcome::Succeeded => v2::ToolCallStatus::Completed,
        InvocationOutcome::Cancelled => v2::ToolCallStatus::Cancelled,
        InvocationOutcome::Denied
        | InvocationOutcome::Failed
        | InvocationOutcome::TimedOut
        | InvocationOutcome::Skipped => v2::ToolCallStatus::Failed,
    }
}

fn phase_status(phase: InvocationPhase) -> v2::ToolCallStatus {
    match phase {
        InvocationPhase::Preparing | InvocationPhase::AwaitingPermission => {
            v2::ToolCallStatus::Pending
        }
        InvocationPhase::WaitingForExecution | InvocationPhase::Running => {
            v2::ToolCallStatus::InProgress
        }
    }
}

fn failure_reason(outcome: InvocationOutcome, summary: &str, preview: &str) -> Option<String> {
    let fallback = match outcome {
        InvocationOutcome::Succeeded => return None,
        InvocationOutcome::Denied => "permission denied",
        InvocationOutcome::Cancelled => "cancelled",
        InvocationOutcome::TimedOut => "timed out",
        InvocationOutcome::Skipped => "skipped",
        InvocationOutcome::Failed => "failed",
    };
    Some(first_text(&[summary, preview, fallback]).to_string())
}

fn first_text<'a>(parts: &[&'a str]) -> &'a str {
    parts
        .iter()
        .copied()
        .find(|part| !part.trim().is_empty())
        .unwrap_or("failed")
}

fn summary_or(summary: &str, name: &str) -> String {
    if summary.trim().is_empty() {
        name.to_string()
    } else {
        summary.to_string()
    }
}

fn text_tool(text: &str) -> v2::ToolCallContent {
    v2::ToolCallContent::Content(Box::new(v2::Content::new(v2::ContentBlock::Text(
        v2::TextContent::new(text.to_string()),
    ))))
}

fn agent_owned_id(call_id: &str) -> String {
    format!("agent-owned:{call_id}")
}

pub(crate) fn display_parts(
    cwd: &std::path::Path,
    call_id: &str,
    name: &str,
    display: Option<&ToolDisplayData>,
    stage: super::DisplayStage,
) -> (
    v2::ToolKind,
    Vec<v2::ToolCallLocation>,
    Vec<v2::ToolCallContent>,
) {
    let Some(display) = display else {
        return (kind_for_name(name), Vec::new(), Vec::new());
    };
    match display {
        ToolDisplayData::Execute(execute) => {
            let mut content = vec![text_tool(&execute.command)];
            if execute.task_id.is_some() {
                let display =
                    crate::client_terminal::TerminalDisplay::agent_owned(agent_owned_id(call_id));
                content.push(v2::ToolCallContent::Terminal(v2::Terminal::new(
                    display.reference_id(),
                )));
            }
            (v2::ToolKind::Execute, Vec::new(), content)
        }
        ToolDisplayData::Edit(edit) => {
            let kind = match edit.kind {
                EditKind::Delete => v2::ToolKind::Delete,
                EditKind::Create | EditKind::Update => v2::ToolKind::Edit,
            };
            let path = absolute_path(cwd, &edit.path);
            let location = v2::ToolCallLocation::new(path.clone());
            let unclassified = stage.unclassified_write(name, edit);
            let first = if unclassified {
                text_tool(&format!("Write {}", path.display()))
            } else {
                let change = match edit.kind {
                    EditKind::Delete => v2::DiffChange::delete(path),
                    EditKind::Create => v2::DiffChange::add(path),
                    EditKind::Update => v2::DiffChange::modify(path),
                }
                .file_type(v2::DiffFileType::Text);
                v2::ToolCallContent::Diff(v2::Diff::new(vec![change]))
            };
            let mut content = vec![first];
            // Display hunks may be truncated and do not carry the original line endings.
            let observed = observed_diff(&edit.hunks);
            if !observed.is_empty() {
                content.push(text_tool(&observed));
            }
            if let Some(preview) = &edit.preview {
                if unclassified || !preview.is_empty() {
                    content.push(text_tool(preview));
                }
            }
            (kind, vec![location], content)
        }
        ToolDisplayData::Read(read) => (
            v2::ToolKind::Read,
            vec![location_line(&read.path, read.start_line)],
            vec![text_tool(&read.content)],
        ),
        ToolDisplayData::Search(search) => {
            let locations = search
                .groups
                .iter()
                .map(|group| {
                    let line = group.lines.first().map(|line| line.line_number);
                    match line {
                        Some(line) => location_line(&group.path, line),
                        None => v2::ToolCallLocation::new(PathBuf::from(&group.path)),
                    }
                })
                .collect();
            (
                v2::ToolKind::Search,
                locations,
                vec![text_tool(&search.pattern)],
            )
        }
        ToolDisplayData::List(list) => {
            let mut locations = vec![v2::ToolCallLocation::new(PathBuf::from(&list.root))];
            for row in &list.rows {
                match row {
                    ListRow::File { path, .. } | ListRow::Directory { path, .. } => {
                        locations.push(v2::ToolCallLocation::new(PathBuf::from(path)));
                    }
                    ListRow::Summary { .. } | ListRow::Notice { .. } => {}
                }
            }
            (v2::ToolKind::Read, locations, Vec::new())
        }
        ToolDisplayData::Task(task) => {
            let mut content = Vec::new();
            for item in &task.tasks {
                content.push(v2::ToolCallContent::Terminal(v2::Terminal::new(
                    item.id.clone(),
                )));
                if !item.output.is_empty() {
                    content.push(text_tool(&item.output));
                }
                if let ToolDisplayStatus::Failed { .. } | ToolDisplayStatus::Signaled { .. } =
                    item.status
                {
                    content.push(text_tool("failed"));
                }
            }
            (v2::ToolKind::Execute, Vec::new(), content)
        }
        ToolDisplayData::Mcp(mcp) => (
            v2::ToolKind::Fetch,
            Vec::new(),
            vec![text_tool(&format!(
                "{}\n{}",
                mcp.arguments_preview, mcp.result_preview
            ))],
        ),
        ToolDisplayData::Skill(skill) => {
            let locations = if skill.base_directory.is_empty() {
                Vec::new()
            } else {
                vec![v2::ToolCallLocation::new(PathBuf::from(
                    &skill.base_directory,
                ))]
            };
            (
                v2::ToolKind::Other,
                locations,
                vec![text_tool(&skill.body_preview)],
            )
        }
        ToolDisplayData::PermissionDetails(text) => {
            (kind_for_name(name), Vec::new(), vec![text_tool(text)])
        }
    }
}

fn kind_for_name(name: &str) -> v2::ToolKind {
    match name {
        "read_file" | "list_dir" => v2::ToolKind::Read,
        "grep" | "tool_search" => v2::ToolKind::Search,
        "write_file" | "edit_file" => v2::ToolKind::Edit,
        "bash" | "get_task_output" | "kill_task" => v2::ToolKind::Execute,
        "todo_write" => v2::ToolKind::Think,
        _ => v2::ToolKind::Other,
    }
}

fn location_line(path: &str, line: usize) -> v2::ToolCallLocation {
    let line = u32::try_from(line).ok();
    v2::ToolCallLocation::new(PathBuf::from(path)).line(line)
}

fn absolute_path(cwd: &std::path::Path, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

pub(super) fn observed_diff(hunks: &[DiffHunk]) -> String {
    let mut observed = String::new();
    for hunk in hunks {
        if !hunk.header.is_empty() {
            observed.push_str(&hunk.header);
            observed.push('\n');
        }
        for line in &hunk.lines {
            match line.kind {
                DiffLineKind::Context => observed.push(' '),
                DiffLineKind::Delete => observed.push('-'),
                DiffLineKind::Insert => observed.push('+'),
                DiffLineKind::Hunk => {}
            }
            observed.push_str(&line.text);
            observed.push('\n');
        }
    }
    observed.pop();
    observed
}

fn stop_reason(outcome: &TurnOutcome, cause: Option<&StopCause>) -> v2::StopReason {
    let finished_normally = matches!(
        outcome,
        TurnOutcome::Completed { .. } | TurnOutcome::Empty | TurnOutcome::PermissionDenied
    );
    let cancelled =
        matches!(outcome, TurnOutcome::Cancelled) || matches!(cause, Some(StopCause::Cancel));
    if cancelled && !finished_normally {
        return v2::StopReason::Cancelled;
    }
    if matches!(cause, Some(StopCause::ProviderRefusal)) {
        return v2::StopReason::Refusal;
    }
    if matches!(cause, Some(StopCause::TokenLimit)) {
        return v2::StopReason::MaxTokens;
    }
    if matches!(cause, Some(StopCause::RequestLimit))
        || matches!(outcome, TurnOutcome::MaxTurnsReached { .. })
    {
        return v2::StopReason::MaxTurnRequests;
    }
    if matches!(cause, Some(StopCause::Stationarity))
        || matches!(outcome, TurnOutcome::StationarityEnded)
    {
        return error_stop("stationarity");
    }
    if let TurnOutcome::Error { message } = outcome {
        return error_stop(message);
    }
    if let TurnOutcome::RejectedInteraction { code, message } = outcome {
        return v2::StopReason::Error(
            v2::ErrorStopReason::new().error(v2::Error::new(*code, message)),
        );
    }
    if matches!(cause, Some(StopCause::Error)) {
        return error_stop("turn failed");
    }
    v2::StopReason::EndTurn
}

fn error_stop(message: &str) -> v2::StopReason {
    v2::StopReason::Error(
        v2::ErrorStopReason::new().error(v2::Error::new(ProtocolError::INTERNAL_ERROR, message)),
    )
}

#[cfg(test)]
mod tests {
    fn live_edit_update(hunks: Vec<DiffHunk>, preview: Option<&str>) -> serde_json::Value {
        let mut events = V2Events::default();
        events.set_cwd(PathBuf::from("/workspace"));
        let updates = events
            .translate(&SessionEvent::ToolCallPrepared {
                call_id: "edit-1".into(),
                name: "edit_file".into(),
                summary: "edit f".into(),
                display: Some(ToolDisplayData::Edit(tools::EditDisplay {
                    path: "f".into(),
                    kind: EditKind::Update,
                    prior_existence_unknown: false,
                    hunks,
                    additions: 1,
                    deletions: 1,
                    line_count: None,
                    preview: preview.map(str::to_owned),
                })),
            })
            .unwrap();
        serde_json::to_value(&updates[0]).unwrap()
    }

    #[test]
    fn write_preview_keeps_path_and_content_without_declaring_creation() {
        let args = serde_json::json!({"file_path": "f", "content": "sample"});
        let display = tools::started_display("write_file", &args);
        let mut events = V2Events::default();
        events.set_cwd(PathBuf::from("/workspace"));
        for event in [
            SessionEvent::ToolCallPrepared {
                call_id: "write-1".into(),
                name: "write_file".into(),
                summary: "write f".into(),
                display: display.clone(),
            },
            SessionEvent::ToolStarted {
                call_id: "write-1".into(),
                name: "write_file".into(),
                summary: "write f".into(),
                display,
            },
        ] {
            let updates = events.translate(&event).unwrap();
            let update = serde_json::to_value(&updates[0]).unwrap();
            assert_eq!(update["sessionUpdate"], "tool_call_update");
            assert_eq!(update["toolCallId"], "write-1");
            assert_eq!(update["kind"], "edit");
            assert_eq!(
                update["locations"],
                serde_json::json!([{"path":"/workspace/f"}])
            );
            assert_eq!(
                update["content"],
                serde_json::json!([text_tool("Write /workspace/f"), text_tool("sample")])
            );
        }
    }

    #[test]
    fn completed_protected_write_projects_neutral_content_in_both_versions() {
        let display = serde_json::from_value(serde_json::json!({
            "type":"edit","data":{"path":"note","kind":"update","prior_existence_unknown":true,
                "hunks":[],"additions":0,"deletions":0,"line_count":1,"preview":"replacement"}
        }))
        .unwrap();
        let event = SessionEvent::tool_finished(
            "write-1",
            "write_file",
            InvocationOutcome::Succeeded,
            "note (1 line)",
            "wrote 1 line",
            false,
            Some(display),
        );
        let cwd = PathBuf::from("/workspace");
        let v1 = crate::events::V1Events::default()
            .translate(&cwd, &event)
            .unwrap();
        let mut events = V2Events::default();
        events.set_cwd(cwd);
        let v2 = events.translate(&event).unwrap();
        for update in [
            serde_json::to_value(&v1[0]).unwrap(),
            serde_json::to_value(&v2[0]).unwrap(),
        ] {
            assert_eq!(update["status"], "completed");
            assert_eq!(update["toolCallId"], "write-1");
            assert_eq!(update["locations"][0]["path"], "/workspace/note");
            let blocks = update["content"].as_array().unwrap();
            assert_eq!(blocks.len(), 2);
            assert!(blocks.iter().all(|block| block["type"] == "content"));
            assert!(blocks[0]["content"]["text"]
                .as_str()
                .unwrap()
                .starts_with("Write /workspace/note"));
            assert_eq!(blocks[1]["content"]["text"], "replacement");
        }
    }

    #[test]
    fn live_edit_preserves_observed_lines_without_claiming_a_patch() {
        let lines = [
            (DiffLineKind::Delete, Some(1), None, "a"),
            (DiffLineKind::Insert, None, Some(1), "b"),
        ]
        .into_iter()
        .map(|(kind, old_line, new_line, text)| tools::DiffLine {
            kind,
            old_line,
            new_line,
            text: text.into(),
        })
        .collect();
        let update = live_edit_update(
            vec![DiffHunk {
                header: "@@ -1 +1 @@".into(),
                lines,
            }],
            None,
        );
        let diff = &update["content"][0];
        assert!(
            diff.get("patch").is_none(),
            "line-ending information is unavailable"
        );
        assert_eq!(diff["changes"][0]["path"], "/workspace/f");
        assert_eq!(diff["changes"][0]["operation"], "modify");
        assert_eq!(
            update["content"][1]["content"]["text"],
            "@@ -1 +1 @@\n-a\n+b"
        );
    }

    #[test]
    fn live_edit_resolves_location_and_keeps_preview_only_as_text() {
        let update = live_edit_update(vec![], Some("sample"));
        assert_eq!(update["locations"][0]["path"], "/workspace/f");
        assert!(update["content"][0].get("patch").is_none());
        assert_eq!(update["content"][1]["content"]["text"], "sample");
        let empty = live_edit_update(vec![], None);
        assert_eq!(empty["content"].as_array().unwrap().len(), 1);
        assert!(empty["content"][0].get("patch").is_none());
    }

    #[test]
    fn child_terminal_bound_covers_live_dto_and_json_snapshot() {
        use super::*;
        let mut events = V2Events::default();
        let initial = SessionEvent::ToolOutputBytes {
            call_id: "child-terminal".into(),
            name: "bash".into(),
            text: "x".repeat(8192),
            bytes: vec![0xff; 8192],
        };
        events.translate(&initial).unwrap();
        let suffix = SessionEvent::ToolOutputBytes {
            call_id: "child-terminal".into(),
            name: "bash".into(),
            text: "y".into(),
            bytes: vec![1],
        };
        let child_bound = events.retained_output_bound(&suffix);
        let dto = events.translate(&suffix).unwrap();
        let json = serde_json::to_value(&dto).unwrap();
        let snapshot = json
            .as_array()
            .unwrap()
            .iter()
            .find_map(|update| {
                (update["sessionUpdate"] == "terminal_update")
                    .then(|| update["output"]["data"].as_str())
                    .flatten()
            })
            .unwrap();
        assert!(
            child_bound >= snapshot.len() * 2,
            "child transaction must fund simultaneous DTO and JSON snapshots"
        );
        assert!(!dto.is_empty());
    }

    #[test]
    fn reported_unstarted_failure_never_closes_an_active_turn() {
        use super::*;
        let mut events = V2Events::default();
        events
            .translate(&SessionEvent::PromptStarted {
                prompt_id: "running".into(),
                text: "running".into(),
                skill_name: None,
            })
            .unwrap();
        let outcome = TurnOutcome::Error {
            message: "answer failed".into(),
        };
        let neutral = events
            .translate(&SessionEvent::PromptCompletedBeforeStart {
                prompt_id: "queued".into(),
                outcome: outcome.clone(),
                report_idle: false,
            })
            .unwrap();
        assert!(neutral.is_empty());
        assert!(events
            .translate(&SessionEvent::PromptCompletedBeforeStart {
                prompt_id: "queued".into(),
                outcome,
                report_idle: true,
            })
            .is_err());
        let end = events
            .translate(&SessionEvent::TurnEnded {
                report: None,
                prompt_id: "running".into(),
                outcome: TurnOutcome::Cancelled,
            })
            .unwrap();
        assert!(end.iter().any(|update| matches!(
            update,
            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(_))
        )));
    }

    #[tokio::test]
    async fn retained_terminal_storage_outlives_source_and_releases_with_translator() {
        use std::sync::Arc;
        let budget = protocol::ContentBudget::new(64, 256 * 1024);
        let admission = shell::EventProcessingAdmission::new(budget.clone(), |_, _| {
            shell::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 64 * 1024,
                retained_growth: 16 * 1024,
            }
        })
        .unwrap();
        let (sender, mut receiver) = shell::session_event_channel();
        let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let mut translator = V2Events::default();
        translator.bind_processing(Some(admission.clone()));
        let baseline = budget.snapshot().bytes;
        for _ in 0..2 {
            sender
                .send(SessionEvent::ToolOutputBytes {
                    call_id: "call".into(),
                    name: "bash".into(),
                    text: "�".repeat(1024),
                    bytes: vec![0xff; 1024],
                })
                .unwrap();
            let event = receiver.recv().await.unwrap();
            let token = receiver.last_write_token().unwrap();
            let workspace = receiver.processing_workspace(Some(token)).unwrap();
            let before = budget.snapshot();
            let pressure = budget
                .try_reserve(0, before.max_bytes - before.bytes)
                .unwrap();
            protocol::with_content_workspace(Some(Arc::clone(&workspace)), async {
                let updates = translator.translate(&event).unwrap();
                assert_eq!(updates.len(), 3);
            })
            .await;
            drop(pressure);
            receiver.finish_write_token(token);
            drop((workspace, event));
            assert!(
                budget.snapshot().bytes >= baseline + translator.retained_bytes(),
                "actual retained logs remain paid after source retirement"
            );
        }
        let replay = translator.logs["call"].v2_replay();
        assert_eq!(replay.snapshot, vec![0xff; 2048]);
        assert_eq!(replay.chunks.concat(), replay.snapshot);
        drop(translator);
        assert_eq!(budget.snapshot().bytes, baseline);
        drop((receiver, sender, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    use super::*;

    #[test]
    fn idle_elicitation_requires_action_until_the_last_close() {
        let mut events = V2Events::default();
        let ended = events
            .translate(&SessionEvent::TurnEnded {
                report: None,
                prompt_id: "u1".into(),
                outcome: TurnOutcome::Completed {
                    final_text: "done".into(),
                },
            })
            .unwrap();
        assert!(ended.iter().any(|update| matches!(
            update,
            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(_))
        )));
        let opened = events
            .translate(&SessionEvent::InteractionOpened { key: "e1".into() })
            .unwrap();
        assert!(
            opened.iter().any(|update| matches!(
                update,
                v2::SessionUpdate::StateUpdate(v2::StateUpdate::RequiresAction(_))
            )),
            "an elicitation opened while idle must require action"
        );
        assert!(
            opened.iter().all(|update| !matches!(
                update,
                v2::SessionUpdate::UserMessage(_)
                    | v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(_))
            )),
            "idle elicitation must not invent a prompt"
        );
        let started = events
            .translate(&SessionEvent::PromptStarted {
                prompt_id: "u2".into(),
                text: "next".into(),
                skill_name: None,
            })
            .unwrap();
        assert!(
            started.iter().all(|update| !matches!(
                update,
                v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(_))
            )),
            "PromptStarted must not clear an open elicitation"
        );
        let closed = events
            .translate(&SessionEvent::InteractionClosed { key: "e1".into() })
            .unwrap();
        assert!(closed.iter().any(|update| matches!(
            update,
            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(_))
        )));
    }

    #[test]
    fn pending_interactions_hold_requires_action_until_all_release() {
        let mut events = V2Events::default();
        let started = events
            .translate(&SessionEvent::PromptStarted {
                prompt_id: "u1".into(),
                text: "go".into(),
                skill_name: None,
            })
            .unwrap();
        assert!(started.iter().any(|update| matches!(
            update,
            v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(_))
        )));
        let first = events
            .translate(&SessionEvent::ToolPhaseChanged {
                call_id: "a".into(),
                phase: InvocationPhase::AwaitingPermission,
            })
            .unwrap();
        assert!(first.iter().any(|update| {
            matches!(
                update,
                v2::SessionUpdate::StateUpdate(v2::StateUpdate::RequiresAction(_))
            )
        }));
        let second = events
            .translate(&SessionEvent::ToolPhaseChanged {
                call_id: "b".into(),
                phase: InvocationPhase::AwaitingPermission,
            })
            .unwrap();
        assert!(second
            .iter()
            .all(|update| { !matches!(update, v2::SessionUpdate::StateUpdate(_)) }));
        let one = events
            .translate(&SessionEvent::ToolStarted {
                call_id: "a".into(),
                name: "bash".into(),
                summary: "one".into(),
                display: None,
            })
            .unwrap();
        assert!(one
            .iter()
            .all(|update| !matches!(update, v2::SessionUpdate::StateUpdate(_))));
        let both = events
            .translate(&SessionEvent::ToolStarted {
                call_id: "b".into(),
                name: "bash".into(),
                summary: "two".into(),
                display: None,
            })
            .unwrap();
        assert!(both.iter().any(|update| {
            matches!(
                update,
                v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(_))
            )
        }));
        let _ = events
            .translate(&SessionEvent::TurnEnded {
                report: None,
                prompt_id: "u1".into(),
                outcome: TurnOutcome::Empty,
            })
            .unwrap();
        let background = events
            .translate(&SessionEvent::ToolOutputDelta {
                call_id: "b".into(),
                name: "bash".into(),
                text: "later".into(),
            })
            .unwrap();
        assert!(
            background
                .iter()
                .all(|update| !matches!(update, v2::SessionUpdate::StateUpdate(_))),
            "background output must not leave idle"
        );
    }

    #[test]
    fn stream_started_opens_new_message_id_across_toolless_resamples() {
        let mut translator = V2Events::default();
        let u1 = translator.translate(&SessionEvent::StreamStarted).unwrap();
        assert!(u1.is_empty());
        let u2 = translator
            .translate(&SessionEvent::TextDelta {
                text: "Scanning...".into(),
            })
            .unwrap();
        let u3 = translator.translate(&SessionEvent::StreamStarted).unwrap();
        assert!(u3.is_empty());
        let u4 = translator
            .translate(&SessionEvent::TextDelta {
                text: "All done.".into(),
            })
            .unwrap();
        assert_eq!(u2.len(), 1);
        assert_eq!(u4.len(), 1);
        let id1 = match &u2[0] {
            v2::SessionUpdate::AgentMessage(message) => message.message_id.clone(),
            other => panic!("expected AgentMessage for first sample, got {other:?}"),
        };
        let id2 = match &u4[0] {
            v2::SessionUpdate::AgentMessage(message) => message.message_id.clone(),
            other => panic!("expected AgentMessage for second sample, got {other:?}"),
        };
        assert_ne!(id1, id2);
    }
}

#[cfg(test)]
#[test]
fn pc_observe_acp() {
    use shell::{session::RouteUsageOrigin, CacheUsageSnapshot};
    let mut events = V2Events::default();
    let first = CacheUsageSnapshot {
        last_input_tokens: Some(100),
        last_cached_input_tokens: Some(25),
        total_input_tokens: 100,
        total_cached_input_tokens: 25,
        ..Default::default()
    };
    let next = CacheUsageSnapshot {
        total_input_tokens: 400,
        total_cached_input_tokens: 100,
        ..first
    };
    let window = SessionEvent::ModelWindows {
        context_window: 128000,
        context_window_known: true,
        max_completion_tokens: 128,
    };
    let translate =
        |translator: &mut V2Events, event: &SessionEvent| translator.translate(event).unwrap();
    translate(&mut events, &window);
    let first_event = first.event(12);
    let ordinary = translate(&mut events, &first_event);
    assert_eq!(
        events.usage_snapshot().cache_usage(),
        CacheUsageSnapshot::default()
    );
    events.commit_usage(&first_event, None);
    assert_eq!(events.observability.cache_usage(), first);
    let event = next.event(12);
    assert!(events
        .prepare_route_usage(&event, RouteUsageOrigin::Window)
        .is_err());
    let origin = RouteUsageOrigin::Usage {
        context_window: 128000,
    };
    let staged = events.prepare_route_usage(&event, origin).unwrap();
    assert_eq!(events.observability.cache_usage(), first);
    let golden: Vec<serde_json::Value> = serde_json::from_str(include_str!(
        "../../tests/fixtures/schema/v2/session_updates.json"
    ))
    .unwrap();
    let expected = golden
        .iter()
        .find(|row| row["sessionUpdate"] == "usage_update")
        .unwrap();
    assert_eq!(serde_json::to_value(&ordinary[0]).unwrap(), *expected);
    assert_eq!(serde_json::to_value(&staged[0]).unwrap(), *expected);
    let child = SessionEvent::SubagentTranscript {
        written: None,
        source: None,
        generation: 1,
        agent_id: "child".into(),
        correlation: shell::AgentEventCorrelation {
            root_session_id: "root".into(),
            parent_session_id: Some("root".into()),
            session_id: "child".into(),
            agent_path: "/root/child".into(),
            turn_id: None,
            tool_call_id: None,
        },
        event: Box::new(next.event(40)),
    };
    assert!(translate(&mut events, &child).is_empty());
    assert_eq!(events.observability.cache_usage(), first);
    events.commit_usage(&event, Some(origin));
    assert_eq!(events.observability.cache_usage(), next);
}
