use std::collections::HashMap;

use protocol::{BackgroundTaskNoticeDraft, BackgroundTaskNoticeEntry, BackgroundTaskNoticeStatus};
use tools::{LogAvailability, TaskCompleteEvent, TaskRegistry, TaskStartEvent, TerminationReason};

pub const DEFAULT_MAX_NOTICE_ENTRIES: usize = 16;
pub const DEFAULT_MAX_NOTICE_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryProofKind {
    NoticeSeq(u64),
    ToolResultCallId(String),
    /// Settled before restart without an inline proof in live history
    /// (e.g. already absorbed into a compaction summary). Do not requeue on rewind.
    RestoredSettled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryProof {
    pub prompt_index: Option<u64>,
    pub kind: DeliveryProofKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryState {
    Pending,
    Reserved { delivery_id: String },
    Delivered { proof: DeliveryProof },
    DiscardedBranch,
}

#[derive(Debug, Clone)]
pub struct SessionTaskRecord {
    pub task_id: String,
    pub origin_bash_call_id: Option<String>,
    pub started_turn_prompt_index: Option<u64>,
    pub started_in_synthetic_wake: bool,
    pub origin_branch_active: bool,
    pub completion: Option<TaskCompleteEvent>,
    pub delivery: DeliveryState,
    pub failed_delivery_id: Option<String>,
}

pub struct SessionTaskCoordinator {
    tasks: HashMap<String, SessionTaskRecord>,
    task_order: Vec<String>,
    last_committed_prompt_index: Option<u64>,
    auto_wake_suppressed: bool,
}

impl Default for SessionTaskCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

fn is_task_observation_call(call: &protocol::ToolCall) -> bool {
    if matches!(call.name.as_str(), "get_task_output" | "kill_task") {
        return true;
    }
    if call.name != "tool_call" {
        return false;
    }
    let parsed = serde_json::from_str::<tools::ToolCallArgs>(&call.arguments).or_else(|err| {
        let repaired = protocol::repaired_tool_arguments(&call.arguments).ok_or(err)?;
        serde_json::from_str(&repaired)
    });
    let Ok(envelope) = parsed else {
        return false;
    };
    let trimmed = tools::strip_matching_quotes(envelope.name.trim()).trim();
    trimmed.eq_ignore_ascii_case("get_task_output") || trimmed.eq_ignore_ascii_case("kill_task")
}

impl SessionTaskCoordinator {
    pub fn new() -> Self {
        Self {
            tasks: HashMap::new(),
            task_order: Vec::new(),
            last_committed_prompt_index: None,
            auto_wake_suppressed: false,
        }
    }

    // Keep rewind proofs for the same bounded history as the log store.
    // A tool result can precede its completion event; keep that binding
    // until the event arrives so it cannot trigger a duplicate notice.
    fn prune_history(&mut self) {
        let limit = tools::task_logs::MAX_DELIVERED_HISTORY;
        if self.task_order.len() <= limit {
            return;
        }
        let mut settled: Vec<_> = self
            .task_order
            .iter()
            .filter_map(|id| {
                let record = &self.tasks[id];
                let completion = record.completion.as_ref()?;
                matches!(
                    record.delivery,
                    DeliveryState::Delivered { .. } | DeliveryState::DiscardedBranch
                )
                .then_some((completion.snapshot.finished_at_ms, id))
            })
            .collect();
        settled.sort_by_key(|(finished, _)| *finished);
        let excess = settled.len().saturating_sub(limit);
        for (_, id) in settled.into_iter().take(excess) {
            self.tasks.remove(id);
        }
        self.task_order.retain(|id| self.tasks.contains_key(id));
    }

    /// Restore task ownership and delivery proofs from durable records and
    /// conversation history without initiating a synthetic wake on startup.
    pub fn restore_from_history(
        &mut self,
        snapshots: &[tools::TaskRecordSnapshot],
        items: &[protocol::ConversationItem],
        registry: &TaskRegistry,
    ) {
        let mut prompt_index = None;
        let mut call_turns = HashMap::new();
        let mut synthetic_calls = HashMap::new();
        let mut calls: HashMap<&str, std::collections::VecDeque<&protocol::ToolCall>> =
            HashMap::new();
        let mut saw_result = false;
        let mut proofs: HashMap<String, DeliveryProof> = HashMap::new();
        let mut synthetic_wake = false;
        for item in items {
            match item {
                protocol::ConversationItem::User(user) if user.prompt_index.is_some() => {
                    prompt_index = user.prompt_index;
                    synthetic_wake = false;
                    calls.clear();
                    saw_result = false;
                }
                protocol::ConversationItem::User(_) if !item.is_environment_context() => {
                    calls.clear();
                    saw_result = false;
                }
                protocol::ConversationItem::TurnAborted(_) => {
                    calls.clear();
                    saw_result = false;
                }
                protocol::ConversationItem::Assistant(assistant) => {
                    if saw_result {
                        calls.clear();
                        saw_result = false;
                    }
                    for call in &assistant.tool_calls {
                        call_turns.insert(call.id.clone(), prompt_index);
                        synthetic_calls.insert(call.id.clone(), synthetic_wake);
                        calls.entry(call.id.as_str()).or_default().push_back(call);
                    }
                }
                protocol::ConversationItem::BackendToolCall(call) => {
                    call_turns.insert(call.id.clone(), prompt_index);
                    synthetic_calls.insert(call.id.clone(), synthetic_wake);
                }
                protocol::ConversationItem::BackgroundTaskNotice(notice) => {
                    synthetic_wake = true;
                    for entry in &notice.entries {
                        proofs.insert(
                            entry.task_id.clone(),
                            DeliveryProof {
                                prompt_index,
                                kind: DeliveryProofKind::NoticeSeq(notice.notice_seq),
                            },
                        );
                    }
                }
                protocol::ConversationItem::ToolResult(result) if result.ok != Some(false) => {
                    saw_result = true;
                    let matched_call = calls
                        .get_mut(result.tool_call_id.as_str())
                        .and_then(|queue| queue.pop_front());
                    let is_task_obs = if let Some(meta) =
                        tools::parse_executed_tool_metadata(result.display.as_ref())
                    {
                        meta.origin == tools::ExecutedToolOrigin::Builtin
                            && matches!(meta.name.as_str(), "get_task_output" | "kill_task")
                    } else if result
                        .display
                        .as_ref()
                        .and_then(|d| d.get("type"))
                        .and_then(serde_json::Value::as_str)
                        == Some("mcp")
                    {
                        false
                    } else {
                        matched_call.is_some_and(is_task_observation_call)
                    };
                    if !is_task_obs {
                        continue;
                    }
                    let Some(display) = result.display.as_ref().and_then(|d| {
                        serde_json::from_value::<tools::ToolDisplayData>(d.clone()).ok()
                    }) else {
                        continue;
                    };
                    let tools::ToolDisplayData::Task(display) = display else {
                        continue;
                    };
                    for task in &display.tasks {
                        if matches!(
                            task.status,
                            tools::ToolDisplayStatus::Running | tools::ToolDisplayStatus::NotFound
                        ) {
                            continue;
                        }
                        if display.tasks.len() > 1
                            && (result.content.len() > tools::MAX_DISPLAY_BYTES
                                || !result.content.contains(&format!("=== {} ===", task.id)))
                        {
                            continue;
                        }
                        proofs.insert(
                            task.id.clone(),
                            DeliveryProof {
                                prompt_index,
                                kind: DeliveryProofKind::ToolResultCallId(
                                    result.tool_call_id.clone(),
                                ),
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        self.last_committed_prompt_index = prompt_index;
        for snap in snapshots {
            if self.tasks.contains_key(&snap.id) {
                continue;
            }
            let proof = proofs.remove(&snap.id);
            let origin_active = snap.origin_branch_active
                && snap
                    .tool_call_id
                    .as_ref()
                    .is_none_or(|id| call_turns.contains_key(id));
            if !origin_active && snap.origin_branch_active {
                registry.set_origin_branch_active(&snap.id, false);
                if snap.needs_model_delivery {
                    registry.release_undelivered_slot(&snap.id);
                }
            }
            let delivery = if !origin_active {
                DeliveryState::DiscardedBranch
            } else if let Some(proof) = proof {
                if snap.needs_model_delivery {
                    registry.mark_delivered(&snap.id);
                }
                DeliveryState::Delivered { proof }
            } else if snap.needs_model_delivery {
                DeliveryState::Pending
            } else {
                DeliveryState::Delivered {
                    proof: DeliveryProof {
                        prompt_index: None,
                        kind: DeliveryProofKind::RestoredSettled,
                    },
                }
            };
            let started_turn_prompt_index = snap
                .tool_call_id
                .as_ref()
                .and_then(|id| call_turns.get(id).copied().flatten());
            let started_in_synthetic_wake = snap
                .tool_call_id
                .as_ref()
                .and_then(|id| synthetic_calls.get(id).copied())
                .unwrap_or(false);
            self.task_order.push(snap.id.clone());
            self.tasks.insert(
                snap.id.clone(),
                SessionTaskRecord {
                    task_id: snap.id.clone(),
                    origin_bash_call_id: snap.tool_call_id.clone(),
                    started_turn_prompt_index,
                    started_in_synthetic_wake,
                    origin_branch_active: origin_active,
                    completion: (snap.phase == tools::TaskPhase::Terminal).then(|| {
                        TaskCompleteEvent {
                            id: snap.id.clone(),
                            snapshot: snap.clone(),
                        }
                    }),
                    delivery,
                    failed_delivery_id: None,
                },
            );
        }
        if !snapshots.is_empty() {
            self.auto_wake_suppressed = true;
        }
        self.prune_history();
    }

    pub fn on_task_started(
        &mut self,
        ev: TaskStartEvent,
        current_prompt_index: Option<u64>,
        in_synthetic_wake: bool,
    ) {
        if let Some(record) = self.tasks.get_mut(&ev.id) {
            record.origin_bash_call_id = ev.tool_call_id;
            if current_prompt_index.is_some() || record.started_turn_prompt_index.is_none() {
                record.started_turn_prompt_index = current_prompt_index;
            }
            if in_synthetic_wake || !record.started_in_synthetic_wake {
                record.started_in_synthetic_wake = in_synthetic_wake;
            }
            record.origin_branch_active = true;
            if !matches!(record.delivery, DeliveryState::Delivered { .. }) {
                record.delivery = DeliveryState::Pending;
            }
        } else {
            self.task_order.push(ev.id.clone());
            self.tasks.insert(
                ev.id.clone(),
                SessionTaskRecord {
                    task_id: ev.id,
                    origin_bash_call_id: ev.tool_call_id,
                    started_turn_prompt_index: current_prompt_index,
                    started_in_synthetic_wake: in_synthetic_wake,
                    origin_branch_active: true,
                    completion: None,
                    delivery: DeliveryState::Pending,
                    failed_delivery_id: None,
                },
            );
        }
    }

    pub fn on_task_completed(&mut self, ev: TaskCompleteEvent) {
        if let Some(record) = self.tasks.get_mut(&ev.id) {
            record.completion = Some(ev);
        } else {
            let id = ev.id.clone();
            self.task_order.push(id.clone());
            self.tasks.insert(
                id.clone(),
                SessionTaskRecord {
                    task_id: id,
                    origin_bash_call_id: None,
                    started_turn_prompt_index: None,
                    started_in_synthetic_wake: false,
                    origin_branch_active: true,
                    completion: Some(ev),
                    delivery: DeliveryState::Pending,
                    failed_delivery_id: None,
                },
            );
        }
        self.prune_history();
    }

    pub fn on_terminal_tool_result_persisted(
        &mut self,
        task_ids: &[String],
        tool_call_id: &str,
        prompt_index: Option<u64>,
        registry: &TaskRegistry,
    ) {
        for task_id in task_ids {
            let proof = DeliveryProof {
                prompt_index,
                kind: DeliveryProofKind::ToolResultCallId(tool_call_id.to_string()),
            };
            if let Some(record) = self.tasks.get_mut(task_id) {
                match &record.delivery {
                    DeliveryState::Pending | DeliveryState::Reserved { .. } => {
                        record.delivery = DeliveryState::Delivered { proof };
                        record.failed_delivery_id = None;
                        registry.mark_delivered(task_id);
                    }
                    DeliveryState::Delivered { .. } | DeliveryState::DiscardedBranch => {}
                }
            } else {
                self.task_order.push(task_id.clone());
                self.tasks.insert(
                    task_id.clone(),
                    SessionTaskRecord {
                        task_id: task_id.clone(),
                        origin_bash_call_id: None,
                        started_turn_prompt_index: prompt_index,
                        started_in_synthetic_wake: false,
                        origin_branch_active: true,
                        completion: None,
                        delivery: DeliveryState::Delivered { proof },
                        failed_delivery_id: None,
                    },
                );
                registry.mark_delivered(task_id);
            }
        }
        self.prune_history();
    }

    pub fn reserve_next_batch(
        &mut self,
        max_entries: usize,
        max_bytes: usize,
    ) -> Option<(BackgroundTaskNoticeDraft, Vec<String>)> {
        let mut pending_ids = Vec::new();
        for id in &self.task_order {
            if let Some(record) = self.tasks.get(id) {
                if record.origin_branch_active
                    && record.completion.is_some()
                    && matches!(record.delivery, DeliveryState::Pending)
                {
                    pending_ids.push(id.clone());
                }
            }
        }
        if pending_ids.is_empty() {
            return None;
        }

        let total_pending = pending_ids.len();
        let mut included_ids = Vec::new();
        let mut entries = Vec::new();
        // A retry must contain only members of the original failed batch: the
        // chat actor may already have committed that delivery ID before its
        // metadata write failed, and will then return the original receipt.
        let reusable_delivery_id = self.tasks.get(&pending_ids[0])?.failed_delivery_id.clone();

        for id in pending_ids {
            let record = self.tasks.get(&id).unwrap();
            if record.failed_delivery_id != reusable_delivery_id {
                break;
            }
            let mut entry = completion_to_notice_entry(&id, record.completion.as_ref().unwrap());

            if !entries.is_empty() && entries.len() >= max_entries {
                break;
            }

            let candidate_entries = {
                let mut c = entries.clone();
                c.push(entry.clone());
                c
            };
            let candidate_draft = BackgroundTaskNoticeDraft {
                delivery_id: "00000000-0000-0000-0000-000000000000".to_string(),
                entries: candidate_entries,
                remaining_pending: total_pending.saturating_sub(entries.len() + 1),
                summary: format!("{} background task(s) completed", entries.len() + 1),
            };
            let candidate_bytes = serde_json::to_vec(&candidate_draft)
                .unwrap_or_default()
                .len();
            if candidate_bytes > max_bytes {
                if !entries.is_empty() {
                    break;
                }
                // A single long command must not bypass the batch limit. Account
                // for JSON escaping as well as UTF-8 when shortening its label.
                let original = entry.label.clone();
                let boundaries: Vec<usize> = original
                    .char_indices()
                    .map(|(i, _)| i)
                    .chain(std::iter::once(original.len()))
                    .collect();
                let mut low = 0;
                let mut high = boundaries.len();
                while low < high {
                    let mid = (low + high) / 2;
                    entry.label = format!("{}…", &original[..boundaries[mid]]);
                    let mut draft = candidate_draft.clone();
                    draft.entries = vec![entry.clone()];
                    if serde_json::to_vec(&draft).unwrap_or_default().len() <= max_bytes {
                        low = mid + 1;
                    } else {
                        high = mid;
                    }
                }
                if low == 0 {
                    return None;
                }
                entry.label = format!("{}…", &original[..boundaries[low - 1]]);
            }

            entries.push(entry);
            included_ids.push(id);
        }

        if included_ids.is_empty() {
            return None;
        }

        let delivery_id = reusable_delivery_id.unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let remaining_pending = total_pending.saturating_sub(included_ids.len());
        let summary = if included_ids.len() == 1 {
            "1 background task completed".to_string()
        } else {
            format!("{} background tasks completed", included_ids.len())
        };

        for id in &included_ids {
            if let Some(record) = self.tasks.get_mut(id) {
                record.delivery = DeliveryState::Reserved {
                    delivery_id: delivery_id.clone(),
                };
            }
        }

        let draft = BackgroundTaskNoticeDraft {
            delivery_id: delivery_id.clone(),
            entries,
            remaining_pending,
            summary,
        };

        Some((draft, included_ids))
    }

    pub fn commit_batch_delivered(
        &mut self,
        batch_ids: &[String],
        delivery_id: &str,
        notice_seq: u64,
        prompt_index: Option<u64>,
        registry: &TaskRegistry,
    ) {
        for id in batch_ids {
            if let Some(record) = self.tasks.get_mut(id) {
                let is_matching_reserved = matches!(
                    &record.delivery,
                    DeliveryState::Reserved { delivery_id: d_id } if d_id == delivery_id
                );
                if is_matching_reserved {
                    record.delivery = DeliveryState::Delivered {
                        proof: DeliveryProof {
                            prompt_index,
                            kind: DeliveryProofKind::NoticeSeq(notice_seq),
                        },
                    };
                    record.failed_delivery_id = None;
                    registry.mark_delivered(id);
                }
            }
        }
        self.prune_history();
    }

    pub fn rollback_reservation(&mut self, batch_ids: &[String], delivery_id: &str) {
        for id in batch_ids {
            if let Some(record) = self.tasks.get_mut(id) {
                let is_matching_reserved = matches!(
                    &record.delivery,
                    DeliveryState::Reserved { delivery_id: d_id } if d_id == delivery_id
                );
                if is_matching_reserved {
                    record.delivery = DeliveryState::Pending;
                    record.failed_delivery_id = Some(delivery_id.to_string());
                }
            }
        }
    }

    pub fn has_pending_for_wake(&self) -> bool {
        !self.auto_wake_suppressed
            && self.tasks.values().any(|t| {
                t.origin_branch_active
                    && t.completion.is_some()
                    && matches!(t.delivery, DeliveryState::Pending)
            })
    }

    pub fn has_pending_delivery(&self) -> bool {
        self.tasks.values().any(|t| {
            t.origin_branch_active
                && t.completion.is_some()
                && matches!(t.delivery, DeliveryState::Pending)
        })
    }

    pub fn set_auto_wake_suppressed(&mut self, suppressed: bool) {
        self.auto_wake_suppressed = suppressed;
    }

    pub fn auto_wake_suppressed(&self) -> bool {
        self.auto_wake_suppressed
    }

    pub fn last_committed_prompt_index(&self) -> Option<u64> {
        self.last_committed_prompt_index
    }

    pub fn set_last_committed_prompt_index(&mut self, index: Option<u64>) {
        self.last_committed_prompt_index = index;
    }

    pub fn get_task(&self, task_id: &str) -> Option<&SessionTaskRecord> {
        self.tasks.get(task_id)
    }

    pub fn pending_count(&self) -> usize {
        self.tasks
            .values()
            .filter(|t| {
                t.origin_branch_active
                    && t.completion.is_some()
                    && matches!(t.delivery, DeliveryState::Pending)
            })
            .count()
    }

    pub fn delivered_count(&self) -> usize {
        self.tasks
            .values()
            .filter(|t| matches!(t.delivery, DeliveryState::Delivered { .. }))
            .count()
    }

    pub fn on_rewind_committed(
        &mut self,
        target_prompt_index: u64,
        surviving_items: &[protocol::ConversationItem],
        registry: &tools::TaskRegistry,
    ) {
        let mut surviving_tool_call_ids = std::collections::HashSet::new();
        let mut surviving_notice_seqs = std::collections::HashSet::new();
        for item in surviving_items {
            match item {
                protocol::ConversationItem::BackendToolCall(call) => {
                    surviving_tool_call_ids.insert(call.id.clone());
                }
                protocol::ConversationItem::ToolResult(result) => {
                    surviving_tool_call_ids.insert(result.tool_call_id.clone());
                }
                protocol::ConversationItem::BackgroundTaskNotice(notice) => {
                    surviving_notice_seqs.insert(notice.notice_seq);
                }
                _ => {}
            }
        }

        for record in self.tasks.values_mut() {
            let in_pruned_branch = match record.started_turn_prompt_index {
                None => true, // conservatively discard uncertain branch
                Some(idx) if idx >= target_prompt_index => true,
                Some(_) => {
                    record.started_in_synthetic_wake
                        && record
                            .origin_bash_call_id
                            .as_ref()
                            .map(|id| !surviving_tool_call_ids.contains(id))
                            .unwrap_or(true)
                }
            };

            if in_pruned_branch {
                record.origin_branch_active = false;
                registry.set_origin_branch_active(&record.task_id, false);
                if matches!(
                    record.delivery,
                    DeliveryState::Pending | DeliveryState::Reserved { .. }
                ) {
                    registry.release_undelivered_slot(&record.task_id);
                }
                record.delivery = DeliveryState::DiscardedBranch;
                record.failed_delivery_id = None;
            } else {
                record.origin_branch_active = true;
                registry.set_origin_branch_active(&record.task_id, true);
                match &record.delivery {
                    DeliveryState::Delivered { proof } => {
                        let proof_survived = match &proof.kind {
                            DeliveryProofKind::NoticeSeq(seq) => {
                                surviving_notice_seqs.contains(seq)
                            }
                            DeliveryProofKind::ToolResultCallId(ref id) => {
                                surviving_tool_call_ids.contains(id)
                            }
                            DeliveryProofKind::RestoredSettled => true,
                        };
                        if !proof_survived {
                            record.delivery = DeliveryState::Pending;
                            record.failed_delivery_id = None;
                            registry.force_reclaim_undelivered_slot(&record.task_id);
                        }
                    }
                    DeliveryState::Reserved { .. } => {
                        record.delivery = DeliveryState::Pending;
                        record.failed_delivery_id = None;
                    }
                    DeliveryState::Pending | DeliveryState::DiscardedBranch => {}
                }
            }
        }

        self.last_committed_prompt_index = chat::rewind::indexed_prompt_indices(surviving_items)
            .last()
            .copied();
        self.prune_history();
    }
}

pub fn completion_to_notice_entry(
    task_id: &str,
    complete: &TaskCompleteEvent,
) -> BackgroundTaskNoticeEntry {
    let snap = &complete.snapshot;
    let (status, exit_code, signal) = match snap.termination {
        Some(TerminationReason::Exited(code)) => {
            if code == 0 {
                (BackgroundTaskNoticeStatus::Completed, Some(code), None)
            } else {
                (BackgroundTaskNoticeStatus::Failed, Some(code), None)
            }
        }
        Some(TerminationReason::Signaled(sig)) => {
            (BackgroundTaskNoticeStatus::Failed, None, Some(sig))
        }
        Some(TerminationReason::TimedOut) => (BackgroundTaskNoticeStatus::TimedOut, None, None),
        Some(TerminationReason::UserStopped) => {
            (BackgroundTaskNoticeStatus::StoppedByUser, None, None)
        }
        Some(TerminationReason::ModelStopped) => {
            (BackgroundTaskNoticeStatus::StoppedByModel, None, None)
        }
        Some(TerminationReason::SessionClosed) => {
            (BackgroundTaskNoticeStatus::SessionClosed, None, None)
        }
        Some(TerminationReason::InterruptedOnRestart) => {
            (BackgroundTaskNoticeStatus::InterruptedOnRestart, None, None)
        }
        Some(TerminationReason::WaitError(_)) | Some(TerminationReason::Unknown) | None => {
            (BackgroundTaskNoticeStatus::Unknown, None, None)
        }
    };
    let duration_ms = snap
        .finished_at_ms
        .unwrap_or(snap.started_at_ms)
        .saturating_sub(snap.started_at_ms);
    let label = snap
        .description
        .clone()
        .unwrap_or_else(|| snap.command.clone());
    let mut notes = Vec::new();
    if snap.output_drain_incomplete {
        notes.push("output drain incomplete".to_string());
    }
    match &snap.log_availability {
        LogAvailability::Unavailable => notes.push("log unavailable".to_string()),
        LogAvailability::Incomplete(reason) => notes.push(format!("log incomplete: {reason}")),
        LogAvailability::Evicted => notes.push("log evicted".to_string()),
        LogAvailability::Available => {}
    }
    let output_note = (!notes.is_empty()).then(|| notes.join("; "));

    BackgroundTaskNoticeEntry {
        task_id: task_id.to_string(),
        status,
        exit_code,
        signal,
        duration_ms: Some(duration_ms),
        label,
        output_note,
        cleanup_unconfirmed: snap.cleanup_unconfirmed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tools::{TaskPhase, TaskRecordSnapshot, TaskRegistry};

    #[test]
    fn delivered_history_is_bounded_without_dropping_pending_tasks() {
        let mut coordinator = SessionTaskCoordinator::new();
        let registry = TaskRegistry::new();
        let limit = tools::task_logs::MAX_DELIVERED_HISTORY;
        let mut history = (0..=limit)
            .map(|i| dummy_snapshot(&format!("t{i}"), TerminationReason::Exited(0)))
            .collect::<Vec<_>>();
        let mut pending = dummy_snapshot("pending", TerminationReason::InterruptedOnRestart);
        pending.needs_model_delivery = true;
        history.insert(0, pending);
        coordinator.restore_from_history(&history, &[], &registry);
        assert_eq!(coordinator.task_order.len(), limit + 1);
        assert_eq!(coordinator.tasks.len(), limit + 1);
        assert!(coordinator.get_task("t0").is_none());
        assert!(matches!(
            coordinator.get_task("pending").unwrap().delivery,
            DeliveryState::Pending
        ));
    }

    fn dummy_snapshot(id: &str, termination: TerminationReason) -> TaskRecordSnapshot {
        TaskRecordSnapshot {
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: id.to_string(),
            command: "echo test".to_string(),
            description: Some(format!("task {id}")),
            cwd: None,
            owner_session_id: None,
            owner_agent_path: None,
            tool_call_id: None,
            started_at_ms: 1000,
            finished_at_ms: Some(1500),
            phase: TaskPhase::Terminal,
            termination: Some(termination),
            cleanup_unconfirmed: false,
            output_drain_incomplete: false,
            log_availability: LogAvailability::Available,
            output_bytes: 42,
            tail_preview: "test\n".to_string(),
            needs_model_delivery: false,
            origin_branch_active: true,
        }
    }

    #[test]
    fn retry_delivery_id_never_includes_newly_completed_task() {
        let mut c = SessionTaskCoordinator::new();
        c.on_task_completed(TaskCompleteEvent {
            id: "a".into(),
            snapshot: dummy_snapshot("a", TerminationReason::Exited(0)),
        });
        let (first, ids) = c.reserve_next_batch(16, 16384).unwrap();
        c.rollback_reservation(&ids, &first.delivery_id);
        c.on_task_completed(TaskCompleteEvent {
            id: "b".into(),
            snapshot: dummy_snapshot("b", TerminationReason::Exited(0)),
        });
        let (retry, ids) = c.reserve_next_batch(16, 16384).unwrap();
        assert_eq!(retry.delivery_id, first.delivery_id);
        assert_eq!(ids, vec!["a"]);
        assert_eq!(retry.remaining_pending, 1);
    }

    #[test]
    fn restored_pending_and_notice_proof_survive_rewind() {
        let store = std::sync::Arc::new(tools::TaskLogStore::in_memory(
            tools::TaskLogConfig::default(),
        ));
        let mut pending = dummy_snapshot("pending", TerminationReason::Exited(0));
        pending.needs_model_delivery = true;
        pending.tool_call_id = Some("bash-pending".into());
        let mut delivered = dummy_snapshot("delivered", TerminationReason::Exited(0));
        delivered.tool_call_id = Some("bash-delivered".into());
        store.register_task("pending", Some(pending.clone()));
        store.register_task("delivered", Some(delivered.clone()));
        let registry = TaskRegistry::new().with_log_store(store);
        let assistant = protocol::ConversationItem::Assistant(protocol::AssistantItem {
            content: String::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
            tool_calls: vec![
                protocol::ToolCall {
                    id: "bash-pending".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                },
                protocol::ToolCall {
                    id: "bash-delivered".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                },
            ],
        });
        let notice =
            protocol::ConversationItem::BackgroundTaskNotice(protocol::BackgroundTaskNoticeItem {
                notice_seq: 42,
                delivery_id: "delivery".into(),
                entries: vec![completion_to_notice_entry(
                    "delivered",
                    &TaskCompleteEvent {
                        id: "delivered".into(),
                        snapshot: delivered.clone(),
                    },
                )],
                remaining_pending: 0,
                summary: "done".into(),
            });
        let before = vec![
            protocol::ConversationItem::indexed_user("first", 1),
            assistant,
        ];
        let mut history = before.clone();
        history.push(protocol::ConversationItem::indexed_user("second", 2));
        history.push(notice);
        let mut c = SessionTaskCoordinator::new();
        c.restore_from_history(&[pending, delivered], &history, &registry);
        assert_eq!(c.pending_count(), 1);
        assert!(!c.has_pending_for_wake());
        c.on_rewind_committed(2, &before, &registry);
        assert_eq!(c.pending_count(), 2);
        assert_eq!(
            c.get_task("delivered").unwrap().started_turn_prompt_index,
            Some(1)
        );
    }

    #[test]
    fn synthetic_wake_writes_background_task_notice_with_no_user_item_or_prompt_index() {
        let registry = TaskRegistry::new();
        let mut coordinator = SessionTaskCoordinator::new();
        coordinator.set_last_committed_prompt_index(Some(2));

        coordinator.on_task_started(
            TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: "b-1".into(),
                command: "echo wake".into(),
                description: None,
                cwd: None,
                started_at_ms: 1000,
                tool_call_id: Some("call-bash-1".into()),
                owner_session_id: Some("sess-1".into()),
            },
            Some(2),
            false,
        );

        coordinator.on_task_completed(TaskCompleteEvent {
            id: "b-1".into(),
            snapshot: dummy_snapshot("b-1", TerminationReason::Exited(0)),
        });

        assert!(coordinator.has_pending_for_wake());
        let (draft, task_ids) = coordinator
            .reserve_next_batch(16, 16384)
            .expect("must reserve next batch");
        assert_eq!(task_ids, vec!["b-1"]);
        assert_eq!(draft.entries.len(), 1);
        assert_eq!(draft.remaining_pending, 0);

        // Verify state is Reserved
        assert!(matches!(
            coordinator.get_task("b-1").unwrap().delivery,
            DeliveryState::Reserved { .. }
        ));

        // Commit delivery with anchor
        coordinator.commit_batch_delivered(
            &task_ids,
            &draft.delivery_id,
            100,
            coordinator.last_committed_prompt_index(),
            &registry,
        );

        assert!(!coordinator.has_pending_for_wake());
        let task = coordinator.get_task("b-1").unwrap();
        assert_eq!(
            task.delivery,
            DeliveryState::Delivered {
                proof: DeliveryProof {
                    prompt_index: Some(2),
                    kind: DeliveryProofKind::NoticeSeq(100),
                }
            }
        );
    }

    #[test]
    fn model_busy_defers_wake_and_real_user_prompt_preempts_with_batch_injection() {
        let registry = TaskRegistry::new();
        let mut coordinator = SessionTaskCoordinator::new();
        coordinator.set_last_committed_prompt_index(Some(5));

        // 2 tasks start and complete
        coordinator.on_task_started(
            TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: "b-1".into(),
                command: "echo 1".into(),
                description: None,
                cwd: None,
                started_at_ms: 1000,
                tool_call_id: Some("call-1".into()),
                owner_session_id: None,
            },
            Some(5),
            false,
        );
        coordinator.on_task_started(
            TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: "b-2".into(),
                command: "echo 2".into(),
                description: None,
                cwd: None,
                started_at_ms: 1010,
                tool_call_id: Some("call-1".into()),
                owner_session_id: None,
            },
            Some(5),
            false,
        );

        coordinator.on_task_completed(TaskCompleteEvent {
            id: "b-1".into(),
            snapshot: dummy_snapshot("b-1", TerminationReason::Exited(0)),
        });
        coordinator.on_task_completed(TaskCompleteEvent {
            id: "b-2".into(),
            snapshot: dummy_snapshot("b-2", TerminationReason::Exited(0)),
        });

        assert_eq!(coordinator.pending_count(), 2);
        assert!(coordinator.has_pending_delivery());

        // Real user prompt arrives: flushes batch
        let (draft, task_ids) = coordinator
            .reserve_next_batch(16, 16384)
            .expect("must reserve both");
        assert_eq!(task_ids, vec!["b-1", "b-2"]);
        assert_eq!(draft.remaining_pending, 0);

        // Commit delivered
        coordinator.commit_batch_delivered(&task_ids, &draft.delivery_id, 101, Some(6), &registry);
        assert_eq!(coordinator.pending_count(), 0);
        assert_eq!(coordinator.delivered_count(), 2);
        assert!(!coordinator.has_pending_for_wake());
    }

    #[test]
    fn batch_overflow_marks_only_included_subset_delivered_and_keeps_remainder_pending() {
        let registry = TaskRegistry::new();
        let mut coordinator = SessionTaskCoordinator::new();

        for i in 1..=5 {
            let id = format!("b-{i}");
            coordinator.on_task_started(
                TaskStartEvent {
                    origin: tools::TaskOrigin::Background,
                    detached: false,
                    id: id.clone(),
                    command: format!("echo {i}"),
                    description: None,
                    cwd: None,
                    started_at_ms: 1000 + i as u64,
                    tool_call_id: None,
                    owner_session_id: None,
                },
                Some(1),
                false,
            );
            coordinator.on_task_completed(TaskCompleteEvent {
                id: id.clone(),
                snapshot: dummy_snapshot(&id, TerminationReason::Exited(0)),
            });
        }

        assert_eq!(coordinator.pending_count(), 5);

        // Budget max_entries = 2
        let (draft1, task_ids1) = coordinator
            .reserve_next_batch(2, 64 * 1024)
            .expect("batch 1");
        assert_eq!(task_ids1, vec!["b-1", "b-2"]);
        assert_eq!(draft1.remaining_pending, 3);
        assert_eq!(draft1.entries.len(), 2);

        // Commit batch 1
        coordinator.commit_batch_delivered(&task_ids1, &draft1.delivery_id, 10, Some(1), &registry);

        // ONLY b-1 and b-2 are delivered, b-3..b-5 are pending
        assert_eq!(coordinator.delivered_count(), 2);
        assert_eq!(coordinator.pending_count(), 3);
        assert!(matches!(
            coordinator.get_task("b-1").unwrap().delivery,
            DeliveryState::Delivered { .. }
        ));
        assert!(matches!(
            coordinator.get_task("b-3").unwrap().delivery,
            DeliveryState::Pending
        ));

        // Batch 2
        let (draft2, task_ids2) = coordinator
            .reserve_next_batch(2, 64 * 1024)
            .expect("batch 2");
        assert_eq!(task_ids2, vec!["b-3", "b-4"]);
        assert_eq!(draft2.remaining_pending, 1);
        coordinator.commit_batch_delivered(&task_ids2, &draft2.delivery_id, 11, Some(1), &registry);
        assert_eq!(coordinator.delivered_count(), 4);
        assert_eq!(coordinator.pending_count(), 1);

        // Batch 3
        let (draft3, task_ids3) = coordinator
            .reserve_next_batch(2, 64 * 1024)
            .expect("batch 3");
        assert_eq!(task_ids3, vec!["b-5"]);
        assert_eq!(draft3.remaining_pending, 0);
        coordinator.commit_batch_delivered(&task_ids3, &draft3.delivery_id, 12, Some(1), &registry);
        assert_eq!(coordinator.delivered_count(), 5);
        assert_eq!(coordinator.pending_count(), 0);
    }

    #[test]
    fn terminal_get_task_output_or_kill_task_dedupes_only_after_tool_result_persists_and_cancel_suppresses_auto_wake(
    ) {
        let registry = TaskRegistry::new();
        let mut coordinator = SessionTaskCoordinator::new();

        coordinator.on_task_started(
            TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: "b-1".into(),
                command: "echo test".into(),
                description: None,
                cwd: None,
                started_at_ms: 1000,
                tool_call_id: None,
                owner_session_id: None,
            },
            Some(1),
            false,
        );
        coordinator.on_task_completed(TaskCompleteEvent {
            id: "b-1".into(),
            snapshot: dummy_snapshot("b-1", TerminationReason::Exited(0)),
        });

        // 1. Still-running -> remains Pending
        assert_eq!(
            coordinator.get_task("b-1").unwrap().delivery,
            DeliveryState::Pending
        );

        // 2. Simulated persistence failure (no commit) -> remains Pending
        assert_eq!(
            coordinator.get_task("b-1").unwrap().delivery,
            DeliveryState::Pending
        );

        // 3. Persist slots commits ToolResult -> marks Delivered
        coordinator.on_terminal_tool_result_persisted(
            &["b-1".into()],
            "call-gto-1",
            Some(1),
            &registry,
        );
        let task = coordinator.get_task("b-1").unwrap();
        assert_eq!(
            task.delivery,
            DeliveryState::Delivered {
                proof: DeliveryProof {
                    prompt_index: Some(1),
                    kind: DeliveryProofKind::ToolResultCallId("call-gto-1".into()),
                }
            }
        );
        assert!(!coordinator.has_pending_for_wake());

        // 4. Cancel suppresses auto wake
        coordinator.set_auto_wake_suppressed(true);
        assert!(coordinator.auto_wake_suppressed());

        coordinator.on_task_started(
            TaskStartEvent {
                origin: tools::TaskOrigin::Background,
                detached: false,
                id: "b-2".into(),
                command: "echo 2".into(),
                description: None,
                cwd: None,
                started_at_ms: 2000,
                tool_call_id: None,
                owner_session_id: None,
            },
            Some(1),
            false,
        );
        coordinator.on_task_completed(TaskCompleteEvent {
            id: "b-2".into(),
            snapshot: dummy_snapshot("b-2", TerminationReason::Exited(0)),
        });

        // Still pending, but does NOT wake model because auto wake is suppressed
        assert_eq!(coordinator.pending_count(), 1);
        assert!(!coordinator.has_pending_for_wake());

        // Next real user prompt clears suppression
        coordinator.set_auto_wake_suppressed(false);
        assert!(!coordinator.auto_wake_suppressed());
        assert!(coordinator.has_pending_for_wake());
    }

    #[test]
    fn interrupted_on_restart_and_compacted_restored_tasks_do_not_requeue_on_rewind() {
        let store = std::sync::Arc::new(tools::TaskLogStore::in_memory(
            tools::TaskLogConfig::default(),
        ));
        let mut interrupted =
            dummy_snapshot("interrupted", TerminationReason::InterruptedOnRestart);
        interrupted.tool_call_id = Some("bash-interrupted".into());
        let mut compacted = dummy_snapshot("compacted", TerminationReason::Exited(0));
        compacted.tool_call_id = Some("bash-compacted".into());
        let mut noticed = dummy_snapshot("noticed", TerminationReason::Exited(0));
        noticed.tool_call_id = Some("bash-noticed".into());

        store.register_task("interrupted", Some(interrupted.clone()));
        store.register_task("compacted", Some(compacted.clone()));
        store.register_task("noticed", Some(noticed.clone()));
        let registry = TaskRegistry::new().with_log_store(store);

        let assistant = protocol::ConversationItem::Assistant(protocol::AssistantItem {
            content: String::new(),
            created_at: None,
            display: None,
            phase: None,
            responses_tool_ids_paired: None,
            tool_calls: vec![
                protocol::ToolCall {
                    id: "bash-interrupted".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                },
                protocol::ToolCall {
                    id: "bash-compacted".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                },
                protocol::ToolCall {
                    id: "bash-noticed".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                },
            ],
        });
        let notice =
            protocol::ConversationItem::BackgroundTaskNotice(protocol::BackgroundTaskNoticeItem {
                notice_seq: 77,
                delivery_id: "delivery-77".into(),
                entries: vec![completion_to_notice_entry(
                    "noticed",
                    &TaskCompleteEvent {
                        id: "noticed".into(),
                        snapshot: noticed.clone(),
                    },
                )],
                remaining_pending: 0,
                summary: "done".into(),
            });
        let before_turn_2 = vec![
            protocol::ConversationItem::indexed_user("first", 1),
            assistant,
        ];
        let mut history = before_turn_2.clone();
        history.push(protocol::ConversationItem::indexed_user("second", 2));
        history.push(notice);

        let mut c = SessionTaskCoordinator::new();
        c.restore_from_history(&[interrupted, compacted, noticed], &history, &registry);
        assert_eq!(c.pending_count(), 0);
        assert_eq!(registry.undelivered_count(), 0);

        c.on_rewind_committed(2, &before_turn_2, &registry);
        assert_eq!(
            c.get_task("interrupted").unwrap().delivery,
            DeliveryState::Delivered {
                proof: DeliveryProof {
                    prompt_index: None,
                    kind: DeliveryProofKind::RestoredSettled,
                },
            }
        );
        assert_eq!(
            c.get_task("compacted").unwrap().delivery,
            DeliveryState::Delivered {
                proof: DeliveryProof {
                    prompt_index: None,
                    kind: DeliveryProofKind::RestoredSettled,
                },
            }
        );
        assert_eq!(
            c.get_task("noticed").unwrap().delivery,
            DeliveryState::Pending
        );
        assert_eq!(c.pending_count(), 1);
        assert_eq!(registry.undelivered_count(), 1);

        c.on_rewind_committed(1, &[], &registry);
        assert_eq!(
            c.get_task("interrupted").unwrap().delivery,
            DeliveryState::DiscardedBranch
        );
        assert_eq!(
            c.get_task("compacted").unwrap().delivery,
            DeliveryState::DiscardedBranch
        );
        assert_eq!(
            c.get_task("noticed").unwrap().delivery,
            DeliveryState::DiscardedBranch
        );
        assert_eq!(c.pending_count(), 0);
        assert_eq!(registry.undelivered_count(), 0);
    }

    #[test]
    fn restore_from_history_recognizes_bridged_casefolded_and_empty_id_task_observation_and_rejects_mcp(
    ) {
        let store = std::sync::Arc::new(tools::TaskLogStore::in_memory(
            tools::TaskLogConfig::default(),
        ));
        let id_bridged = "t-bridged".to_string();
        let mut snap_bridged = dummy_snapshot(&id_bridged, TerminationReason::Exited(0));
        snap_bridged.needs_model_delivery = true;
        let id_mcp = "t-mcp".to_string();
        let mut snap_mcp = dummy_snapshot(&id_mcp, TerminationReason::Exited(0));
        snap_mcp.needs_model_delivery = true;
        store.register_task(&id_bridged, Some(snap_bridged.clone()));
        store.register_task(&id_mcp, Some(snap_mcp.clone()));
        let registry = TaskRegistry::new().with_log_store(store);

        let make_task_display = |tid: &str| {
            let mut val = serde_json::to_value(tools::ToolDisplayData::Task(tools::TaskDisplay {
                tasks: vec![tools::TaskItem {
                    id: tid.to_string(),
                    status: tools::ToolDisplayStatus::Completed { exit_code: Some(0) },
                    output: String::new(),
                    output_truncated: false,
                }],
            }))
            .unwrap();
            val["executed_tool"] = serde_json::json!({
                "version": 1,
                "name": "get_task_output",
                "origin": "builtin",
                "bridged": true
            });
            val
        };

        let history = vec![
            protocol::ConversationItem::indexed_user("check", 1),
            protocol::ConversationItem::assistant(
                "",
                vec![
                    protocol::ToolCall {
                        id: String::new(),
                        name: "tool_call".into(),
                        arguments: serde_json::json!({
                            "name": "GET_TASK_OUTPUT",
                            "arguments": {"task_id": id_bridged}
                        })
                        .to_string(),
                    },
                    protocol::ToolCall {
                        id: String::new(),
                        name: "bash".into(),
                        arguments: r#"{"command":"echo sibling"}"#.into(),
                    },
                    protocol::ToolCall {
                        id: "mcp-1".into(),
                        name: "tool_call".into(),
                        arguments: serde_json::json!({
                            "name": "mcp__get_task_output",
                            "arguments": {"task_id": id_mcp}
                        })
                        .to_string(),
                    },
                ],
            ),
            protocol::ConversationItem::ToolResult(protocol::ToolResultItem {
                tool_call_id: String::new(),
                content: format!("=== {id_bridged} ==="),
                images: vec![],
                ok: Some(true),
                outcome: Some(protocol::InvocationOutcome::Succeeded),
                display: Some(make_task_display(&id_bridged)),
                control: None,
            }),
            protocol::ConversationItem::ToolResult(protocol::ToolResultItem {
                tool_call_id: String::new(),
                content: "sibling".into(),
                images: vec![],
                ok: Some(true),
                outcome: Some(protocol::InvocationOutcome::Succeeded),
                display: None,
                control: None,
            }),
            protocol::ConversationItem::ToolResult(protocol::ToolResultItem {
                tool_call_id: "mcp-1".into(),
                content: format!("=== {id_mcp} ==="),
                images: vec![],
                ok: Some(true),
                outcome: Some(protocol::InvocationOutcome::Succeeded),
                display: Some(serde_json::json!({
                    "type": "mcp",
                    "data": {
                        "version": tools::TOOL_DISPLAY_VERSION,
                        "server": "mcp",
                        "tool": "get_task_output",
                        "arguments_preview": "{}",
                        "arguments_truncated": false,
                        "result_preview": "ok",
                        "result_truncated": false,
                        "result_unknown": false
                    },
                    "executed_tool": {
                        "version": 1,
                        "name": "mcp__get_task_output",
                        "origin": "mcp",
                        "bridged": true
                    }
                })),
                control: None,
            }),
        ];

        let mut c = SessionTaskCoordinator::new();
        c.restore_from_history(&[snap_bridged, snap_mcp], &history, &registry);
        assert!(matches!(
            c.get_task(&id_bridged).unwrap().delivery,
            DeliveryState::Delivered { .. }
        ));
        assert_eq!(
            c.get_task(&id_mcp).unwrap().delivery,
            DeliveryState::Pending
        );
    }
}

#[cfg(test)]
mod notice_budget_regression {
    use super::*;
    #[test]
    fn oversized_label_is_truncated_to_serialized_budget() {
        let registry = TaskRegistry::new();
        let id = registry.insert_test_task(
            &"中\\\"".repeat(10000),
            std::sync::Arc::new(std::sync::Mutex::new(String::new())),
            tools::TaskStatus::Running,
        );
        let start = TaskStartEvent {
            origin: tools::TaskOrigin::Background,
            detached: false,
            id: id.clone(),
            command: "cmd".into(),
            description: None,
            cwd: None,
            started_at_ms: 0,
            tool_call_id: None,
            owner_session_id: None,
        };
        let snapshot = registry
            .commit_terminal(&id, TerminationReason::Exited(0), false, false, None)
            .unwrap();
        let mut coordinator = SessionTaskCoordinator::new();
        coordinator.on_task_started(start, Some(1), false);
        coordinator.on_task_completed(TaskCompleteEvent { id, snapshot });
        let (draft, _) = coordinator
            .reserve_next_batch(16, DEFAULT_MAX_NOTICE_BYTES)
            .unwrap();
        assert!(serde_json::to_vec(&draft).unwrap().len() <= DEFAULT_MAX_NOTICE_BYTES);
        assert!(draft.entries[0].label.ends_with('…'));
    }
}
