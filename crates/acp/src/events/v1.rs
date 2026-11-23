//! Map one shell session event onto v1 session updates.

use std::path::PathBuf;

use agent_client_protocol::schema::v1;
use agent_client_protocol_schema::MaybeUndefined;
use protocol::{InvocationOutcome, InvocationPhase};
use shell::{CompactionSummaryOp, CompactionTerminal, SessionEvent, TurnPreparation};

use crate::observability::{
    CompactionEffect, CompactionPhase, CompactionProjection, ErrorPatch, SessionObservability,
    SummaryPatch, UsagePair,
};
use tools::{
    DiffHunk, DiffLineKind, EditKind, ListRow, TodoStatus, ToolDisplayData, ToolDisplayStatus,
};

use crate::error::AcpResult;

/// Remembers the latest context count and window so a usage frame is
/// `{ used, size: window }`. A window event must not publish `used: 0`.
#[derive(Default)]
pub(crate) struct V1Events {
    processing_retained: shell::EventRetainedOwner,
    usage: UsagePair,
    compaction: CompactionProjection,
}

impl V1Events {
    pub(crate) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.compaction.retained_bytes())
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
        let mut next = self.usage;
        let pair = match (event, origin) {
            (
                SessionEvent::ModelWindows { context_window, .. },
                shell::session::RouteUsageOrigin::Window,
            ) => {
                next.observe_route_window(*context_window);
                None
            }
            (
                SessionEvent::Usage { used_tokens },
                shell::session::RouteUsageOrigin::Usage { context_window },
            ) => Some(next.observe_route_used(*used_tokens, context_window)),
            _ => {
                return Err(crate::ProtocolError::internal(
                    "route usage origin mismatch",
                ))
            }
        };
        Ok(self.usage_record(pair))
    }

    pub(crate) fn commit_route_usage(
        &mut self,
        event: &SessionEvent,
        origin: shell::session::RouteUsageOrigin,
    ) {
        match (event, origin) {
            (
                SessionEvent::ModelWindows { context_window, .. },
                shell::session::RouteUsageOrigin::Window,
            ) => self.usage.observe_route_window(*context_window),
            (
                SessionEvent::Usage { used_tokens },
                shell::session::RouteUsageOrigin::Usage { context_window },
            ) => {
                self.usage.observe_route_used(*used_tokens, context_window);
            }
            _ => unreachable!("validated route usage origin"),
        }
    }

    #[cfg(test)]
    pub(crate) fn usage_snapshot(&self) -> UsagePair {
        self.usage
    }

    pub(crate) fn prepare_translation(&mut self, event: &SessionEvent) -> AcpResult<()> {
        if matches!(
            event,
            SessionEvent::CompactionStarted { .. } | SessionEvent::CompactionSummary { .. }
        ) {
            let id = match event {
                SessionEvent::CompactionStarted { id, .. }
                | SessionEvent::CompactionSummary { id, .. } => id,
                _ => unreachable!(),
            };
            let bound = self
                .retained_bytes()
                .saturating_mul(2)
                .saturating_add(id.len())
                .saturating_add(3 * 128);
            self.processing_retained
                .prepare_storage(bound)
                .map_err(|_| {
                    crate::ProtocolError::internal("retained projection budget exhausted")
                })?;
        }
        Ok(())
    }
    pub(crate) fn translate(&mut self, event: &SessionEvent) -> AcpResult<Vec<v1::SessionUpdate>> {
        self.prepare_translation(event)?;
        self.translate_prepared(event)
    }
    /// The successful preflight above is the only fallible step before mutation.
    pub(crate) fn translate_prepared(
        &mut self,
        event: &SessionEvent,
    ) -> AcpResult<Vec<v1::SessionUpdate>> {
        let translated = self.translate_inner(event);
        // Publish even on a partially applied translation error. The source
        // growth claim is retired only after this actual owner was updated.
        self.processing_retained.replace(self.retained_bytes());
        translated
    }

    fn translate_inner(&mut self, event: &SessionEvent) -> AcpResult<Vec<v1::SessionUpdate>> {
        Ok(match event {
            SessionEvent::CommandsChanged { commands } => {
                vec![v1::SessionUpdate::AvailableCommandsUpdate(
                    v1::AvailableCommandsUpdate::new(crate::commands::v1_catalog_commands(
                        commands,
                    )),
                )]
            }
            SessionEvent::TextDelta { text } => {
                vec![v1::SessionUpdate::AgentMessageChunk(chunk(text, "agent"))]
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
            } => vec![v1::SessionUpdate::ToolCall(tool_call(
                call_id,
                name,
                summary,
                display.as_ref(),
                v1::ToolCallStatus::Pending,
                None,
            ))],
            SessionEvent::ToolStarted {
                call_id,
                name,
                summary,
                display,
            } => vec![v1::SessionUpdate::ToolCallUpdate(tool_update(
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
                ..
            } => {
                vec![v1::SessionUpdate::ToolCallUpdate(v1::ToolCallUpdate::new(
                    call_id.clone(),
                    v1::ToolCallUpdateFields::new().content(vec![v1::ToolCallContent::Terminal(
                        v1::Terminal::new(terminal_id.clone()),
                    )]),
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
                vec![v1::SessionUpdate::ToolCallUpdate(v1::ToolCallUpdate::new(
                    call_id.clone(),
                    // The tool may have already returned a background task.
                    // Output alone does not change its last published status.
                    v1::ToolCallUpdateFields::new().content(vec![text_tool(text)]),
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
                let reason = failure_reason(*outcome, summary, preview);
                let status = if reason.is_some() {
                    v1::ToolCallStatus::Failed
                } else {
                    v1::ToolCallStatus::Completed
                };
                vec![v1::SessionUpdate::ToolCallUpdate(tool_update(
                    call_id,
                    name,
                    summary,
                    display.as_ref(),
                    status,
                    reason.as_deref(),
                ))]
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
            SessionEvent::Usage { used_tokens } => self.usage_update(*used_tokens),
            SessionEvent::ModelWindows { context_window, .. } => {
                self.usage_update_window(*context_window)
            }
            SessionEvent::Notice { text } => notice(v1::NoticeSeverity::Info, text, None),
            SessionEvent::Error { message } => {
                notice(v1::NoticeSeverity::Error, "Error", Some(message))
            }
            SessionEvent::Retrying { attempt } => notice(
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
                    tools::SubagentStatus::Pending | tools::SubagentStatus::Running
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
                    tools::SubagentStatus::Pending | tools::SubagentStatus::Running => {
                        v1::StateUpdate::Running(v1::RunningStateUpdate::new())
                    }
                    tools::SubagentStatus::Completed
                    | tools::SubagentStatus::Failed
                    | tools::SubagentStatus::Cancelled
                    | tools::SubagentStatus::Interrupted => {
                        v1::StateUpdate::Idle(v1::IdleStateUpdate::new())
                    }
                };
                let mut update = v1::SubagentUpdate::new(snapshot.agent_id.clone()).state(state);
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
            | SessionEvent::StreamStarted
            | SessionEvent::ToolCallWriting { .. }
            | SessionEvent::PromptQueued { .. }
            | SessionEvent::PromptQueueState { .. }
            | SessionEvent::PromptSteered { .. }
            | SessionEvent::TurnEnded { .. }
            | SessionEvent::Stopped { .. }
            | SessionEvent::OperationStarted { .. }
            | SessionEvent::OperationFinished { .. }
            | SessionEvent::CompactionCompleted { .. }
            | SessionEvent::ExtensionOperationUpdated { .. }
            | SessionEvent::McpServersUpdated { .. }
            | SessionEvent::SubagentTranscript { .. }
            | SessionEvent::DisplayStarted { .. }
            | SessionEvent::InteractionOpened { .. }
            | SessionEvent::InteractionClosed { .. } => Vec::new(),
        })
    }

    fn usage_update(&mut self, used: u64) -> Vec<v1::SessionUpdate> {
        let pair = self.usage.observe_used(used);
        self.usage_record(pair)
    }

    fn usage_update_window(&mut self, window: u64) -> Vec<v1::SessionUpdate> {
        let pair = self.usage.observe_window(window);
        self.usage_record(pair)
    }

    fn usage_record(&self, pair: Option<(u64, u64)>) -> Vec<v1::SessionUpdate> {
        let Some((used, size)) = pair else {
            return Vec::new();
        };
        let record = SessionObservability::new().update_usage(used, size, None);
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
    call_id: &str,
    name: &str,
    summary: &str,
    display: Option<&ToolDisplayData>,
    status: v1::ToolCallStatus,
    reason: Option<&str>,
) -> v1::ToolCall {
    let (kind, locations, mut content) = display_parts(name, display);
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
    call_id: &str,
    name: &str,
    summary: &str,
    display: Option<&ToolDisplayData>,
    status: v1::ToolCallStatus,
    reason: Option<&str>,
) -> v1::ToolCallUpdate {
    let (kind, locations, mut content) = display_parts(name, display);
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
    name: &str,
    display: Option<&ToolDisplayData>,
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
            let kind = match edit.kind {
                EditKind::Delete => v1::ToolKind::Delete,
                EditKind::Create | EditKind::Update => v1::ToolKind::Edit,
            };
            let (old_text, new_text) = diff_texts(&edit.hunks, edit.preview.as_deref());
            let mut diff = v1::Diff::new(PathBuf::from(&edit.path), new_text);
            if !old_text.is_empty() {
                diff = diff.old_text(old_text);
            }
            (
                kind,
                vec![v1::ToolCallLocation::new(PathBuf::from(&edit.path))],
                vec![v1::ToolCallContent::Diff(diff)],
            )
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
    }
}

fn kind_for_name(name: &str) -> v1::ToolKind {
    match name {
        "read_file" | "list_dir" => v1::ToolKind::Read,
        "grep" => v1::ToolKind::Search,
        "write_file" | "search_replace" => v1::ToolKind::Edit,
        "bash" | "get_task_output" | "kill_task" => v1::ToolKind::Execute,
        "todo_write" => v1::ToolKind::Think,
        _ => v1::ToolKind::Other,
    }
}

fn location_line(path: &str, line: usize) -> v1::ToolCallLocation {
    let line = u32::try_from(line).ok();
    v1::ToolCallLocation::new(PathBuf::from(path)).line(line)
}

fn diff_texts(hunks: &[DiffHunk], preview: Option<&str>) -> (String, String) {
    let mut old_text = String::new();
    let mut new_text = String::new();
    for hunk in hunks {
        for line in &hunk.lines {
            match line.kind {
                DiffLineKind::Context => {
                    old_text.push_str(&line.text);
                    old_text.push('\n');
                    new_text.push_str(&line.text);
                    new_text.push('\n');
                }
                DiffLineKind::Delete => {
                    old_text.push_str(&line.text);
                    old_text.push('\n');
                }
                DiffLineKind::Insert => {
                    new_text.push_str(&line.text);
                    new_text.push('\n');
                }
                DiffLineKind::Hunk => {}
            }
        }
    }
    if new_text.is_empty() {
        if let Some(preview) = preview {
            new_text = preview.to_string();
        }
    }
    (old_text, new_text)
}

#[cfg(test)]
mod child_usage_tests {
    use super::*;

    #[test]
    fn child_usage_does_not_change_root_context() {
        let mut events = V1Events::default();
        assert!(events
            .translate(&SessionEvent::Usage { used_tokens: 40 })
            .unwrap()
            .is_empty());
        let paired = events
            .translate(&SessionEvent::ModelWindows {
                context_window: 100,
                max_completion_tokens: 8,
            })
            .unwrap();
        let wire = serde_json::to_value(&paired[0]).unwrap();
        assert_eq!(wire["used"], 40);
        assert!(wire.get("cost").is_none());
        let child = events
            .translate(&SessionEvent::SubagentTranscript {
                written: None,
                source: None,
                generation: 1,
                agent_id: "child".into(),
                event: Box::new(SessionEvent::Usage {
                    used_tokens: 9_000_000,
                }),
            })
            .unwrap();
        assert!(child.is_empty(), "{child:?}");
        let again = events
            .translate(&SessionEvent::Usage { used_tokens: 41 })
            .unwrap();
        let wire = serde_json::to_value(&again[0]).unwrap();
        assert_eq!(wire["used"], 41);
        assert_eq!(wire["size"], 100);
    }
}
