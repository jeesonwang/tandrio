use std::collections::HashMap;

use protocol::{BackgroundTaskNoticeDraft, BackgroundTaskNoticeEntry, BackgroundTaskNoticeStatus};
use tools::{LogAvailability, TaskCompleteEvent, TaskRegistry, TaskStartEvent, TerminationReason};

pub(super) const NOTICE_SEQ_BYTES: usize = r#","notice_seq":18446744073709551615"#.len();
pub const DEFAULT_MAX_NOTICE_ENTRIES: usize = 16;
pub const DEFAULT_MAX_NOTICE_BYTES: usize = 16 * 1024;

pub use tools::{DeliverySource, TerminalDelivery};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryState {
    Pending,
    Reserved { delivery_id: String },
    Delivered { receipt: TerminalDelivery },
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
    pub delivery_exhausted: bool,
    pub failed_delivery_id: Option<String>,
}

type DeliveryVersion = (bool, DeliveryState, bool);
#[derive(Clone)]
pub(super) struct CheckVersion {
    branch: u64,
    rows: Vec<(String, bool, Option<DeliveryVersion>)>,
}

pub struct SessionTaskCoordinator {
    owner_session_id: Option<String>,
    branch: u64,
    deferred: Option<Vec<DeferredEvent>>,
    quarantined: std::collections::HashSet<String>,
    // A verified, log-only failure can be acknowledged as unverified. It
    // never becomes a confirmed termination or a successful tool result.
    recovered_failures: std::collections::HashSet<String>,
    history_registry: Option<TaskRegistry>,
    settled: tokio::sync::watch::Sender<()>,
    tasks: HashMap<String, SessionTaskRecord>,
    task_order: Vec<String>,
    last_committed_prompt_index: Option<u64>,
    auto_wake_suppressed: bool,
}

enum DeferredEvent {
    Started(TaskStartEvent, Option<u64>, bool),
    Completed(Box<TaskCompleteEvent>),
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

fn validated_tool_deliveries(
    result: &protocol::ToolResultItem,
    rows: &serde_json::Value,
    matches_task: impl Fn(&tools::TaskObservation) -> bool,
) -> Vec<TerminalDelivery> {
    let Some(meta) = tools::parse_executed_tool_metadata(result.display.as_ref()) else {
        return vec![];
    };
    if meta.origin != tools::ExecutedToolOrigin::Builtin {
        return vec![];
    }
    let Some(observations) = result
        .display
        .as_ref()
        .and_then(|d| d.get("task_observations"))
        .and_then(|v| serde_json::from_value::<Vec<tools::TaskObservation>>(v.clone()).ok())
    else {
        return vec![];
    };
    let mut proofs =
        serde_json::from_value::<Vec<TerminalDelivery>>(rows.clone()).unwrap_or_default();
    proofs.retain(|proof| {
        let DeliverySource::Builtin {
            operation,
            bridged,
            batch_id,
            assistant_offset,
            raw_index,
            tool_call_id,
            result_id,
        } = &proof.kind
        else {
            return false;
        };
        let name = match operation {
            tools::TaskOperation::GetTaskOutput => "get_task_output",
            tools::TaskOperation::KillTask => "kill_task",
        };
        meta.name == name
            && meta.bridged == *bridged
            && !batch_id.is_empty()
            && !result_id.is_empty()
            && tool_call_id == &result.tool_call_id
            && observations.iter().any(|o| {
                o.task_id == proof.task_id
                    && o.operation == *operation
                    && o.bridged == *bridged
                    && o.tool_call_id.as_ref() == Some(tool_call_id)
                    && matches_task(o)
                    && o.batch_id.as_ref().is_none_or(|id| {
                        id == batch_id
                            && o.assistant_offset == Some(*assistant_offset)
                            && o.raw_index == Some(*raw_index)
                    })
                    && o.visible_proof.as_ref().is_some_and(|v| {
                        !v.line.is_empty()
                            && result
                                .content
                                .get(v.offset..v.offset.saturating_add(v.line.len()))
                                == Some(v.line.as_str())
                    })
            })
    });
    proofs
}

fn legacy_launch(
    result: &protocol::ToolResultItem,
    call: Option<&protocol::ToolCall>,
) -> Option<(String, String)> {
    let meta = tools::parse_executed_tool_metadata(result.display.as_ref())?;
    let display = chat::usage::background_launch(result)?;
    let call = call?;
    let args: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
    let args = if meta.bridged
        && call.name == "tool_call"
        && args["name"].as_str()?.eq_ignore_ascii_case("bash")
    {
        &args["arguments"]
    } else if !meta.bridged && call.name == "bash" {
        &args
    } else {
        return None;
    };
    args["block_until_ms"].as_u64()?;
    let id = display.task_id?;
    if args["command"].as_str()? != display.command {
        return None;
    }
    Some((id, display.command))
}

impl SessionTaskCoordinator {
    pub(super) fn stall_branch(&self) -> u64 {
        self.branch
    }

    pub fn new() -> Self {
        Self {
            owner_session_id: None,
            branch: 0,
            deferred: None,
            quarantined: Default::default(),
            recovered_failures: Default::default(),
            history_registry: None,
            settled: tokio::sync::watch::channel(()).0,
            tasks: HashMap::new(),
            task_order: Vec::new(),
            last_committed_prompt_index: None,
            auto_wake_suppressed: false,
        }
    }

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
                (!self.quarantined.contains(id)
                    && matches!(
                        record.delivery,
                        DeliveryState::Delivered { .. } | DeliveryState::DiscardedBranch
                    ))
                .then_some((completion.snapshot.finished_at_ms, id))
            })
            .collect();
        let excess = settled.len().saturating_sub(limit);
        if excess == 0 {
            return;
        }
        // The log prunes by finish time, memory by completion sequence, and
        // waiters can pin either. Keep validated proofs for their entire union.
        // Only history absent from both stores can be trimmed to the limit.
        if let Some(registry) = &self.history_registry {
            let retained: std::collections::HashSet<_> = registry.known_ids().into_iter().collect();
            settled.retain(|(_, id)| !retained.contains(*id));
        }
        settled.sort_by_key(|(finished, _)| *finished);
        for (_, id) in settled.into_iter().take(excess) {
            self.tasks.remove(id);
            self.recovered_failures.remove(id);
        }
        self.task_order.retain(|id| self.tasks.contains_key(id));
    }

    /// Restore task ownership and terminal receipts from durable records and
    /// conversation history without initiating a synthetic wake on startup.
    pub fn restore_from_history(
        &mut self,
        snapshots: &[tools::TaskRecordSnapshot],
        items: &[protocol::ConversationItem],
        registry: &TaskRegistry,
    ) {
        self.restore_with_view(snapshots, items, registry, &Default::default());
    }

    pub(super) fn restore_with_view(
        &mut self,
        snapshots: &[tools::TaskRecordSnapshot],
        items: &[protocol::ConversationItem],
        registry: &TaskRegistry,
        view: &chat::usage::TaskBranch,
    ) {
        self.branch = view.branch_id;
        self.history_registry = Some(registry.clone());
        self.owner_session_id = registry.owner_session_id();
        let records: HashMap<_, _> = snapshots.iter().map(|s| (s.id.as_str(), s)).collect();
        let mut launches = std::collections::HashSet::new();
        let mut evictable = std::collections::HashSet::new();
        let mut prompt_index = None;
        let mut call_turns = HashMap::new();
        let mut synthetic_calls = HashMap::new();
        let mut calls: HashMap<&str, std::collections::VecDeque<&protocol::ToolCall>> =
            HashMap::new();
        let mut saw_result = false;
        let mut proofs: HashMap<String, TerminalDelivery> = HashMap::new();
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
                        calls.entry(call.id.as_str()).or_default().push_back(call);
                        if !matches!(call.name.as_str(), "bash" | "tool_call") {
                            continue;
                        }
                        call_turns.insert(call.id.clone(), prompt_index);
                        synthetic_calls.insert(call.id.clone(), synthetic_wake);
                    }
                }
                protocol::ConversationItem::BackendToolCall(call) => {
                    call_turns.insert(call.id.clone(), prompt_index);
                    synthetic_calls.insert(call.id.clone(), synthetic_wake);
                }
                protocol::ConversationItem::BackgroundTaskNotice(notice) => {
                    synthetic_wake = true;
                    for entry in &notice.entries {
                        let Some(snap) = records.get(entry.task_id.as_str()) else {
                            continue;
                        };
                        let expected = completion_to_notice_entry(
                            &snap.id,
                            &TaskCompleteEvent {
                                id: snap.id.clone(),
                                snapshot: (*snap).clone(),
                            },
                        );
                        if snap.owner_session_id != self.owner_session_id
                            || notice.notice_seq == 0
                            || notice.delivery_id.is_empty()
                            || entry.status != expected.status
                            || entry.exit_code != expected.exit_code
                            || entry.signal != expected.signal
                            || entry.cleanup_unconfirmed != snap.cleanup_unconfirmed
                            || entry
                                .output_note
                                .as_deref()
                                .is_some_and(|note| note.starts_with("output drain incomplete"))
                                != snap.output_drain_incomplete
                        {
                            continue;
                        }
                        proofs.entry(entry.task_id.clone()).or_insert_with(|| {
                            self.receipt(
                                &entry.task_id,
                                prompt_index,
                                DeliverySource::Notice {
                                    delivery_id: notice.delivery_id.clone(),
                                    notice_seq: notice.notice_seq,
                                },
                            )
                        });
                    }
                }
                protocol::ConversationItem::ToolResult(result) => {
                    saw_result = true;
                    let matched_call = calls
                        .get_mut(result.tool_call_id.as_str())
                        .and_then(|queue| queue.pop_front());
                    if let Some((id, command)) = legacy_launch(result, matched_call) {
                        launches.insert((id, result.tool_call_id.clone(), command));
                    }
                    if let Some(rows) = result.display.as_ref().and_then(|d| d.get("task_delivery"))
                    {
                        for proof in validated_tool_deliveries(result, rows, |o| {
                            records
                                .get(o.task_id.as_str())
                                .is_some_and(|snap| snap.matches_terminal_row(o))
                        }) {
                            if proof.owner_session_id == self.owner_session_id
                                && proof.branch <= self.branch
                            {
                                proofs.entry(proof.task_id.clone()).or_insert(proof);
                            }
                        }
                        continue;
                    }
                    if !matched_call.is_some_and(is_task_observation_call) {
                        continue;
                    }
                    let Some((id, code)) = chat::usage::legacy_task_exit(result) else {
                        continue;
                    };
                    if records.get(id.as_str()).is_some_and(|snap| {
                        snap.termination == Some(TerminationReason::Exited(code))
                            && !snap.cleanup_unconfirmed
                    }) {
                        proofs.entry(id.clone()).or_insert_with(|| {
                            self.receipt(
                                &id,
                                prompt_index,
                                DeliverySource::ToolResultCallId(result.tool_call_id.clone()),
                            )
                        });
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
            if snap.origin == tools::TaskOrigin::CleanupOnly {
                registry.release_undelivered_slot(&snap.id);
                evictable.insert(snap.id.clone());
                continue;
            }
            let discarded = view.discarded_tasks.contains(&snap.id);
            let same_owner = snap.owner_session_id == self.owner_session_id;
            let verified_launch = same_owner
                && snap.owner_session_id.is_some()
                && snap.tool_call_id.as_ref().is_some_and(|call| {
                    launches.contains(&(snap.id.clone(), call.clone(), snap.command.clone()))
                });
            let verified_legacy = snap.origin == tools::TaskOrigin::Unknown && verified_launch;
            let known_call = snap
                .tool_call_id
                .as_ref()
                .is_some_and(|id| !id.is_empty() && call_turns.contains_key(id));
            let transferred = registry
                .log_store()
                .is_some_and(|store| store.has_transfer(snap));
            let registered = snap.origin == tools::TaskOrigin::Background
                && (known_call
                    || verified_launch
                    || transferred
                    || self.owner_session_id.is_none());
            if !same_owner
                || (!discarded && (!snap.origin_branch_active || !(registered || verified_legacy)))
            {
                tracing::warn!(task_id=%snap.id,"unverified background task origin, retaining for inspection only");
                registry.force_reclaim_undelivered_slot(&snap.id);
                self.quarantined.insert(snap.id.clone());
                continue;
            }
            if verified_legacy {
                if let Some(store) = registry.log_store() {
                    store.promote_recovered_background(&snap.id);
                }
            }
            if !discarded
                && self.owner_session_id.is_some()
                && snap.phase == tools::TaskPhase::Terminal
                && snap.confirmed_termination().is_none()
                && registry.is_log_only(&snap.id)
            {
                self.recovered_failures.insert(snap.id.clone());
            }
            let origin_active = !discarded;
            let delivery = if discarded {
                registry.set_origin_branch_active(&snap.id, false);
                registry.release_undelivered_slot(&snap.id);
                evictable.insert(snap.id.clone());
                DeliveryState::DiscardedBranch
            } else if let Some(proof) = proofs.remove(&snap.id).filter(|row| {
                row.owner_session_id
                    .as_ref()
                    .is_some_and(|owner| !owner.is_empty())
                    && self.can_deliver(snap, Some(row))
            }) {
                registry.confirm_delivery(proof.clone());
                evictable.insert(snap.id.clone());
                DeliveryState::Delivered { receipt: proof }
            } else {
                registry.force_reclaim_undelivered_slot(&snap.id);
                DeliveryState::Pending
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
                            snapshot: registry
                                .record_snapshot(&snap.id)
                                .unwrap_or_else(|| snap.clone()),
                        }
                    }),
                    delivery,
                    delivery_exhausted: false,
                    failed_delivery_id: None,
                },
            );
        }
        if let Some(store) = registry.log_store() {
            store.finish_recovery(&evictable);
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
        if let Some(queue) = &mut self.deferred {
            queue.push(DeferredEvent::Started(
                ev,
                current_prompt_index,
                in_synthetic_wake,
            ));
            return;
        }
        if self.quarantined.contains(&ev.id) || ev.origin != tools::TaskOrigin::Background {
            return;
        }
        if self.owner_session_id.is_none() {
            self.owner_session_id = ev.owner_session_id.clone();
        }
        if ev.owner_session_id != self.owner_session_id {
            return;
        }
        if let Some(record) = self.tasks.get_mut(&ev.id) {
            record.origin_bash_call_id = ev.tool_call_id;
            if current_prompt_index.is_some() || record.started_turn_prompt_index.is_none() {
                record.started_turn_prompt_index = current_prompt_index;
            }
            if in_synthetic_wake || !record.started_in_synthetic_wake {
                record.started_in_synthetic_wake = in_synthetic_wake;
            }
            // A late start must not undo a reservation, delivery, or branch discard.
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
                    delivery_exhausted: false,
                    failed_delivery_id: None,
                },
            );
        }
    }

    pub fn on_task_completed(&mut self, ev: TaskCompleteEvent) {
        if let Some(queue) = &mut self.deferred {
            queue.push(DeferredEvent::Completed(Box::new(ev)));
            return;
        }
        if self.quarantined.contains(&ev.id) || ev.snapshot.origin != tools::TaskOrigin::Background
        {
            return;
        }
        if self.owner_session_id.is_none() {
            self.owner_session_id = ev.snapshot.owner_session_id.clone();
        }
        if !ev.snapshot.origin_branch_active
            || ev.snapshot.owner_session_id != self.owner_session_id
            || ev.snapshot.id != ev.id
            || ev.snapshot.phase != tools::TaskPhase::Terminal
        {
            return;
        }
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
                    delivery_exhausted: false,
                    failed_delivery_id: None,
                },
            );
        }
        self.prune_history();
    }

    fn receipt(
        &self,
        task_id: &str,
        prompt_index: Option<u64>,
        kind: DeliverySource,
    ) -> TerminalDelivery {
        TerminalDelivery {
            owner_session_id: self.owner_session_id.clone(),
            branch: self.branch,
            task_id: task_id.to_owned(),
            prompt_index,
            kind,
        }
    }

    pub(super) fn tool_deliveries(
        &mut self,
        registry: &TaskRegistry,
        observations: &[tools::TaskObservation],
        prompt_index: Option<u64>,
        batch_id: &str,
        index: usize,
    ) -> Vec<TerminalDelivery> {
        let owner = registry.owner_session_id();
        if self.owner_session_id.is_none() {
            self.owner_session_id = owner.clone();
        }
        if owner != self.owner_session_id {
            return Vec::new();
        }
        let result_id = uuid::Uuid::now_v7().to_string();
        let mut seen = std::collections::HashSet::new();
        observations
            .iter()
            .filter(|o| {
                o.visible_proof.as_ref().is_some_and(|v| !v.line.is_empty())
                    && o.terminal.is_some()
                    && !o.cleanup_unconfirmed
                    && !self.quarantined.contains(&o.task_id)
                    && self.deferred.is_none()
                    && self.tasks.get(&o.task_id).is_none_or(|record| {
                        record.origin_branch_active
                            && !record.delivery_exhausted
                            && matches!(record.delivery, DeliveryState::Pending)
                    })
                    && registry.record_snapshot(&o.task_id).is_some_and(|snap| {
                        snap.owner_session_id == owner
                            && snap.origin_branch_active
                            && snap.matches_terminal_row(o)
                    })
                    && seen.insert(&o.task_id)
            })
            .map(|o| {
                self.receipt(
                    &o.task_id,
                    prompt_index,
                    DeliverySource::Builtin {
                        operation: o.operation,
                        bridged: o.bridged,
                        batch_id: o.batch_id.clone().unwrap_or_else(|| batch_id.to_owned()),
                        assistant_offset: o.assistant_offset.unwrap_or_default(),
                        raw_index: o.raw_index.unwrap_or(index),
                        tool_call_id: o.tool_call_id.clone().unwrap_or_default(),
                        result_id: result_id.clone(),
                    },
                )
            })
            .collect()
    }

    /// Only the first committed row on the active branch owns notice deduplication.
    pub(super) fn record_delivery(
        &mut self,
        proof: TerminalDelivery,
        registry: &TaskRegistry,
    ) -> bool {
        if self.deferred.is_some()
            || self.quarantined.contains(&proof.task_id)
            || proof.owner_session_id != self.owner_session_id
            || proof.owner_session_id != registry.owner_session_id()
            || proof.branch != self.branch
            || proof.task_id.is_empty()
        {
            return false;
        }
        let id = &proof.task_id;
        let current = self.tasks.get(id);
        if current.is_some_and(|r| {
            !r.origin_branch_active
                || matches!(
                    r.delivery,
                    DeliveryState::Delivered { .. } | DeliveryState::DiscardedBranch
                )
        }) {
            return false;
        }
        match &proof.kind {
            DeliverySource::Notice {
                delivery_id,
                notice_seq,
            } => {
                let reserved = current.is_some_and(|r| {
                    matches!(&r.delivery,
                    DeliveryState::Reserved{delivery_id:d} if d==delivery_id)
                });
                if *notice_seq == 0
                    || delivery_id.is_empty()
                    || !reserved
                    || !current
                        .and_then(|r| r.completion.as_ref())
                        .is_some_and(|event| {
                            event.snapshot.id == *id
                                && event.snapshot.owner_session_id == proof.owner_session_id
                                && self.can_deliver(&event.snapshot, Some(&proof))
                        })
                {
                    return false;
                }
            }
            DeliverySource::Builtin {
                batch_id,
                result_id,
                ..
            } if !batch_id.is_empty() && !result_id.is_empty() => {}
            _ => return false,
        }
        self.history_registry = Some(registry.clone());
        registry.confirm_delivery(proof.clone());
        self.install_delivery(proof);
        true
    }

    fn install_delivery(&mut self, proof: TerminalDelivery) {
        if let Some(record) = self.tasks.get_mut(&proof.task_id) {
            record.delivery = DeliveryState::Delivered { receipt: proof };
            record.delivery_exhausted = false;
            record.failed_delivery_id = None;
        } else {
            let id = proof.task_id.clone();
            self.task_order.push(id.clone());
            self.tasks.insert(
                id.clone(),
                SessionTaskRecord {
                    task_id: id,
                    origin_bash_call_id: None,
                    started_turn_prompt_index: proof.prompt_index,
                    started_in_synthetic_wake: false,
                    origin_branch_active: true,
                    completion: None,
                    delivery: DeliveryState::Delivered { receipt: proof },
                    delivery_exhausted: false,
                    failed_delivery_id: None,
                },
            );
        }
        self.settled.send_replace(());
        self.prune_history();
    }

    /// Compatibility for fixtures modelling legacy tool transcripts.
    #[cfg(any(test, feature = "test-support"))]
    pub fn on_terminal_tool_result_persisted(
        &mut self,
        task_ids: &[String],
        tool_call_id: &str,
        prompt_index: Option<u64>,
        registry: &TaskRegistry,
    ) {
        for id in task_ids {
            if self.tasks.get(id).is_none_or(|r| {
                matches!(
                    r.delivery,
                    DeliveryState::Pending | DeliveryState::Reserved { .. }
                )
            }) {
                let receipt = self.receipt(
                    id,
                    prompt_index,
                    DeliverySource::ToolResultCallId(tool_call_id.to_string()),
                );
                registry.confirm_delivery(receipt.clone());
                self.install_delivery(receipt);
            }
        }
    }

    pub fn reserve_next_batch(
        &mut self,
        max_entries: usize,
        max_bytes: usize,
    ) -> Option<(BackgroundTaskNoticeDraft, Vec<String>)> {
        self.reserve_from(&self.pending_tasks(), max_entries, max_bytes, false)
    }

    #[cfg(test)]
    pub(super) fn reserve_wake_batch(
        &mut self,
    ) -> Option<(BackgroundTaskNoticeDraft, Vec<String>)> {
        self.reserve_from(
            &self.pending_tasks(),
            DEFAULT_MAX_NOTICE_ENTRIES,
            DEFAULT_MAX_NOTICE_BYTES,
            true,
        )
    }

    pub(super) fn pending_tasks(&self) -> Vec<String> {
        self.task_order
            .iter()
            .filter(|id| {
                let record = &self.tasks[*id];
                record.origin_branch_active
                    && !record.delivery_exhausted
                    && record
                        .completion
                        .as_ref()
                        .is_some_and(|event| self.can_deliver(&event.snapshot, None))
                    && matches!(
                        record.delivery,
                        DeliveryState::Pending | DeliveryState::Reserved { .. }
                    )
            })
            .cloned()
            .collect()
    }

    pub(super) fn input_tasks(&self) -> Vec<String> {
        let mut ids = self.pending_tasks();
        ids.sort_by_key(|id| {
            self.tasks[id]
                .completion
                .as_ref()
                .is_some_and(|c| c.snapshot.detached)
        });
        ids
    }

    /// Gather the full reservation, including siblings omitted from this query.
    /// Chat verifies the ordered membership before reporting a prior commit.
    pub(super) fn uncertain_notices(
        &self,
        observations: &[tools::TaskObservation],
    ) -> std::collections::BTreeMap<String, Vec<String>> {
        let mut batches = std::collections::BTreeMap::new();
        for observation in observations {
            if let Some(id) = self
                .tasks
                .get(&observation.task_id)
                .and_then(|task| task.failed_delivery_id.as_ref())
            {
                batches.entry(id.clone()).or_insert_with(Vec::new);
            }
        }
        if !batches.is_empty() {
            for id in &self.task_order {
                if let Some(ids) = self.tasks[id]
                    .failed_delivery_id
                    .as_ref()
                    .and_then(|key| batches.get_mut(key))
                {
                    ids.push(id.clone());
                }
            }
        }
        batches
    }

    /// A previous writer may have lost its receipt after the JSONL commit.
    pub(super) fn reconcile_retry(
        &mut self,
        delivery_id: &str,
        task_ids: &[String],
        notice_seq: u64,
        registry: &TaskRegistry,
    ) {
        for id in task_ids {
            let Some(record) = self.tasks.get_mut(id) else {
                continue;
            };
            if record.failed_delivery_id.as_deref() == Some(delivery_id)
                && matches!(record.delivery, DeliveryState::Pending)
            {
                record.delivery = DeliveryState::Reserved {
                    delivery_id: delivery_id.to_owned(),
                };
            }
        }
        self.commit_batch_delivered(
            task_ids,
            delivery_id,
            notice_seq,
            self.last_committed_prompt_index,
            registry,
        );
    }

    pub(super) fn in_flight(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        if self.deferred.is_some() {
            return Some(self.settled.subscribe());
        }
        self.tasks
            .values()
            .any(|r| matches!(r.delivery, DeliveryState::Reserved { .. }))
            .then(|| self.settled.subscribe())
    }

    pub(super) fn reserve_from(
        &mut self,
        fixed: &[String],
        max_entries: usize,
        max_bytes: usize,
        interactive_root: bool,
    ) -> Option<(BackgroundTaskNoticeDraft, Vec<String>)> {
        if self.deferred.is_some() || max_entries == 0 || self.in_flight().is_some() {
            return None;
        }
        let max_entries = max_entries.min(DEFAULT_MAX_NOTICE_ENTRIES);
        // Reserve space for the chat actor's largest serialized notice_seq.
        let max_bytes = max_bytes
            .min(DEFAULT_MAX_NOTICE_BYTES)
            .checked_sub(NOTICE_SEQ_BYTES)?;
        let pending_ids: Vec<_> = fixed
            .iter()
            .filter(|id| {
                self.tasks.get(*id).is_some_and(|r| {
                    r.origin_branch_active
                        && !r.delivery_exhausted
                        && r.completion
                            .as_ref()
                            .is_some_and(|event| self.can_deliver(&event.snapshot, None))
                        && matches!(r.delivery, DeliveryState::Pending)
                })
            })
            .collect();
        let total_pending = pending_ids.len();
        let mut included_ids = Vec::new();
        let mut entries = Vec::new();
        let first = self.tasks.get(*pending_ids.first()?)?;
        let detached = first.completion.as_ref()?.snapshot.detached;
        let reusable_delivery_id = first.failed_delivery_id.clone();
        let retry_size = reusable_delivery_id.as_ref().map(|delivery| {
            self.tasks
                .values()
                .filter(|r| r.failed_delivery_id.as_ref() == Some(delivery))
                .count()
        });

        for id in pending_ids {
            let record = &self.tasks[id];
            if record.failed_delivery_id != reusable_delivery_id {
                if reusable_delivery_id.is_some() {
                    continue;
                }
                break;
            }
            // Only checked turns can retry just the ordinary tasks at finish.
            // Interactive wakes and input flushes share one ordered queue.
            let completion = record.completion.as_ref()?;
            if !interactive_root && completion.snapshot.detached != detached {
                break;
            }
            let mut entry = completion_to_notice_entry(id, completion);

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
                // A retry keeps its members even if later completions add digits
                // to the remainder. Only the emitted draft uses the actual count.
                remaining_pending: tools::MAX_UNDELIVERED_TASKS.max(total_pending),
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
            included_ids.push(id.clone());
        }

        if included_ids.is_empty() || retry_size.is_some_and(|size| size != included_ids.len()) {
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
            let proof = self.receipt(
                id,
                prompt_index,
                DeliverySource::Notice {
                    delivery_id: delivery_id.to_owned(),
                    notice_seq,
                },
            );
            if !self.record_delivery(proof, registry) {
                self.rollback_reservation(std::slice::from_ref(id), delivery_id);
            }
        }
        mirror_deliveries(registry);
    }

    pub fn rollback_reservation(&mut self, batch_ids: &[String], delivery_id: &str) {
        self.settled.send_replace(());
        for id in batch_ids {
            if let Some(record) = self.tasks.get_mut(id) {
                let is_matching_reserved = matches!(
                    &record.delivery,
                    DeliveryState::Reserved { delivery_id: d_id } if d_id == delivery_id
                );
                if is_matching_reserved {
                    record.delivery_exhausted =
                        record.failed_delivery_id.as_deref() == Some(delivery_id);
                    record.delivery = DeliveryState::Pending;
                    record.failed_delivery_id = Some(delivery_id.to_string());
                }
            }
        }
    }

    pub fn has_pending_for_wake(&self) -> bool {
        self.deferred.is_none()
            && !self.auto_wake_suppressed
            && self.tasks.values().any(|t| {
                t.origin_branch_active
                    && !t.delivery_exhausted
                    && t.completion
                        .as_ref()
                        .is_some_and(|event| self.can_deliver(&event.snapshot, None))
                    && matches!(t.delivery, DeliveryState::Pending)
            })
    }

    pub fn has_pending_delivery(&self) -> bool {
        self.tasks.values().any(|t| {
            t.origin_branch_active
                && !t.delivery_exhausted
                && t.completion
                    .as_ref()
                    .is_some_and(|event| self.can_deliver(&event.snapshot, None))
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

    // The registry revision protects immutable task data. Retain only the
    // coordinator fields needed for a cheap, allocation-free commit check.
    pub(super) fn check_version(
        &self,
        owner: Option<&str>,
        records: &[tools::TaskRecordSnapshot],
    ) -> CheckVersion {
        let rows = records
            .iter()
            .filter(|t| {
                t.origin == tools::TaskOrigin::Background
                    && t.origin_branch_active
                    && t.owner_session_id.as_deref() == owner
            })
            .map(|t| {
                let local = self.tasks.get(&t.id);
                (
                    t.id.clone(),
                    self.quarantined.contains(&t.id),
                    local.map(|r| {
                        (
                            r.origin_branch_active,
                            r.delivery.clone(),
                            r.delivery_exhausted,
                        )
                    }),
                )
            })
            .collect();
        CheckVersion {
            branch: self.branch,
            rows,
        }
    }

    pub(super) fn matches_version(&self, version: &CheckVersion) -> bool {
        self.branch == version.branch
            && version.rows.iter().all(|(id, quarantined, row)| {
                self.quarantined.contains(id) == *quarantined
                    && match (row, self.tasks.get(id)) {
                        (None, None) => true,
                        (Some((active, delivery, exhausted)), Some(now)) => {
                            *active == now.origin_branch_active
                                && *delivery == now.delivery
                                && *exhausted == now.delivery_exhausted
                        }
                        _ => false,
                    }
            })
    }

    // Only a host notice can convey an unrecoverable failure. A tool
    // returning AlreadyExited has no knowledge of the old process group.
    fn can_deliver(
        &self,
        task: &tools::TaskRecordSnapshot,
        proof: Option<&TerminalDelivery>,
    ) -> bool {
        task.confirmed_termination().is_some()
            || (task.phase == tools::TaskPhase::Terminal
                && self.recovered_failures.contains(&task.id)
                && proof.is_none_or(|p| matches!(p.kind, DeliverySource::Notice { .. })))
    }

    /// Project one registry cut, including registrations whose events are in flight.
    pub(super) fn check_snapshot(
        &self,
        owner: Option<&str>,
        records: &[tools::TaskRecordSnapshot],
    ) -> super::background_finish::TaskCheckSnapshot {
        let mut snapshot = super::background_finish::TaskCheckSnapshot::default();
        snapshot.branch = self.branch;
        for task in records {
            if task.origin != tools::TaskOrigin::Background
                || !task.origin_branch_active
                || task.owner_session_id.as_deref() != owner
                || self.quarantined.contains(&task.id)
            {
                continue;
            }
            let local = self.tasks.get(&task.id);
            if local.is_some_and(|r| {
                !r.origin_branch_active || r.delivery == DeliveryState::DiscardedBranch
            }) {
                continue;
            }
            let proof = local.and_then(|r| match &r.delivery {
                DeliveryState::Delivered { receipt } => Some(receipt),
                _ => None,
            });
            let valid = proof.is_none_or(|receipt| {
                receipt.task_id == task.id
                    && receipt.owner_session_id == task.owner_session_id
                    && receipt.branch <= self.branch
            });
            snapshot.push(task, local, valid && self.can_deliver(task, proof));
        }
        snapshot
    }

    pub fn get_task(&self, task_id: &str) -> Option<&SessionTaskRecord> {
        self.tasks.get(task_id)
    }

    pub(super) fn quarantined_count(&self) -> usize {
        self.quarantined.len()
    }

    /// Includes failed deliveries. Exhausted rows stay visible but can no
    /// longer be reserved for an automatic retry in this session.
    pub fn pending_count(&self) -> usize {
        self.tasks
            .values()
            .filter(|task| {
                task.origin_branch_active
                    && task.completion.is_some()
                    && matches!(task.delivery, DeliveryState::Pending)
            })
            .count()
    }

    pub(super) fn detached_deliveries(&self) -> Vec<String> {
        self.task_order
            .iter()
            .filter(|id| {
                let task = &self.tasks[*id];
                matches!(task.delivery, DeliveryState::Delivered { .. })
                    && task
                        .completion
                        .as_ref()
                        .is_some_and(|event| event.snapshot.detached)
            })
            .cloned()
            .collect()
    }

    pub fn delivered_count(&self) -> usize {
        self.tasks
            .values()
            .filter(|t| matches!(t.delivery, DeliveryState::Delivered { .. }))
            .count()
    }

    pub(super) fn begin_rewind(&mut self) {
        self.deferred = Some(Vec::new());
    }

    pub(super) fn replay_deferred(&mut self) {
        self.settled.send_replace(());
        for event in self.deferred.take().unwrap_or_default() {
            match event {
                DeferredEvent::Started(ev, index, wake) => self.on_task_started(ev, index, wake),
                DeferredEvent::Completed(ev) => self.on_task_completed(*ev),
            }
        }
    }

    pub fn on_rewind_committed(
        &mut self,
        target_prompt_index: u64,
        surviving_items: &[protocol::ConversationItem],
        registry: &tools::TaskRegistry,
    ) {
        let view = chat::usage::TaskBranch {
            branch_id: self.branch + 1,
            ..Default::default()
        };
        self.commit_rewind_view(target_prompt_index, surviving_items, registry, &view);
    }

    pub(super) fn commit_rewind_view(
        &mut self,
        target_prompt_index: u64,
        surviving_items: &[protocol::ConversationItem],
        registry: &TaskRegistry,
        view: &chat::usage::TaskBranch,
    ) {
        let mut surviving_tool_call_ids = std::collections::HashSet::new();
        self.branch = view.branch_id;
        self.replay_deferred();
        // A start may still be queued in the actor when the registry commits.
        for id in &view.discarded_tasks {
            if !self.tasks.contains_key(id) {
                if let Some(snap) = registry.record_snapshot(id) {
                    self.on_task_started(
                        TaskStartEvent {
                            id: id.clone(),
                            origin: snap.origin,
                            detached: snap.detached,
                            command: snap.command,
                            description: snap.description,
                            cwd: snap.cwd,
                            started_at_ms: snap.started_at_ms,
                            owner_session_id: snap.owner_session_id,
                            tool_call_id: snap.tool_call_id,
                        },
                        None,
                        false,
                    );
                }
            }
        }
        self.settled.send_replace(());
        let mut surviving_notices = std::collections::HashSet::new();
        let mut surviving_results = Vec::new();
        let mut legacy_results = std::collections::HashSet::new();
        let mut surviving_launches = std::collections::HashSet::new();
        for item in surviving_items {
            match item {
                protocol::ConversationItem::Assistant(a) => {
                    surviving_tool_call_ids.extend(a.tool_calls.iter().map(|c| c.id.clone()))
                }
                protocol::ConversationItem::BackendToolCall(call) => {
                    surviving_tool_call_ids.insert(call.id.clone());
                }
                protocol::ConversationItem::ToolResult(result) => {
                    if let Some(id) = chat::usage::background_launch(result).and_then(|d| d.task_id)
                    {
                        surviving_launches.insert(id);
                    }
                    surviving_tool_call_ids.insert(result.tool_call_id.clone());
                    if let Some(rows) = result.display.as_ref().and_then(|d| d.get("task_delivery"))
                    {
                        surviving_results.extend(validated_tool_deliveries(result, rows, |o| {
                            registry
                                .record_snapshot(&o.task_id)
                                .is_some_and(|snap| snap.matches_terminal_row(o))
                        }));
                    } else if let Some((task_id, _)) = chat::usage::legacy_task_exit(result) {
                        // A provider can reuse a call ID for a different task.
                        legacy_results.insert((&result.tool_call_id, task_id));
                    }
                }
                protocol::ConversationItem::BackgroundTaskNotice(notice) => {
                    for e in &notice.entries {
                        surviving_notices.insert((
                            &notice.delivery_id,
                            notice.notice_seq,
                            &e.task_id,
                        ));
                    }
                }
                _ => {}
            }
        }

        // Releasing even one slot can immediately prune both stores. Protect
        // every newly unread task first, regardless of hash iteration order.
        let mut discarded = Vec::new();
        let mut confirmed = Vec::new();
        for record in self.tasks.values_mut() {
            // A transferred service has no receiver-side launch call. Its
            // obligation survives rewind independently of an imported call ID.
            // Discarded tasks and deleted delivery rows still follow
            // the normal branch checks below.
            let retained_call = registry.received_service(&record.task_id)
                || surviving_launches.contains(&record.task_id)
                || record
                    .origin_bash_call_id
                    .as_ref()
                    .is_some_and(|id| !id.is_empty() && surviving_tool_call_ids.contains(id));
            let uncertain = record.origin_branch_active
                && record.started_turn_prompt_index.is_none()
                && !retained_call
                && !view.discarded_tasks.contains(&record.task_id);
            let in_pruned_branch = !record.origin_branch_active
                || view.discarded_tasks.contains(&record.task_id)
                || (!retained_call
                    && (record.started_in_synthetic_wake
                        || record
                            .started_turn_prompt_index
                            .is_none_or(|idx| idx >= target_prompt_index)));
            if uncertain && registry.record_snapshot(&record.task_id).is_some() {
                tracing::warn!(task_id=%record.task_id,"unknown rewind origin; task isolated");
                self.quarantined.insert(record.task_id.clone());
                registry.force_reclaim_undelivered_slot(&record.task_id);
            }
            if self.quarantined.contains(&record.task_id) {
                record.origin_branch_active = false;
                record.delivery = DeliveryState::Pending;
                record.failed_delivery_id = None;
                continue;
            }
            if in_pruned_branch {
                record.origin_branch_active = false;
                registry.set_origin_branch_active(&record.task_id, false);
                discarded.push(record.task_id.clone());
                record.delivery = DeliveryState::DiscardedBranch;
                record.failed_delivery_id = None;
            } else {
                record.origin_branch_active = true;
                registry.set_origin_branch_active(&record.task_id, true);
                match &record.delivery {
                    DeliveryState::Delivered { receipt: proof } => {
                        let proof_survived = match &proof.kind {
                            DeliverySource::Notice {
                                delivery_id,
                                notice_seq,
                            } => surviving_notices.contains(&(
                                delivery_id,
                                *notice_seq,
                                &record.task_id,
                            )),
                            DeliverySource::Builtin { .. } => surviving_results.contains(proof),
                            DeliverySource::ToolResultCallId(id) => {
                                legacy_results.contains(&(id, record.task_id.clone()))
                            }
                        };
                        if proof_survived {
                            confirmed.push(proof.clone());
                        } else {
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

        for proof in confirmed {
            registry.confirm_delivery(proof);
        }
        for id in discarded {
            registry.release_undelivered_slot(&id);
        }

        self.last_committed_prompt_index = chat::rewind::indexed_prompt_indices(surviving_items)
            .last()
            .copied();
        self.prune_history();
    }
}

/// JSONL is authoritative. Mirror a whole committed batch together to avoid
/// a metadata rewrite per task during delivery or history reconstruction.
pub(super) fn mirror_deliveries(registry: &TaskRegistry) {
    if let (Some(store), Ok(runtime)) =
        (registry.log_store(), tokio::runtime::Handle::try_current())
    {
        runtime.spawn(async move {
            if let Err(error) = store.sync_meta().await {
                tracing::warn!(%error, "failed to mirror task delivery");
            }
        });
    }
}

pub(super) fn task_summary(text: &str) -> String {
    if text.len() <= 128 {
        return text.to_owned();
    }
    let mut end = 128 - '…'.len_utf8();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

pub fn completion_to_notice_entry(
    task_id: &str,
    complete: &TaskCompleteEvent,
) -> BackgroundTaskNoticeEntry {
    let snap = &complete.snapshot;
    let (status, exit_code, signal) = match snap.termination {
        Some(TerminationReason::Exited(code)) => {
            if code == 0 && !snap.output_drain_incomplete && !snap.cleanup_unconfirmed {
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
        Some(TerminationReason::WaitError(_)) => {
            (BackgroundTaskNoticeStatus::WaitError, None, None)
        }
        Some(TerminationReason::Unknown) | None => {
            (BackgroundTaskNoticeStatus::Unknown, None, None)
        }
    };
    let duration_ms = snap
        .finished_at_ms
        .unwrap_or(snap.started_at_ms)
        .saturating_sub(snap.started_at_ms);
    let label = task_summary(snap.description.as_deref().unwrap_or(&snap.command));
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
pub(crate) mod tests {
    use super::*;
    use tools::{TaskPhase, TaskRecordSnapshot, TaskRegistry};

    #[test]
    fn quarantined_count_does_not_change_finish_snapshot() {
        let registry = TaskRegistry::new();
        registry.set_owner_session_id("s");
        let mut c = SessionTaskCoordinator::new();
        let mut known = dummy_snapshot("known", TerminationReason::Exited(0));
        known.owner_session_id = Some("s".into());
        c.on_task_completed(TaskCompleteEvent {
            id: known.id.clone(),
            snapshot: known.clone(),
        });
        let before = c.check_snapshot(Some("s"), std::slice::from_ref(&known));
        assert_eq!(before.actions.len(), 1);
        assert_eq!(c.quarantined_count(), 0);

        // Same owner, but no launch in the restored history for either task.
        let mut records = vec![known];
        for id in ["unknown-a", "unknown-b"] {
            let mut snap = dummy_snapshot(id, TerminationReason::Exited(7));
            snap.owner_session_id = Some("s".into());
            records.push(snap);
        }
        c.restore_from_history(&records, &[], &registry);
        assert_eq!(c.quarantined_count(), 2);
        assert_eq!(c.check_snapshot(Some("s"), &records), before);
    }

    #[test]
    fn bg_contract_delivery_history_survives_divergent_retention_until_rewind() {
        use crate::session::background_finish::{
            evaluate, BackgroundTurnState, CheckCause, CheckDecision, TurnLimits,
        };

        let store = std::sync::Arc::new(tools::TaskLogStore::in_memory(Default::default()));
        let registry = TaskRegistry::new().with_log_store(store.clone());
        registry.set_owner_session_id("s");
        let mut c = SessionTaskCoordinator::new();
        let log_limit = tools::task_logs::MAX_DELIVERED_HISTORY;
        let bound = log_limit + registry.completed_limit();
        let mut ids = Vec::new();
        for i in 0..=bound {
            let id = registry.register_reserved(
                registry.reserve_capacity().unwrap(),
                "exit 7".into(),
                0,
                Default::default(),
                None,
            );
            let mut snapshot = registry
                .commit_terminal(&id, TerminationReason::Exited(7), false, false, None)
                .unwrap();
            // Reverse wall-clock order without changing the registry's completion sequence.
            snapshot.finished_at_ms = Some((bound - i) as u64);
            store.mark_terminal_with_snapshot(&id, snapshot.clone());
            c.on_task_completed(TaskCompleteEvent {
                id: id.clone(),
                snapshot,
            });
            c.tasks.get_mut(&id).unwrap().started_turn_prompt_index = Some(1);
            let seq = i as u64 + 1;
            let (draft, batch_ids) = c.reserve_next_batch(1, DEFAULT_MAX_NOTICE_BYTES).unwrap();
            c.commit_batch_delivered(&batch_ids, &draft.delivery_id, seq, Some(2), &registry);
            let delivered = registry.record_snapshot(&id).unwrap();
            assert!(
                matches!(&delivered.delivery, Some(row) if row.task_id == id && row.owner_session_id.as_deref() == Some("s"))
            );
            assert_eq!(delivered.termination, Some(TerminationReason::Exited(7)));
            ids.push(id);
        }

        // The first group is log-only, the last group memory-only, and one
        // task has expired from both stores and must lose its proof.
        assert!(registry.is_log_only(&ids[0]));
        assert!(store.record_snapshot(&ids[bound]).is_none());
        // A repeated completion for the memory-only tail must not queue a new notice.
        c.on_task_completed(TaskCompleteEvent {
            id: ids[bound].clone(),
            snapshot: registry.record_snapshot(&ids[bound]).unwrap(),
        });
        assert!(c.reserve_next_batch(1, DEFAULT_MAX_NOTICE_BYTES).is_none());
        assert!(registry.record_snapshot(&ids[log_limit]).is_none());
        assert!(c.get_task(&ids[log_limit]).is_none());
        assert_eq!(c.tasks.len(), bound);
        assert_eq!(c.task_order.len(), bound);
        let (_, owner, records) = registry.versioned_records();
        assert_eq!(records.len(), bound);
        let cut = c.check_snapshot(owner.as_deref(), &records);
        assert_eq!(c.delivered_count(), bound);
        assert!(cut.report.unresolved.is_empty());
        assert!(cut.actions.is_empty());

        // A sidecar alone still cannot authorize finishing. Retry the
        // unverified cut before presenting the validated one.
        let log = store.record_snapshot(&ids[0]).unwrap();
        assert!(log.delivery.is_some());
        let unverified = SessionTaskCoordinator::new().check_snapshot(Some("s"), &[log]);
        let mut turn = BackgroundTurnState::new(crate::session::TurnKey {
            prompt_id: "prompt".into(),
            generation: 1,
        });
        let limits = TurnLimits {
            finish_policy: tools::FinishPolicy::ChildBlock,
            ..Default::default()
        };
        let finish = |sample| CheckCause::Finish {
            sample,
            final_text: Some("Tasks failed"),
        };
        let max = 4;
        for sample in 1..=max {
            let CheckDecision::Remind(r) = evaluate(&turn, &unverified, &finish(sample), &limits)
            else {
                panic!("unverified log should require a reminder");
            };
            assert!(turn.reserve(&r.id));
            turn.submitted(sample, Some(&r.id), &unverified);
        }
        turn.submitted(max + 1, None, &cut);
        assert_eq!(
            evaluate(&turn, &cut, &finish(max + 1), &limits),
            CheckDecision::Allow
        );

        c.on_rewind_committed(
            2,
            &[protocol::ConversationItem::indexed_user("one", 1)],
            &registry,
        );
        assert_eq!(registry.undelivered_count(), bound);
        assert_eq!(c.pending_count(), bound);
        let rewound = c.check_snapshot(owner.as_deref(), &registry.record_snapshots());
        assert_eq!(c.delivered_count(), 0);
        assert_eq!(rewound.actions.len(), bound);
    }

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
        assert_eq!(coordinator.task_order.len(), limit + 2);
        for record in coordinator.tasks.values_mut() {
            if record.task_id != "pending" {
                record.delivery = DeliveryState::Delivered {
                    receipt: TerminalDelivery {
                        owner_session_id: None,
                        branch: 0,
                        prompt_index: None,
                        task_id: record.task_id.clone(),
                        kind: DeliverySource::Notice {
                            delivery_id: record.task_id.clone(),
                            notice_seq: 1,
                        },
                    },
                };
            }
        }
        coordinator.prune_history();
        assert_eq!(coordinator.task_order.len(), limit + 1);
        assert_eq!(coordinator.tasks.len(), limit + 1);
        assert!(coordinator.get_task("t0").is_none());
        assert!(matches!(
            coordinator.get_task("pending").unwrap().delivery,
            DeliveryState::Pending
        ));
    }

    pub(crate) fn dummy_snapshot(id: &str, termination: TerminationReason) -> TaskRecordSnapshot {
        TaskRecordSnapshot {
            provenance: None,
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
            delivery: None,
            needs_model_delivery: false,
            origin_branch_active: true,
        }
    }

    #[test]
    fn bg_contract_rewind_proofs_protect_revoked_before_discard() {
        let store = std::sync::Arc::new(tools::TaskLogStore::in_memory(Default::default()));
        let registry = TaskRegistry::new().with_log_store(store.clone());
        let mut c = SessionTaskCoordinator::new();
        for i in 0..257 {
            let id = format!("b-{i}");
            c.on_task_completed(TaskCompleteEvent {
                id: id.clone(),
                snapshot: dummy_snapshot(&id, TerminationReason::Exited(7)),
            });
        }
        // Make the first visited record a suffix discard. Its release must
        // not evict the oldest of the 256 deliveries about to be revoked.
        for (i, r) in c.tasks.values_mut().enumerate() {
            let mut snap = r.completion.as_ref().unwrap().snapshot.clone();
            snap.finished_at_ms = Some(if i == 0 { 2000 } else { 1500 });
            store.register_task(&r.task_id, Some(snap));
            r.started_turn_prompt_index = Some(if i == 0 { 2 } else { 1 });
            registry.force_reclaim_undelivered_slot(&r.task_id);
            if i != 0 {
                let proof = TerminalDelivery {
                    owner_session_id: None,
                    branch: 0,
                    prompt_index: Some(2),
                    task_id: r.task_id.clone(),
                    kind: DeliverySource::Notice {
                        delivery_id: format!("d-{i}"),
                        notice_seq: i as u64,
                    },
                };
                registry.confirm_delivery(proof.clone());
                r.delivery = DeliveryState::Delivered { receipt: proof };
            }
        }
        assert_eq!(registry.undelivered_count(), 1);
        c.on_rewind_committed(
            2,
            &[protocol::ConversationItem::indexed_user("one", 1)],
            &registry,
        );
        assert_eq!(registry.undelivered_count(), 256);
        assert_eq!(store.record_snapshots().len(), 257);
    }

    #[test]
    fn bg_contract_rewind_proofs_barrier_and_none_anchor() {
        let registry = TaskRegistry::new();
        let mut c = SessionTaskCoordinator::new();
        let mut snap = dummy_snapshot("synthetic", TerminationReason::Exited(7));
        snap.tool_call_id = Some("launch".into());
        let event = TaskStartEvent {
            id: snap.id.clone(),
            origin: snap.origin,
            detached: false,
            command: snap.command.clone(),
            description: None,
            cwd: None,
            started_at_ms: 1,
            tool_call_id: snap.tool_call_id.clone(),
            owner_session_id: None,
        };
        c.on_task_started(event, None, true);
        let completion = TaskCompleteEvent {
            id: snap.id.clone(),
            snapshot: snap,
        };
        c.begin_rewind();
        c.on_task_completed(completion.clone());
        assert!(c.get_task("synthetic").unwrap().completion.is_none());
        assert!(c.reserve_next_batch(16, 16384).is_none());
        c.replay_deferred();
        assert_eq!(c.pending_count(), 1);
        let launch = protocol::ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                name: "bash".into(),
                arguments: "{}".into(),
                id: "launch".into(),
            }],
        );
        c.begin_rewind();
        c.on_task_completed(completion.clone());
        c.on_rewind_committed(1, &[launch], &registry);
        assert_eq!(c.pending_count(), 1);
        c.begin_rewind();
        c.on_task_completed(completion.clone());
        let mut view = chat::usage::TaskBranch {
            branch_id: 2,
            ..Default::default()
        };
        view.discarded_tasks.insert("synthetic".into());
        c.commit_rewind_view(1, &[], &registry, &view);
        c.on_task_completed(completion);
        assert_eq!(c.pending_count(), 0);
        assert_eq!(
            c.get_task("synthetic").unwrap().delivery,
            DeliveryState::DiscardedBranch
        );
    }

    #[tokio::test]
    async fn bg_contract_rewind_proofs_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut snapshots = vec![];
        let mut history = vec![];
        for name in [
            "valid",
            "cleanup",
            "missing",
            "foreign",
            "mcp",
            "foreground",
        ] {
            let mut snap = dummy_snapshot(name, TerminationReason::Exited(7));
            snap.owner_session_id = Some(if name == "foreign" { "other" } else { "s" }.into());
            snap.tool_call_id = Some(name.into());
            let mut value = serde_json::to_value(&snap).unwrap();
            if name == "cleanup" {
                value["origin"] = serde_json::json!("cleanup_only");
            } else {
                value.as_object_mut().unwrap().remove("origin");
            }
            snapshots.push(value);
            if name == "missing" {
                continue;
            }
            let args = if name == "foreground" {
                r#"{"command":"echo test"}"#
            } else {
                r#"{"command":"echo test","block_until_ms":0}"#
            };
            history.push(protocol::ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: name.into(),
                    name: "bash".into(),
                    arguments: args.into(),
                }],
            ));
            let mut display =
                serde_json::to_value(tools::ToolDisplayData::Execute(tools::ExecuteDisplay {
                    command: snap.command,
                    task_id: Some(name.into()),
                    terminal_id: None,
                }))
                .unwrap();
            display["executed_tool"] = serde_json::json!({"version":1,"name":"bash","origin":if name=="mcp"{"mcp"}else{"builtin"},"bridged":false});
            let mut result =
                protocol::ConversationItem::tool_result(name, format!("task_id: {name}"));
            if let protocol::ConversationItem::ToolResult(r) = &mut result {
                r.display = Some(display);
                r.ok = Some(true);
            }
            history.push(result);
        }
        std::fs::create_dir(tools::task_dir_for(&path)).unwrap();
        std::fs::write(
            tools::tasks_meta_path_for(&path),
            serde_json::to_vec(&snapshots).unwrap(),
        )
        .unwrap();
        let logs = std::sync::Arc::new(
            tools::TaskLogStore::new_persistent(&path, Default::default()).unwrap(),
        );
        let registry = TaskRegistry::new().with_log_store(logs.clone());
        registry.set_owner_session_id("s");
        let mut c = SessionTaskCoordinator::new();
        c.restore_from_history(&logs.recovered_snapshots(), &history, &registry);
        assert_eq!(registry.undelivered_count(), 5);
        assert_eq!(c.pending_tasks(), ["valid"]);
        assert!(!c.has_pending_for_wake());
        assert_eq!(
            registry.record_snapshot("valid").unwrap().origin,
            tools::TaskOrigin::Background
        );
        for id in ["cleanup", "missing", "foreign", "mcp", "foreground"] {
            assert!(c.get_task(id).is_none());
            assert!(registry.snapshot(id).is_some());
        }
        logs.quiesce_for_delete().await;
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
    fn bg_contract_delivery_legacy_owner_row_required_after_restart() {
        use protocol::ConversationItem as Item;
        let mut snap = dummy_snapshot("job", TerminationReason::Exited(7));
        snap.owner_session_id = Some("s".into());
        snap.tool_call_id = Some("launch".into());
        let delivery = TerminalDelivery::for_test("job");
        let mut old = serde_json::to_value(&snap).unwrap();
        old["observed"] = serde_json::json!({
            "delivery": delivery,
            "anchor": {"session_id":"s", "branch_id":0, "turn_id":"t",
                       "request_id":"old", "submit_seq":1}
        });
        let recovered: TaskRecordSnapshot = serde_json::from_value(old).unwrap();
        assert!(recovered.delivery.is_none());
        let prefix = vec![
            Item::indexed_user("start", 1),
            Item::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "launch".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
        ];
        for case in [
            "metadata",
            "log_only",
            "foreign",
            "missing_owner",
            "exit_mismatch",
            "cleanup_mismatch",
            "visible",
        ] {
            let mut history = prefix.clone();
            let mut snap = recovered.clone();
            if case == "missing_owner" {
                snap.owner_session_id = None;
            }
            if case == "log_only" {
                snap.delivery = Some(delivery.clone());
            }
            let store = std::sync::Arc::new(tools::TaskLogStore::in_memory(Default::default()));
            store.register_task("job", Some(snap.clone()));
            let registry = TaskRegistry::new().with_log_store(store);
            if case != "missing_owner" {
                registry.set_owner_session_id(if case == "foreign" { "parent" } else { "s" });
            }
            if !matches!(case, "metadata" | "log_only") {
                let mut entry = completion_to_notice_entry(
                    "job",
                    &TaskCompleteEvent {
                        id: "job".into(),
                        snapshot: snap.clone(),
                    },
                );
                if case == "exit_mismatch" {
                    entry.exit_code = Some(0);
                }
                if case == "cleanup_mismatch" {
                    entry.cleanup_unconfirmed = true;
                }
                let row = Item::BackgroundTaskNotice(protocol::BackgroundTaskNoticeItem {
                    notice_seq: 1,
                    delivery_id: "delivery".into(),
                    entries: vec![entry],
                    remaining_pending: 0,
                    summary: String::new(),
                });
                history.extend([row.clone(), row]);
            }
            let mut c = SessionTaskCoordinator::new();
            c.restore_from_history(&[snap], &history, &registry);
            assert_eq!(
                c.delivered_count(),
                usize::from(case == "visible"),
                "{case}"
            );
            assert_eq!(
                registry.undelivered_count(),
                usize::from(case != "visible"),
                "{case}"
            );
            let saved = registry.record_snapshot("job").unwrap();
            assert_eq!(saved.termination, Some(TerminationReason::Exited(7)));
            if case == "visible" {
                assert_eq!(saved.delivery, Some(delivery.clone()));
                assert!(c.reserve_next_batch(16, 16384).is_none());
                let wire = serde_json::to_value(&saved).unwrap();
                assert!(wire.get("observed").is_none());
                let roundtrip: TaskRecordSnapshot = serde_json::from_value(wire).unwrap();
                assert_eq!(roundtrip, saved);
            } else {
                assert!(saved.delivery.is_none(), "{case}");
            }
        }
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
        pending.owner_session_id = Some("s".into());
        delivered.owner_session_id = Some("s".into());
        store.register_task("pending", Some(pending.clone()));
        store.register_task("delivered", Some(delivered.clone()));
        let registry = TaskRegistry::new().with_log_store(store);
        registry.set_owner_session_id("s");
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
        registry.set_owner_session_id("sess-1");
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
            snapshot: TaskRecordSnapshot {
                owner_session_id: Some("sess-1".into()),
                ..dummy_snapshot("b-1", TerminationReason::Exited(0))
            },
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

        // Commit delivery with the notice identity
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
                receipt: TerminalDelivery {
                    prompt_index: Some(2),
                    owner_session_id: Some("sess-1".into()),
                    branch: 0,
                    task_id: "b-1".into(),
                    kind: DeliverySource::Notice {
                        delivery_id: draft.delivery_id,
                        notice_seq: 100
                    },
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
                receipt: TerminalDelivery {
                    prompt_index: Some(1),
                    owner_session_id: None,
                    branch: 0,
                    task_id: "b-1".into(),
                    kind: DeliverySource::ToolResultCallId("call-gto-1".into()),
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
    fn bg_contract_rewind_proofs_interrupted_and_compacted_restore() {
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

        for snapshot in [&mut interrupted, &mut compacted, &mut noticed] {
            snapshot.owner_session_id = Some("s".into());
        }
        store.register_task("interrupted", Some(interrupted.clone()));
        store.register_task("compacted", Some(compacted.clone()));
        store.register_task("noticed", Some(noticed.clone()));
        let registry = TaskRegistry::new().with_log_store(store);
        registry.set_owner_session_id("s");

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
        assert!(!c.has_pending_for_wake());
        assert_eq!(c.pending_count(), 2);
        assert_eq!(registry.undelivered_count(), 2);
        c.on_rewind_committed(2, &before_turn_2, &registry);
        for id in ["interrupted", "compacted"] {
            assert_eq!(c.get_task(id).unwrap().delivery, DeliveryState::Pending);
        }
        assert_eq!(
            c.get_task("noticed").unwrap().delivery,
            DeliveryState::Pending
        );
        assert_eq!(c.pending_count(), 3);
        assert_eq!(registry.undelivered_count(), 3);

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

    fn make_task_display(tid: &str) -> serde_json::Value {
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
    }

    #[test]
    fn bg_contract_legacy_exit_rejects_inconsistent_footer() {
        for content in [
            "exit: 0\ntermination_reason: exited (7)",
            "exit: 7\ntermination_reason: exited (0)",
            "exit: 0\ntermination_reason: exited (0)\ncleanup_unconfirmed: true\nlog_availability: available",
            "exit: 0\ntermination_reason: exited (0)\nrunning",
        ] {
            let result = protocol::ToolResultItem {
                tool_call_id: "query".into(),
                content: content.into(),
                images: vec![],
                ok: Some(true),
                outcome: Some(protocol::InvocationOutcome::Succeeded),
                display: Some(make_task_display("task")),
                control: None,
            };
            assert_eq!(chat::usage::legacy_task_exit(&result), None, "{content}");
        }
    }

    #[test]
    fn bg_contract_rewind_proofs_reused_legacy_call_id() {
        use protocol::{ConversationItem as Item, ToolCall};
        let mut history = vec![
            Item::indexed_user("start", 1),
            Item::assistant(
                "",
                vec![ToolCall {
                    id: "launch".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
            ),
        ];
        let mut snap = dummy_snapshot("target", TerminationReason::Exited(0));
        snap.tool_call_id = Some("launch".into());
        snap.owner_session_id = Some("s".into());
        let registry = TaskRegistry::new();
        registry.set_owner_session_id("s");
        let mut c = SessionTaskCoordinator::new();
        let mut cut = 0;
        for task in ["other", "target"] {
            if task == "target" {
                cut = history.len();
                history.push(Item::indexed_user("check again", 2));
            }
            history.push(Item::assistant(
                "",
                vec![ToolCall {
                    id: "reused".into(),
                    name: "tool_call".into(),
                    arguments:
                        serde_json::json!({"name":"get_task_output","arguments":{"task_id":task}})
                            .to_string(),
                }],
            ));
            history.push(Item::ToolResult(protocol::ToolResultItem {
                tool_call_id: "reused".into(),
                // 2e2d3051 snapshot_text, persistent log and incomplete output drain.
                content: "exit: 0\ntermination_reason: exited (0)\noutput_drain_incomplete: true\nlog_availability: available\noutput_file: /tmp/task.log".into(),
                images: vec![],
                ok: Some(true),
                outcome: Some(protocol::InvocationOutcome::Succeeded),
                display: Some(make_task_display(task)),
                control: None,
            }));
        }
        c.restore_from_history(std::slice::from_ref(&snap), &history, &registry);
        assert!(matches!(
            c.get_task("target").unwrap().delivery,
            DeliveryState::Delivered { .. }
        ));
        c.on_rewind_committed(3, &history, &registry);
        assert!(c.pending_tasks().is_empty());
        c.on_rewind_committed(2, &history[..cut], &registry);
        assert_eq!(
            c.get_task("target").unwrap().delivery,
            DeliveryState::Pending
        );
        assert_eq!(c.pending_tasks(), ["target"]);
        let mut restarted = SessionTaskCoordinator::new();
        let fresh = TaskRegistry::new();
        fresh.set_owner_session_id("s");
        restarted.restore_from_history(&[snap], &history[..cut], &fresh);
        assert_eq!(c.pending_tasks(), restarted.pending_tasks());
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
        for snap in [&mut snap_bridged, &mut snap_mcp] {
            snap.owner_session_id = Some("s".into());
            snap.tool_call_id = Some(format!("start-{}", snap.id));
        }
        store.register_task(&id_bridged, Some(snap_bridged.clone()));
        store.register_task(&id_mcp, Some(snap_mcp.clone()));
        let registry = TaskRegistry::new().with_log_store(store);
        registry.set_owner_session_id("s");

        let history = vec![
            protocol::ConversationItem::indexed_user("check", 1),
            protocol::ConversationItem::assistant(
                "",
                [&id_bridged, &id_mcp]
                    .into_iter()
                    .map(|id| protocol::ToolCall {
                        id: format!("start-{id}"),
                        name: "bash".into(),
                        arguments: "{}".into(),
                    })
                    .collect(),
            ),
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
                // 2e2d3051 snapshot_text, in-memory log.
                content: "exit: 0\ntermination_reason: exited (0)\nlog_availability: unavailable"
                    .into(),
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

    #[test]
    fn bg_contract_delivery_single_writer_and_retry() {
        let mut c = SessionTaskCoordinator::new();
        for id in ["a", "b"] {
            c.on_task_completed(TaskCompleteEvent {
                id: id.into(),
                snapshot: super::tests::dummy_snapshot(id, TerminationReason::Exited(7)),
            });
        }
        let (first, ids) = c.reserve_next_batch(1, 16384).unwrap();
        assert!(c.reserve_next_batch(16, 16384).is_none());
        c.rollback_reservation(&ids, &first.delivery_id);
        let (retry, retried) = c.reserve_next_batch(16, 16384).unwrap();
        assert_eq!(retry.delivery_id, first.delivery_id);
        assert_eq!(retried, ids);
    }

    fn complete(c: &mut SessionTaskCoordinator, id: &str, detached: bool, note: usize) {
        let mut snapshot = super::tests::dummy_snapshot(id, TerminationReason::Exited(7));
        snapshot.detached = detached;
        if note > 0 {
            snapshot.log_availability = LogAvailability::Incomplete("x".repeat(note));
        }
        c.on_task_completed(TaskCompleteEvent {
            id: id.to_owned(),
            snapshot,
        });
    }

    #[tokio::test]
    async fn bg_contract_mixed_wake_retry_on_real_input_keeps_membership() {
        use crate::session::actor::{flush_input_notices, NoticeFlush};
        let dir = tempfile::tempdir().unwrap();
        let chat = chat::ChatStateHandle::spawn(dir.path().join("mixed.jsonl"), "sys".into())
            .await
            .unwrap();
        let tasks = TaskRegistry::new();
        let mut c = SessionTaskCoordinator::new();
        for i in 0..8 {
            complete(&mut c, &format!("task-{i}"), i % 2 != 0, 3000);
        }
        let (draft, ids) = c.reserve_wake_batch().unwrap();
        assert!(ids.len() > 1 && ids.len() < 8);
        assert!(
            serde_json::to_vec(&draft).unwrap().len() + NOTICE_SEQ_BYTES
                <= DEFAULT_MAX_NOTICE_BYTES
        );
        c.rollback_reservation(&ids, &draft.delivery_id);
        complete(&mut c, "late", false, 0);
        let fixed = c.pending_tasks();
        let state = std::sync::Mutex::new(c);
        let report = flush_input_notices(&state, &chat, &tasks, fixed, usize::MAX, true).await;
        let NoticeFlush::Committed { receipt, .. } = report.stop else {
            panic!("mixed retry lost")
        };
        assert_eq!(receipt.delivery_id, draft.delivery_id);
        assert_eq!(report.committed, ids);
        assert_eq!(report.undelivered.len(), 9 - ids.len());
    }

    #[test]
    fn bg_contract_delivery_service_budget() {
        let mut c = SessionTaskCoordinator::new();
        let registry = TaskRegistry::new();
        complete(&mut c, "ordinary", false, 0);
        // Calibrate the combined byte limit with two ordinary entries.
        // Detachment is not serialized in a notice entry.
        complete(&mut c, "service", false, 1);
        let (draft, ids) = c.reserve_next_batch(16, 16384).unwrap();
        assert_eq!(ids.len(), 2);
        c.rollback_reservation(&ids, &draft.delivery_id);
        let mut candidate = draft.clone();
        candidate.remaining_pending = 256;
        candidate.summary = "2 background task(s) completed".into();
        let size = serde_json::to_vec(&candidate).unwrap().len();
        let mut c = SessionTaskCoordinator::new();
        complete(&mut c, "ordinary", false, 0);
        complete(&mut c, "service", true, 1 + 16385 - size - NOTICE_SEQ_BYTES);
        for seq in 1..=2 {
            let (draft, ids) = c.reserve_next_batch(16, 16384).unwrap();
            assert_eq!(ids.len(), 1);
            c.commit_batch_delivered(&ids, &draft.delivery_id, seq, None, &registry);
        }
        assert_eq!(c.delivered_count(), 2);
        assert_eq!(c.detached_deliveries(), ["service"]);
        assert!(c.reserve_wake_batch().is_none());
    }

    #[tokio::test]
    async fn bg_contract_service_backlog_budget_retry_and_fixed_cut() {
        use crate::session::actor::{flush_input_notices, NoticeFlush};
        let dir = tempfile::tempdir().unwrap();
        let chat = chat::ChatStateHandle::spawn(dir.path().join("budget.jsonl"), "sys".into())
            .await
            .unwrap();
        let tasks = TaskRegistry::new();
        let mut c = SessionTaskCoordinator::new();
        for i in 0..17 {
            complete(&mut c, &format!("s{i}"), true, 2000);
        }
        let (first, ids) = c.reserve_next_batch(16, 16384).unwrap();
        assert!(ids.len() < 16 && ids.len() > 1);
        assert_eq!(first.remaining_pending, 17 - ids.len());
        c.rollback_reservation(&ids, &first.delivery_id);
        complete(&mut c, "ordinary", false, 0);
        let fixed = c.input_tasks();
        complete(&mut c, "late", false, 0);
        let state = std::sync::Mutex::new(c);
        let partial = flush_input_notices(&state, &chat, &tasks, fixed, 4096, false).await;
        assert_eq!(partial.committed, ["ordinary"]);
        assert_eq!(partial.undelivered.len(), 17);
        assert!(matches!(partial.stop, NoticeFlush::BudgetBlocked));
        let rest = flush_input_notices(
            &state,
            &chat,
            &tasks,
            partial.undelivered,
            usize::MAX,
            false,
        )
        .await;
        assert_eq!(rest.committed.len(), 17);
        assert!(rest.undelivered.is_empty());
        assert_eq!(state.lock().unwrap().input_tasks(), ["late"]);
        let history = chat.items().await.unwrap();
        let notices = history
            .iter()
            .filter_map(|item| {
                if let protocol::ConversationItem::BackgroundTaskNotice(n) = item {
                    Some(n)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(notices[1].delivery_id, first.delivery_id);
        assert_eq!(notices[1].entries, first.entries);
        assert!(notices
            .iter()
            .all(|n| serde_json::to_vec(n).unwrap().len() <= 16384));
    }

    #[tokio::test]
    async fn bg_contract_mixed_failure_same_turn_verification() {
        use crate::session::actor::{flush_input_notices, NoticeFlush};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.jsonl");
        let chat = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let tasks = TaskRegistry::new();
        let mut c = SessionTaskCoordinator::new();
        complete(&mut c, "service", true, 0);
        complete(&mut c, "ordinary", false, 0);
        let fixed = c.input_tasks();
        let state = std::sync::Mutex::new(c);
        chat::persist_fault::fail_stream_partial_write_for(path.clone());
        let initial = flush_input_notices(&state, &chat, &tasks, fixed, usize::MAX, false).await;
        let NoticeFlush::WriteFailed { delivery_id, .. } = initial.stop else {
            panic!("expected a failed input write")
        };
        let _ = chat.shutdown_history().await;
        let chat = chat::ChatStateHandle::load(path, "sys".into())
            .await
            .unwrap();
        // Same coordinator and turn, but the finish check requires only ordinary tasks.
        let retry = flush_input_notices(
            &state,
            &chat,
            &tasks,
            vec!["ordinary".into()],
            usize::MAX,
            false,
        )
        .await;
        assert_eq!(retry.committed, ["ordinary"]);
        assert!(retry.undelivered.is_empty());
        let history = chat.items().await.unwrap();
        assert!(history.iter().any(|item| matches!(
            item, protocol::ConversationItem::BackgroundTaskNotice(n)
            if n.delivery_id == delivery_id && n.entries.len() == 1
        )));
        let c = state.lock().unwrap();
        assert_eq!(c.pending_tasks(), ["service"]);
        assert_eq!(c.delivered_count(), 1);
        let records = ["ordinary", "service"].map(|id| {
            c.get_task(id)
                .unwrap()
                .completion
                .as_ref()
                .unwrap()
                .snapshot
                .clone()
        });
        let check = c.check_snapshot(None, &records);
        assert!(check.actions.is_empty());
        assert_eq!(check.report.detached_finished[0].task_id, "service");
    }

    #[test]
    fn bg_contract_wait_error_requires_specific_notice() {
        let registry = TaskRegistry::new();
        let mut c = SessionTaskCoordinator::new();
        c.on_task_completed(TaskCompleteEvent {
            id: "wait".into(),
            snapshot: super::tests::dummy_snapshot(
                "wait",
                TerminationReason::WaitError("private detail".into()),
            ),
        });
        let (draft, ids) = c.reserve_next_batch(16, 16384).unwrap();
        c.commit_batch_delivered(&ids, &draft.delivery_id, 1, None, &registry);
        let mut notice = protocol::BackgroundTaskNoticeItem {
            delivery_id: draft.delivery_id,
            notice_seq: 1,
            entries: draft.entries,
            remaining_pending: 0,
            summary: draft.summary,
        };
        let item = protocol::ConversationItem::BackgroundTaskNotice(notice.clone());
        let mut snap = c
            .get_task("wait")
            .unwrap()
            .completion
            .as_ref()
            .unwrap()
            .snapshot
            .clone();
        snap.owner_session_id = Some("s".into());
        snap.tool_call_id = Some("launch".into());
        registry.set_owner_session_id("s");
        let launch = protocol::ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "launch".into(),
                name: "bash".into(),
                arguments: "{}".into(),
            }],
        );
        let mut valid = SessionTaskCoordinator::new();
        valid.restore_from_history(
            std::slice::from_ref(&snap),
            &[launch.clone(), item.clone()],
            &registry,
        );
        assert_eq!(valid.delivered_count(), 1);
        notice.entries[0].status = BackgroundTaskNoticeStatus::Unknown;
        let mut wrong = SessionTaskCoordinator::new();
        wrong.restore_from_history(
            &[snap],
            &[
                launch,
                protocol::ConversationItem::BackgroundTaskNotice(notice),
            ],
            &registry,
        );
        assert_eq!(wrong.delivered_count(), 0);
        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains("wait_error"));
        assert!(!json.contains("private detail"));
    }

    #[tokio::test]
    async fn bg_contract_delivery_write_failure_and_new_completion() {
        use crate::session::actor::{flush_input_notices, NoticeFlush};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("failed.jsonl");
        let chat = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let tasks = TaskRegistry::new();
        let mut c = SessionTaskCoordinator::new();
        complete(&mut c, "a", false, 0);
        let fixed = c.input_tasks();
        let state = std::sync::Mutex::new(c);
        chat::persist_fault::fail_stream_partial_write_for(path.clone());
        let report = flush_input_notices(&state, &chat, &tasks, fixed, usize::MAX, false).await;
        let NoticeFlush::WriteFailed {
            delivery_id,
            task_ids,
            ..
        } = report.stop
        else {
            panic!("expected a failed write")
        };
        assert_eq!(report.undelivered, task_ids);
        assert!(report.committed.is_empty());
        let _ = chat.shutdown_history().await;
        let chat = chat::ChatStateHandle::load(path, "sys".into())
            .await
            .unwrap();
        let fixed = {
            let mut c = state.lock().unwrap();
            complete(&mut c, "b", false, 0);
            c.input_tasks()
        };
        let retry = flush_input_notices(&state, &chat, &tasks, fixed, usize::MAX, true).await;
        let NoticeFlush::Committed {
            receipt: retry_receipt,
            ..
        } = retry.stop
        else {
            panic!("expected a retry")
        };
        assert_eq!(retry_receipt.delivery_id, delivery_id);
        assert_eq!(retry_receipt.task_ids, task_ids);
        assert_eq!(retry.undelivered, ["b"]);
    }

    #[tokio::test]
    async fn bg_contract_delivery_in_flight_then_lost_receipt() {
        use crate::session::actor::flush_input_notices;
        let dir = tempfile::tempdir().unwrap();
        let chat = chat::ChatStateHandle::spawn(dir.path().join("lost.jsonl"), "sys".into())
            .await
            .unwrap();
        let tasks = TaskRegistry::new();
        let mut c = SessionTaskCoordinator::new();
        complete(&mut c, "old", true, 0);
        let (draft, ids) = c.reserve_next_batch(16, 16384).unwrap();
        complete(&mut c, "new", false, 0);
        let fixed = c.input_tasks();
        let state = std::sync::Mutex::new(c);
        let flush = flush_input_notices(&state, &chat, &tasks, fixed, 0, false);
        tokio::pin!(flush);
        tokio::select! {biased;
            _=&mut flush=>panic!("must wait for the original writer"),
            _=tokio::task::yield_now()=>{}
        }
        let receipt = chat.append_background_task_notice(draft).await.unwrap();
        state
            .lock()
            .unwrap()
            .rollback_reservation(&ids, &receipt.delivery_id);
        let report = flush.await;
        assert_eq!(report.committed, ["old"]);
        assert_eq!(report.undelivered, ["new"]);
        assert_eq!(
            chat.items()
                .await
                .unwrap()
                .iter()
                .filter(|i| matches!(i, protocol::ConversationItem::BackgroundTaskNotice(_)))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn bg_contract_delivery_race_and_branch_scope() {
        use crate::session::actor::flush_input_notices;
        for notice_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let chat = chat::ChatStateHandle::spawn(dir.path().join("race.jsonl"), "sys".into())
                .await
                .unwrap();
            let tasks = TaskRegistry::new();
            let mut c = SessionTaskCoordinator::new();
            complete(&mut c, "a", false, 0);
            let fixed = c.input_tasks();
            let tool = c.receipt(
                "a",
                Some(1),
                DeliverySource::Builtin {
                    operation: tools::TaskOperation::KillTask,
                    bridged: true,
                    batch_id: "batch".into(),
                    assistant_offset: 0,
                    raw_index: 1,
                    tool_call_id: String::new(),
                    result_id: "result".into(),
                },
            );
            let mut wrong = tool.clone();
            wrong.owner_session_id = Some("other".into());
            assert!(!c.record_delivery(wrong, &tasks));
            let mut stale = tool.clone();
            stale.branch += 1;
            assert!(!c.record_delivery(stale, &tasks));
            let state = std::sync::Mutex::new(c);
            if !notice_first {
                assert!(state.lock().unwrap().record_delivery(tool.clone(), &tasks));
            }
            let report = flush_input_notices(&state, &chat, &tasks, fixed, usize::MAX, false).await;
            assert_eq!(report.committed, ["a"]);
            assert!(!state.lock().unwrap().record_delivery(tool, &tasks));
            assert!(!state.lock().unwrap().has_pending_for_wake());
            let notices = chat
                .items()
                .await
                .unwrap()
                .iter()
                .filter(|i| matches!(i, protocol::ConversationItem::BackgroundTaskNotice(_)))
                .count();
            assert_eq!(notices, usize::from(notice_first));
        }
    }

    #[tokio::test]
    async fn bg_contract_delivery_retry_compacted_receipt_before_budget() {
        use crate::session::actor::{flush_input_notices, NoticeFlush};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compact.jsonl");
        let chat = chat::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        let registry = TaskRegistry::new();
        let mut c = SessionTaskCoordinator::new();
        complete(&mut c, "old", true, 0);
        let (draft, ids) = c.reserve_next_batch(16, 16384).unwrap();
        let receipt = chat.append_background_task_notice(draft).await.unwrap();
        c.rollback_reservation(&ids, &receipt.delivery_id);
        chat.shutdown_history().await.unwrap();
        // Compact away the row while retaining the real meta sidecar.
        let system = serde_json::to_string(&protocol::ConversationItem::system("sys")).unwrap();
        std::fs::write(&path, format!("{system}\n")).unwrap();
        let chat = chat::ChatStateHandle::load(path, "sys".into())
            .await
            .unwrap();
        complete(&mut c, "new", false, 0);
        let fixed = c.input_tasks();
        let state = std::sync::Mutex::new(c);
        let report = flush_input_notices(&state, &chat, &registry, fixed, 0, false).await;
        assert_eq!(report.committed, ["old"]);
        assert_eq!(report.undelivered, ["new"]);
        assert!(matches!(report.stop, NoticeFlush::BudgetBlocked));
        {
            let c = state.lock().unwrap();
            let DeliveryState::Delivered { receipt: proof } = &c.get_task("old").unwrap().delivery
            else {
                panic!("missing delivery proof")
            };
            assert_eq!(
                proof.kind,
                DeliverySource::Notice {
                    delivery_id: receipt.delivery_id,
                    notice_seq: receipt.notice_seq,
                }
            );
        }
        assert!(!chat
            .items()
            .await
            .unwrap()
            .iter()
            .any(|i| matches!(i, protocol::ConversationItem::BackgroundTaskNotice(_))));
    }

    #[test]
    fn bg_contract_delivery_retry_counter_growth_keeps_full_batch() {
        // Find the exact two-entry threshold without assuming a particular JSON schema.
        let pair = || {
            let mut c = SessionTaskCoordinator::new();
            complete(&mut c, "a", false, 0);
            complete(&mut c, "b", false, 0);
            c
        };
        let mut low = 0;
        let mut high = DEFAULT_MAX_NOTICE_BYTES;
        while low < high {
            let mid = (low + high) / 2;
            if pair()
                .reserve_next_batch(16, mid)
                .is_some_and(|(_, ids)| ids.len() == 2)
            {
                high = mid;
            } else {
                low = mid + 1;
            }
        }
        let mut c = pair();
        let (first, ids) = c.reserve_next_batch(16, high).unwrap();
        assert_eq!(ids, ["a", "b"]);
        c.rollback_reservation(&ids, &first.delivery_id);
        for i in 0..100 {
            complete(&mut c, &format!("late-{i}"), false, 0);
        }
        let (retry, retried) = c
            .reserve_next_batch(16, high)
            .expect("same budget must fit after counter growth");
        assert_eq!(retry.delivery_id, first.delivery_id);
        assert_eq!(retried, ids);
        assert_eq!(retry.entries, first.entries);
        assert_eq!(retry.remaining_pending, 100);
        assert!(serde_json::to_vec(&retry).unwrap().len() + NOTICE_SEQ_BYTES <= high);
    }
}

#[cfg(test)]
#[test]
fn bg_contract_recovered_failure_requires_full_notice_and_excludes_live_cleanup() {
    let registry = TaskRegistry::new();
    for termination in [
        TerminationReason::InterruptedOnRestart,
        TerminationReason::Unknown,
    ] {
        let mut c = SessionTaskCoordinator::new();
        let mut snapshot = tests::dummy_snapshot("b", termination);
        snapshot.cleanup_unconfirmed = true;
        snapshot.owner_session_id = Some("s".into());
        c.on_task_completed(TaskCompleteEvent {
            id: "b".into(),
            snapshot: snapshot.clone(),
        });
        assert!(c.reserve_next_batch(16, 16384).is_none());
        assert_eq!(c.delivered_count(), 0);
        assert_eq!(
            c.check_snapshot(Some("s"), std::slice::from_ref(&snapshot))
                .report
                .unresolved
                .len(),
            1
        );
        registry.set_owner_session_id("s");
        c.recovered_failures.insert("b".into());
        let (draft, ids) = c.reserve_next_batch(16, 16384).unwrap();
        assert!(draft.entries[0].cleanup_unconfirmed);
        c.commit_batch_delivered(&ids, &draft.delivery_id, 1, None, &registry);
        assert_eq!(c.delivered_count(), 1);
        let lookup = c.receipt("b", None, DeliverySource::ToolResultCallId("kill".into()));
        assert!(!c.can_deliver(&snapshot, Some(&lookup)));
    }
}

#[test]
fn bg_contract_delivery_exhaustion_keeps_unverified_and_recovery_can_retry() {
    let registry = TaskRegistry::new();
    registry.set_owner_session_id("owner");
    let mut snapshot = tests::dummy_snapshot("exit-7", TerminationReason::Exited(7));
    snapshot.owner_session_id = registry.owner_session_id();
    snapshot.tool_call_id = Some("launch".into());
    let mut c = SessionTaskCoordinator::new();
    c.on_task_completed(TaskCompleteEvent {
        id: snapshot.id.clone(),
        snapshot: snapshot.clone(),
    });
    let (first, ids) = c.reserve_next_batch(16, 16384).unwrap();
    let old = c.check_version(Some("owner"), std::slice::from_ref(&snapshot));
    c.rollback_reservation(&ids, &first.delivery_id);
    assert!(!c.matches_version(&old));
    let (retry, repeated) = c.reserve_next_batch(16, 16384).unwrap();
    assert_eq!(retry.delivery_id, first.delivery_id);
    assert_eq!(ids, repeated);
    c.rollback_reservation(&ids, &retry.delivery_id);
    assert!(c.get_task(&snapshot.id).unwrap().delivery_exhausted);
    assert_eq!(c.pending_count(), 1);
    assert_eq!(c.delivered_count(), 0);
    assert!(c.reserve_next_batch(16, 16384).is_none());
    assert!(!c.has_pending_for_wake());
    assert_eq!(
        c.check_snapshot(Some("owner"), std::slice::from_ref(&snapshot))
            .report
            .unresolved
            .len(),
        1
    );
    let mut recovered = SessionTaskCoordinator::new();
    let launch = protocol::ConversationItem::assistant(
        "",
        vec![protocol::ToolCall {
            id: "launch".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        }],
    );
    recovered.restore_from_history(&[snapshot], &[launch], &registry);
    let (draft, ids) = recovered.reserve_next_batch(16, 16384).unwrap();
    assert_eq!(draft.entries[0].exit_code, Some(7));
    recovered.commit_batch_delivered(&ids, &draft.delivery_id, 1, None, &registry);
    assert_eq!(recovered.delivered_count(), 1);
}

#[derive(Clone, Debug)]
pub(crate) struct StallCandidate {
    pub(super) evidence: tools::StallEvidence,
    source: StallSource,
}

#[derive(Clone, Debug)]
enum StallSource {
    Builtin {
        meta: tools::ExecutedToolMetadata,
        call: String,
        key: serde_json::Value,
        proof: tools::StallDiagnostic,
    },
    Host {
        row: usize,
        content: std::sync::Arc<str>,
        reminder: Option<super::background_finish::ReminderId>,
    },
}

impl StallCandidate {
    pub(super) fn builtin(
        evidence: tools::StallEvidence,
        proof: tools::StallDiagnostic,
        meta: &tools::ExecutedToolMetadata,
        call: &str,
        key: serde_json::Value,
    ) -> Self {
        Self {
            evidence,
            source: StallSource::Builtin {
                meta: meta.clone(),
                call: call.into(),
                key,
                proof,
            },
        }
    }

    pub(super) fn host(
        evidence: tools::StallEvidence,
        row: usize,
        content: std::sync::Arc<str>,
        reminder: Option<super::background_finish::ReminderId>,
    ) -> Self {
        Self {
            evidence,
            source: StallSource::Host {
                row,
                content,
                reminder,
            },
        }
    }

    // Match the unique execution before consulting either byte range. Never
    // search command output for status text, even when withdrawing a row.
    fn builtin_row(&self, items: &[protocol::ConversationItem]) -> Option<usize> {
        let StallSource::Builtin {
            meta,
            call,
            key,
            proof,
        } = &self.source
        else {
            return None;
        };
        let mut rows = items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| match item {
                protocol::ConversationItem::ToolResult(r)
                    if r.display.as_ref()?.get("execution_key") == Some(key) =>
                {
                    Some((index, r))
                }
                _ => None,
            });
        let (index, r) = rows.next()?;
        (rows.next().is_none()
            && r.tool_call_id == *call
            && r.ok == Some(true)
            && meta.origin == tools::ExecutedToolOrigin::Builtin
            && matches!(meta.name.as_str(), "bash" | "get_task_output")
            && tools::parse_executed_tool_metadata(r.display.as_ref()).as_ref() == Some(meta)
            && proof.alert.visible_in(&r.content))
        .then_some(index)
    }

    pub(super) fn has_diagnostic(&self, items: &[protocol::ConversationItem]) -> bool {
        let StallSource::Builtin { proof, .. } = &self.source else {
            return false;
        };
        self.builtin_row(items).is_some_and(|i| {
            let protocol::ConversationItem::ToolResult(row) = &items[i] else {
                return false;
            };
            proof
                .task_id_line
                .as_ref()
                .is_some_and(|id| id.line == format!("task_id: {}\n", self.evidence.task_id))
                && proof.visible_in(&row.content)
        })
    }

    pub(super) fn withdraw(&mut self, items: &mut [protocol::ConversationItem]) -> bool {
        let Some(index) = self.builtin_row(items) else {
            return false;
        };
        let protocol::ConversationItem::ToolResult(row) = &mut items[index] else {
            return false;
        };
        let StallSource::Builtin { meta, proof, .. } = &mut self.source else {
            return false;
        };
        proof.material = None;
        let alert = &proof.alert;
        // Keep the byte positions of sibling stalls and terminal proofs
        // unchanged, including the offsets held in display metadata.
        // Bash already has a separate launch header. Do not insert a
        // second task ID, or overwrite the instructions after its alert.
        let mut replacement = String::new();
        if meta.name == "get_task_output" {
            let note = format!(
                "task_id: {}\n[diagnostic unavailable; check current output]\n",
                self.evidence.task_id
            );
            if note.len() <= alert.line.len() {
                replacement = note;
            }
        }
        replacement.extend(alert.line.bytes().skip(replacement.len()).map(|b| {
            if b == b'\n' {
                '\n'
            } else {
                ' '
            }
        }));
        row.content
            .replace_range(alert.offset..alert.offset + alert.line.len(), &replacement);
        true
    }

    pub(super) fn is_host(&self) -> bool {
        matches!(self.source, StallSource::Host { .. })
    }

    pub(super) fn remap(&mut self, map: &[Option<usize>]) {
        if let StallSource::Host { row, .. } = &mut self.source {
            *row = map.get(*row).copied().flatten().unwrap_or(usize::MAX);
        }
    }

    pub(super) fn reserved(&self, turn: &super::background_finish::BackgroundTurnState) -> bool {
        match &self.source {
            StallSource::Host {
                reminder: Some(id), ..
            } => turn.reserved(id),
            _ => true,
        }
    }
}

/// Only runtime candidates from this turn are eligible. Neither a history row
/// nor a process printing the same bytes can manufacture a candidate.
pub(super) fn visible_stalls(
    items: &[protocol::ConversationItem],
    candidates: &[StallCandidate],
) -> tools::StallView {
    use protocol::ConversationItem as Item;
    let mut view = tools::StallView::new();
    for c in candidates {
        let visible = match &c.source {
            StallSource::Host { row, content, .. } => {
                matches!(items.get(*row),Some(Item::SystemReminder(r)) if r.content==content.as_ref() && !r.compaction_summary)
            }
            StallSource::Builtin { .. } => c.has_diagnostic(items),
        };
        if visible
            && view
                .get(&c.evidence.task_id)
                .is_none_or(|old| old.stall_count < c.evidence.stall_count)
        {
            view.insert(c.evidence.task_id.clone(), c.evidence.clone());
        }
    }
    view
}

pub(super) struct TaskLayout {
    pub map: Vec<Option<usize>>,
    pub deferred: usize,
}

/// Sort notices without manufacturing terminal rows for a sampling request.
/// Only detached rows can be omitted under pressure. The original history
/// and its committed delivery identities are never modified.
pub(super) fn layout_task_evidence(
    req: &mut protocol::RequestBuilder,
    detached: &[String],
    fits: impl Fn(&protocol::ConversationRequest) -> bool,
) -> chat::ChatResult<TaskLayout> {
    let order = protocol::notice::notice_order(&req.items)
        .map_err(|_| chat::ChatError::PreconditionRejected)?;
    let mut map = vec![None; order.len()];
    for (new, &old) in order.iter().enumerate() {
        map[old] = Some(new);
    }
    if !order.iter().copied().eq(0..req.items.len()) {
        let rows = order.iter().map(|&i| req.items[i].clone()).collect();
        req.replace_projected_items(rows)
            .map_err(|_| chat::ChatError::ContentBudgetExceeded)?;
    }
    let mut deferred = 0;
    for task in detached.iter().rev() {
        if fits(req) {
            break;
        }
        let mut rows = req.items.clone();
        for item in &mut rows {
            if let protocol::ConversationItem::BackgroundTaskNotice(n) = item {
                let before = n.entries.len();
                n.entries.retain(|entry| &entry.task_id != task);
                if before != n.entries.len() {
                    n.summary.clear();
                    n.remaining_pending += 1;
                    deferred += 1;
                }
            }
        }
        if rows != req.items {
            req.replace_projected_items(rows)
                .map_err(|_| chat::ChatError::ContentBudgetExceeded)?;
        }
    }
    Ok(TaskLayout { map, deferred })
}

#[test]
fn bg_p0_stall_visibility() {
    use protocol::ConversationItem as Item;
    let evidence = tools::StallEvidence {
        task_id: "job".into(),
        owner_session_id: "s".into(),
        stall_count: 1,
        progress_version: 3,
    };
    let label = "task_id: job\n";
    let proof = tools::TaskVisibleProof {
        offset: label.len(),
        line: "suspected_stall".into(),
    };
    let meta = tools::ExecutedToolMetadata {
        version: tools::EXECUTED_TOOL_METADATA_VERSION,
        name: "bash".into(),
        origin: tools::ExecutedToolOrigin::Builtin,
        bridged: false,
    };
    let key = serde_json::json!(["batch", 0, "result"]);
    let mut row = protocol::ToolResultItem {
        tool_call_id: "call".into(),
        content: format!("{label}{}tail", proof.line),
        images: vec![],
        ok: Some(true),
        display: Some(
            serde_json::json!({(tools::EXECUTED_TOOL_METADATA_KEY):meta,"execution_key":key}),
        ),
        outcome: Some(protocol::InvocationOutcome::Succeeded),
        control: None,
    };
    let candidates = [StallCandidate::builtin(
        evidence.clone(),
        tools::StallDiagnostic {
            task_id_line: Some(tools::TaskVisibleProof {
                offset: 0,
                line: label.into(),
            }),
            material: Some(tools::TaskVisibleProof {
                offset: label.len() + proof.line.len(),
                line: "tail".into(),
            }),
            alert: proof,
        },
        &meta,
        "call",
        key,
    )];
    let view = |r| visible_stalls(&[Item::ToolResult(r)], &candidates);
    assert!(!visible_stalls(&[], &candidates).contains_key("job"));
    assert!(visible_stalls(&[Item::system_reminder(row.content.clone())], &candidates).is_empty());
    assert_eq!(view(row.clone()).get("job"), Some(&evidence));
    let mut mismatched = candidates.clone();
    mismatched[0].evidence.task_id = "other".into();
    assert!(visible_stalls(&[Item::ToolResult(row.clone())], &mismatched).is_empty());
    for (field, value) in [
        ("execution_key", serde_json::json!(["other", 0, "result"])),
        (
            tools::EXECUTED_TOOL_METADATA_KEY,
            serde_json::json!({"name":"read_file","version":1,"origin":"builtin","bridged":false}),
        ),
    ] {
        let mut other = row.clone();
        other.display.as_mut().unwrap()[field] = value;
        assert!(view(other).is_empty());
    }
    let mut stale = candidates[0].clone();
    let mut projected = [Item::ToolResult(row.clone())];
    assert!(stale.withdraw(&mut projected));
    assert!(visible_stalls(&projected, &candidates).is_empty());
    let Item::ToolResult(clean) = &projected[0] else {
        unreachable!()
    };
    assert!(clean.content.ends_with("tail"));
    assert!(!clean.content.contains("suspected_stall"));
    let mut missing_tail = row.clone();
    missing_tail.content.pop();
    assert!(view(missing_tail).is_empty());
    let mut cropped = row.clone();
    cropped.content.remove(0);
    assert!(view(cropped).is_empty());
    row.tool_call_id = "different".into();
    assert!(view(row).is_empty());
}

#[test]
fn bg_p0_stall_fragments_withdraw_exact_result_only() {
    use protocol::ConversationItem as Item;
    let alert = "wait_reason: suspected_stall\nidle_ms: 123456789\nstall_count: 123456789\n";
    // Historical receipts include the retired line. Proofs must still match their exact bytes.
    let prefix = format!("{alert}task_id: job\nauto_wake: true\ndetached: false\n");
    let suffix = "Use get_task_output. Tool success does not imply a successful command exit.\n";
    let meta = tools::ExecutedToolMetadata {
        version: tools::EXECUTED_TOOL_METADATA_VERSION,
        name: "bash".into(),
        origin: tools::ExecutedToolOrigin::Builtin,
        bridged: false,
    };
    let key = serde_json::json!(["batch", 0, 1, "result"]);
    let row = protocol::ToolResultItem {
        tool_call_id: "call".into(),
        content: format!("{prefix}{alert}{suffix}"),
        images: vec![],
        ok: Some(true),
        display: Some(
            serde_json::json!({(tools::EXECUTED_TOOL_METADATA_KEY):meta,"execution_key":key}),
        ),
        outcome: Some(protocol::InvocationOutcome::Succeeded),
        control: None,
    };
    let mut candidate = StallCandidate::builtin(
        tools::StallEvidence {
            task_id: "job".into(),
            owner_session_id: "s".into(),
            stall_count: 1,
            progress_version: 0,
        },
        tools::StallDiagnostic {
            task_id_line: None,
            alert: tools::TaskVisibleProof {
                offset: prefix.len(),
                line: alert.into(),
            },
            material: None,
        },
        &meta,
        "call",
        key,
    );
    let mut other = row.clone();
    other.display.as_mut().unwrap()["execution_key"] = serde_json::json!(["batch", 0, 2, "other"]);
    let mut altered = row.clone();
    altered
        .content
        .replace_range(prefix.len()..prefix.len() + 1, "X");
    assert!(!candidate.withdraw(&mut [Item::ToolResult(altered)]));
    let mut wrong = [Item::ToolResult(other.clone())];
    assert!(!candidate.withdraw(&mut wrong));
    let mut duplicate = [Item::ToolResult(row.clone()), Item::ToolResult(row.clone())];
    assert!(!candidate.withdraw(&mut duplicate));
    let mut items = [Item::ToolResult(other.clone()), Item::ToolResult(row)];
    assert!(!candidate.has_diagnostic(&items));
    assert!(candidate.withdraw(&mut items));
    assert_eq!(items[0], Item::ToolResult(other));
    let Item::ToolResult(clean) = &items[1] else {
        unreachable!()
    };
    assert!(clean.content.starts_with(&prefix) && clean.content.ends_with(suffix));
    assert!(clean.content[prefix.len()..prefix.len() + alert.len()]
        .trim()
        .is_empty());
}
