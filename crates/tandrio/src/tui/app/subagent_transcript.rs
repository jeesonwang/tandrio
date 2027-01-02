use std::collections::HashSet;

use super::permission_navigation::ApprovalTarget;
use super::*;
use crate::tui::transcript::MirroredEntry;

/// Capture both clocks on receipt. Replaying a resident child must never time
/// the replay loop or stamp a user prompt with the time its view was opened.
#[derive(Clone, Copy)]
struct ChildEventTime {
    wall: chrono::DateTime<Local>,
    tick: Instant,
}

impl ChildEventTime {
    fn now() -> Self {
        Self {
            wall: Local::now(),
            tick: Instant::now(),
        }
    }
}

#[derive(Default)]
pub(super) struct ChildMirror {
    // Keep a contiguous event slice for persisted transcript reconciliation.
    events: Vec<SessionEvent>,
    times: Vec<ChildEventTime>,
    failed_turns: HashSet<String>,
    reported_turns: HashSet<String>,
    // Keep diagnostics from before the last unload at their disk boundaries.
    restored_failures: Vec<(usize, String)>,
    restored_report: Option<(usize, Arc<protocol::BackgroundTaskReport>)>,
    // The manager can reject a successful model response. Keep its reason
    // alongside the original TurnEnded so disk matching still sees final_text.
    validation_failures: HashMap<usize, String>,
    // Index the existing event buffer. Concurrent calls can have identical summaries.
    running_tools: Vec<usize>,
    last_finished_tool: Option<usize>,
}

impl ChildMirror {
    fn push(&mut self, event: &SessionEvent, time: ChildEventTime) -> Option<usize> {
        if let SessionEvent::TurnEnded {
            prompt_id, report, ..
        } = event
        {
            if self.failed_turns.contains(prompt_id)
                || (report.is_some() && !self.reported_turns.insert(prompt_id.clone()))
            {
                return None;
            }
        }
        let index = self.events.len();
        match event {
            SessionEvent::PromptStarted { .. } | SessionEvent::TurnEnded { .. } => {
                self.running_tools.clear();
                self.last_finished_tool = None;
            }
            SessionEvent::ToolStarted { call_id, .. } => {
                self.running_tools.retain(|&i| !matches!(
                    &self.events[i], SessionEvent::ToolStarted { call_id: id, .. } if id == call_id
                ));
                self.running_tools.push(index);
                self.last_finished_tool = None;
            }
            SessionEvent::ToolFinished { call_id, .. } => {
                if let Some(pos) = self.running_tools.iter().position(|&i| matches!(
                    &self.events[i], SessionEvent::ToolStarted { call_id: id, .. } if id == call_id
                )) {
                    self.last_finished_tool = Some(self.running_tools.remove(pos));
                }
            }
            _ => {}
        }
        // The child stream mirrors TurnEnded but omits the separate Error event.
        // Retain one safe reason per turn so live and reopened views agree.
        let event = match event {
            SessionEvent::TurnEnded {
                prompt_id,
                outcome: shell::TurnOutcome::Error { message },
                report,
            } => {
                self.failed_turns.insert(prompt_id.clone());
                SessionEvent::TurnEnded {
                    report: report.clone(),
                    prompt_id: prompt_id.clone(),
                    outcome: shell::TurnOutcome::Error {
                        message: child_failure_reason(message),
                    },
                }
            }
            other => other.clone(),
        };
        self.events.push(event);
        self.times.push(time);
        Some(index)
    }

    fn activity_finished(&self, row: &tools::AgentSnapshot) -> bool {
        let matches_row = |index: usize| {
            matches!(
                &self.events[index],
                SessionEvent::ToolStarted { name, summary, .. }
                    if row.activity_name.as_ref() == Some(name)
                        && row.activity_summary.as_ref().is_none_or(|text| text == summary)
            )
        };
        self.last_finished_tool.is_some_and(matches_row)
            && !self.running_tools.iter().copied().any(matches_row)
    }

    fn only_restored_diagnostics(&self) -> bool {
        self.events.is_empty()
            && (!self.restored_failures.is_empty() || self.restored_report.is_some())
    }

    // Keep only the already sanitized diagnostics and turn IDs when a live
    // view freezes. The next read may include prompts submitted after unload.
    fn freeze_failures(&mut self, items: &[ConversationItem]) {
        let mut boundary = items.len();
        let mut frozen = Vec::new();
        for (index, event) in self.events.iter().enumerate().rev() {
            // Only the failure text survives freezing. A removed terminal
            // cannot suppress the host's persisted report on reactivation.
            if let SessionEvent::TurnEnded {
                prompt_id,
                report: Some(_),
                ..
            } = event
            {
                self.reported_turns.remove(prompt_id);
            }
            if let Some(message) = self.failure(index) {
                frozen.push((boundary, message.to_owned()));
            }
            if let SessionEvent::PromptStarted { text, .. } = event {
                if let Some(pos) = items[..boundary]
                    .iter()
                    .rposition(|item| starter_matches_prompt(item, text))
                {
                    boundary = pos;
                }
            }
        }
        self.restored_failures.extend(frozen.into_iter().rev());
        *self = Self {
            failed_turns: std::mem::take(&mut self.failed_turns),
            restored_failures: std::mem::take(&mut self.restored_failures),
            restored_report: self.restored_report.take(),
            reported_turns: std::mem::take(&mut self.reported_turns),
            ..Self::default()
        };
    }

    fn record_validation_failure(&mut self, row: &tools::AgentSnapshot) -> Option<&str> {
        let turn_id = row.last_turn_id.as_deref()?;
        if row.status != tools::AgentStatus::Errored || self.failed_turns.contains(turn_id) {
            return None;
        }
        let index = self.events.iter().rposition(|event| {
            matches!(
                event,
                SessionEvent::PromptStarted { .. } | SessionEvent::TurnEnded { .. }
            )
        })?;
        if !matches!(
            &self.events[index],
            SessionEvent::TurnEnded {
                prompt_id,
                outcome: shell::TurnOutcome::Completed { .. } | shell::TurnOutcome::Empty,
                ..
            } if prompt_id == turn_id
        ) {
            return None;
        }
        let reason = snapshot_failure_reason(row.message.as_deref()?);
        self.failed_turns.insert(turn_id.to_owned());
        Some(self.validation_failures.entry(index).or_insert(reason))
    }

    fn sync_validation_failure(
        &mut self,
        row: &tools::AgentSnapshot,
        views: &mut [SubagentTranscriptView],
    ) {
        if let Some(message) = self.record_validation_failure(row) {
            for view in views {
                if view.live && view.matches_snapshot(row) {
                    view.transcript.system(message, SystemKind::Error);
                }
            }
        }
    }

    fn failure(&self, index: usize) -> Option<&str> {
        match &self.events[index] {
            SessionEvent::TurnEnded {
                outcome: shell::TurnOutcome::Error { message },
                ..
            } => Some(message),
            SessionEvent::TurnEnded { .. } => {
                self.validation_failures.get(&index).map(String::as_str)
            }
            _ => None,
        }
    }

    fn apply(&self, transcript: &mut TranscriptModel, index: usize) {
        apply_child_event(transcript, &self.events[index], self.times[index]);
        if let Some(message) = self.failure(index) {
            transcript.system(message, SystemKind::Error);
        }
    }

    fn replay(&self, transcript: &mut TranscriptModel) {
        for index in 0..self.events.len() {
            self.apply(transcript, index);
        }
    }

    // A failed stream can end before its sample is saved. Compare only against
    // this turn's samples after the last tool, never a later retry's output.
    fn interrupted_output(
        &self,
        start: usize,
        end: usize,
        window: &[ConversationItem],
    ) -> Vec<MirroredEntry> {
        let events = &self.events[start..end];
        let after_tool = events
            .iter()
            .rposition(|event| tool_replay_id(event).is_some())
            .map_or(0, |pos| pos + 1);
        let steps = segment_toolless_sample_steps(events, after_tool, events.len());
        let cursor = window
            .iter()
            .rposition(|item| matches!(item, ConversationItem::ToolResult(_)))
            .map_or(0, |pos| pos + 1);
        let matched = match_persisted_sample_steps(window, cursor, &steps);
        let (text_end, reasoning_end) = (matched.text_end, matched.reasoning_end);
        let mut extra = Vec::new();
        let mut from = after_tool;
        for step in steps {
            if step.end > reasoning_end && !step.live_reasoning.is_empty() {
                extra.push(MirroredEntry::Thought(step.live_reasoning));
            }
            if step.end > text_end && !step.live_text.is_empty() {
                let offset = events[from..step.end]
                    .iter()
                    .position(|event| matches!(event, SessionEvent::TextDelta { .. }))
                    .unwrap_or_default();
                extra.push(MirroredEntry::Assistant(
                    step.live_text,
                    self.times[start + from + offset].wall,
                ));
            }
            from = step.end;
        }
        extra
    }

    // Walk backwards from the last matched turn, keeping the prompt, saved
    // output, any interrupted sample and the diagnostic in that order.
    fn persisted_diagnostics(
        &self,
        items: &[ConversationItem],
        turns: &[(usize, usize)],
        prompts: &[Option<&str>],
        mut boundary: Option<usize>,
    ) -> HashMap<usize, Vec<MirroredEntry>> {
        let mut diagnostics = HashMap::<usize, Vec<MirroredEntry>>::new();
        if self.failed_turns.is_empty()
            && self.restored_failures.is_empty()
            && self.reported_turns.is_empty()
        {
            return diagnostics;
        }
        for (idx, &(event_start, end)) in turns.iter().enumerate().rev() {
            let start = boundary.and_then(|limit| {
                let pos = items[..limit].iter().rposition(is_turn_starter_item)?;
                starter_matches_prompt(&items[pos], prompts[idx]?).then_some(pos)
            });
            let at = boundary.filter(|_| start.is_some() || idx + 1 == turns.len());
            // A matched assistant response skips its live TurnEnded, but the
            // host report isn't part of that response on disk.
            if let SessionEvent::TurnEnded {
                report: Some(report),
                ..
            } = &self.events[end]
            {
                diagnostics
                    .entry(at.unwrap_or(items.len()))
                    .or_default()
                    .push(MirroredEntry::BackgroundReport(report.clone()));
            }
            if let Some(message) = self.failure(end) {
                if let Some(at) = at {
                    let rows = diagnostics.entry(at).or_default();
                    rows.push(MirroredEntry::Error(message.to_owned()));
                    // Validation errors follow an already completed response.
                    // Its original output is authoritative on disk.
                    if let Some(pos) =
                        start.filter(|_| !self.validation_failures.contains_key(&end))
                    {
                        let extra = self.interrupted_output(event_start, end, &items[pos + 1..at]);
                        rows.extend(extra.into_iter().rev());
                    }
                } else {
                    // A compacted or promptless history can lose the alignment.
                    let time = self.times[end].wall.format("%H:%M:%S");
                    diagnostics
                        .entry(items.len())
                        .or_default()
                        .push(MirroredEntry::Error(format!(
                            "Earlier turn failed at {time} · {message}"
                        )));
                }
            }
            boundary = start;
        }
        if let Some((at, report)) = &self.restored_report {
            diagnostics
                .entry((*at).min(items.len()))
                .or_default()
                .push(MirroredEntry::BackgroundReport(report.clone()));
        }
        for (at, reason) in self.restored_failures.iter().rev() {
            diagnostics
                .entry((*at).min(items.len()))
                .or_default()
                .push(MirroredEntry::Error(reason.clone()));
        }
        for messages in diagnostics.values_mut() {
            messages.reverse();
        }
        diagnostics
    }
}

fn child_diagnostic(text: &str) -> String {
    crate::config::sanitize_config_diagnostic(&tools::redact_display_text(text))
}

fn snapshot_failure_reason(message: &str) -> String {
    // The manager appends the rejected response to its validation notice.
    // The assistant row already contains that output.
    let reason = message
        .split_once("\nRaw output:")
        .map_or(message, |(reason, _)| reason);
    child_failure_reason(reason)
}

fn child_failure_reason(message: &str) -> String {
    let reason = child_diagnostic(message);
    if reason.is_empty() {
        "Subagent turn failed".to_string()
    } else {
        truncate_ellipsis(&reason, 240)
    }
}

fn child_activity(row: &tools::AgentSnapshot, width: usize) -> Option<String> {
    if row.status != tools::AgentStatus::Running || row.waiting_for_approval || width == 0 {
        return None;
    }
    let name = row.activity_name.as_deref().filter(|s| !s.is_empty())?;
    let summary = row.activity_summary.as_deref().unwrap_or_default();
    // Coordination actions sanitize the target before adding presentation quotes.
    let activity =
        crate::tui::transcript::subagent_action_for(Some(&row.canonical_path), name, summary)
            .unwrap_or_else(|| {
                child_diagnostic(&crate::tui::render::tool_activity_text(name, summary))
            });
    (!activity.is_empty()).then(|| truncate_ellipsis(&activity, width))
}

// Retain only the reading position when opening a sibling discards its view.
pub(super) struct ChildReading {
    root: String,
    path: String,
    anchor: ScrollAnchor,
}

/// One resident child's display events. Dropped when that child unloads
/// unless its transcript is currently on screen.
pub(crate) struct SubagentTranscriptView {
    pub(crate) session_id: String,
    pub(crate) agent_path: String,
    pub(crate) transcript: TranscriptModel,
    /// Still accepts `SubagentTranscript`. File replay and an unload while
    /// open both clear this.
    pub(super) live: bool,
    missing: bool,
    follow: bool,
    scroll: usize,
    /// Source position of `scroll`. `None` while following the tail.
    anchor: Option<ScrollAnchor>,
    pub(super) scrollback: ScrollbackCache,
    pub(super) selection: Option<InteractionTarget>,
    pub(super) activity_units: Vec<ActivityUnit>,
    pub(super) activity_state: ActivityState,
}

impl SubagentTranscriptView {
    pub(super) fn selection_slots(&self, height: usize) -> Vec<super::super::sticky::ViewportSlot> {
        use super::super::sticky::ViewportSlot;
        if self.missing || height < 2 {
            return Vec::new();
        }
        let offset = self.body_offset(height - 1);
        std::iter::once(ViewportSlot::Gap)
            .chain((0..height - 1).map(|i| ViewportSlot::Content(offset + i)))
            .collect()
    }

    fn body_offset(&self, rows: usize) -> usize {
        if self.follow {
            self.scrollback.follow_offset(rows)
        } else {
            self.scroll
                .min(self.scrollback.total_lines().saturating_sub(rows))
        }
    }

    fn reconcile_scrolled_selection(&mut self, page: usize) {
        let offset = if self.follow {
            self.scrollback.follow_offset(page)
        } else {
            self.scroll
        };
        self.selection = self.selection.filter(|target| {
            self.scrollback
                .target_visible(*target, offset, offset.saturating_add(page))
        });
    }

    #[cfg(test)]
    pub(crate) fn is_live(&self) -> bool {
        self.live
    }

    fn draft_key(&self) -> &str {
        self.mirror_key()
    }

    fn mirror_key(&self) -> &str {
        if !self.session_id.is_empty() {
            &self.session_id
        } else {
            &self.agent_path
        }
    }

    fn matches_correlation(&self, correlation: &shell::AgentEventCorrelation) -> bool {
        if !self.session_id.is_empty() && !correlation.session_id.is_empty() {
            self.session_id == correlation.session_id
        } else {
            self.agent_path == correlation.agent_path
        }
    }

    fn matches_key_or_path(&self, key: &str, agent_path: &str) -> bool {
        if !self.session_id.is_empty() && !key.is_empty() {
            self.session_id == key
        } else {
            self.agent_path == agent_path
        }
    }

    pub(super) fn matches_snapshot(&self, snapshot: &tools::AgentSnapshot) -> bool {
        if !self.session_id.is_empty() && !snapshot.session_id.is_empty() {
            self.session_id == snapshot.session_id
        } else {
            self.agent_path == snapshot.canonical_path
        }
    }

    fn same_target(&self, session_id: &str, agent_path: &str) -> bool {
        if !self.session_id.is_empty() && !session_id.is_empty() {
            self.session_id == session_id
        } else {
            self.agent_path == agent_path
        }
    }

    fn has_navigable_rows(&self) -> bool {
        self.transcript.entries().iter().any(|entry| {
            matches!(
                entry,
                TranscriptEntry::SubagentRow { .. }
                    | TranscriptEntry::AgentMessage { .. }
                    | TranscriptEntry::SubagentFailure { .. }
                    | TranscriptEntry::Tool { .. }
                    | TranscriptEntry::Thought { .. }
            )
        })
    }

    pub(super) fn tool_animation_active(&self, page: usize) -> bool {
        if self.missing {
            return false;
        }
        let page = page.max(1);
        let visible_start = if self.follow {
            self.scrollback.follow_offset(page)
        } else {
            self.scroll
        };
        self.scrollback.running_tool_in_view(visible_start, page)
            || self.scrollback.live_thought_in_view(visible_start, page)
    }
}

fn correlation_mirror_key(correlation: &shell::AgentEventCorrelation) -> &str {
    if !correlation.session_id.is_empty() {
        &correlation.session_id
    } else {
        &correlation.agent_path
    }
}

fn snapshot_mirror_key(snapshot: &tools::AgentSnapshot) -> &str {
    if !snapshot.session_id.is_empty() {
        &snapshot.session_id
    } else {
        &snapshot.canonical_path
    }
}

fn is_ancestor_path(ancestor: &str, descendant: &str) -> bool {
    if ancestor == "/" {
        return descendant.starts_with('/') && descendant.len() > 1;
    }
    descendant.len() > ancestor.len()
        && descendant.starts_with(ancestor)
        && descendant.as_bytes()[ancestor.len()] == b'/'
}

impl TuiView {
    pub(crate) fn active_subagent_view(&self) -> Option<&SubagentTranscriptView> {
        self.subagent_view_stack.last()
    }

    #[cfg(test)]
    pub(crate) fn active_subagent_path(&self) -> Option<&str> {
        self.subagent_view_stack
            .last()
            .map(|view| view.agent_path.as_str())
    }

    pub(super) fn active_subagent_selection(&self) -> Option<InteractionTarget> {
        self.subagent_view_stack.last().and_then(|v| v.selection)
    }

    pub(super) fn set_child_selection(&mut self, target: Option<InteractionTarget>) {
        if let Some(view) = self.subagent_view_stack.last_mut() {
            view.selection = target;
        }
    }

    pub(super) fn select_child_target(&mut self, target: InteractionTarget) {
        let width = self.transcript_column_width();
        self.sync_child_scrollback(width);
        let body_rows = self.subagent_body_rows();
        let Some(view) = self.subagent_view_stack.last_mut() else {
            return;
        };
        view.selection = Some(target);
        Self::leave_child_follow(view, body_rows);
        Self::reveal_in_child(view, target, body_rows);
        self.dirty = true;
    }

    pub(super) fn leave_child_follow_for_selection(&mut self) {
        let body_rows = self.subagent_body_rows();
        if let Some(view) = self.subagent_view_stack.last_mut() {
            Self::leave_child_follow(view, body_rows);
        }
    }

    fn leave_child_follow(view: &mut SubagentTranscriptView, body_rows: usize) {
        let visible = if view.follow {
            view.scrollback.follow_offset(body_rows)
        } else {
            view.scroll
        };
        view.follow = false;
        let max = view.scrollback.total_lines().saturating_sub(body_rows);
        view.scroll = visible.min(max);
        view.anchor = view.scrollback.anchor_at(view.scroll);
    }

    fn reveal_in_child(
        view: &mut SubagentTranscriptView,
        target: InteractionTarget,
        body_rows: usize,
    ) {
        let Some((start, len)) = view.scrollback.target_span(target) else {
            return;
        };
        let visible = if view.follow {
            view.scrollback.follow_offset(body_rows)
        } else {
            view.scroll
        };
        let visible_end = visible.saturating_add(body_rows);
        let end = start.saturating_add(len);
        let max = view.scrollback.total_lines().saturating_sub(body_rows);
        let next = if start >= visible && end <= visible_end {
            return;
        } else if start < visible {
            start.min(max)
        } else {
            end.saturating_sub(body_rows).min(max)
        };
        view.follow = false;
        view.scroll = next;
        view.anchor = view.scrollback.anchor_at(view.scroll);
    }

    pub(super) fn note_subagent_transcript(
        &mut self,
        correlation: &shell::AgentEventCorrelation,
        event: &SessionEvent,
    ) {
        // Child commands can outlive the turn and its transcript view.
        if correlation.root_session_id == self.root_session_id {
            match event {
                SessionEvent::TurnEnded {
                    report: Some(report),
                    ..
                } => {
                    for receipt in &report.handoffs {
                        if receipt.previous_session_id == correlation.session_id
                            && correlation.parent_session_id.as_ref()
                                == Some(&receipt.owner_session_id)
                        {
                            self.dirty |= self.child_tasks.remove(&(
                                correlation.session_id.clone(),
                                receipt.task.task_id.clone(),
                            ));
                        }
                    }
                }
                SessionEvent::TaskStarted {
                    session_id,
                    task_id,
                    ..
                }
                | SessionEvent::TaskCompleted {
                    session_id,
                    task_id,
                    ..
                } if *session_id == correlation.session_id
                    && *session_id != self.root_session_id =>
                {
                    let key = (session_id.clone(), task_id.clone());
                    self.dirty |= if matches!(event, SessionEvent::TaskStarted { .. }) {
                        self.child_tasks.insert(key)
                    } else {
                        self.child_tasks.remove(&key)
                    };
                }
                _ => {}
            }
        }
        if let SessionEvent::EffectivePermissionModeChanged {
            executor_session_id,
            workspace,
            effective_mode,
            ..
        } = event
        {
            let root_matches = self.permission_root_session_id.is_empty()
                || correlation.root_session_id == self.permission_root_session_id;
            let session_matches =
                correlation.session_id.is_empty() || correlation.session_id == *executor_session_id;
            if root_matches && session_matches {
                self.note_effective_permission_mode(
                    executor_session_id,
                    workspace,
                    *effective_mode,
                    true,
                );
            }
            return;
        }
        if matches!(event, SessionEvent::TurnEnded { .. }) {
            let turn_id = correlation.turn_id.as_deref();
            self.clear_subagent_cancelling_for_turn(&correlation.session_id, turn_id);
            self.clear_subagent_cancelling_for_turn(&correlation.agent_path, turn_id);
        }
        let key = correlation_mirror_key(correlation);
        if !self.accepts_subagent_mirror(key, &correlation.agent_path) {
            return;
        }
        let time = ChildEventTime::now();
        let mirror = self.subagent_mirrors.entry(key.to_string()).or_default();
        let Some(index) = mirror.push(event, time) else {
            return;
        };
        // Validation may be published before or after the mirrored completion.
        if matches!(event, SessionEvent::TurnEnded { .. }) {
            if let Some(row) = self
                .subagents
                .iter()
                .find(|row| snapshot_mirror_key(row) == key)
            {
                let _ = mirror.record_validation_failure(row);
            }
        }
        let mut painted = false;
        for view in &mut self.subagent_view_stack {
            if view.matches_correlation(correlation) && view.live {
                mirror.apply(&mut view.transcript, index);
                painted = true;
            }
        }
        if painted {
            self.dirty = true;
        }
    }

    pub(super) fn note_subagent_unloaded(&mut self, snapshot: &tools::AgentSnapshot) {
        let key = snapshot_mirror_key(snapshot).to_string();
        self.child_reading.retain(|id, saved| {
            (id != &snapshot.session_id && saved.path != snapshot.canonical_path)
                || (snapshot.resident
                    && saved.root == snapshot.root_session_id
                    && id == &snapshot.session_id
                    && saved.path == snapshot.canonical_path)
        });
        if snapshot.resident {
            if let Some(mirror) = self.subagent_mirrors.get_mut(&key) {
                mirror.sync_validation_failure(snapshot, &mut self.subagent_view_stack);
            }
            self.subagent_seen_resident.insert(key);
            return;
        }
        // `record_accept` publishes this row before commit, while `resident`
        // is still false. That is not an unload until a resident snapshot
        // has already been seen; the following `PromptStarted` must land.
        if !self.subagent_seen_resident.contains(&key) {
            return;
        }
        // A subsequent snapshot can already refer to a new runtime with this
        // same session ID. Retire the old runtime's commands at the unload event.
        self.child_tasks
            .retain(|(owner, _)| owner != &snapshot.session_id);
        self.subagent_reloaded_needs_disk.insert(key.clone());
        self.subagent_reloaded_needs_disk
            .insert(snapshot.canonical_path.clone());
        self.freeze_or_drop_mirror(&key, &snapshot.canonical_path);
    }

    pub(super) fn reconcile_subagent_mirrors(&mut self) {
        self.sync_seen_resident();
        self.child_reading.retain(|id, saved| {
            self.subagents.iter().any(|row| {
                row.resident
                    && row.root_session_id == saved.root
                    && row.session_id == *id
                    && row.canonical_path == saved.path
            })
        });
        if let Some(request) = self.subagent_open_request.clone() {
            let known = self
                .subagents
                .iter()
                .any(|row| row.canonical_path == request || row.session_id == request);
            if !known {
                self.subagent_open_request = None;
                self.subagent_open_from_list = false;
            }
        }
        // If an ancestor on the stack vanished (e.g. session replacement), pop it and descendants.
        if let Some(bad_idx) = self
            .subagent_view_stack
            .iter()
            .position(|view| !self.subagents.iter().any(|row| view.matches_snapshot(row)))
        {
            let before_key = self.active_draft_key();
            self.save_active_session_draft();
            let removed = self.subagent_view_stack.split_off(bad_idx);
            for view in removed {
                self.subagent_mirrors.remove(view.mirror_key());
            }
            self.sync_subagent_scope();
            if self.active_draft_key() != before_key {
                self.restore_active_session_draft();
                if self.subagent_view_stack.is_empty() {
                    self.sync_queue_card_slot();
                }
            }
            self.invalidate_approval_view();
        }
        // List refreshes and individual updates must freeze the same history.
        let unloaded: Vec<_> = self
            .subagent_view_stack
            .iter()
            .filter(|view| {
                view.live
                    && self.subagent_seen_resident.contains(view.mirror_key())
                    && !self
                        .subagents
                        .iter()
                        .any(|row| view.matches_snapshot(row) && row.resident)
            })
            .map(|view| (view.mirror_key().to_owned(), view.agent_path.clone()))
            .collect();
        for (key, path) in unloaded {
            self.freeze_or_drop_mirror(&key, &path);
        }
        let open_keys: HashSet<String> = self
            .subagent_view_stack
            .iter()
            .filter(|view| view.live)
            .map(|view| view.mirror_key().to_string())
            .collect();
        self.subagent_mirrors.retain(|key, mirror| {
            if open_keys.contains(key) {
                return true;
            }
            match self
                .subagents
                .iter()
                .find(|row| snapshot_mirror_key(row) == key)
            {
                Some(row) if row.resident => true,
                Some(_) => {
                    mirror.only_restored_diagnostics() || !self.subagent_seen_resident.contains(key)
                }
                None => false,
            }
        });
    }

    fn sync_seen_resident(&mut self) {
        let listed: HashSet<String> = self
            .subagents
            .iter()
            .map(|row| snapshot_mirror_key(row).to_string())
            .collect();
        let listed_paths: HashSet<String> = self
            .subagents
            .iter()
            .map(|row| row.canonical_path.clone())
            .collect();
        self.subagent_seen_resident
            .retain(|key| listed.contains(key));
        self.subagent_reloaded_needs_disk
            .retain(|key| listed.contains(key) || listed_paths.contains(key));
        for row in &self.subagents {
            let key = snapshot_mirror_key(row).to_string();
            if row.resident {
                if let Some(mirror) = self.subagent_mirrors.get_mut(&key) {
                    mirror.sync_validation_failure(row, &mut self.subagent_view_stack);
                }
                self.subagent_seen_resident.insert(key);
            } else if row.status != tools::AgentStatus::PendingInit {
                self.subagent_reloaded_needs_disk.insert(key);
                self.subagent_reloaded_needs_disk
                    .insert(row.canonical_path.clone());
            }
        }
    }

    pub(super) fn subagent_cwd(&self, agent_path: &str) -> PathBuf {
        self.subagent_reader
            .as_ref()
            .and_then(|reader| reader.agent_cwd(agent_path))
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| self.cwd.clone())
    }

    pub(super) fn active_composer_cwd(&self) -> PathBuf {
        match self.active_subagent_view() {
            Some(view) => self.subagent_cwd(&view.agent_path),
            None => self.cwd.clone(),
        }
    }

    pub(super) fn sync_subagent_scope(&mut self) {
        self.input
            .set_subagent_scope(!self.subagent_view_stack.is_empty());
        self.reset_mention_query_state();
        self.sync_active_permission_mode();
    }

    pub(super) fn sync_open_child_settings(&mut self) {
        let show = self.transcript.show_timestamps();
        let cards = self.run_edit;
        let child_cwds: Vec<PathBuf> = self
            .subagent_view_stack
            .iter()
            .map(|view| self.subagent_cwd(&view.agent_path))
            .collect();
        for (view, cwd) in self.subagent_view_stack.iter_mut().zip(child_cwds) {
            view.transcript.set_cwd(&cwd);
            view.transcript.set_show_timestamps(show);
            view.transcript.set_run_edit_cards(cards);
        }
    }

    pub(super) fn consume_subagent_open_request(&mut self) {
        let from_list = std::mem::take(&mut self.subagent_open_from_list);
        let Some(request) = self.subagent_open_request.clone() else {
            return;
        };
        self.subagent_open_request = None;
        if request.is_empty() {
            return;
        }
        let snap = self
            .subagents
            .iter()
            .find(|row| {
                row.canonical_path == request
                    || (!row.session_id.is_empty() && row.session_id == request)
            })
            .cloned();
        let (session_id, agent_path, resident) = match snap {
            Some(row) => (row.session_id, row.canonical_path, row.resident),
            None => (String::new(), request, false),
        };
        if from_list {
            let identity = if !session_id.is_empty() {
                session_id.clone()
            } else {
                agent_path.clone()
            };
            if !identity.is_empty() {
                self.overlays.last_opened_subagent_session_id = Some(identity);
            }
        }
        if resident {
            self.open_live_subagent_entry(session_id, agent_path);
            return;
        }
        let loaded = self
            .subagent_reader
            .as_ref()
            .and_then(|reader| reader.read_transcript(&agent_path).ok());
        match loaded {
            Some(items) => self.open_replayed_subagent_entry(session_id, agent_path, items),
            None => self.open_missing_subagent_entry(session_id, agent_path),
        }
    }

    fn enter_child_scrollback(&mut self) {
        let width = self.transcript_column_width();
        self.sync_child_scrollback(width);
        self.focus = Focus::Scrollback;
        self.dirty = true;
        let body_rows = self.subagent_body_rows();
        let Some(view) = self.subagent_view_stack.last_mut() else {
            return;
        };
        let start = if view.follow {
            view.scrollback.follow_offset(body_rows)
        } else {
            view.scroll
        };
        let ids = view.scrollback.interactive_in_view(start, body_rows);
        if let Some(target) = ids.last().copied() {
            view.selection = Some(target);
            Self::leave_child_follow(view, body_rows);
        } else {
            view.selection = None;
        }
    }

    fn move_subagent_selection(&mut self, dir: i32) {
        let width = self.transcript_column_width();
        self.sync_child_scrollback(width);
        let body_rows = self.subagent_body_rows();
        let Some(view) = self.subagent_view_stack.last_mut() else {
            return;
        };
        let ids = view.scrollback.interactive_targets();
        if ids.is_empty() {
            view.selection = None;
            return;
        }
        let next = match view
            .selection
            .and_then(|id| ids.iter().position(|item| *item == id))
        {
            Some(idx) => {
                let n = ids.len() as i32;
                ids[(idx as i32 + dir).clamp(0, n - 1) as usize]
            }
            None if dir >= 0 => ids[0],
            None => ids[ids.len() - 1],
        };
        view.selection = Some(next);
        Self::leave_child_follow(view, body_rows);
        Self::reveal_in_child(view, next, body_rows);
        self.dirty = true;
    }

    fn with_child_header_anchor(
        &mut self,
        target: InteractionTarget,
        action: impl FnOnce(&mut SubagentTranscriptView),
    ) {
        let width = self.transcript_column_width();
        self.sync_child_scrollback(width);
        let body_rows = self.subagent_body_rows();
        let screen_row = self.subagent_view_stack.last().and_then(|view| {
            let visible = if view.follow {
                view.scrollback.follow_offset(body_rows)
            } else {
                view.scroll
            };
            view.scrollback.target_span(target).and_then(|(start, _)| {
                (start >= visible && start < visible.saturating_add(body_rows))
                    .then(|| start - visible)
            })
        });
        let visible_before = self.subagent_view_stack.last().map_or(0, |view| {
            if view.follow {
                view.scrollback.follow_offset(body_rows)
            } else {
                view.scroll
            }
        });
        if let Some(view) = self.subagent_view_stack.last_mut() {
            action(view);
        }
        self.dirty = true;
        self.sync_child_scrollback(width);
        if let Some(view) = self.subagent_view_stack.last_mut() {
            let restore = view.selection.unwrap_or(target);
            let scroll = match (screen_row, view.scrollback.target_span(restore)) {
                (Some(row), Some((start, _))) => start.saturating_sub(row),
                (_, Some((start, _))) => start.min(visible_before),
                _ => visible_before,
            };
            Self::leave_child_follow(view, body_rows);
            let max = view.scrollback.total_lines().saturating_sub(body_rows);
            view.scroll = scroll.min(max);
            view.anchor = view.scrollback.anchor_at(view.scroll);
        }
    }

    pub(super) fn activate_selected_in_subagent_view(&mut self) {
        let width = self.transcript_column_width();
        self.sync_child_scrollback(width);
        let Some(target) = self.subagent_view_stack.last().and_then(|v| v.selection) else {
            return;
        };
        if let InteractionTarget::Member(id) = target {
            let open_agent = {
                let view = self.subagent_view_stack.last().expect("child view");
                match view.transcript.entry(id) {
                    Some(TranscriptEntry::SubagentRow { agent_id, .. }) => Some(agent_id.clone()),
                    Some(entry) if entry.activity_collapsed().is_some() => None,
                    _ => return,
                }
            };
            if let Some(agent_path) = open_agent {
                self.subagent_open_request = Some(agent_path);
                self.dirty = true;
                return;
            }
        }
        self.with_child_header_anchor(target, |view| match target {
            InteractionTarget::GroupHeader(group_id) => {
                let expanded = view.activity_state.expanded(group_id);
                view.activity_state.set_expanded(group_id, !expanded);
            }
            InteractionTarget::Member(id) => view.transcript.toggle_collapsed(id),
        });
    }

    fn handle_child_selected_right(&mut self) {
        let width = self.transcript_column_width();
        self.sync_child_scrollback(width);
        let Some(target) = self.subagent_view_stack.last().and_then(|v| v.selection) else {
            return;
        };
        match target {
            InteractionTarget::GroupHeader(group_id) => {
                let expanded_first = self.subagent_view_stack.last().and_then(|view| {
                    view.activity_state
                        .expanded(group_id)
                        .then(|| first_member_of(&view.activity_units, group_id))
                        .flatten()
                });
                if let Some(first) = expanded_first {
                    self.select_child_target(InteractionTarget::Member(first));
                } else if self
                    .subagent_view_stack
                    .last()
                    .is_some_and(|view| !view.activity_state.expanded(group_id))
                {
                    self.with_child_header_anchor(target, |view| {
                        view.activity_state.set_expanded(group_id, true);
                    });
                }
            }
            InteractionTarget::Member(id) => {
                let collapsed = self.subagent_view_stack.last().and_then(|view| {
                    super::navigation::entry_member_collapsed(&view.transcript, id)
                });
                if collapsed == Some(true) {
                    self.with_child_header_anchor(target, |view| {
                        view.transcript.set_collapsed(id, false);
                    });
                }
            }
        }
    }

    fn handle_child_selected_left(&mut self) {
        let width = self.transcript_column_width();
        self.sync_child_scrollback(width);
        let Some(target) = self.subagent_view_stack.last().and_then(|v| v.selection) else {
            return;
        };
        match target {
            InteractionTarget::GroupHeader(group_id) => {
                if self
                    .subagent_view_stack
                    .last()
                    .is_some_and(|view| view.activity_state.expanded(group_id))
                {
                    self.with_child_header_anchor(target, |view| {
                        view.activity_state.set_expanded(group_id, false);
                    });
                }
            }
            InteractionTarget::Member(id) => {
                let (collapsed, parent_group) = self
                    .subagent_view_stack
                    .last()
                    .map(|view| {
                        (
                            super::navigation::entry_member_collapsed(&view.transcript, id),
                            group_id_of(&view.activity_units, id),
                        )
                    })
                    .unwrap_or((None, None));
                if collapsed == Some(false) {
                    self.with_child_header_anchor(target, |view| {
                        view.transcript.set_collapsed(id, true);
                    });
                } else if let Some(group_id) = parent_group {
                    let header = InteractionTarget::GroupHeader(group_id);
                    self.with_child_header_anchor(header, |view| {
                        view.activity_state.set_expanded(group_id, false);
                        view.selection = Some(header);
                    });
                }
            }
        }
    }

    pub(super) fn handle_subagent_view_key(&mut self, key: &KeyEvent) -> bool {
        let allow_shift_page = key.modifiers == KeyModifiers::SHIFT
            && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown);
        if self.subagent_view_stack.is_empty() || (!key.modifiers.is_empty() && !allow_shift_page) {
            return false;
        }
        // The composer, slash card, and mention card keep their own keys.
        let parent_nav =
            self.focus == Focus::Input || self.slash_card_open() || self.mention_card_open();
        let has_interactive_child = self.subagent_view_stack.last().is_some_and(|view| {
            !view.missing && (view.has_navigable_rows() || view.selection.is_some())
        });
        match key.code {
            KeyCode::Esc => {
                self.close_subagent_view();
                true
            }
            KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End | KeyCode::Tab
                if parent_nav =>
            {
                if key.code == KeyCode::Tab
                    && self.focus == Focus::Input
                    && !self.slash_card_open()
                    && !self.mention_card_open()
                {
                    self.enter_child_scrollback();
                    return true;
                }
                false
            }
            KeyCode::PageUp | KeyCode::PageDown
                if self.slash_card_open() || self.mention_card_open() =>
            {
                false
            }
            KeyCode::Up if has_interactive_child => {
                self.move_subagent_selection(-1);
                true
            }
            KeyCode::Down if has_interactive_child => {
                self.move_subagent_selection(1);
                true
            }
            KeyCode::Up => {
                self.scroll_subagent_view(-1);
                true
            }
            KeyCode::Down => {
                self.scroll_subagent_view(1);
                true
            }
            KeyCode::PageUp => {
                self.scroll_subagent_view(-(self.subagent_body_rows() as i32));
                true
            }
            KeyCode::PageDown => {
                self.scroll_subagent_view(self.subagent_body_rows() as i32);
                true
            }
            KeyCode::Home => {
                self.subagent_view_home();
                true
            }
            KeyCode::End => {
                self.subagent_view_end();
                true
            }
            KeyCode::Enter if self.focus != Focus::Input => {
                self.activate_selected_in_subagent_view();
                true
            }
            KeyCode::Right if self.focus != Focus::Input => {
                self.handle_child_selected_right();
                true
            }
            KeyCode::Left if self.focus != Focus::Input => {
                self.handle_child_selected_left();
                true
            }
            KeyCode::Tab => {
                self.focus = Focus::Input;
                self.dirty = true;
                true
            }
            KeyCode::Char(c) if !c.is_control() && self.focus != Focus::Input => {
                self.focus = Focus::Input;
                let _ = self.handle_input_key(*key);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn scroll_subagent_view(&mut self, delta: i32) {
        if self.subagent_view_stack.is_empty()
            || self
                .subagent_view_stack
                .last()
                .is_some_and(|view| view.missing)
        {
            return;
        }
        let width = self.transcript_column_width();
        self.sync_child_scrollback(width);
        let page = self.subagent_body_rows();
        let Some(view) = self.subagent_view_stack.last_mut() else {
            return;
        };
        let max = view.scrollback.total_lines().saturating_sub(page);
        // `sync` leaves an unclamped resolve. Clamp before the step so
        // `anchor_at` is not handed an offset past the cached lines.
        if delta < 0 {
            if view.follow {
                view.follow = false;
                view.scroll = max;
            }
            view.scroll = view.scroll.min(max);
            view.scroll = view.scroll.saturating_sub((-delta) as usize);
        } else if view.follow {
            return;
        } else {
            view.scroll = view.scroll.min(max);
            view.scroll = view.scroll.saturating_add(delta as usize).min(max);
            if view.scroll >= max {
                view.follow = true;
            }
        }
        if view.follow {
            view.anchor = None;
        } else {
            view.anchor = view.scrollback.anchor_at(view.scroll);
        }
        view.reconcile_scrolled_selection(page);
        self.dirty = true;
    }

    pub(super) fn child_transcript_lines(
        &mut self,
        height: usize,
        width: usize,
    ) -> Vec<Line<'static>> {
        if height == 0 || self.subagent_view_stack.is_empty() {
            return Vec::new();
        }
        let header = pad_line_to_width(self.subagent_header_line(width), width);
        let mut lines = vec![header];
        let body_rows = height.saturating_sub(1);
        if body_rows == 0 {
            return lines;
        }
        if self
            .subagent_view_stack
            .last()
            .is_some_and(|view| view.missing)
        {
            lines.push(pad_line_to_width(Line::from("No transcript"), width));
            while lines.len() < height {
                lines.push(pad_line_to_width(Line::default(), width));
            }
            return lines;
        }
        self.sync_child_scrollback(width);
        let selection = self.active_subagent_selection();
        let painted = {
            let view = self.subagent_view_stack.last_mut().expect("child view");
            let offset = view.body_offset(body_rows);
            self.visible_running_agent = view.scrollback.refresh_running_agents(
                offset,
                body_rows,
                self.agent_frame,
                chrono::Local::now(),
            );
            view.scrollback
                .visible_painted(offset, body_rows)
                .into_iter()
                .enumerate()
                .map(|(row, line)| {
                    let selected = self.focus == Focus::Scrollback
                        && selection.is_some_and(|sel| {
                            view.scrollback
                                .line_hit(offset + row)
                                .is_some_and(|hit| hit.target == sel && hit.interactive_header)
                        });
                    (line.clone(), selected)
                })
                .collect::<Vec<_>>()
        };
        let tick = self.animation_tick;
        let status_tick = self.turn_status.animation_tick();
        let theme = self.theme;
        let mut highlighted = false;
        for (line, selected) in painted {
            let rendered = paint_entry_line(line, width, tick, status_tick, false, selected, theme);
            if selected && !highlighted {
                highlighted = true;
                lines.push(highlight_selected_line(self.theme, rendered, width));
            } else {
                lines.push(rendered);
            }
        }
        while lines.len() < height {
            lines.push(pad_line_to_width(Line::default(), width));
        }
        lines
    }

    pub(super) fn rebuild_child_hits(&mut self, height: usize) {
        self.geometry.header_hits.clear();
        self.geometry.body_hits.clear();
        let body_rows = height.saturating_sub(1);
        if body_rows == 0 {
            return;
        }
        let area = self.geometry.transcript_area;
        let width = self.width.max(1);
        let raw_hits: Vec<(bool, InteractionTarget, Rect)> = {
            let Some(view) = self.subagent_view_stack.last_mut() else {
                return;
            };
            if view.missing {
                return;
            }
            // Commit the clamped reading position only after this frame was painted.
            let max_off = view.scrollback.total_lines().saturating_sub(body_rows);
            let offset = if view.follow {
                view.anchor = None;
                view.scrollback.follow_offset(body_rows)
            } else {
                view.scroll = view.scroll.min(max_off);
                view.anchor = view.scrollback.anchor_at(view.scroll);
                view.scroll
            };
            (0..body_rows)
                .filter_map(|row| {
                    let index = offset + row;
                    let hit = view.scrollback.line_hit(index)?;
                    if !hit.interactive {
                        return None;
                    }
                    Some((
                        hit.interactive_header,
                        hit.target,
                        Rect {
                            x: 0,
                            y: area.y.saturating_add(1 + row as u16),
                            width,
                            height: 1,
                        },
                    ))
                })
                .collect()
        };
        for (is_header, target, raw_rect) in raw_hits {
            let Some(rect) = self.clip_rail_hit(raw_rect) else {
                continue;
            };
            if is_header {
                self.geometry.header_hits.push((target, rect));
            } else {
                self.geometry.body_hits.push((target, rect));
            }
        }
    }

    fn accepts_subagent_mirror(&self, key: &str, agent_path: &str) -> bool {
        // An open view that already unloaded stays frozen: no live events,
        // and no file reread. However, if the agent later reloads (`resident: true`),
        // resume buffering live mirror events for when a user reopens it while keeping
        // the existing `!view.live` view untouched.
        if self.subagents.iter().any(|row| {
            row.resident && (snapshot_mirror_key(row) == key || row.canonical_path == agent_path)
        }) {
            return true;
        }
        !self
            .subagent_view_stack
            .iter()
            .any(|view| view.matches_key_or_path(key, agent_path) && !view.live)
    }

    fn freeze_or_drop_mirror(&mut self, key: &str, agent_path: &str) {
        let mut freezing = false;
        for view in &mut self.subagent_view_stack {
            if view.matches_key_or_path(key, agent_path) {
                freezing |= view.live;
                view.live = false;
            }
        }
        if let Some(mirror) = self.subagent_mirrors.get_mut(key) {
            // Repeated unloaded snapshots must not erase a restored diagnostic.
            if mirror.only_restored_diagnostics() {
                return;
            }
            if freezing && (!mirror.failed_turns.is_empty() || !mirror.restored_failures.is_empty())
            {
                let items = self
                    .subagent_reader
                    .as_ref()
                    .and_then(|reader| reader.read_transcript(agent_path).ok())
                    .unwrap_or_default();
                mirror.freeze_failures(&items);
                return;
            }
        }
        self.subagent_mirrors.remove(key);
        self.subagent_mirrors.remove(agent_path);
    }

    #[cfg(test)]
    pub(crate) fn open_live_subagent(&mut self, agent_id: String) {
        let snap = self
            .subagents
            .iter()
            .find(|row| {
                row.canonical_path == agent_id
                    || (!row.session_id.is_empty() && row.session_id == agent_id)
            })
            .cloned();
        let (session_id, agent_path) = match snap {
            Some(row) => (row.session_id, row.canonical_path),
            None => (String::new(), agent_id),
        };
        self.open_live_subagent_entry(session_id, agent_path);
    }

    fn remember_child_reading(&mut self, view: &SubagentTranscriptView) {
        if !view.live || !self.approval_agent_is_live(&view.session_id, &view.agent_path) {
            return;
        }
        if let Some(mut anchor) = view.anchor.filter(|_| !view.follow) {
            // A new scrollback cache has a different visual coordinate space.
            anchor.visual = None;
            self.child_reading.insert(
                view.session_id.clone(),
                ChildReading {
                    root: self.root_session_id.clone(),
                    path: view.agent_path.clone(),
                    anchor,
                },
            );
        } else {
            self.child_reading.remove(&view.session_id);
        }
    }

    pub(super) fn switch_approval_view(&mut self, target: &ApprovalTarget) -> bool {
        if self.approval_target().as_ref() != Some(target) {
            return false;
        }
        match target {
            ApprovalTarget::Agent { session_id, path } => {
                self.open_live_subagent_entry(session_id.clone(), path.clone())
            }
            ApprovalTarget::Root => {
                self.save_active_session_draft();
                for view in std::mem::take(&mut self.subagent_view_stack) {
                    self.remember_child_reading(&view);
                    self.drop_mirror_if_unresident(&view);
                }
                self.sync_subagent_scope();
                self.restore_active_session_draft();
                self.sync_queue_card_slot();
            }
        }
        true
    }

    fn open_live_subagent_entry(&mut self, session_id: String, agent_path: String) {
        let empty = ChildMirror::default();
        let mirror = self
            .subagent_mirrors
            .get(&session_id)
            .filter(|_| !session_id.is_empty())
            // A previous session can have occupied this path. Approval navigation
            // may use only the live mirror belonging to the validated session.
            .or_else(|| {
                self.subagent_mirrors
                    .get(&agent_path)
                    .filter(|_| self.permission.is_none())
            })
            .unwrap_or(&empty);
        let needs_disk = mirror.restored_report.is_some()
            || !mirror.restored_failures.is_empty()
            || (!session_id.is_empty() && self.subagent_reloaded_needs_disk.contains(&session_id))
            || self.subagent_reloaded_needs_disk.contains(&agent_path);
        let mut transcript = self.fresh_child_transcript(&agent_path);
        let loaded = self
            .subagent_reader
            .as_ref()
            .filter(|_| needs_disk && self.permission.is_none())
            .and_then(|reader| reader.read_transcript(&agent_path).ok());
        if let Some(items) = loaded {
            replay_child_history(
                &mut transcript,
                &items,
                &mut self.subagent_mirrors,
                self.subagent_reader.as_deref(),
                &self.subagents,
                &session_id,
                &agent_path,
            );
        } else {
            for (_, reason) in &mirror.restored_failures {
                transcript.system(reason, SystemKind::Error);
            }
            mirror.replay(&mut transcript);
        }
        transcript.sync_subagent_rows(&self.subagents);
        self.install_subagent_view(session_id, agent_path, transcript, true, false);
    }

    fn open_replayed_subagent_entry(
        &mut self,
        session_id: String,
        agent_path: String,
        items: Vec<ConversationItem>,
    ) {
        if !session_id.is_empty() {
            self.subagent_mirrors.remove(&session_id);
        }
        self.subagent_mirrors.remove(&agent_path);
        let mut transcript = self.fresh_child_transcript(&agent_path);
        replay_child_history(
            &mut transcript,
            &items,
            &mut self.subagent_mirrors,
            self.subagent_reader.as_deref(),
            &self.subagents,
            &session_id,
            &agent_path,
        );
        // Seed the new mirror with the sanitized failure if present.
        if let Some((row, message)) = self
            .subagents
            .iter()
            .find(|row| row.canonical_path == agent_path && row.session_id == session_id)
            .filter(|row| row.status == tools::AgentStatus::Errored)
            .and_then(|row| row.message.as_deref().map(|message| (row, message)))
        {
            let reason = snapshot_failure_reason(message);
            transcript.system(&reason, SystemKind::Error);
            let mirror = self
                .subagent_mirrors
                .entry(snapshot_mirror_key(row).to_owned())
                .or_default();
            mirror.restored_failures.push((items.len(), reason));
            if let Some(turn_id) = &row.last_turn_id {
                mirror.failed_turns.insert(turn_id.clone());
            }
        }
        self.install_subagent_view(session_id, agent_path, transcript, false, false);
    }

    fn open_missing_subagent_entry(&mut self, session_id: String, agent_path: String) {
        if !session_id.is_empty() {
            self.subagent_mirrors.remove(&session_id);
        }
        self.subagent_mirrors.remove(&agent_path);
        let transcript = self.fresh_child_transcript(&agent_path);
        self.install_subagent_view(session_id, agent_path, transcript, false, true);
    }

    fn active_draft_key(&self) -> String {
        match self.subagent_view_stack.last() {
            Some(view) => view.draft_key().to_string(),
            None => String::new(),
        }
    }

    pub(super) fn sync_active_draft_version(&mut self) {
        if self.editing_queue.is_some() && self.subagent_view_stack.is_empty() {
            return;
        }
        let key = self.active_draft_key();
        let draft = self.input_draft();
        let changed = match self.session_drafts.get(&key) {
            Some(prev) => prev.draft != draft,
            None => !draft.text.is_empty() || !draft.image_spans.is_empty(),
        };
        if changed {
            let next_gen = self
                .session_drafts
                .get(&key)
                .map_or(self.active_draft_generation, |prev| prev.generation)
                .saturating_add(1);
            self.active_draft_generation = next_gen;
            self.session_drafts.insert(
                key,
                VersionedDraft {
                    generation: next_gen,
                    draft,
                },
            );
        }
    }

    fn save_active_session_draft(&mut self) {
        let key = self.active_draft_key();
        let draft = if key.is_empty() && self.editing_queue.is_some() {
            if self.permission.is_none() {
                return;
            }
            // F6 is view-only. Keep the actor's edit hold, but detach the
            // target from the composer before installing any child draft.
            let edit = self.editing_queue.take().expect("active root queue edit");
            self.suspended_queue_edit = Some(SuspendedQueueEdit {
                prompt_id: edit.prompt_id,
                draft: self.input_draft(),
            });
            edit.stash.unwrap_or_default()
        } else {
            self.input_draft()
        };
        let generation = match self.session_drafts.get(&key) {
            Some(prev) if prev.draft == draft => prev.generation,
            Some(prev) => prev.generation.saturating_add(1),
            None => {
                if draft.text.is_empty() && draft.image_spans.is_empty() {
                    self.active_draft_generation
                } else {
                    self.active_draft_generation.saturating_add(1)
                }
            }
        };
        self.active_draft_generation = generation;
        self.session_drafts
            .insert(key, VersionedDraft { generation, draft });
    }

    fn restore_active_session_draft(&mut self) {
        let key = self.active_draft_key();
        let mut entry = self.session_drafts.get(&key).cloned().unwrap_or_default();
        if key.is_empty() {
            if let Some(edit) = self.suspended_queue_edit.take() {
                self.editing_queue = Some(QueueEditSession {
                    prompt_id: edit.prompt_id,
                    stash: (!entry.draft.text.is_empty()).then_some(entry.draft),
                });
                entry.draft = edit.draft;
            }
        }
        self.cancel_esc_arm();
        self.input.switch_session_draft(
            &entry.draft.text,
            &entry.draft.image_spans,
            entry.draft.image_counter,
        );
        self.note_composer_replaced();
        self.active_draft_generation = entry.generation;
        self.sync_mention_list();
        self.dirty = true;
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_subagent_cancelling(&mut self, session_id: &str, cancelling: bool) {
        if cancelling {
            self.subagent_cancelling.insert(session_id.to_string());
        } else {
            self.subagent_cancelling.remove(session_id);
            self.subagent_cancelling_turns.remove(session_id);
        }
        self.dirty = true;
    }

    pub(crate) fn clear_subagent_cancelling_for_snapshot(
        &mut self,
        snapshot: &tools::AgentSnapshot,
    ) {
        if snapshot.status != tools::AgentStatus::Running {
            if !snapshot.session_id.is_empty() {
                self.subagent_cancelling.remove(&snapshot.session_id);
                self.subagent_cancelling_turns.remove(&snapshot.session_id);
            }
            self.subagent_cancelling.remove(&snapshot.canonical_path);
            self.subagent_cancelling_turns
                .remove(&snapshot.canonical_path);
        } else {
            let sid_stale = !snapshot.session_id.is_empty()
                && self
                    .subagent_cancelling_turns
                    .get(&snapshot.session_id)
                    .is_some_and(|turn| *turn != snapshot.active_turn_id);
            let path_stale = self
                .subagent_cancelling_turns
                .get(&snapshot.canonical_path)
                .is_some_and(|turn| *turn != snapshot.active_turn_id);
            if sid_stale || path_stale {
                if !snapshot.session_id.is_empty() {
                    self.subagent_cancelling.remove(&snapshot.session_id);
                    self.subagent_cancelling_turns.remove(&snapshot.session_id);
                }
                self.subagent_cancelling.remove(&snapshot.canonical_path);
                self.subagent_cancelling_turns
                    .remove(&snapshot.canonical_path);
            }
        }
    }

    // Both the painted shortcut and the key handler must target the same live turn.
    fn subagent_cancel_pending(&self, view: &SubagentTranscriptView) -> Result<bool, &'static str> {
        if view.missing {
            return Err("Subagent is unavailable");
        }
        let snap = self
            .subagents
            .iter()
            .find(|row| view.matches_snapshot(row))
            .ok_or("Subagent is unavailable")?;
        if snap.status == tools::AgentStatus::PendingInit {
            return Err("Subagent is starting; wait until ready");
        }
        if snap.status == tools::AgentStatus::Shutdown || (!snap.resident && !snap.resumable) {
            return Err("Subagent is not loaded");
        }
        if snap.status == tools::AgentStatus::Running && snap.active_turn_id.is_none() {
            return Err("Subagent is not running");
        }
        let session_id = if view.session_id.is_empty() {
            &snap.session_id
        } else {
            &view.session_id
        };
        if session_id.is_empty() {
            return Err("Subagent session unavailable");
        }
        Ok((self.subagent_cancelling.contains(session_id)
            || self.subagent_cancelling.contains(&view.agent_path))
            && self
                .subagent_cancelling_turns
                .get(session_id)
                .or_else(|| self.subagent_cancelling_turns.get(&view.agent_path))
                .is_none_or(|turn| *turn == snap.active_turn_id))
    }

    pub(crate) fn subagent_cancel_status_line(&self) -> Option<&'static str> {
        let view = self.active_subagent_view()?;
        if self.subagent_cancel_pending(view).ok()? {
            return Some("Stopping…");
        }
        self.subagents
            .iter()
            .find(|row| view.matches_snapshot(row))?
            .active_turn_id
            .as_ref()
            .map(|_| "Ctrl+C stop")
    }

    pub(crate) fn upgrade_replayed_subagent_view_to_live(
        &mut self,
        session_id: &str,
        agent_path: &str,
    ) {
        let touches_top = self.subagent_view_stack.last().is_some_and(|view| {
            !session_id.is_empty()
                && view.session_id.is_empty()
                && view.matches_key_or_path(session_id, agent_path)
        });
        if touches_top {
            self.save_active_session_draft();
        }
        let mut upgraded = false;
        let mut migrated_from: Option<String> = None;
        let mut upgraded_targets: Vec<(String, String)> = Vec::new();
        let child_cwds: Vec<PathBuf> = self
            .subagent_view_stack
            .iter()
            .map(|view| self.subagent_cwd(&view.agent_path))
            .collect();
        for (view, child_cwd) in self.subagent_view_stack.iter_mut().zip(child_cwds) {
            if !view.matches_key_or_path(session_id, agent_path) {
                continue;
            }
            if view.live && !view.missing {
                continue;
            }
            if view.session_id.is_empty() && !session_id.is_empty() {
                migrated_from = Some(view.agent_path.clone());
                view.session_id = session_id.to_string();
            }
            let mirror_sid = if !session_id.is_empty() {
                session_id
            } else {
                view.session_id.as_str()
            };
            let mirror_path = if !agent_path.is_empty() {
                agent_path
            } else {
                view.agent_path.as_str()
            };
            let loaded = self
                .subagent_reader
                .as_ref()
                .and_then(|reader| reader.read_transcript(mirror_path).ok());
            match loaded {
                Some(items) => {
                    replay_child_history(
                        &mut view.transcript,
                        &items,
                        &mut self.subagent_mirrors,
                        self.subagent_reader.as_deref(),
                        &self.subagents,
                        mirror_sid,
                        mirror_path,
                    );
                }
                None => {
                    let empty = ChildMirror::default();
                    let mirror = self
                        .subagent_mirrors
                        .get(mirror_sid)
                        .filter(|_| !mirror_sid.is_empty())
                        .or_else(|| self.subagent_mirrors.get(mirror_path))
                        .unwrap_or(&empty);
                    if view.missing {
                        let mut transcript = TranscriptModel::default();
                        transcript.set_cwd(&child_cwd);
                        transcript.set_show_timestamps(self.transcript.show_timestamps());
                        transcript.set_run_edit_cards(self.run_edit);
                        transcript.set_owner_agent_path(&view.agent_path);
                        view.transcript = transcript;
                    }
                    mirror.replay(&mut view.transcript);
                    view.transcript.sync_subagent_rows(&self.subagents);
                }
            }
            view.live = true;
            view.missing = false;
            upgraded_targets.push((view.session_id.clone(), view.agent_path.clone()));
            upgraded = true;
        }
        if let Some(old_path) = migrated_from {
            self.migrate_subagent_identity(&old_path, session_id);
        }
        if !session_id.is_empty() && !agent_path.is_empty() {
            self.migrate_subagent_identity(agent_path, session_id);
        }
        if !session_id.is_empty()
            && self
                .active_subagent_view()
                .is_some_and(|view| view.session_id == session_id)
        {
            if let Some(entry) = self.session_drafts.get(session_id) {
                self.active_draft_generation = entry.generation;
            }
        }
        if upgraded {
            let matches_upgraded = |row: &tools::AgentSnapshot| {
                (!session_id.is_empty() && row.session_id == session_id)
                    || (!agent_path.is_empty() && row.canonical_path == agent_path)
                    || upgraded_targets.iter().any(|(sid, path)| {
                        (!sid.is_empty() && row.session_id == *sid)
                            || (!path.is_empty() && row.canonical_path == *path)
                    })
            };
            let has_resident = self
                .subagents
                .iter()
                .any(|row| row.resident && matches_upgraded(row));
            if has_resident {
                for row in &self.subagents {
                    if row.resident && matches_upgraded(row) {
                        self.subagent_seen_resident
                            .insert(snapshot_mirror_key(row).to_string());
                    }
                }
            } else {
                if !session_id.is_empty() {
                    self.subagent_seen_resident.remove(session_id);
                }
                if !agent_path.is_empty() {
                    self.subagent_seen_resident.remove(agent_path);
                }
                for (sid, path) in &upgraded_targets {
                    if !sid.is_empty() {
                        self.subagent_seen_resident.remove(sid);
                    }
                    if !path.is_empty() {
                        self.subagent_seen_resident.remove(path);
                    }
                }
            }
            if !session_id.is_empty() {
                self.subagent_reloaded_needs_disk.remove(session_id);
            }
            if !agent_path.is_empty() {
                self.subagent_reloaded_needs_disk.remove(agent_path);
            }
            for (sid, path) in &upgraded_targets {
                if !sid.is_empty() {
                    self.subagent_reloaded_needs_disk.remove(sid);
                }
                if !path.is_empty() {
                    self.subagent_reloaded_needs_disk.remove(path);
                }
            }
            self.dirty = true;
        }
    }

    fn install_subagent_view(
        &mut self,
        session_id: String,
        agent_path: String,
        transcript: TranscriptModel,
        live: bool,
        missing: bool,
    ) {
        self.save_active_session_draft();
        // Keep only strict tree ancestors of `agent_path` on the stack so
        // drilling down preserves parent frames while opening a sibling or
        // ancestor cleanly unwinds back to the shared tree branch.
        let keep_len = self
            .subagent_view_stack
            .iter()
            .take_while(|view| {
                !view.same_target(&session_id, &agent_path)
                    && is_ancestor_path(&view.agent_path, &agent_path)
            })
            .count();
        if keep_len < self.subagent_view_stack.len() {
            let removed = self.subagent_view_stack.split_off(keep_len);
            for previous in removed {
                if self.permission.is_some() {
                    self.remember_child_reading(&previous);
                }
                if !previous.same_target(&session_id, &agent_path) {
                    self.drop_mirror_if_unresident(&previous);
                }
            }
        }
        self.text_selection = None;
        self.last_text_click = None;
        self.overlays.suspend_queue();
        let reading = self.child_reading.remove(&session_id).filter(|saved| {
            live && saved.root == self.root_session_id
                && saved.path == agent_path
                && self.approval_agent_is_live(&session_id, &agent_path)
        });
        self.subagent_view_stack.push(SubagentTranscriptView {
            session_id,
            agent_path,
            transcript,
            live,
            missing,
            follow: reading.is_none(),
            scroll: 0,
            anchor: reading.map(|saved| saved.anchor),
            scrollback: ScrollbackCache::new(),
            selection: None,
            activity_units: Vec::new(),
            activity_state: ActivityState::default(),
        });
        self.sync_subagent_scope();
        self.restore_active_session_draft();
        self.dirty = true;
    }

    fn fresh_child_transcript(&self, owner_path: &str) -> TranscriptModel {
        let mut transcript = TranscriptModel::default();
        transcript.set_cwd(&self.subagent_cwd(owner_path));
        transcript.set_show_timestamps(self.transcript.show_timestamps());
        transcript.set_run_edit_cards(self.run_edit);
        transcript.set_owner_agent_path(owner_path);
        transcript.sync_subagent_rows(&self.subagents);
        transcript
    }

    pub(crate) fn close_subagent_view(&mut self) {
        if self.subagent_view_stack.is_empty() {
            return;
        }
        self.save_active_session_draft();
        let Some(view) = self.subagent_view_stack.pop() else {
            return;
        };
        let agent_path = view.agent_path.clone();
        self.drop_mirror_if_unresident(&view);
        self.text_selection = None;
        self.last_text_click = None;
        self.sync_subagent_scope();
        self.restore_active_session_draft();
        if self.subagent_view_stack.is_empty() {
            self.sync_queue_card_slot();
        }
        self.dirty = true;

        if !self.subagent_view_stack.is_empty() {
            let width = self.transcript_column_width();
            self.sync_child_scrollback(width);
            let target = self.subagent_view_stack.last().and_then(|parent| {
                parent
                    .transcript
                    .entries()
                    .iter()
                    .find_map(|entry| match entry {
                        TranscriptEntry::SubagentRow {
                            id,
                            agent_id: row_id,
                            ..
                        } if row_id == &agent_path => Some(InteractionTarget::Member(*id)),
                        _ => None,
                    })
            });
            if let Some(target) = target {
                self.focus = Focus::Scrollback;
                self.select_child_target(target);
            }
            return;
        }

        let target = self
            .transcript
            .entries()
            .iter()
            .find_map(|entry| match entry {
                TranscriptEntry::SubagentRow {
                    id,
                    agent_id: row_id,
                    ..
                } if row_id == &agent_path => Some(InteractionTarget::Member(*id)),
                _ => None,
            });
        if let Some(target) = target {
            self.focus = Focus::Scrollback;
            self.select_target(target);
        }
    }

    fn drop_mirror_if_unresident(&mut self, view: &SubagentTranscriptView) {
        let still_on_stack = self
            .subagent_view_stack
            .iter()
            .any(|other| other.same_target(&view.session_id, &view.agent_path));
        if still_on_stack {
            return;
        }
        let resident = self
            .subagents
            .iter()
            .any(|row| view.matches_snapshot(row) && row.resident);
        let key = view.mirror_key();
        if resident || !self.subagent_seen_resident.contains(key) {
            return;
        }
        self.subagent_mirrors.remove(key);
        self.subagent_mirrors.remove(&view.agent_path);
    }

    pub(super) fn subagent_body_rows(&self) -> usize {
        self.page.max(1).saturating_sub(1).max(1) as usize
    }

    fn subagent_view_home(&mut self) {
        if self
            .subagent_view_stack
            .last()
            .is_some_and(|view| view.missing)
        {
            return;
        }
        let width = self.transcript_column_width();
        self.sync_child_scrollback(width);
        let page = self.subagent_body_rows();
        if let Some(view) = self.subagent_view_stack.last_mut() {
            view.follow = false;
            view.scroll = 0;
            view.reconcile_scrolled_selection(page);
            view.anchor = view.scrollback.anchor_at(0);
            self.dirty = true;
        }
    }

    fn subagent_view_end(&mut self) {
        let page = self.subagent_body_rows();
        if let Some(view) = self.subagent_view_stack.last_mut() {
            view.follow = true;
            view.reconcile_scrolled_selection(page);
            view.anchor = None;
            self.dirty = true;
        }
    }

    pub(super) fn sync_child_scrollback(&mut self, width: usize) {
        let cwd = self.active_composer_cwd();
        let Some(view) = self.subagent_view_stack.last_mut() else {
            return;
        };
        if view.missing {
            return;
        }
        let keep_visible = view
            .scrollback
            .keep_visible_members(view.selection, view.anchor.as_ref());
        let old_targets = view.scrollback.interactive_targets();
        let units = scan_activity(view.transcript.entries());
        let mapping = view.activity_state.reconcile(
            &view.activity_units,
            &units,
            view.transcript.entries(),
            &keep_visible,
        );
        view.activity_units = units;
        if let Some(selected) = view.selection {
            view.selection = Some(mapping.get(&selected).copied().unwrap_or(selected));
        }
        if let Some(anchor) = &mut view.anchor {
            if let Some(mapped) = mapping.get(&anchor.target) {
                anchor.target = *mapped;
                anchor.visual = None;
            } else if let InteractionTarget::Member(id) = anchor.target {
                if let Some(group_id) = group_id_of(&view.activity_units, id) {
                    if !view.activity_state.expanded(group_id)
                        && view
                            .transcript
                            .entry(id)
                            .and_then(TranscriptEntry::activity_collapsed)
                            == Some(true)
                    {
                        anchor.target = InteractionTarget::GroupHeader(group_id);
                        anchor.point = AnchorPoint::Header;
                        anchor.visual = None;
                    }
                }
            }
        }
        view.scrollback.sync_activity(
            &view.transcript,
            width.max(1),
            Some(&cwd),
            &view.activity_units,
            &view.activity_state,
            0,
        );
        TextSelectionState::reconcile(&mut self.text_selection, &view.scrollback);
        TextClick::reconcile(&mut self.last_text_click, &view.scrollback);
        let new_targets = view.scrollback.interactive_targets();
        view.selection = resolved_selection(
            view.selection,
            &view.activity_units,
            &old_targets,
            &new_targets,
        );
        if view.follow {
            view.anchor = None;
            return;
        }
        let Some(anchor) = view.anchor else {
            return;
        };
        // This frame's body height is not known yet. Clamping with the
        // previous page pulls an anchor in the closing-rail gap upward
        // and then saves that earlier text.
        view.scroll = view.scrollback.resolve(&view.transcript, &anchor);
    }

    fn subagent_header_line(&self, width: usize) -> Line<'static> {
        let colors = self.theme.colors();
        let Some(view) = self.subagent_view_stack.last() else {
            return Line::default();
        };
        let snap = self.subagents.iter().find(|row| view.matches_snapshot(row));
        let name = view
            .agent_path
            .strip_prefix("/root/")
            .unwrap_or(&view.agent_path);
        let state = match snap {
            Some(row) => {
                crate::tui::render::subagent_status_word(row.status, row.waiting_for_approval)
            }
            None if view.missing => "unavailable",
            None => "unknown",
        };
        let elapsed = snap.and_then(|row| match row.status {
            tools::AgentStatus::Running => {
                super::super::transcript::elapsed_since(&row.segment_started_at, Local::now())
            }
            tools::AgentStatus::PendingInit => None,
            _ => row
                .segment_elapsed_ms
                .map(Duration::from_millis)
                .or_else(|| {
                    let parent = self
                        .subagent_view_stack
                        .iter()
                        .rev()
                        .nth(1)
                        .map_or(&self.transcript, |parent| &parent.transcript);
                    parent.entries().iter().rev().find_map(|entry| match entry {
                        TranscriptEntry::SubagentRow {
                            agent_id,
                            status,
                            elapsed,
                            segment_started_at,
                            ..
                        } if agent_id == &row.canonical_path
                            && *status == row.status
                            && *segment_started_at == row.segment_started_at =>
                        {
                            *elapsed
                        }
                        _ => None,
                    })
                }),
        });
        let time = elapsed
            .map(|d| format!(" · {}", super::super::format_worked(d)))
            .unwrap_or_default();
        let mut suffix = format!(" · {state}{time}");
        if suffix.width() + 10 > width {
            suffix = format!(" · {state}");
        }
        if suffix.width() + 4 > width {
            suffix.clear();
        }
        let available = width.saturating_sub(suffix.width());
        let name = if name.width() <= available {
            name
        } else {
            name.rsplit('/').next().unwrap_or(name)
        };
        let title = super::super::render::truncate_middle(name, available);
        let mut line = Line::from(vec![
            Span::styled(
                title,
                Style::default()
                    .fg(rgb(colors.fg))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(suffix, Style::default().fg(rgb(palette(self.theme).dim))),
        ]);
        let cancel = self.subagent_cancel_status_line();
        let reserved = cancel.map_or(0, |text| text.width() + 2);
        let activity_cols = width.saturating_sub(line.width() + reserved + 3);
        let activity = snap.filter(|row| {
            !self
                .subagent_mirrors
                .get(view.mirror_key())
                .is_some_and(|mirror| mirror.activity_finished(row))
        });
        if let Some(text) = activity.and_then(|row| child_activity(row, activity_cols)) {
            line.push_span(Span::styled(
                format!(" · {text}"),
                Style::default().fg(rgb(colors.dim)),
            ));
        }
        if let Some(cancel) = cancel {
            if line.width() + 2 + cancel.width() <= width {
                line.push_span(Span::raw(" ".repeat(width - line.width() - cancel.width())));
                line.push_span(Span::styled(cancel, Style::default().fg(rgb(colors.dim))));
            }
        }
        line
    }

    fn migrate_subagent_identity(&mut self, old_path: &str, session_id: &str) {
        if old_path.is_empty() || session_id.is_empty() || old_path == session_id {
            return;
        }
        if let Some(migrated) = self.session_drafts.remove(old_path) {
            let keep_migrated = match self.session_drafts.get(session_id) {
                Some(existing) => migrated.generation >= existing.generation,
                None => true,
            };
            if keep_migrated {
                self.session_drafts.insert(session_id.to_string(), migrated);
            }
        }
        if self.subagent_cancelling.remove(old_path) {
            self.subagent_cancelling.insert(session_id.to_string());
        }
        if let Some(turn) = self.subagent_cancelling_turns.remove(old_path) {
            self.subagent_cancelling_turns
                .insert(session_id.to_string(), turn);
        }
        if self.subagent_reloaded_needs_disk.remove(old_path) {
            self.subagent_reloaded_needs_disk
                .insert(session_id.to_string());
        }
        if self.overlays.last_opened_subagent_session_id.as_deref() == Some(old_path) {
            self.overlays.last_opened_subagent_session_id = Some(session_id.to_string());
        }
        if let Some(old_events) = self.subagent_mirrors.remove(old_path) {
            self.subagent_mirrors
                .entry(session_id.to_string())
                .or_insert(old_events);
        }
    }

    pub(super) fn backfill_subagent_session_ids(&mut self) {
        let pending: Vec<(usize, String, String)> = self
            .subagent_view_stack
            .iter()
            .enumerate()
            .filter(|(_, view)| view.session_id.is_empty())
            .filter_map(|(idx, view)| {
                self.subagents
                    .iter()
                    .find(|row| row.canonical_path == view.agent_path && !row.session_id.is_empty())
                    .map(|row| (idx, view.agent_path.clone(), row.session_id.clone()))
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        let top_idx = self.subagent_view_stack.len().saturating_sub(1);
        if pending.iter().any(|(idx, _, _)| *idx == top_idx) {
            self.save_active_session_draft();
        }
        for (idx, old_path, new_sid) in pending {
            if let Some(view) = self.subagent_view_stack.get_mut(idx) {
                view.session_id = new_sid.clone();
            }
            self.migrate_subagent_identity(&old_path, &new_sid);
            if idx == top_idx {
                if let Some(entry) = self.session_drafts.get(&new_sid) {
                    self.active_draft_generation = entry.generation;
                }
            }
        }
        self.sync_active_permission_mode();
        self.dirty = true;
    }

    pub(super) fn is_empty_subagent_composer(&self) -> bool {
        !self.subagent_view_stack.is_empty()
            && self.input.buffer().trim().is_empty()
            && self.input.image_spans().is_empty()
            && !self.input.has_pending_continuation()
    }

    pub(super) fn active_subagent_target(
        &self,
    ) -> Option<(String, String, String, Option<String>)> {
        let view = self.active_subagent_view()?;
        let snap = self.subagents.iter().find(|row| view.matches_snapshot(row));
        let root_session_id = if !self.root_session_id.is_empty() {
            self.root_session_id.clone()
        } else {
            snap.map(|row| row.root_session_id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| self.bound_changes_session.clone())
        };
        let session_id = if !view.session_id.is_empty() {
            view.session_id.clone()
        } else {
            snap.map(|row| row.session_id.clone()).unwrap_or_default()
        };
        let expected_turn_id = snap.and_then(|row| row.active_turn_id.clone());
        Some((
            root_session_id,
            session_id,
            view.agent_path.clone(),
            expected_turn_id,
        ))
    }

    fn matching_skill_slash_name(&self, name: &str) -> Option<String> {
        let normalized = skills::normalize_skill_name(name);
        self.skill_slash.iter().find_map(|entry| {
            let raw_name = entry.command.strip_prefix('/')?;
            if raw_name == name || (!normalized.is_empty() && raw_name == normalized) {
                Some(raw_name.to_string())
            } else {
                None
            }
        })
    }

    pub(super) fn subagent_draft_is_local(&self) -> bool {
        use crate::input::{
            parse_input, parse_tui_changes_command, ParsedInput, SlashCommand, TuiChangesCommand,
        };

        if !self.input.buffer().trim_start().starts_with('/')
            && !self.input.has_pending_continuation()
        {
            return false;
        }
        // Preview uses the selected completion, just as Enter does.
        let Some(submission) = self.input.preview_submission() else {
            return false;
        };
        if !submission.image_spans.is_empty() {
            return false;
        }
        let command = &submission.command_text;
        matches!(
            parse_tui_changes_command(command),
            Some(TuiChangesCommand::Open)
        ) || matches!(parse_input(command), ParsedInput::Slash(cmd)
                if crate::input::is_subagent_allowed_command(&cmd)
                    && !matches!(cmd, SlashCommand::SkillInvoke { .. }))
    }

    pub(super) fn subagent_submit_blocker(&self) -> Option<&'static str> {
        let view = self.active_subagent_view()?;
        if view.missing {
            return Some("Subagent is unavailable");
        }
        let Some(snap) = self.subagents.iter().find(|row| view.matches_snapshot(row)) else {
            return Some("Subagent is unavailable");
        };
        if snap.status == tools::AgentStatus::PendingInit {
            return Some("Subagent is starting · wait until ready");
        }
        if !snap.resident && !snap.resumable {
            return Some("Subagent is unavailable");
        }
        if snap.status == tools::AgentStatus::Shutdown && !snap.resumable {
            return Some("Subagent has stopped");
        }
        (view.session_id.is_empty() && snap.session_id.is_empty())
            .then_some("Subagent session unavailable")
    }

    fn ensure_subagent_submit_ready(&mut self) -> Option<(String, String, String, Option<String>)> {
        self.backfill_subagent_session_ids();
        if let Some(reason) = self.subagent_submit_blocker() {
            self.toast(reason, Duration::from_secs(2), ToastKind::Info);
            return None;
        }
        self.active_subagent_target()
    }

    fn build_subagent_skill_invoke(
        &mut self,
        name: String,
        args: String,
        original_input: String,
        image_spans: Vec<protocol::ImageSpan>,
    ) -> Option<InputEvent> {
        let (root_session_id, session_id, agent_path, expected_turn_id) =
            self.ensure_subagent_submit_ready()?;
        self.sync_active_draft_version();
        let draft_generation = self.active_draft_generation;
        Some(InputEvent::SubagentSkillInvoke {
            root_session_id,
            session_id,
            agent_path,
            expected_turn_id,
            draft_generation,
            name,
            args,
            original_input,
            image_spans,
        })
    }

    pub(super) fn submit_subagent_composer(&mut self) -> Option<InputEvent> {
        self.active_subagent_view()?;
        if self.input.buffer().trim().is_empty()
            && self.input.image_spans().is_empty()
            && !self.input.has_pending_continuation()
        {
            return None;
        }
        if self.input.has_line_continuation() {
            let _ = self.input.take_submission();
            self.note_composer_replaced();
            self.sync_active_draft_version();
            return None;
        }
        if self.replace_pending {
            self.toast(
                "session operation in progress. Wait for it to finish and try again.",
                Duration::from_secs(2),
                ToastKind::Danger,
            );
            return None;
        }
        let submission = self.input.preview_submission()?;
        if submission.text.trim().is_empty() && submission.image_spans.is_empty() {
            return None;
        }
        if let Some(cmd) = crate::input::parse_tui_changes_command(&submission.command_text) {
            if !submission.image_spans.is_empty() {
                self.toast(
                    "This command does not accept images",
                    Duration::from_secs(2),
                    ToastKind::Info,
                );
                return None;
            }
            match cmd {
                crate::input::TuiChangesCommand::Open => {
                    let _ = self.input.take_submission();
                    self.note_composer_replaced();
                    self.sync_active_draft_version();
                    return Some(InputEvent::OpenChanges);
                }
                crate::input::TuiChangesCommand::InvalidUsage => {
                    self.toast("Usage: /changes", Duration::from_secs(2), ToastKind::Info);
                    return None;
                }
            }
        }
        match crate::input::parse_input(&submission.command_text) {
            crate::input::ParsedInput::Empty if submission.image_spans.is_empty() => return None,
            crate::input::ParsedInput::Empty | crate::input::ParsedInput::Prompt(_) => {}
            crate::input::ParsedInput::Slash(cmd) => {
                if let crate::input::SlashCommand::Unknown(ref raw) = cmd {
                    if !crate::session_ui::is_removed_skill_slash(raw) {
                        if let Some((name, args)) = crate::session_ui::unknown_skill_parts(raw) {
                            let canonical_name =
                                self.matching_skill_slash_name(&name).unwrap_or(name);
                            return self.build_subagent_skill_invoke(
                                canonical_name,
                                args,
                                submission.text,
                                submission.image_spans,
                            );
                        }
                    }
                }
                if let crate::input::SlashCommand::InvalidUsage {
                    command: "/agents" | "/subagents",
                    usage,
                } = &cmd
                {
                    self.toast(
                        &format!("Usage: {usage}"),
                        Duration::from_secs(2),
                        ToastKind::Info,
                    );
                    return None;
                }
                if !crate::input::is_subagent_allowed_command(&cmd) {
                    self.toast(
                        "Only available in root session",
                        Duration::from_secs(2),
                        ToastKind::Info,
                    );
                    return None;
                }
                match cmd {
                    crate::input::SlashCommand::SkillInvoke { name, args } => {
                        let canonical_name = self.matching_skill_slash_name(&name).unwrap_or(name);
                        return self.build_subagent_skill_invoke(
                            canonical_name,
                            args,
                            submission.text,
                            submission.image_spans,
                        );
                    }
                    _ if !submission.image_spans.is_empty() => {
                        self.toast(
                            "This command does not accept images",
                            Duration::from_secs(2),
                            ToastKind::Info,
                        );
                        return None;
                    }
                    crate::input::SlashCommand::Copy => {
                        let last_only =
                            submission.command_text.split_whitespace().nth(1) == Some("last");
                        let _ = self.input.take_submission();
                        self.note_composer_replaced();
                        self.sync_active_draft_version();
                        let (_, session_id, agent_path, _) = self.active_subagent_target()?;
                        return Some(InputEvent::SubagentCopy {
                            session_id,
                            agent_path,
                            last_only,
                        });
                    }
                    crate::input::SlashCommand::Help
                    | crate::input::SlashCommand::Subagents
                    | crate::input::SlashCommand::Agents
                    | crate::input::SlashCommand::Tasks
                    | crate::input::SlashCommand::McpList
                    | crate::input::SlashCommand::SkillsList => {
                        // These commands take no arguments. Forward only the name so
                        // the root cannot interpret extra text as a prompt or continuation.
                        let name = submission.command_text.split_whitespace().next()?;
                        let _ = self.input.take_submission();
                        self.note_composer_replaced();
                        self.sync_active_draft_version();
                        return Some(InputEvent::Line(name.to_owned()));
                    }
                    _ => {
                        self.toast(
                            "Only available in root session",
                            Duration::from_secs(2),
                            ToastKind::Info,
                        );
                        return None;
                    }
                }
            }
        }
        let (root_session_id, session_id, agent_path, expected_turn_id) =
            self.ensure_subagent_submit_ready()?;
        self.sync_active_draft_version();
        let draft_generation = self.active_draft_generation;
        Some(InputEvent::SubagentSubmit {
            root_session_id,
            session_id,
            agent_path,
            expected_turn_id,
            draft_generation,
            submission,
        })
    }

    pub(super) fn handle_subagent_ctrl_c(&mut self) -> Option<InputEvent> {
        let view = self.active_subagent_view()?;
        match self.subagent_cancel_pending(view) {
            Err(reason) => {
                self.toast(reason, Duration::from_secs(2), ToastKind::Info);
                return None;
            }
            Ok(true) => return None,
            Ok(false) => {}
        }
        let (root_session_id, session_id, agent_path, expected_turn_id) =
            self.active_subagent_target()?;
        self.subagent_cancelling.insert(session_id.clone());
        self.subagent_cancelling_turns
            .insert(session_id.clone(), expected_turn_id.clone());
        self.dirty = true;
        Some(InputEvent::SubagentCancel {
            root_session_id,
            session_id,
            agent_path,
            expected_turn_id,
        })
    }

    pub(crate) fn subagent_submit_settled(
        &mut self,
        session_id: &str,
        draft_generation: u64,
        outcome: Result<(), String>,
    ) {
        if session_id.is_empty() {
            return;
        }
        self.sync_active_draft_version();
        let active_matches = self
            .active_subagent_view()
            .is_some_and(|view| !view.session_id.is_empty() && view.session_id == session_id);
        match outcome {
            Ok(()) => {
                if let Some(path) = self
                    .subagent_view_stack
                    .iter()
                    .find(|view| {
                        view.session_id == session_id
                            && !view.live
                            && self
                                .subagents
                                .iter()
                                .any(|row| view.matches_snapshot(row) && row.resident)
                    })
                    .map(|view| view.agent_path.clone())
                {
                    self.upgrade_replayed_subagent_view_to_live(session_id, &path);
                }
                if active_matches {
                    if self.active_draft_generation == draft_generation {
                        self.input.clear();
                        self.note_composer_replaced();
                        let next_gen = draft_generation.saturating_add(1);
                        self.active_draft_generation = next_gen;
                        self.session_drafts.insert(
                            session_id.to_string(),
                            VersionedDraft {
                                generation: next_gen,
                                draft: ComposerDraft::default(),
                            },
                        );
                        self.sync_mention_list();
                        self.dirty = true;
                    }
                } else if let Some(entry) = self.session_drafts.get_mut(session_id) {
                    if entry.generation == draft_generation {
                        entry.generation = draft_generation.saturating_add(1);
                        entry.draft = ComposerDraft::default();
                    }
                }
            }
            Err(err) => {
                if active_matches {
                    self.toast(&err, Duration::from_secs(3), ToastKind::Danger);
                    self.dirty = true;
                }
            }
        }
    }

    fn clear_subagent_cancelling_for_turn(&mut self, key: &str, turn_id: Option<&str>) -> bool {
        if self
            .subagent_cancelling_turns
            .get(key)
            .map(Option::as_deref)
            != Some(turn_id)
        {
            return false;
        }
        self.subagent_cancelling_turns.remove(key);
        self.subagent_cancelling.remove(key)
    }

    pub(crate) fn subagent_cancel_settled(
        &mut self,
        session_id: &str,
        expected_turn_id: Option<&str>,
        outcome: shell::HostCancelOutcome,
    ) {
        if !self.clear_subagent_cancelling_for_turn(session_id, expected_turn_id) {
            return;
        }
        let active_matches = self
            .active_subagent_view()
            .is_some_and(|view| !view.session_id.is_empty() && view.session_id == session_id);
        if !active_matches {
            return;
        }
        match outcome {
            shell::HostCancelOutcome::Confirmed => {}
            shell::HostCancelOutcome::StaleOrIdle => {
                self.toast(
                    "Subagent already idle",
                    Duration::from_secs(2),
                    ToastKind::Info,
                );
            }
            shell::HostCancelOutcome::TimedOut => {
                self.toast(
                    "Cancel timed out; subagent still stopping",
                    Duration::from_secs(2),
                    ToastKind::Danger,
                );
            }
            shell::HostCancelOutcome::Failed(reason) => {
                self.toast(
                    &format!("Cancel failed: {reason}"),
                    Duration::from_secs(3),
                    ToastKind::Danger,
                );
            }
        }
        self.dirty = true;
    }
}

fn is_real_turn_starter(item: &ConversationItem) -> bool {
    matches!(item, ConversationItem::User(u) if !u.interjection && !item.is_environment_context())
}

fn is_turn_starter_item(item: &ConversationItem) -> bool {
    is_real_turn_starter(item)
        || matches!(
            item,
            ConversationItem::AgentMessage(m) if m.kind == protocol::AgentMessageKind::Followup
        )
}

fn starter_matches_prompt(item: &ConversationItem, prompt_text: &str) -> bool {
    match item {
        ConversationItem::User(u) if !u.interjection && !item.is_environment_context() => {
            u.content == prompt_text
        }
        ConversationItem::AgentMessage(m) => m.body == prompt_text,
        _ => false,
    }
}

fn tool_replay_aliases(events: &[SessionEvent]) -> HashMap<&str, &str> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ToolCallReconciled {
                call_id,
                provider_call_id,
            } => Some((call_id.as_str(), provider_call_id.as_str())),
            _ => None,
        })
        .collect()
}

fn tool_replay_id(event: &SessionEvent) -> Option<&str> {
    match event {
        SessionEvent::ToolCallPrepared { call_id, .. }
        | SessionEvent::ToolStarted { call_id, .. }
        | SessionEvent::ToolOutputDelta { call_id, .. }
        | SessionEvent::ToolOutputBytes { call_id, .. }
        | SessionEvent::ToolFinished { call_id, .. } => Some(call_id),
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn replay_post_persisted_mirror_events(
    transcript: &mut TranscriptModel,
    items: &[ConversationItem],
    events: &[SessionEvent],
    rows: &[tools::AgentSnapshot],
) {
    let mut mirror = ChildMirror::default();
    for event in events {
        let _ = mirror.push(event, ChildEventTime::now());
    }
    replay_timed_mirror_events(transcript, items, &mirror, rows);
}

// The host terminal is outside model history. A follow-up may have made
// the session resident again before the first view opens.
fn replay_child_history(
    transcript: &mut TranscriptModel,
    items: &[ConversationItem],
    mirrors: &mut HashMap<String, ChildMirror>,
    reader: Option<&dyn tools::AgentControl>,
    rows: &[tools::AgentSnapshot],
    session_id: &str,
    agent_path: &str,
) {
    let key = if session_id.is_empty()
        || (!mirrors.contains_key(session_id) && mirrors.contains_key(agent_path))
    {
        agent_path
    } else {
        session_id
    };
    let row = rows
        .iter()
        .find(|r| r.session_id == session_id && r.canonical_path == agent_path);
    if let Some((row, turn, report)) = row.and_then(|row| {
        let turn = row.last_turn_id.as_deref()?;
        if session_id.is_empty()
            || mirrors
                .get(key)
                .is_some_and(|m| m.reported_turns.contains(turn))
        {
            return None;
        }
        let report = reader?.last_turn_background_report(agent_path, session_id, turn)?;
        (report.owner_agent_path == agent_path).then_some((row, turn, report))
    }) {
        let mirror = mirrors.entry(key.to_owned()).or_default();
        // Keep the active prompt on the live side of the boundary even if
        // the writer already appended it before we read the transcript.
        let at = row
            .active_turn_id
            .as_deref()
            .and_then(|active| {
                let text = mirror.events.iter().rev().find_map(|event| match event {
                    SessionEvent::PromptStarted {
                        prompt_id, text, ..
                    } if prompt_id == active => Some(text),
                    _ => None,
                })?;
                items
                    .iter()
                    .rposition(is_turn_starter_item)
                    .filter(|&pos| starter_matches_prompt(&items[pos], text))
            })
            .unwrap_or(items.len());
        mirror.reported_turns.insert(turn.to_owned());
        mirror.restored_report = Some((at, Arc::new(report)));
    }
    let empty = ChildMirror::default();
    replay_timed_mirror_events(transcript, items, mirrors.get(key).unwrap_or(&empty), rows);
}

fn replay_timed_mirror_events(
    transcript: &mut TranscriptModel,
    items: &[ConversationItem],
    mirror: &ChildMirror,
    rows: &[tools::AgentSnapshot],
) {
    let events = &mirror.events;
    // No event in this mirror can consume a prompt or tool from before the
    // last restored diagnostic, even when a retry uses exactly the same text.
    let restored_end = mirror
        .restored_failures
        .last()
        .map_or(0, |(at, _)| (*at).min(items.len()))
        .max(
            mirror
                .restored_report
                .as_ref()
                .map_or(0, |(at, _)| (*at).min(items.len())),
        );
    let recent = &items[restored_end..];
    let mut replay_start = 0usize;
    let mut turn_start = 0usize;
    let mut turn_ranges = Vec::new();
    for (idx, ev) in events.iter().enumerate() {
        if matches!(ev, SessionEvent::TurnEnded { .. }) {
            turn_ranges.push((turn_start, idx));
            turn_start = idx + 1;
        }
    }
    let turn_prompts: Vec<Option<&str>> = turn_ranges
        .iter()
        .map(|&(start, end_idx)| {
            events[start..=end_idx]
                .iter()
                .rev()
                .find_map(|ev| match ev {
                    SessionEvent::PromptStarted { text, .. } => Some(text.as_str()),
                    _ => None,
                })
        })
        .collect();
    // Reserve the active prompt only when disk has an occurrence left after
    // every earlier identical prompt. A retry may still be entirely live.
    let mut upper_item_bound = events[turn_start..]
        .iter()
        .rev()
        .find_map(|event| match event {
            SessionEvent::PromptStarted { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .and_then(|text| {
            let pos = recent.iter().rposition(is_turn_starter_item)?;
            let earlier = turn_prompts.iter().filter(|p| **p == Some(text)).count();
            (starter_matches_prompt(&recent[pos], text)
                && recent[..pos]
                    .iter()
                    .filter(|item| starter_matches_prompt(item, text))
                    .count()
                    >= earlier)
                .then_some(pos)
        })
        .unwrap_or(recent.len());
    let mut skipped_turn_end_idx: Option<usize> = None;
    let mut skipped_window_end: Option<usize> = None;
    for (r_idx, &(start, end_idx)) in turn_ranges.iter().enumerate().rev() {
        let same_up_to_here = turn_prompts[r_idx].map_or(0, |prompt| {
            turn_prompts[..=r_idx]
                .iter()
                .filter(|other| **other == Some(prompt))
                .count()
        });
        match check_turn_slice_persisted_with_end(
            &recent[..upper_item_bound],
            &events[start..=end_idx],
            same_up_to_here,
            upper_item_bound < recent.len(),
        ) {
            (TurnPersistMatch::Persisted, window_end) => {
                replay_start = end_idx + 1;
                skipped_turn_end_idx = Some(r_idx);
                skipped_window_end = window_end.map(|end| restored_end + end);
                break;
            }
            (TurnPersistMatch::UnpersistedAtStarter(pos), _) => {
                upper_item_bound = pos;
            }
            (TurnPersistMatch::Unpersisted, _) => {}
        }
    }
    let diagnostics = mirror.persisted_diagnostics(
        items,
        &turn_ranges[..skipped_turn_end_idx.map_or(0, |idx| idx + 1)],
        &turn_prompts,
        skipped_window_end,
    );
    let replay_slice = &events[replay_start..];
    if replay_slice.is_empty() {
        transcript.replace_items_with_mirror(items, rows, &HashMap::new(), diagnostics);
        return;
    }

    let mut completed_call_ids = HashSet::new();
    for item in recent {
        match item {
            ConversationItem::Assistant(assistant) => {
                for call in &assistant.tool_calls {
                    completed_call_ids.remove(call.id.as_str());
                }
            }
            ConversationItem::ToolResult(result) => {
                completed_call_ids.insert(result.tool_call_id.as_str());
            }
            _ => {}
        }
    }
    let aliases = tool_replay_aliases(replay_slice);
    let persisted_id = |id| aliases.get(id).copied().unwrap_or(id);
    let replay_call_ids: HashMap<&str, &str> = replay_slice
        .iter()
        .filter_map(tool_replay_id)
        .map(|id| (persisted_id(id), id))
        .collect();
    let last_aborted_start = recent
        .iter()
        .rposition(|item| matches!(item, ConversationItem::TurnAborted(_)))
        .map_or(restored_end, |p| restored_end + p + 1);
    let active_turn_start = items[last_aborted_start..]
        .iter()
        .rposition(is_turn_starter_item)
        .map_or(last_aborted_start, |rel| last_aborted_start + rel);

    let prepared_only_calls: HashMap<&str, (String, &str)> = items[active_turn_start..]
        .iter()
        .flat_map(|item| match item {
            ConversationItem::Assistant(a) => a
                .tool_calls
                .iter()
                .filter_map(|call| {
                    let id = call.id.as_str();
                    let &display_id = replay_call_ids.get(id)?;
                    if completed_call_ids.contains(id) {
                        return None;
                    }
                    let (name, _) = tools::resolve_persisted_tool_call(call, None);
                    Some((id, (name, display_id)))
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();

    let last_persisted_prepared_idx = replay_slice.iter().rposition(|ev| match ev {
        SessionEvent::ToolCallPrepared { call_id, .. } => {
            let id = persisted_id(call_id);
            completed_call_ids.contains(id) || prepared_only_calls.contains_key(id)
        }
        _ => false,
    });
    let last_persisted_done_idx = replay_slice.iter().rposition(|ev| match ev {
        SessionEvent::ToolFinished { call_id, .. } => {
            completed_call_ids.contains(persisted_id(call_id))
        }
        _ => false,
    });
    let persisted_step_cutoff = last_persisted_prepared_idx.max(last_persisted_done_idx);

    let first_turn_end = replay_slice
        .iter()
        .position(|ev| matches!(ev, SessionEvent::TurnEnded { .. }))
        .map_or(replay_slice.len(), |idx| idx + 1);
    let step_start = persisted_step_cutoff.map_or(0, |cut| (cut + 1).min(first_turn_end));
    let step_end = replay_slice[step_start..first_turn_end]
        .iter()
        .position(|ev| {
            matches!(
                ev,
                SessionEvent::ToolCallPrepared { .. }
                    | SessionEvent::ToolStarted { .. }
                    | SessionEvent::ToolFinished { .. }
                    | SessionEvent::TurnEnded { .. }
            )
        })
        .map_or(first_turn_end, |rel| step_start + rel);

    let sample_steps = segment_toolless_sample_steps(replay_slice, step_start, step_end);

    let tail_items = &items[active_turn_start..];
    let after_tool_result = tail_items
        .iter()
        .rposition(|item| matches!(item, ConversationItem::ToolResult(_)))
        .map_or(0, |p| p + 1);
    let skipped_same_prompt_count = match replay_slice.first() {
        Some(SessionEvent::PromptStarted { text, .. }) => {
            skipped_turn_end_idx.map_or(0, |end_r_idx| {
                turn_prompts[..=end_r_idx]
                    .iter()
                    .filter(|p| **p == Some(text.as_str()))
                    .count()
            })
        }
        _ => 0,
    };
    let starter_count_on_disk = match replay_slice.first() {
        Some(SessionEvent::PromptStarted { text, .. }) => items[last_aborted_start..]
            .iter()
            .filter(|item| starter_matches_prompt(item, text))
            .count(),
        _ => 0,
    };
    let tail_starter_matches = match replay_slice.first() {
        Some(SessionEvent::PromptStarted { text, .. }) => {
            starter_count_on_disk > skipped_same_prompt_count
                && tail_items
                    .first()
                    .is_some_and(|item| starter_matches_prompt(item, text))
        }
        _ => false,
    };
    let starter_matches_for_sample = match replay_slice.first() {
        Some(SessionEvent::PromptStarted { .. }) => tail_starter_matches,
        _ => true,
    };
    let matched = if persisted_step_cutoff.is_some() || starter_matches_for_sample {
        match_persisted_sample_steps(items, active_turn_start + after_tool_result, &sample_steps)
    } else {
        MatchedSampleSteps::default()
    };

    transcript.replace_items_with_mirror(items, rows, &matched.mirrored_reasoning, diagnostics);
    if tail_starter_matches {
        let mut counts = HashMap::new();
        for item in tail_items {
            if let ConversationItem::Assistant(assistant) = item {
                for call in &assistant.tool_calls {
                    *counts.entry(call.id.as_str()).or_insert(0usize) += 1;
                }
            }
        }
        for (id, count) in counts {
            if count == 1 {
                transcript.track_replayed_tool(id);
            }
        }
    }
    for (&call_id, (tool_name, display_id)) in &prepared_only_calls {
        if TranscriptModel::is_subagent_tool_name(tool_name) {
            transcript.remove_placeholder_failed_tool(call_id);
        } else {
            transcript.resume_inflight_tool(call_id, display_id);
        }
    }

    let skip_first_prompt = persisted_step_cutoff.is_some() || tail_starter_matches;
    let interjections_belong_to_replay_turn = !matches!(
        replay_slice.first(),
        Some(SessionEvent::PromptStarted { .. }) if !skip_first_prompt
    ) && skipped_window_end
        .is_none_or(|end| active_turn_start >= end);
    let mut persisted_interjections: VecDeque<&str> = if interjections_belong_to_replay_turn {
        tail_items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::User(u) if u.interjection && !item.is_environment_context() => {
                    Some(u.content.as_str())
                }
                _ => None,
            })
            .collect()
    } else {
        VecDeque::new()
    };

    for (idx, event) in replay_slice.iter().enumerate() {
        if idx == 0 && skip_first_prompt && matches!(event, SessionEvent::PromptStarted { .. }) {
            continue;
        }
        if let SessionEvent::PromptSteered { text, .. } = event {
            if let Some(pos) = persisted_interjections
                .iter()
                .position(|persisted| *persisted == text.as_str())
            {
                persisted_interjections.remove(pos);
                continue;
            }
        }
        if persisted_step_cutoff.is_some_and(|cut| idx < cut)
            && matches!(
                event,
                SessionEvent::TextDelta { .. }
                    | SessionEvent::ReasoningStarted
                    | SessionEvent::ReasoningDelta { .. }
                    | SessionEvent::ReasoningFinished { .. }
            )
        {
            continue;
        }
        if idx >= step_start
            && ((idx < matched.text_end && matches!(event, SessionEvent::TextDelta { .. }))
                || (idx < matched.reasoning_end
                    && matches!(
                        event,
                        SessionEvent::ReasoningStarted
                            | SessionEvent::ReasoningDelta { .. }
                            | SessionEvent::ReasoningFinished { .. }
                    )))
        {
            continue;
        }
        if tool_replay_id(event).is_some_and(|id| completed_call_ids.contains(persisted_id(id))) {
            continue;
        }
        match event {
            SessionEvent::ToolCallPrepared { call_id, name, .. }
                if !TranscriptModel::is_subagent_tool_name(name)
                    && prepared_only_calls.contains_key(persisted_id(call_id)) =>
            {
                continue;
            }
            _ => {}
        }
        mirror.apply(transcript, replay_start + idx);
        if matches!(event, SessionEvent::TurnEnded { .. }) {
            persisted_interjections.clear();
        }
    }
}

struct ToollessSampleStep {
    end: usize,
    live_text: String,
    live_reasoning: String,
}

fn segment_toolless_sample_steps(
    events: &[SessionEvent],
    start: usize,
    end: usize,
) -> Vec<ToollessSampleStep> {
    let mut steps = Vec::new();
    let mut live_text = String::new();
    let mut live_reasoning = String::new();

    for (offset, ev) in events[start..end].iter().enumerate() {
        let idx = start + offset;
        match ev {
            SessionEvent::StreamStarted => {
                // Only split when the current step already has content so leading
                // StreamStarted events and zero-output retries fold into one step.
                if !live_text.is_empty() || !live_reasoning.is_empty() {
                    steps.push(ToollessSampleStep {
                        end: idx,
                        live_text: std::mem::take(&mut live_text),
                        live_reasoning: std::mem::take(&mut live_reasoning),
                    });
                }
            }
            SessionEvent::TextDelta { text } => live_text.push_str(text),
            SessionEvent::ReasoningDelta { text } => live_reasoning.push_str(text),
            _ => {}
        }
    }
    if !live_text.is_empty() || !live_reasoning.is_empty() {
        steps.push(ToollessSampleStep {
            end,
            live_text,
            live_reasoning,
        });
    }
    steps
}

#[derive(Default)]
struct MatchedSampleSteps<'a> {
    reasoning_end: usize,
    text_end: usize,
    // Item index of the opaque reasoning or the adjacent assistant that confirms the sample.
    mirrored_reasoning: HashMap<usize, &'a str>,
}

fn match_persisted_sample_steps<'a>(
    items: &[ConversationItem],
    mut cursor: usize,
    steps: &'a [ToollessSampleStep],
) -> MatchedSampleSteps<'a> {
    let mut matched = MatchedSampleSteps::default();
    for step in steps {
        // Ignore metadata between samples, but never search past another model output.
        let Some(offset) = items[cursor..].iter().position(|item| {
            matches!(
                item,
                ConversationItem::Reasoning(_) | ConversationItem::Assistant(_)
            )
        }) else {
            break;
        };
        cursor += offset;
        // Skip silent opaque-reasoning pauses (e.g. encrypted Reasoning + web_search_call
        // before a visible Reasoning step) that emitted zero transcript deltas.
        while let Some(ConversationItem::Reasoning(r)) = items.get(cursor) {
            if r.text.as_deref().is_some_and(|t| !t.is_empty()) {
                break;
            }
            let next_output = items[cursor + 1..].iter().position(|item| {
                !matches!(
                    item,
                    ConversationItem::BackendToolCall(_)
                        | ConversationItem::SessionMeta(_)
                        | ConversationItem::Route(_)
                )
            });
            let Some(rel) = next_output else {
                break;
            };
            let next_idx = cursor + 1 + rel;
            if matches!(items[next_idx], ConversationItem::Reasoning(_)) {
                cursor = next_idx;
            } else {
                break;
            }
        }

        let mut rem_reasoning = step.live_reasoning.as_str();
        let mut rem_text = step.live_text.as_str();
        let mut matched_any_reasoning_text = false;
        let mut first_opaque_reasoning: Option<usize> = None;
        let mut first_assistant: Option<usize> = None;
        let mut step_matched_end: Option<(usize, bool)> = None;

        for (idx, item) in items.iter().enumerate().skip(cursor) {
            match item {
                ConversationItem::BackendToolCall(_) => continue,
                ConversationItem::Reasoning(r) => {
                    if let Some(text) = r.text.as_deref().filter(|t| !t.is_empty()) {
                        if !step.live_reasoning.is_empty() {
                            let Some(rest) = rem_reasoning.strip_prefix(text) else {
                                break;
                            };
                            rem_reasoning = rest;
                            matched_any_reasoning_text = true;
                        }
                    } else {
                        first_opaque_reasoning.get_or_insert(idx);
                    }
                }
                ConversationItem::Assistant(a) if a.tool_calls.is_empty() => {
                    if step.live_text.is_empty() {
                        break;
                    }
                    first_assistant.get_or_insert(idx);
                    let Some(rest) = rem_text.strip_prefix(&a.content) else {
                        break;
                    };
                    rem_text = rest;
                }
                _ => break,
            }

            if rem_reasoning.is_empty() && rem_text.is_empty() {
                step_matched_end = Some((idx + 1, false));
                break;
            }
            if !step.live_reasoning.is_empty()
                && !step.live_text.is_empty()
                && rem_text.is_empty()
                && !matched_any_reasoning_text
                && first_assistant.is_some()
            {
                step_matched_end = Some((idx + 1, true));
                break;
            }
        }

        if let Some((end_pos, mirrored)) = step_matched_end {
            if mirrored {
                if let Some(anchor) = first_opaque_reasoning.or(first_assistant) {
                    matched
                        .mirrored_reasoning
                        .insert(anchor, &step.live_reasoning);
                }
            }
            matched.reasoning_end = step.end;
            matched.text_end = step.end;
            cursor = end_pos;
        } else {
            if !step.live_reasoning.is_empty()
                && matched_any_reasoning_text
                && rem_reasoning.is_empty()
            {
                matched.reasoning_end = step.end;
            }
            break;
        }
    }
    matched
}

fn match_toolless_assistant_prefix(items: &[ConversationItem], mut text: &str) -> Option<usize> {
    for (idx, item) in items.iter().enumerate() {
        // Hosted tools and reasoning items can sit between phase-split assistant rows.
        if matches!(
            item,
            ConversationItem::BackendToolCall(_) | ConversationItem::Reasoning(_)
        ) {
            continue;
        }
        let ConversationItem::Assistant(assistant) = item else {
            break;
        };
        if !assistant.tool_calls.is_empty() {
            break;
        }
        text = text.strip_prefix(&assistant.content)?;
        if text.is_empty() {
            return Some(idx + 1);
        }
    }
    None
}

fn window_contains_toolless_assistant_text(window: &[ConversationItem], target: &str) -> bool {
    window.iter().enumerate().any(|(idx, item)| {
        matches!(item, ConversationItem::Assistant(_))
            && match_toolless_assistant_prefix(&window[idx..], target).is_some()
    })
}

pub(super) enum TurnPersistMatch {
    Persisted,
    UnpersistedAtStarter(usize),
    Unpersisted,
}

fn turn_window_end(items: &[ConversationItem], start: usize, turn_call_ids: &[&str]) -> usize {
    for idx in start..items.len() {
        if is_real_turn_starter(&items[idx]) {
            return idx;
        }
        if matches!(
            &items[idx],
            ConversationItem::AgentMessage(m) if m.kind == protocol::AgentMessageKind::Followup
        ) {
            let mut look = idx + 1;
            let mut has_remaining_turn_call = false;
            while look < items.len() && !is_real_turn_starter(&items[look]) {
                let matches_call = match &items[look] {
                    ConversationItem::ToolResult(tr) => {
                        turn_call_ids.contains(&tr.tool_call_id.as_str())
                    }
                    ConversationItem::Assistant(a) => a
                        .tool_calls
                        .iter()
                        .any(|c| turn_call_ids.contains(&c.id.as_str())),
                    _ => false,
                };
                if matches_call {
                    has_remaining_turn_call = true;
                    break;
                }
                look += 1;
            }
            if !has_remaining_turn_call {
                return idx;
            }
        }
    }
    items.len()
}

fn window_matches_turn(
    window: &[ConversationItem],
    has_prompt: bool,
    outcome: &shell::TurnOutcome,
    turn_call_ids: &[&str],
    has_trailing_text: bool,
    has_later_turn_on_disk: bool,
    is_promptless_toolless: bool,
) -> bool {
    if !turn_call_ids.iter().all(|id| {
        window
            .iter()
            .any(|item| matches!(item, ConversationItem::ToolResult(tr) if tr.tool_call_id == *id))
    }) {
        return false;
    }

    match outcome {
        // A failed sample may be missing even though its prompt and tools
        // are on disk. The mirror supplies the missing deltas and diagnostic.
        shell::TurnOutcome::Error { .. } if has_prompt => true,
        shell::TurnOutcome::Completed { final_text } if !final_text.trim().is_empty() => {
            window_contains_toolless_assistant_text(window, final_text)
        }
        shell::TurnOutcome::Cancelled => {
            if has_later_turn_on_disk
                || window.iter().any(|item| {
                    matches!(item, ConversationItem::TurnAborted(ab) if ab.reason != "fork_boundary")
                })
            {
                return true;
            }
            if has_trailing_text {
                return window.iter().any(|item| {
                    matches!(
                        item,
                        ConversationItem::Assistant(a)
                            if a.tool_calls.is_empty() && !a.content.trim().is_empty()
                    )
                });
            }
            false
        }
        shell::TurnOutcome::Completed { .. }
        | shell::TurnOutcome::Empty
        | shell::TurnOutcome::Error { .. }
        | shell::TurnOutcome::StationarityEnded
        | shell::TurnOutcome::MaxTurnsReached { .. }
        | shell::TurnOutcome::Steered { .. }
        | shell::TurnOutcome::PermissionDenied
        | shell::TurnOutcome::WaitingUser { .. }
        | shell::TurnOutcome::RejectedInteraction { .. } => {
            if is_promptless_toolless {
                return false;
            }
            if has_trailing_text {
                return window.iter().any(|item| {
                    matches!(
                        item,
                        ConversationItem::Assistant(a)
                            if a.tool_calls.is_empty() && !a.content.trim().is_empty()
                    )
                });
            }
            !turn_call_ids.is_empty()
                || has_later_turn_on_disk
                || window.iter().any(|item| {
                    matches!(
                        item,
                        ConversationItem::Assistant(_) | ConversationItem::TurnAborted(_)
                    )
                })
        }
    }
}

#[cfg(test)]
pub(super) fn check_turn_slice_persisted(
    items: &[ConversationItem],
    turn_slice: &[SessionEvent],
    same_prompt_count: usize,
) -> TurnPersistMatch {
    check_turn_slice_persisted_with_end(items, turn_slice, same_prompt_count, false).0
}

fn check_turn_slice_persisted_with_end(
    items: &[ConversationItem],
    turn_slice: &[SessionEvent],
    same_prompt_count: usize,
    reserved_later_turn: bool,
) -> (TurnPersistMatch, Option<usize>) {
    let Some(SessionEvent::TurnEnded {
        prompt_id, outcome, ..
    }) = turn_slice.last()
    else {
        return (TurnPersistMatch::Unpersisted, None);
    };

    let mut turn_call_ids: Vec<&str> = Vec::new();
    let mut last_tool_idx: Option<usize> = None;
    let aliases = tool_replay_aliases(turn_slice);
    for (idx, ev) in turn_slice.iter().enumerate() {
        match ev {
            SessionEvent::ToolCallPrepared { call_id, .. }
            | SessionEvent::ToolStarted { call_id, .. }
            | SessionEvent::ToolFinished { call_id, .. } => {
                last_tool_idx = Some(idx);
                let id = aliases.get(call_id.as_str()).copied().unwrap_or(call_id);
                if !turn_call_ids.contains(&id) {
                    turn_call_ids.push(id);
                }
            }
            SessionEvent::ToolOutputDelta { .. } | SessionEvent::ToolOutputBytes { .. } => {
                last_tool_idx = Some(idx);
            }
            _ => {}
        }
    }
    let text_scan_start = last_tool_idx.map_or(0, |idx| idx + 1);
    let has_trailing_text = turn_slice[text_scan_start..]
        .iter()
        .any(|ev| matches!(ev, SessionEvent::TextDelta { text } if !text.trim().is_empty()));

    if let Some(prompt_text) = turn_slice.iter().rev().find_map(|ev| match ev {
        SessionEvent::PromptStarted { text, .. } => Some(text.as_str()),
        _ => None,
    }) {
        let matching_positions: Vec<usize> = items
            .iter()
            .enumerate()
            .filter_map(|(pos, item)| starter_matches_prompt(item, prompt_text).then_some(pos))
            .collect();
        if matching_positions.len() < same_prompt_count.max(1) {
            return (TurnPersistMatch::Unpersisted, None);
        }
        let pos = *matching_positions.last().expect("non-empty positions");
        let end = turn_window_end(items, pos + 1, &turn_call_ids);
        let has_later_turn = reserved_later_turn || end < items.len();
        if window_matches_turn(
            &items[pos + 1..end],
            true,
            outcome,
            &turn_call_ids,
            has_trailing_text,
            has_later_turn,
            false,
        ) {
            return (TurnPersistMatch::Persisted, Some(end));
        }
        return (TurnPersistMatch::UnpersistedAtStarter(pos), None);
    }

    if let Some(pos) = items.iter().rposition(|item| {
        matches!(
            item,
            ConversationItem::AgentMessage(m) if m.turn_id.as_deref() == Some(prompt_id.as_str())
        )
    }) {
        let end = turn_window_end(items, pos + 1, &turn_call_ids);
        let has_later_turn = reserved_later_turn || end < items.len();
        if window_matches_turn(
            &items[pos + 1..end],
            false,
            outcome,
            &turn_call_ids,
            has_trailing_text,
            has_later_turn,
            false,
        ) {
            return (TurnPersistMatch::Persisted, Some(end));
        }
        return (TurnPersistMatch::UnpersistedAtStarter(pos), None);
    }

    if let Some(first_call_id) = turn_call_ids.first().copied() {
        if let Some(call_pos) = items.iter().rposition(|item| match item {
            ConversationItem::Assistant(a) => a.tool_calls.iter().any(|c| c.id == first_call_id),
            ConversationItem::ToolResult(tr) => tr.tool_call_id == first_call_id,
            _ => false,
        }) {
            let win_start = items[..=call_pos]
                .iter()
                .rposition(|item| {
                    is_turn_starter_item(item) || matches!(item, ConversationItem::TurnAborted(_))
                })
                .map_or(0, |p| p + 1);
            let win_end = turn_window_end(items, call_pos + 1, &turn_call_ids);
            let has_later_turn = reserved_later_turn || win_end < items.len();
            if window_matches_turn(
                &items[win_start..win_end],
                false,
                outcome,
                &turn_call_ids,
                has_trailing_text,
                has_later_turn,
                false,
            ) {
                return (TurnPersistMatch::Persisted, Some(win_end));
            }
        }
        return (TurnPersistMatch::Unpersisted, None);
    }

    // Promptless wake with no tool calls: restrict strictly past last starter and TurnAborted.
    let last_start = items
        .iter()
        .rposition(|item| {
            is_turn_starter_item(item) || matches!(item, ConversationItem::TurnAborted(_))
        })
        .map_or(0, |p| p + 1);
    if window_matches_turn(
        &items[last_start..],
        false,
        outcome,
        &turn_call_ids,
        has_trailing_text,
        false,
        true,
    ) {
        (TurnPersistMatch::Persisted, Some(items.len()))
    } else {
        (TurnPersistMatch::Unpersisted, None)
    }
}

fn apply_child_event(transcript: &mut TranscriptModel, event: &SessionEvent, time: ChildEventTime) {
    let ChildEventTime { wall: now, tick } = time;
    match event {
        SessionEvent::PromptStarted {
            prompt_id,
            text,
            skill_name,
        } => {
            transcript.begin_turn(tick);
            match skill_name {
                Some(name) => transcript.echo_skill_user(prompt_id, name, text, now),
                None => transcript.echo_user(text, now),
            }
        }
        SessionEvent::PromptSteered { text, .. } => {
            transcript.echo_user(text, now);
        }
        other => transcript.apply_event(other, now, tick),
    }
}

#[cfg(test)]
impl TuiView {
    pub(super) fn child_anchor_source_offset(&self) -> Option<u64> {
        let view = self.subagent_view_stack.last()?;
        match view.anchor?.point {
            AnchorPoint::Content { source_offset, .. } => Some(source_offset),
            _ => None,
        }
    }

    pub(super) fn child_top_covers(&self, offset: u64) -> bool {
        let Some(view) = self.subagent_view_stack.last() else {
            return false;
        };
        view.scrollback
            .visible_painted(view.scroll, 1)
            .first()
            .is_some_and(|line| {
                line.spans.iter().any(|span| {
                    span.source_range
                        .as_ref()
                        .is_some_and(|range| range.start <= offset && offset < range.end)
                })
            })
    }

    pub(super) fn child_is_following(&self) -> bool {
        self.subagent_view_stack
            .last()
            .is_some_and(|view| view.follow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::{ApiBackend, AssistantPhase, ProviderScope, ReasoningItem, ToolCall};

    #[test]
    fn child_errors_redact_incomplete_private_keys_before_live_and_snapshot_display() {
        let raw = format!(
            "request failed\n-----BEGIN PRIVATE KEY-----\n{}... [truncated]",
            "QUJDREVG".repeat(495)
        );
        for reason in [child_failure_reason(&raw), snapshot_failure_reason(&raw)] {
            assert!(reason.contains("request failed"));
            assert!(!reason.contains("QUJDREVG"));
        }
    }

    #[test]
    fn child_replay_preserves_the_received_clock_and_turn_duration() {
        let mut mirror = ChildMirror::default();
        let start = ChildEventTime {
            wall: Local::now() - chrono::Duration::hours(1),
            tick: Instant::now(),
        };
        let _ = mirror.push(
            &SessionEvent::PromptStarted {
                prompt_id: "p".into(),
                text: "test".into(),
                skill_name: None,
            },
            start,
        );
        let elapsed = Duration::from_secs(64);
        let _ = mirror.push(
            &SessionEvent::TurnEnded {
                report: None,
                prompt_id: "p".into(),
                outcome: shell::TurnOutcome::Empty,
            },
            ChildEventTime {
                wall: start.wall + elapsed,
                tick: start.tick + elapsed,
            },
        );
        let mut transcript = TranscriptModel::default();
        mirror.replay(&mut transcript);
        let expected = start.wall.format("%H:%M").to_string();
        assert!(
            matches!(transcript.entries().first(), Some(TranscriptEntry::User { time: Some(time), .. }) if time == &expected)
        );
        assert!(
            matches!(transcript.entries().last(), Some(TranscriptEntry::Worked { duration, .. }) if *duration == elapsed)
        );
    }

    fn reasoning_item(text: &str) -> ConversationItem {
        ConversationItem::Reasoning(ReasoningItem {
            scope: ProviderScope::new(ApiBackend::Responses, "test", "test-model"),
            text: Some(text.to_string()),
            encrypted: None,
            id: None,
            raw: None,
            duration_ms: None,
        })
    }

    #[test]
    fn window_contains_toolless_assistant_text_requires_contiguous_toolless_items() {
        let split_items = vec![
            ConversationItem::assistant_with_phase(
                "Checking.",
                vec![],
                Some(AssistantPhase::Commentary),
            ),
            ConversationItem::assistant_with_phase(
                "Ready.",
                vec![],
                Some(AssistantPhase::FinalAnswer),
            ),
        ];
        assert!(window_contains_toolless_assistant_text(
            &split_items,
            "Checking.Ready."
        ));

        let broken_by_tool = vec![
            ConversationItem::assistant("Checking.", vec![]),
            ConversationItem::assistant(
                "mid",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
            ConversationItem::tool_result("c1", "ok"),
            ConversationItem::assistant("Ready.", vec![]),
        ];
        assert!(!window_contains_toolless_assistant_text(
            &broken_by_tool,
            "Checking.Ready."
        ));
        assert!(!window_contains_toolless_assistant_text(
            &broken_by_tool,
            "Checking.mid"
        ));
    }

    #[test]
    fn replay_cursor_handles_reasoning_plus_text_steps_and_partial_mismatch() {
        let items = vec![
            ConversationItem::user("go"),
            reasoning_item("think 1"),
            ConversationItem::assistant("step 1", vec![]),
        ];
        let events = vec![
            SessionEvent::PromptStarted {
                prompt_id: "p1".into(),
                text: "go".into(),
                skill_name: None,
            },
            SessionEvent::StreamStarted,
            SessionEvent::ReasoningDelta {
                text: "think 1".into(),
            },
            SessionEvent::TextDelta {
                text: "step 1".into(),
            },
            SessionEvent::StreamStarted,
            SessionEvent::ReasoningDelta {
                text: "think 2".into(),
            },
            SessionEvent::TextDelta {
                text: "step 2".into(),
            },
        ];
        let mut transcript = TranscriptModel::default();
        replay_post_persisted_mirror_events(&mut transcript, &items, &events, &[]);

        let thoughts: Vec<(Option<&str>, bool)> = transcript
            .entries()
            .iter()
            .filter_map(|e| match e {
                TranscriptEntry::Thought { text, live, .. } => Some((text.as_deref(), *live)),
                _ => None,
            })
            .collect();
        let assistants: Vec<(&str, bool)> = transcript
            .entries()
            .iter()
            .filter_map(|e| match e {
                TranscriptEntry::Assistant { text, live, .. } => Some((text.as_str(), *live)),
                _ => None,
            })
            .collect();
        assert_eq!(
            thoughts,
            vec![(Some("think 1"), false), (Some("think 2"), false)]
        );
        assert_eq!(assistants, vec![("step 1", false), ("step 2", true)]);

        // Only the thought is persisted; keep the matching thought and replay the live answer.
        let partial_items = vec![ConversationItem::user("go"), reasoning_item("think 1")];
        let mut partial_transcript = TranscriptModel::default();
        replay_post_persisted_mirror_events(
            &mut partial_transcript,
            &partial_items,
            &events[..4],
            &[],
        );
        let entries = partial_transcript.entries();
        assert!(
            matches!(entries, [
            TranscriptEntry::User { .. },
            TranscriptEntry::Thought { text: Some(reason), live: false, .. },
            TranscriptEntry::Assistant { text: answer, live: true, .. },
        ] if reason == "think 1" && answer == "step 1"),
            "{entries:?}"
        );
    }

    #[test]
    fn replay_does_not_consume_later_disk_sample_with_equal_output() {
        let items = [
            ConversationItem::user("go"),
            reasoning_item("earlier"),
            ConversationItem::assistant("different", vec![]),
            reasoning_item("thinking"),
            ConversationItem::assistant("answer", vec![]),
        ];
        let events = [
            SessionEvent::PromptStarted {
                prompt_id: "p1".into(),
                text: "go".into(),
                skill_name: None,
            },
            SessionEvent::StreamStarted,
            SessionEvent::ReasoningDelta {
                text: "thinking".into(),
            },
            SessionEvent::TextDelta {
                text: "answer".into(),
            },
        ];
        let mut transcript = TranscriptModel::default();
        replay_post_persisted_mirror_events(&mut transcript, &items, &events, &[]);
        assert!(matches!(transcript.entries().last(),
            Some(TranscriptEntry::Assistant { text, live: true, .. }) if text == "answer"));
    }

    #[test]
    fn replay_inserts_mirrored_thought_before_a_persisted_answer_without_reasoning() {
        let items = [
            ConversationItem::user("go"),
            ConversationItem::assistant("answer", vec![]),
        ];
        let events = [
            SessionEvent::PromptStarted {
                prompt_id: "p1".into(),
                text: "go".into(),
                skill_name: None,
            },
            SessionEvent::StreamStarted,
            SessionEvent::ReasoningDelta {
                text: "thinking".into(),
            },
            SessionEvent::TextDelta {
                text: "answer".into(),
            },
        ];
        let mut transcript = TranscriptModel::default();
        replay_post_persisted_mirror_events(&mut transcript, &items, &events, &[]);
        assert!(matches!(transcript.entries(), [
            TranscriptEntry::User { .. }, TranscriptEntry::Thought { text: Some(reason), .. },
            TranscriptEntry::Assistant { text: answer, live: false, .. },
        ] if reason == "thinking" && answer == "answer"));
    }

    #[test]
    fn replay_skips_silent_opaque_reasoning_and_web_search_pause_before_visible_sample() {
        let scope = ProviderScope::new(ApiBackend::Responses, "test", "test-model");
        let items = [
            ConversationItem::user("go"),
            ConversationItem::Reasoning(ReasoningItem {
                scope: scope.clone(),
                text: None,
                encrypted: Some("enc".into()),
                id: Some("rs_1".into()),
                raw: None,
                duration_ms: None,
            }),
            ConversationItem::BackendToolCall(protocol::BackendToolCallItem {
                scope,
                id: "ws_1".into(),
                name: "web_search_call".into(),
                raw: protocol::ProviderRawItem::new(
                    r#"{"type":"web_search_call","id":"ws_1","status":"completed"}"#.into(),
                )
                .unwrap(),
                summary: None,
            }),
            reasoning_item("plan"),
            ConversationItem::assistant("Done.", vec![]),
        ];
        let events = [
            SessionEvent::PromptStarted {
                prompt_id: "p1".into(),
                text: "go".into(),
                skill_name: None,
            },
            SessionEvent::StreamStarted,
            SessionEvent::StreamStarted,
            SessionEvent::ReasoningDelta {
                text: "plan".into(),
            },
            SessionEvent::TextDelta {
                text: "Done.".into(),
            },
        ];
        let mut transcript = TranscriptModel::default();
        replay_post_persisted_mirror_events(&mut transcript, &items, &events, &[]);

        let thoughts: Vec<Option<&str>> = transcript
            .entries()
            .iter()
            .filter_map(|e| match e {
                TranscriptEntry::Thought { text, .. } => Some(text.as_deref()),
                _ => None,
            })
            .collect();
        let assistants: Vec<&str> = transcript
            .entries()
            .iter()
            .filter_map(|e| match e {
                TranscriptEntry::Assistant { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(thoughts, vec![None, Some("plan")]);
        assert_eq!(assistants, vec!["Done."]);
    }

    #[test]
    fn replay_and_window_match_multi_reasoning_single_sample() {
        let items = [
            ConversationItem::user("go"),
            reasoning_item("t1"),
            ConversationItem::assistant("A", vec![]),
            reasoning_item("t2"),
            ConversationItem::assistant("B", vec![]),
        ];
        assert!(window_contains_toolless_assistant_text(&items[1..], "AB"));

        let events = [
            SessionEvent::PromptStarted {
                prompt_id: "p1".into(),
                text: "go".into(),
                skill_name: None,
            },
            SessionEvent::StreamStarted,
            SessionEvent::ReasoningDelta { text: "t1".into() },
            SessionEvent::TextDelta { text: "A".into() },
            SessionEvent::ReasoningDelta { text: "t2".into() },
            SessionEvent::TextDelta { text: "B".into() },
        ];
        let mut transcript = TranscriptModel::default();
        replay_post_persisted_mirror_events(&mut transcript, &items, &events, &[]);

        let assistants: Vec<&str> = transcript
            .entries()
            .iter()
            .filter_map(|e| match e {
                TranscriptEntry::Assistant { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(assistants, vec!["A", "B"]);
    }

    #[test]
    fn replay_post_persisted_clears_inflight_bridged_spawn_placeholder() {
        let items = [
            ConversationItem::user("go"),
            ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c-spawn".into(),
                    name: "tool_call".into(),
                    arguments: serde_json::json!({
                        "name": "spawn_agent",
                        "arguments": {"task_name": "worker_a", "message": "check"}
                    })
                    .to_string(),
                }],
            ),
        ];
        let events = [
            SessionEvent::PromptStarted {
                prompt_id: "p1".into(),
                text: "go".into(),
                skill_name: None,
            },
            SessionEvent::ToolCallPrepared {
                call_id: "c-spawn".into(),
                name: "spawn_agent".into(),
                summary: "spawn_agent".into(),
                display: None,
            },
        ];
        let mut transcript = TranscriptModel::default();
        replay_post_persisted_mirror_events(&mut transcript, &items, &events, &[]);
        assert!(
            !transcript.entries().iter().any(|entry| matches!(
                entry,
                TranscriptEntry::Tool { call_id: Some(id), .. }
                    | TranscriptEntry::SubagentFailure { call_id: Some(id), .. }
                    if id == "c-spawn"
            )),
            "inflight bridged spawn_agent must not leave orphan Agent failure or Subagent card: {:?}",
            transcript.entries()
        );
    }
}

#[cfg(test)]
#[test]
fn tool_lifecycle_disk_overlay_merges_responses_stream_alias() {
    let assistant = ConversationItem::assistant(
        "",
        vec![protocol::ToolCall {
            id: "read-id|fc_item".into(),
            name: "read_file".into(),
            arguments: r#"{"file_path":"fixture.txt"}"#.into(),
        }],
    );
    let base = vec![ConversationItem::user("Child prompt"), assistant];
    let mut events = vec![
        SessionEvent::PromptStarted {
            prompt_id: "p".into(),
            text: "Child prompt".into(),
            skill_name: None,
        },
        SessionEvent::ToolCallPrepared {
            call_id: "read-id".into(),
            name: "read_file".into(),
            summary: "fixture.txt".into(),
            display: None,
        },
        SessionEvent::ToolStarted {
            call_id: "read-id".into(),
            name: "read_file".into(),
            summary: "fixture.txt".into(),
            display: None,
        },
        SessionEvent::ToolCallReconciled {
            call_id: "read-id".into(),
            provider_call_id: "read-id|fc_item".into(),
        },
    ];
    let tool_count = |t: &TranscriptModel| {
        t.entries()
            .iter()
            .filter(|entry| matches!(entry, TranscriptEntry::Tool { .. }))
            .count()
    };
    let mut transcript = TranscriptModel::default();
    let (alias, earlier) = events.split_last().unwrap();
    replay_post_persisted_mirror_events(&mut transcript, &base, earlier, &[]);
    apply_child_event(&mut transcript, alias, ChildEventTime::now());
    assert_eq!(tool_count(&transcript), 1, "{:?}", transcript.entries());

    replay_post_persisted_mirror_events(&mut transcript, &base, &events, &[]);
    assert_eq!(tool_count(&transcript), 1, "{:?}", transcript.entries());
    assert!(transcript.entries().iter().any(|entry| matches!(
        entry,
        TranscriptEntry::Tool { call_id: Some(id), status: crate::tui::ToolStatus::Running, .. }
            if id == "read-id"
    )));

    let mut base = base;
    base.push(ConversationItem::tool_result(
        "read-id|fc_item",
        "tool output",
    ));
    events.push(SessionEvent::tool_finished(
        "read-id",
        "read_file",
        protocol::InvocationOutcome::Succeeded,
        "fixture.txt (1 of 1)",
        "tool output",
        false,
        None,
    ));
    replay_post_persisted_mirror_events(&mut transcript, &base, &events, &[]);
    assert_eq!(tool_count(&transcript), 1, "{:?}", transcript.entries());
}

#[cfg(test)]
#[test]
fn tool_lifecycle_disk_overlay_does_not_repeat_completed_bash_byte_output() {
    let output = "ONE-OUTPUT-LINE\n";
    let items = vec![
        ConversationItem::user("Child prompt"),
        ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "bash-id".into(),
                name: "bash".into(),
                arguments: r#"{"command":"printf ONE-OUTPUT-LINE"}"#.into(),
            }],
        ),
        ConversationItem::tool_result("bash-id", output),
    ];
    let events = vec![
        SessionEvent::PromptStarted {
            prompt_id: "p".into(),
            text: "Child prompt".into(),
            skill_name: None,
        },
        SessionEvent::ToolCallPrepared {
            call_id: "bash-id".into(),
            name: "bash".into(),
            summary: "printf ONE-OUTPUT-LINE".into(),
            display: None,
        },
        SessionEvent::ToolOutputBytes {
            call_id: "bash-id".into(),
            name: "bash".into(),
            text: output.into(),
            bytes: output.as_bytes().to_vec(),
        },
        SessionEvent::tool_finished(
            "bash-id",
            "bash",
            protocol::InvocationOutcome::Succeeded,
            "",
            output,
            false,
            None,
        ),
    ];
    let mut transcript = TranscriptModel::default();
    replay_post_persisted_mirror_events(&mut transcript, &items, &events, &[]);
    let body = transcript
        .entries()
        .iter()
        .find_map(|entry| match entry {
            TranscriptEntry::Tool { output, .. } => Some(output),
            _ => None,
        })
        .unwrap();
    assert_eq!(body, output);
}
