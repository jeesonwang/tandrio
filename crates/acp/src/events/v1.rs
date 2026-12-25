//! Map one shell session event onto v1 session updates.

use std::path::{Path, PathBuf};

use agent_client_protocol::schema::v1;
use agent_client_protocol_schema::MaybeUndefined;
use protocol::{InvocationOutcome, InvocationPhase};
use shell::{CompactionSummaryOp, CompactionTerminal, SessionEvent, TurnPreparation};

use crate::observability::{
    CompactionEffect, CompactionPhase, CompactionProjection, ErrorPatch, SessionObservability,
    SummaryPatch, UsageRecord,
};
use tools::{EditKind, ListRow, TodoStatus, ToolDisplayData, ToolDisplayStatus};

use crate::error::AcpResult;

#[derive(Default)]
struct V1ToolOutput {
    text: String,
    terminal_id: Option<String>,
    terminal_ack: Option<tools::TerminalPresentationAck>,
}

impl V1ToolOutput {
    fn retained_bytes(&self) -> usize {
        self.text
            .capacity()
            .saturating_add(self.terminal_id.as_ref().map_or(0, String::capacity))
    }
}

pub(crate) fn v1_retained_growth(event: &SessionEvent) -> Option<usize> {
    match event {
        SessionEvent::ToolOutputDelta { call_id, text, .. }
        | SessionEvent::ToolOutputBytes { call_id, text, .. } => Some(
            (3 * 128usize)
                .saturating_add(call_id.len())
                .saturating_add(text.len().max(8).saturating_mul(2))
                .saturating_add(std::mem::size_of::<V1ToolOutput>()),
        ),
        SessionEvent::ToolTerminalAvailable {
            call_id,
            terminal_id,
            ..
        } => Some(
            (3 * 128usize)
                .saturating_add(call_id.len())
                .saturating_add(terminal_id.len())
                .saturating_add(std::mem::size_of::<V1ToolOutput>()),
        ),
        SessionEvent::CompactionStarted { id, .. } | SessionEvent::CompactionSummary { id, .. } => {
            Some(id.len().saturating_add(3 * 128))
        }
        _ => None,
    }
}

/// Remembers the latest context count and window so a usage frame is
/// `{ used, size: window }`. A window event must not publish `used: 0`.
#[derive(Default)]
pub(crate) struct V1Events {
    processing_retained: shell::EventRetainedOwner,
    observability: SessionObservability,
    compaction: CompactionProjection,
    tool_outputs: std::collections::HashMap<String, V1ToolOutput>,
}

impl V1Events {
    pub(crate) fn assistant_chunk(text: &str, message_id: &str) -> v1::SessionUpdate {
        v1::SessionUpdate::AgentMessageChunk(chunk(text, message_id))
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.compaction.retained_bytes())
            .saturating_add(crate::observability::hash_storage::<String, V1ToolOutput>(
                self.tool_outputs.capacity(),
            ))
            .saturating_add(
                self.tool_outputs
                    .iter()
                    .map(|(key, value)| key.capacity().saturating_add(value.retained_bytes()))
                    .sum::<usize>(),
            )
    }

    pub(crate) fn retained_output_bound(&self, event: &SessionEvent) -> usize {
        match event {
            SessionEvent::ToolOutputDelta { call_id, .. }
            | SessionEvent::ToolOutputBytes { call_id, .. }
            | SessionEvent::ToolFinished { call_id, .. }
            | SessionEvent::ToolTerminalAvailable { call_id, .. } => {
                self.tool_outputs.get(call_id).map_or(0, |entry| {
                    crate::processing::retained_json_bound(entry.text.len()).saturating_add(
                        entry
                            .terminal_id
                            .as_ref()
                            .map_or(0, |id| crate::processing::retained_json_bound(id.len())),
                    )
                })
            }
            _ => 0,
        }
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
    ) -> AcpResult<Vec<v1::SessionUpdate>> {
        let mut next = self.observability;
        Ok(Self::usage_record(next.observe_route(event, origin)?))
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
        if let Some(growth) = v1_retained_growth(event) {
            let bound = self
                .retained_bytes()
                .saturating_mul(2)
                .saturating_add(growth);
            self.processing_retained
                .prepare_storage(bound)
                .map_err(|_| {
                    crate::ProtocolError::internal("retained projection budget exhausted")
                })?;
        }
        Ok(())
    }
    pub(crate) fn translate(
        &mut self,
        cwd: &Path,
        event: &SessionEvent,
    ) -> AcpResult<Vec<v1::SessionUpdate>> {
        self.prepare_translation(event)?;
        self.translate_prepared(cwd, event)
    }
    /// The successful preflight above is the only fallible step before mutation.
    pub(crate) fn translate_prepared(
        &mut self,
        cwd: &Path,
        event: &SessionEvent,
    ) -> AcpResult<Vec<v1::SessionUpdate>> {
        self.translate_prepared_with_refs(cwd, event)
            .map(|(updates, _)| updates)
    }
    pub(crate) fn translate_prepared_with_refs(
        &mut self,
        cwd: &Path,
        event: &SessionEvent,
    ) -> AcpResult<(Vec<v1::SessionUpdate>, Vec<tools::TerminalReferenceAck>)> {
        let translated = self.translate_inner(cwd, event);
        // Publish even on a partially applied translation error. The source
        // growth claim is retired only after this actual owner was updated.
        self.processing_retained.replace(self.retained_bytes());
        translated
    }

    fn translate_inner(
        &mut self,
        cwd: &Path,
        event: &SessionEvent,
    ) -> AcpResult<(Vec<v1::SessionUpdate>, Vec<tools::TerminalReferenceAck>)> {
        let mut refs = Vec::new();
        let updates = match event {
            SessionEvent::CommandsChanged { commands } => {
                vec![v1::SessionUpdate::AvailableCommandsUpdate(
                    v1::AvailableCommandsUpdate::new(crate::commands::v1_catalog_commands(
                        commands,
                    )),
                )]
            }
            SessionEvent::TextDelta { text } => {
                vec![Self::assistant_chunk(text, "agent")]
            }
            SessionEvent::ReasoningDelta { text } => {
                vec![v1::SessionUpdate::AgentThoughtChunk(chunk(text, "thought"))]
            }
            SessionEvent::PromptStarted { text, .. } => {
                vec![v1::SessionUpdate::UserMessageChunk(chunk(text, "user"))]
            }
            SessionEvent::ToolCallPrepared {
                call_id,
                name,
                summary,
                display,
            } => {
                self.tool_outputs.remove(call_id);
                if self.tool_outputs.is_empty() {
                    self.tool_outputs = std::collections::HashMap::new();
                }
                vec![v1::SessionUpdate::ToolCall(tool_call(
                    cwd,
                    call_id,
                    name,
                    summary,
                    display.as_ref(),
                    v1::ToolCallStatus::Pending,
                    None,
                ))]
            }
            SessionEvent::ToolStarted {
                call_id,
                name,
                summary,
                display,
            } => vec![v1::SessionUpdate::ToolCallUpdate(tool_update(
                cwd,
                call_id,
                name,
                summary,
                display.as_ref(),
                v1::ToolCallStatus::InProgress,
                None,
            ))],
            SessionEvent::ToolTerminalAvailable {
                call_id,
                terminal_id,
                written,
            } => {
                let entry = self.tool_outputs.entry(call_id.clone()).or_default();
                entry.terminal_id = Some(terminal_id.clone());
                entry.terminal_ack = Some(written.clone());
                let mut content = Vec::new();
                if !entry.text.is_empty() {
                    content.push(text_tool(&entry.text));
                }
                content.push(v1::ToolCallContent::Terminal(v1::Terminal::new(
                    terminal_id.clone(),
                )));
                vec![v1::SessionUpdate::ToolCallUpdate(v1::ToolCallUpdate::new(
                    call_id.clone(),
                    v1::ToolCallUpdateFields::new().content(content),
                ))]
            }
            SessionEvent::ToolPhaseChanged { call_id, phase } => {
                vec![v1::SessionUpdate::ToolCallUpdate(v1::ToolCallUpdate::new(
                    call_id.clone(),
                    v1::ToolCallUpdateFields::new().status(phase_status(*phase)),
                ))]
            }
            SessionEvent::ToolOutputDelta { call_id, text, .. }
            | SessionEvent::ToolOutputBytes { call_id, text, .. } => {
                let entry = self.tool_outputs.entry(call_id.clone()).or_default();
                let mut terminal_ref = None;
                if let (Some(terminal_id), Some(ack)) =
                    (entry.terminal_id.as_ref(), entry.terminal_ack.as_ref())
                {
                    match ack.try_admit_reference() {
                        Ok(ref_ack) => {
                            terminal_ref = Some((terminal_id.clone(), ref_ack));
                        }
                        Err(tools::TerminalReferenceError::Closing) => {
                            entry.terminal_id = None;
                            entry.terminal_ack = None;
                        }
                        Err(tools::TerminalReferenceError::Unfunded) => {}
                        Err(tools::TerminalReferenceError::Capacity) => {
                            return Err(crate::ProtocolError::internal(
                                "retained projection budget exhausted",
                            ));
                        }
                    }
                }
                entry.text.push_str(text);
                let mut content = vec![text_tool(&entry.text)];
                if let Some((terminal_id, ref_ack)) = terminal_ref {
                    content.push(v1::ToolCallContent::Terminal(v1::Terminal::new(
                        terminal_id,
                    )));
                    refs.push(ref_ack);
                }
                vec![v1::SessionUpdate::ToolCallUpdate(v1::ToolCallUpdate::new(
                    call_id.clone(),
                    // The tool may have already returned a background task.
                    // Output alone does not change its last published status.
                    v1::ToolCallUpdateFields::new().content(content),
                ))]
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
                let is_background = matches!(
                    display,
                    Some(ToolDisplayData::Execute(execute)) if execute.task_id.is_some()
                );
                let accumulated = if is_background {
                    self.tool_outputs.get(call_id).map(|e| e.text.clone())
                } else {
                    let removed = self.tool_outputs.remove(call_id).map(|e| e.text);
                    if self.tool_outputs.is_empty() {
                        self.tool_outputs = std::collections::HashMap::new();
                    }
                    removed
                }
                .filter(|text| !text.is_empty());
                let reason = failure_reason(*outcome, summary, preview);
                let status = if reason.is_some() {
                    v1::ToolCallStatus::Failed
                } else {
                    v1::ToolCallStatus::Completed
                };
                let mut update = tool_update(
                    cwd,
                    call_id,
                    name,
                    summary,
                    display.as_ref(),
                    status,
                    reason.as_deref(),
                );
                let output = accumulated.as_deref().or_else(|| {
                    // A foreground Bash snapshot can reach completion without a
                    // writable terminal reference or any streamed text.
                    (*outcome == InvocationOutcome::Succeeded
                        && name == "bash"
                        && matches!(display, Some(ToolDisplayData::Execute(execute))
                            if execute.task_id.is_none() && execute.terminal_id.is_none())
                        && !preview.is_empty())
                    .then_some(preview.as_str())
                });
                if let Some(text) = output {
                    let content = update.fields.content.get_or_insert_with(Vec::new);
                    content.push(text_tool(text));
                }
                vec![v1::SessionUpdate::ToolCallUpdate(update)]
            }
            SessionEvent::TodosUpdated { items, .. } => {
                vec![v1::SessionUpdate::Plan(v1::Plan::new(
                    items
                        .iter()
                        .map(|item| {
                            let (status, priority) = match item.status {
                                TodoStatus::InProgress => {
                                    (v1::PlanEntryStatus::InProgress, v1::PlanEntryPriority::High)
                                }
                                TodoStatus::Completed => (
                                    v1::PlanEntryStatus::Completed,
                                    v1::PlanEntryPriority::Medium,
                                ),
                                TodoStatus::Pending | TodoStatus::Cancelled => {
                                    (v1::PlanEntryStatus::Pending, v1::PlanEntryPriority::Medium)
                                }
                            };
                            v1::PlanEntry::new(item.content.clone(), priority, status)
                        })
                        .collect(),
                ))]
            }
            SessionEvent::ConfigCommitted { config } => {
                let view =
                    crate::ConfigView::from_runtime(config, crate::ConfigCapabilities::default());
                vec![
                    v1::SessionUpdate::ConfigOptionUpdate(v1::ConfigOptionUpdate::new(
                        view.v1_options,
                    )),
                    v1::SessionUpdate::CurrentModeUpdate(v1::CurrentModeUpdate::new(
                        view.modes.current_mode_id,
                    )),
                ]
            }
            SessionEvent::Usage { .. } | SessionEvent::ModelWindows { .. } => {
                Self::usage_record(self.observability.observe_event(event))
            }
            SessionEvent::TurnEnded { .. } | SessionEvent::AgentMessageReceived { .. } => {
                // v1 notices require a client capability. Use an independent
                // display ID so a report never joins the streamed model answer.
                super::background_report_text(event)
                    .map(|(title, details)| {
                        let id = chat::native_fallback_display_id();
                        vec![Self::assistant_chunk(&format!("{title}\n{details}"), &id)]
                    })
                    .unwrap_or_default()
            }
            SessionEvent::Notice { text } => notice(v1::NoticeSeverity::Info, text, None),
            SessionEvent::Error { message } => {
                notice(v1::NoticeSeverity::Error, "Error", Some(message))
            }
            SessionEvent::Retrying { attempt, .. } => notice(
                v1::NoticeSeverity::Info,
                "Retrying",
                Some(&format!("attempt {attempt}")),
            ),
            SessionEvent::ImagesOmitted => {
                notice(v1::NoticeSeverity::Warning, "Images omitted", None)
            }
            SessionEvent::TurnPreparing { step, .. } => notice(
                v1::NoticeSeverity::Info,
                "Preparing",
                Some(prepare_label(*step)),
            ),
            SessionEvent::CompactionStarted { id, .. } => {
                map_v1(self.compaction.start(id.clone()).unwrap_or_default())
            }
            SessionEvent::CompactionFinished {
                id, status, error, ..
            } => map_v1(
                self.compaction
                    .finish(id, phase(*status), error.clone())
                    .unwrap_or_default(),
            ),
            SessionEvent::CompactionSummary { id, text, op, .. } => {
                let effects = match op {
                    CompactionSummaryOp::Append => self.compaction.append_summary(id, text),
                    CompactionSummaryOp::Replace => self.compaction.publish_retained(id, text),
                    CompactionSummaryOp::Clear => self.compaction.clear_summary(id),
                };
                map_v1(effects.unwrap_or_default())
            }
            SessionEvent::CommandTerminal { id, name, ok } => {
                vec![v1::SessionUpdate::ToolCallUpdate(v1::ToolCallUpdate::new(
                    id.clone(),
                    v1::ToolCallUpdateFields::new()
                        .title(name.clone())
                        .kind(v1::ToolKind::Execute)
                        .status(if *ok {
                            v1::ToolCallStatus::Completed
                        } else {
                            v1::ToolCallStatus::Failed
                        })
                        .content(vec![v1::ToolCallContent::Terminal(v1::Terminal::new({
                            let display = crate::client_terminal::TerminalDisplay::client_reference(
                                id.clone(),
                            );
                            display.v1_terminal_id().unwrap_or(id).to_string()
                        }))]),
                ))]
            }
            SessionEvent::SkillInvocationUpdated {
                prompt_id,
                outcome,
                display,
                error,
                phase,
            } => {
                let name = display
                    .as_ref()
                    .map(|skill| skill.name.clone())
                    .unwrap_or_else(|| "skill".to_string());
                let status = match outcome {
                    Some(InvocationOutcome::Succeeded) => v1::ToolCallStatus::Completed,
                    Some(_) => v1::ToolCallStatus::Failed,
                    None => phase_status(phase.unwrap_or(InvocationPhase::Preparing)),
                };
                vec![v1::SessionUpdate::ToolCallUpdate(tool_update(
                    cwd,
                    prompt_id,
                    &name,
                    error.as_deref().unwrap_or(&name),
                    None,
                    status,
                    error.as_deref(),
                ))]
            }
            SessionEvent::SubagentStatusChanged { patch } => {
                let state = if matches!(
                    patch.status,
                    tools::AgentStatus::PendingInit | tools::AgentStatus::Running
                ) {
                    v1::StateUpdate::Running(v1::RunningStateUpdate::new())
                } else {
                    v1::StateUpdate::Idle(v1::IdleStateUpdate::new())
                };
                let mut update = v1::SubagentUpdate::new(patch.agent_id.clone()).state(state);
                if let Some(message) = &patch.message {
                    update = update.description(message.clone());
                }
                vec![v1::SessionUpdate::SubagentUpdate(update)]
            }
            SessionEvent::SubagentUpdated { snapshot } => {
                let state = match snapshot.status {
                    tools::AgentStatus::PendingInit | tools::AgentStatus::Running => {
                        v1::StateUpdate::Running(v1::RunningStateUpdate::new())
                    }
                    tools::AgentStatus::Completed
                    | tools::AgentStatus::Interrupted
                    | tools::AgentStatus::Errored
                    | tools::AgentStatus::Shutdown => {
                        v1::StateUpdate::Idle(v1::IdleStateUpdate::new())
                    }
                };
                let mut update = v1::SubagentUpdate::new(snapshot.session_id.clone()).state(state);
                if let Some(title) = snapshot
                    .task_line
                    .clone()
                    .or_else(|| snapshot.activity_summary.clone())
                {
                    update = update.title(title);
                }
                if let Some(description) = snapshot.message.clone() {
                    update = update.description(description);
                }
                vec![v1::SessionUpdate::SubagentUpdate(update)]
            }
            SessionEvent::PromptCompletedBeforeStart { .. }
            | SessionEvent::ForkBarrier { .. }
            | SessionEvent::OutputBarrier { .. }
            | SessionEvent::HistoryPosition { .. }
            | SessionEvent::ToolCallReconciled { .. }
            | SessionEvent::StreamStarted
            | SessionEvent::ReasoningStarted
            | SessionEvent::ReasoningFinished { .. }
            | SessionEvent::RetryAttemptStarted { .. }
            | SessionEvent::ToolCallWriting { .. }
            | SessionEvent::PromptQueued { .. }
            | SessionEvent::PromptQueueState { .. }
            | SessionEvent::PromptSteered { .. }
            | SessionEvent::Stopped { .. }
            | SessionEvent::OperationStarted { .. }
            | SessionEvent::OperationFinished { .. }
            | SessionEvent::CompactionCompleted { .. }
            | SessionEvent::ExtensionOperationUpdated { .. }
            | SessionEvent::McpServersUpdated { .. }
            | SessionEvent::SubagentTranscript { .. }
            | SessionEvent::DisplayStarted { .. }
            | SessionEvent::InteractionOpened { .. }
            | SessionEvent::InteractionClosed { .. }
            | SessionEvent::TaskStarted { .. }
            | SessionEvent::TaskCompleted { .. }
            | SessionEvent::BackgroundWakeStarted { .. }
            | SessionEvent::EffectivePermissionModeChanged { .. } => Vec::new(),
        };
        Ok((updates, refs))
    }

    fn usage_record(record: Option<UsageRecord>) -> Vec<v1::SessionUpdate> {
        let Some(record) = record else {
            return Vec::new();
        };

        let mut update = v1::UsageUpdate::new(record.used, record.size);
        if let Some(cost) = record.cost {
            update = update.cost(v1::Cost::new(cost.amount, cost.currency));
        }
        vec![v1::SessionUpdate::UsageUpdate(update)]
    }
}

fn map_v1(effects: Vec<CompactionEffect>) -> Vec<v1::SessionUpdate> {
    effects.into_iter().map(v1_effect).collect()
}

fn phase(status: CompactionTerminal) -> CompactionPhase {
    match status {
        CompactionTerminal::Completed => CompactionPhase::Completed,
        CompactionTerminal::Failed => CompactionPhase::Failed,
        CompactionTerminal::Cancelled => CompactionPhase::Cancelled,
    }
}

fn v1_status(status: CompactionPhase) -> v1::CompactionStatus {
    match status {
        CompactionPhase::InProgress => v1::CompactionStatus::InProgress,
        CompactionPhase::Completed => v1::CompactionStatus::Completed,
        CompactionPhase::Failed => v1::CompactionStatus::Failed,
        CompactionPhase::Cancelled => v1::CompactionStatus::Cancelled,
    }
}

fn v1_effect(effect: CompactionEffect) -> v1::SessionUpdate {
    match effect {
        CompactionEffect::Chunk { id, text } => v1::SessionUpdate::CompactionSummaryChunk(
            v1::CompactionSummaryChunk::new(id, v1::ContentBlock::Text(v1::TextContent::new(text))),
        ),
        CompactionEffect::Update {
            id,
            status,
            summary,
            error,
        } => {
            let mut update = v1::CompactionUpdate::new(id, v1_status(status));
            update = match summary {
                SummaryPatch::Unchanged => update,
                SummaryPatch::Clear => update.summary(MaybeUndefined::Null),
                SummaryPatch::Replace(text) => {
                    update.summary(vec![v1::ContentBlock::Text(v1::TextContent::new(text))])
                }
            };
            update = match error {
                ErrorPatch::Unchanged => update,
                ErrorPatch::Clear => update.error(MaybeUndefined::Null),
                ErrorPatch::Set(message) => update.error(message),
            };
            v1::SessionUpdate::CompactionUpdate(update)
        }
    }
}

fn chunk(text: &str, message_id: &str) -> v1::ContentChunk {
    v1::ContentChunk::new(v1::ContentBlock::Text(v1::TextContent::new(
        text.to_string(),
    )))
    .message_id(v1::MessageId::new(message_id))
}

fn notice(
    severity: v1::NoticeSeverity,
    title: &str,
    description: Option<&str>,
) -> Vec<v1::SessionUpdate> {
    let title = title.trim();
    if title.is_empty() {
        return Vec::new();
    }
    let mut notice = v1::Notice::new(severity, title.to_string());
    if let Some(description) = description.map(str::trim).filter(|text| !text.is_empty()) {
        notice = notice.description(description.to_string());
    }
    vec![v1::SessionUpdate::Notice(notice)]
}

fn prepare_label(step: TurnPreparation) -> &'static str {
    match step {
        TurnPreparation::WaitForExtensions => "waiting for extensions",
        TurnPreparation::RefreshCatalog => "refreshing the catalog",
        TurnPreparation::LoadUserSkill => "loading a skill",
    }
}

fn phase_status(phase: InvocationPhase) -> v1::ToolCallStatus {
    match phase {
        InvocationPhase::Preparing | InvocationPhase::AwaitingPermission => {
            v1::ToolCallStatus::Pending
        }
        InvocationPhase::WaitingForExecution | InvocationPhase::Running => {
            v1::ToolCallStatus::InProgress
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

fn tool_call(
    cwd: &Path,
    call_id: &str,
    name: &str,
    summary: &str,
    display: Option<&ToolDisplayData>,
    status: v1::ToolCallStatus,
    reason: Option<&str>,
) -> v1::ToolCall {
    let (kind, locations, mut content) =
        display_parts(cwd, name, display, super::DisplayStage::Preview);
    if let Some(reason) = reason {
        content.insert(0, text_tool(reason));
    }
    v1::ToolCall::new(call_id.to_string(), summary_or(summary, name))
        .name(name.to_string())
        .kind(kind)
        .status(status)
        .locations(locations)
        .content(content)
}

fn tool_update(
    cwd: &Path,
    call_id: &str,
    name: &str,
    summary: &str,
    display: Option<&ToolDisplayData>,
    status: v1::ToolCallStatus,
    reason: Option<&str>,
) -> v1::ToolCallUpdate {
    let stage = match status {
        v1::ToolCallStatus::Pending | v1::ToolCallStatus::InProgress => {
            super::DisplayStage::Preview
        }
        _ => super::DisplayStage::Result,
    };
    let (kind, locations, mut content) = display_parts(cwd, name, display, stage);
    if let Some(reason) = reason {
        content.insert(0, text_tool(reason));
    }
    v1::ToolCallUpdate::new(
        call_id.to_string(),
        v1::ToolCallUpdateFields::new()
            .title(summary_or(summary, name))
            .name(name.to_string())
            .kind(kind)
            .status(status)
            .locations(locations)
            .content(content),
    )
}

fn summary_or<'a>(summary: &'a str, name: &'a str) -> String {
    if summary.trim().is_empty() {
        name.to_string()
    } else {
        summary.to_string()
    }
}

fn text_tool(text: &str) -> v1::ToolCallContent {
    v1::ToolCallContent::from(v1::ContentBlock::Text(v1::TextContent::new(
        text.to_string(),
    )))
}

pub(crate) fn display_parts(
    cwd: &Path,
    name: &str,
    display: Option<&ToolDisplayData>,
    stage: super::DisplayStage,
) -> (
    v1::ToolKind,
    Vec<v1::ToolCallLocation>,
    Vec<v1::ToolCallContent>,
) {
    let Some(display) = display else {
        return (kind_for_name(name), Vec::new(), Vec::new());
    };
    match display {
        ToolDisplayData::Execute(execute) => {
            let mut content = vec![text_tool(&execute.command)];
            if let Some(terminal_id) = execute.terminal_id.clone() {
                let display =
                    crate::client_terminal::TerminalDisplay::client_reference(terminal_id.clone());
                let id = display
                    .v1_terminal_id()
                    .unwrap_or(terminal_id.as_str())
                    .to_string();
                content.push(v1::ToolCallContent::Terminal(v1::Terminal::new(id)));
            }
            (v1::ToolKind::Execute, Vec::new(), content)
        }
        ToolDisplayData::Edit(edit) => {
            let (kind, operation) = match edit.kind {
                _ if stage.unclassified_write(name, edit) => (v1::ToolKind::Edit, "Write"),
                EditKind::Create => (v1::ToolKind::Edit, "Create"),
                EditKind::Update => (v1::ToolKind::Edit, "Update"),
                EditKind::Delete => (v1::ToolKind::Delete, "Delete"),
            };
            let path = cwd.join(&edit.path);
            let mut summary = format!("{operation} {}", path.display());
            if !edit.hunks.is_empty() || edit.additions != 0 || edit.deletions != 0 {
                summary.push_str(&format!(" (+{}, -{})", edit.additions, edit.deletions));
            } else if let Some(lines) = edit.line_count {
                let unit = if lines == 1 { "line" } else { "lines" };
                summary.push_str(&format!(" ({lines} {unit})"));
            }
            let mut content = vec![text_tool(&summary)];
            // Hunks can be capped and have no terminal-newline information.
            let patch = super::v2::observed_diff(&edit.hunks);
            if !patch.is_empty() {
                content.push(text_tool(&patch));
            }
            if let Some(preview) = &edit.preview {
                content.push(text_tool(preview));
            }
            (kind, vec![v1::ToolCallLocation::new(path)], content)
        }
        ToolDisplayData::Read(read) => (
            v1::ToolKind::Read,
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
                        None => v1::ToolCallLocation::new(PathBuf::from(&group.path)),
                    }
                })
                .collect();
            (
                v1::ToolKind::Search,
                locations,
                vec![text_tool(&search.pattern)],
            )
        }
        ToolDisplayData::List(list) => {
            let mut locations = vec![v1::ToolCallLocation::new(PathBuf::from(&list.root))];
            for row in &list.rows {
                match row {
                    ListRow::File { path, .. } | ListRow::Directory { path, .. } => {
                        locations.push(v1::ToolCallLocation::new(PathBuf::from(path)));
                    }
                    ListRow::Summary { .. } | ListRow::Notice { .. } => {}
                }
            }
            (v1::ToolKind::Read, locations, Vec::new())
        }
        ToolDisplayData::Task(task) => {
            let mut content = Vec::new();
            for item in &task.tasks {
                content.push(v1::ToolCallContent::Terminal(v1::Terminal::new(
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
            (v1::ToolKind::Execute, Vec::new(), content)
        }
        ToolDisplayData::Mcp(mcp) => (
            v1::ToolKind::Fetch,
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
                vec![v1::ToolCallLocation::new(PathBuf::from(
                    &skill.base_directory,
                ))]
            };
            (
                v1::ToolKind::Other,
                locations,
                vec![text_tool(&skill.body_preview)],
            )
        }
        ToolDisplayData::PermissionDetails(text) => {
            (kind_for_name(name), Vec::new(), vec![text_tool(text)])
        }
    }
}

fn kind_for_name(name: &str) -> v1::ToolKind {
    match name {
        "read_file" | "list_dir" => v1::ToolKind::Read,
        "grep" | "tool_search" => v1::ToolKind::Search,
        "write_file" | "edit_file" => v1::ToolKind::Edit,
        "bash" | "get_task_output" | "kill_task" => v1::ToolKind::Execute,
        "todo_write" => v1::ToolKind::Think,
        _ => v1::ToolKind::Other,
    }
}

fn location_line(path: &str, line: usize) -> v1::ToolCallLocation {
    let line = u32::try_from(line).ok();
    v1::ToolCallLocation::new(PathBuf::from(path)).line(line)
}

#[cfg(test)]
mod child_usage_tests {
    use super::*;

    #[test]
    fn child_usage_does_not_change_root_context() {
        let mut events = V1Events::default();
        assert!(events
            .translate(
                Path::new("/workspace"),
                &shell::CacheUsageSnapshot::default().event(40)
            )
            .unwrap()
            .is_empty());
        let paired = events
            .translate(
                Path::new("/workspace"),
                &SessionEvent::ModelWindows {
                    context_window: 100,
                    context_window_known: true,
                    max_completion_tokens: 8,
                },
            )
            .unwrap();
        let wire = serde_json::to_value(&paired[0]).unwrap();
        assert_eq!(wire["used"], 40);
        assert!(wire.get("cost").is_none());
        let child = events
            .translate(
                Path::new("/workspace"),
                &SessionEvent::SubagentTranscript {
                    written: None,
                    source: None,
                    generation: 1,
                    agent_id: "child".into(),
                    correlation: shell::AgentEventCorrelation {
                        root_session_id: String::new(),
                        parent_session_id: None,
                        session_id: "child".into(),
                        agent_path: "/root/child".into(),
                        turn_id: None,
                        tool_call_id: None,
                    },
                    event: Box::new(shell::CacheUsageSnapshot::default().event(9_000_000)),
                },
            )
            .unwrap();
        assert!(child.is_empty(), "{child:?}");
        let again = events
            .translate(
                Path::new("/workspace"),
                &shell::CacheUsageSnapshot::default().event(41),
            )
            .unwrap();
        let wire = serde_json::to_value(&again[0]).unwrap();
        assert_eq!(wire["used"], 41);
        assert_eq!(wire["size"], 100);
    }

    #[test]
    fn v1_cumulative_output_replaces_and_retires_foreground_but_keeps_background() {
        let mut events = V1Events::default();
        let baseline = events.retained_bytes();
        let cwd = Path::new("/workspace");

        events
            .translate(
                cwd,
                &SessionEvent::ToolCallPrepared {
                    call_id: "c1".into(),
                    name: "bash".into(),
                    summary: "echo".into(),
                    display: None,
                },
            )
            .unwrap();

        let u1 = serde_json::to_value(
            &events
                .translate(
                    cwd,
                    &SessionEvent::ToolOutputDelta {
                        call_id: "c1".into(),
                        name: "bash".into(),
                        text: "hello ".into(),
                    },
                )
                .unwrap()[0],
        )
        .unwrap();
        assert_eq!(u1["content"][0]["content"]["text"], "hello ");

        let u2 = serde_json::to_value(
            &events
                .translate(
                    cwd,
                    &SessionEvent::ToolOutputBytes {
                        call_id: "c1".into(),
                        name: "bash".into(),
                        text: "world\n".into(),
                        bytes: b"world\n".to_vec(),
                    },
                )
                .unwrap()[0],
        )
        .unwrap();
        assert_eq!(u2["content"][0]["content"]["text"], "hello world\n");
        assert!(events.retained_bytes() > baseline);

        let finished = serde_json::to_value(
            &events
                .translate(
                    cwd,
                    &SessionEvent::ToolFinished {
                        call_id: "c1".into(),
                        name: "bash".into(),
                        ok: true,
                        outcome: InvocationOutcome::Succeeded,
                        summary: "exit: 0".into(),
                        preview: "hello world\nexit: 0".into(),
                        preview_truncated: false,
                        display: Some(ToolDisplayData::Execute(tools::ExecuteDisplay {
                            command: "echo hello world".into(),
                            task_id: None,
                            terminal_id: None,
                        })),
                    },
                )
                .unwrap()[0],
        )
        .unwrap();
        let texts: Vec<_> = finished["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["content"]["text"].as_str())
            .collect();
        assert_eq!(texts, vec!["echo hello world", "hello world\n"]);
        assert_eq!(events.retained_bytes(), baseline);

        // Reusing the same call_id after ToolCallPrepared starts from a clean buffer.
        events
            .translate(
                cwd,
                &SessionEvent::ToolCallPrepared {
                    call_id: "c1".into(),
                    name: "bash".into(),
                    summary: "again".into(),
                    display: None,
                },
            )
            .unwrap();
        let u3 = serde_json::to_value(
            &events
                .translate(
                    cwd,
                    &SessionEvent::ToolOutputDelta {
                        call_id: "c1".into(),
                        name: "bash".into(),
                        text: "fresh".into(),
                    },
                )
                .unwrap()[0],
        )
        .unwrap();
        assert_eq!(u3["content"][0]["content"]["text"], "fresh");

        // Background task keeps accumulated text across ToolFinished for later chunks.
        events
            .translate(
                cwd,
                &SessionEvent::ToolCallPrepared {
                    call_id: "bg1".into(),
                    name: "bash".into(),
                    summary: "bg".into(),
                    display: None,
                },
            )
            .unwrap();
        events
            .translate(
                cwd,
                &SessionEvent::ToolOutputDelta {
                    call_id: "bg1".into(),
                    name: "bash".into(),
                    text: "part1-".into(),
                },
            )
            .unwrap();
        let bg_fin = serde_json::to_value(
            &events
                .translate(
                    cwd,
                    &SessionEvent::ToolFinished {
                        call_id: "bg1".into(),
                        name: "bash".into(),
                        ok: true,
                        outcome: InvocationOutcome::Succeeded,
                        summary: "running".into(),
                        preview: String::new(),
                        preview_truncated: false,
                        display: Some(ToolDisplayData::Execute(tools::ExecuteDisplay {
                            command: "sleep 1".into(),
                            task_id: Some("task-1".into()),
                            terminal_id: None,
                        })),
                    },
                )
                .unwrap()[0],
        )
        .unwrap();
        assert!(bg_fin["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["content"]["text"] == "part1-"));
        let bg_cont = serde_json::to_value(
            &events
                .translate(
                    cwd,
                    &SessionEvent::ToolOutputDelta {
                        call_id: "bg1".into(),
                        name: "bash".into(),
                        text: "part2".into(),
                    },
                )
                .unwrap()[0],
        )
        .unwrap();
        assert_eq!(bg_cont["content"][0]["content"]["text"], "part1-part2");
    }

    #[test]
    fn v1_gated_terminal_reference_survives_output_and_clears_on_closing() {
        let budget = protocol::ContentBudget::new(16, 1024 * 1024);
        let hold = budget
            .try_reserve(0, tools::terminal_presentation_metadata_bytes())
            .unwrap();
        let (written, presentation) = tools::TerminalPresentation::gated_channel(hold).unwrap();
        let mut events = V1Events::default();
        let cwd = Path::new("/workspace");

        let avail = serde_json::to_value(
            &events
                .translate(
                    cwd,
                    &SessionEvent::ToolTerminalAvailable {
                        call_id: "term-call".into(),
                        terminal_id: "term-1".into(),
                        written: written.clone(),
                    },
                )
                .unwrap()[0],
        )
        .unwrap();
        assert!(avail["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "terminal" && item["terminalId"] == "term-1"));

        let out1 = serde_json::to_value(
            &events
                .translate(
                    cwd,
                    &SessionEvent::ToolOutputDelta {
                        call_id: "term-call".into(),
                        name: "bash".into(),
                        text: "alpha ".into(),
                    },
                )
                .unwrap()[0],
        )
        .unwrap();
        let items1 = out1["content"].as_array().unwrap();
        assert_eq!(items1[0]["content"]["text"], "alpha ");
        assert!(items1
            .iter()
            .any(|item| item["type"] == "terminal" && item["terminalId"] == "term-1"));

        presentation.close_admission();

        let out2 = serde_json::to_value(
            &events
                .translate(
                    cwd,
                    &SessionEvent::ToolOutputDelta {
                        call_id: "term-call".into(),
                        name: "bash".into(),
                        text: "beta".into(),
                    },
                )
                .unwrap()[0],
        )
        .unwrap();
        let items2 = out2["content"].as_array().unwrap();
        assert_eq!(items2.len(), 1);
        assert_eq!(items2[0]["content"]["text"], "alpha beta");
        assert!(!items2.iter().any(|item| item["type"] == "terminal"));
    }
}

#[cfg(test)]
#[test]
fn pc_observe_acp() {
    use shell::{session::RouteUsageOrigin, CacheUsageSnapshot};
    let mut events = V1Events::default();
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
    let translate = |translator: &mut V1Events, event: &SessionEvent| {
        translator
            .translate(Path::new("/workspace"), event)
            .unwrap()
    };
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
        "../../tests/fixtures/schema/v1/session_updates.json"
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
