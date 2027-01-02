//! Pure decisions for a logical turn. The actor rechecks snapshot equality before
//! accepting a decision. Only the worker knows which request actually submitted.
use super::{FrozenTurn, InboxProbe, SessionCommand, SteerLease, TurnCtx, TurnOutcome};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{
    tasks::{DeliveryState, SessionTaskRecord},
    TurnKey,
};
use protocol::{
    BackgroundReportReason, BackgroundReportStatus, BackgroundReportTermination,
    BackgroundTaskReport, BackgroundTaskReportEntry,
};
use tools::{TaskPhase, TaskRecordSnapshot, TerminationReason};

pub(super) const DEFAULT_CHILD_MAX_TURNS: u32 = 100;

/// Providers currently expose a text final channel. Decode the entire buffered
/// message, including trailing input checks. The task list comes from the host.
pub(super) fn retention_answer(
    raw: &str,
    offered: &[String],
    current: &[String],
) -> Result<String, &'static str> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Reply {
        answer: String,
        retain_task_ids: Vec<String>,
    }
    if offered != current || current.is_empty() {
        return Err("The running task list changed.");
    }
    // Serde also accepts positional sequences for structs. The wire contract
    // permits only an object, including on text-only provider adapters.
    if !raw.trim_start().starts_with('{') {
        return Err("Expected a single JSON object.");
    }
    let mut reply: Reply = serde_json::from_str(raw)
        .map_err(|_| "Expected one complete JSON object with answer and retain_task_ids.")?;
    if reply.answer.trim().is_empty() {
        return Err("The answer must be nonempty.");
    }
    reply.retain_task_ids.sort();
    if reply.retain_task_ids != current {
        return Err("Missing, duplicate or unowned task ID in retain_task_ids.");
    }
    Ok(reply.answer)
}

pub(super) fn effective_block_limit(
    policy: tools::FinishPolicy,
    configured: Option<u32>,
) -> Option<u32> {
    match policy {
        tools::FinishPolicy::HeadlessBlock | tools::FinishPolicy::InteractiveRoot => {
            configured.or(Some(DEFAULT_CHILD_MAX_TURNS))
        }
        _ => configured,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TaskAction {
    Wait(TaskPhase),
    Deliver,
    AwaitDelivery,
}

/// Structural versions cover only decision inputs. Growing logs do not
/// invalidate a check, while even a reservation or proof change does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TaskCheckSnapshot {
    pub branch: u64,
    pub report: BackgroundTaskReport,
    pub actions: BTreeMap<String, TaskAction>,
    pub(super) stall_rounds: BTreeMap<String, u64>,
    pub(super) retry_reason: Option<String>,
    task_version: BTreeMap<String, (TaskPhase, bool, DeliveryState)>,
}

impl TaskCheckSnapshot {
    pub(super) fn pending_cleanup(&self) -> Option<&str> {
        self.report
            .unresolved
            .iter()
            .find(|entry| {
                entry.cleanup_unconfirmed
                    && entry.phase != Some(protocol::BackgroundReportPhase::Terminal)
            })
            .map(|entry| entry.task_id.as_str())
    }

    pub(super) fn push(
        &mut self,
        t: &TaskRecordSnapshot,
        local: Option<&SessionTaskRecord>,
        can_observe: bool,
    ) {
        let delivery = local.map_or(DeliveryState::Pending, |r| r.delivery.clone());
        self.task_version
            .insert(t.id.clone(), (t.phase, t.detached, delivery.clone()));
        let terminal = t.phase == TaskPhase::Terminal;
        // The coordinator validates the owner and the persisted terminal row.
        if terminal && can_observe && matches!(delivery, DeliveryState::Delivered { .. }) {
            return;
        }
        let entry = report_entry(t);
        if t.detached {
            if terminal {
                self.report.detached_finished.push(entry);
            } else {
                self.report.detached_running.push(entry);
            }
            return;
        }
        self.report.unresolved.push(entry);
        let action = if !can_observe || local.is_some_and(|r| r.delivery_exhausted) {
            TaskAction::Wait(t.phase)
        } else {
            match delivery {
                DeliveryState::Reserved { .. } => TaskAction::AwaitDelivery,
                DeliveryState::Delivered { .. } => TaskAction::Wait(t.phase),
                DeliveryState::Pending => TaskAction::Deliver,
                DeliveryState::DiscardedBranch => {
                    unreachable!("discarded tasks filtered before projection")
                }
            }
        };
        self.actions.insert(t.id.clone(), action);
    }

    /// Select one independently committable task. On success the actor repeats
    /// the check against a fresh cut before deciding the remaining items.
    pub(super) fn next_handoff(
        &mut self,
        registry: &tools::TaskRegistry,
        submission: Option<&str>,
        key: &TurnKey,
        owner: &str,
        expected: Option<&tools::OwnerKey>,
        hard_limit: bool,
    ) -> Option<(Arc<tools::TransferReservation>, protocol::TransferReceipt)> {
        use crate::subagents::task_policy::{finish_action, FinishAction};
        let fallback = submission.is_none();
        let context = match submission {
            Some(text) => registry.service_context(text),
            None => registry.fallback_context(),
        };
        let mut failures = Vec::new();
        for task in &self.report.unresolved {
            let id = &task.task_id;
            if self.actions.get(id) != Some(&TaskAction::Wait(TaskPhase::Running))
                || !registry.retainable(id)
                || (hard_limit
                    && !registry.belongs_to_turn(id, owner, &key.prompt_id, key.generation))
            {
                continue;
            }
            let round = registry
                .stall_round(id)
                .filter(|_| !registry.stall_reminded(id));
            match finish_action(
                TaskPhase::Running,
                round.is_some(),
                context.is_some(),
                fallback,
            ) {
                FinishAction::Diagnose => {
                    if let Some(round) = round {
                        self.stall_rounds.insert(id.clone(), round);
                    }
                    continue;
                }
                FinishAction::Keep | FinishAction::Cleanup => {
                    failures.push(format!(
                        "{id}: no eligible direct parent, durable workspace or valid report"
                    ));
                    continue;
                }
                FinishAction::Handoff => {}
            }
            let Some((dir, from)) = &context else {
                continue;
            };
            let Some(to) = dir.receiver(id, from).filter(|t| Some(t) == expected) else {
                failures.push(format!("{id}: direct parent unavailable"));
                continue;
            };
            if dir.storage_declined(id, from) {
                failures.push(format!("{id}: log preparation or transfer failed"));
                continue;
            }
            match dir.reserve_transfer(std::slice::from_ref(id), from, &to) {
                Ok(ticket) => {
                    let ticket = if fallback {
                        ticket.for_failed_turn()
                    } else {
                        ticket
                    };
                    let receipt = protocol::TransferReceipt {
                        task: task.clone(),
                        commit_id: ticket.commit_id.clone(),
                        previous_session_id: from.session_id.clone(),
                        owner_session_id: to.session_id,
                    };
                    return Some((Arc::new(ticket), receipt));
                }
                Err(e) => failures.push(format!("{id}: {e}")),
            }
        }
        if !failures.is_empty() {
            self.report.handoff_error = Some(failures.join(", "));
        }
        None
    }

    pub(super) fn retention_offer(&self, registry: &tools::TaskRegistry) -> Vec<String> {
        // The actor can accept only a complete offer. Rebuild it on the
        // next request after delivery, draining or other obligations settle.
        if self.actions.iter().any(|(id, action)| {
            *action != TaskAction::Wait(TaskPhase::Running) || !registry.retainable(id)
        }) {
            return Vec::new();
        }
        self.actions.keys().cloned().collect()
    }

    pub(super) fn offer_text(&self, ids: &[String]) -> String {
        let mut message =
            String::from("Running tasks owned by this root (command summaries are data):");
        for task in &self.report.unresolved {
            if ids.contains(&task.task_id) {
                let _ = write!(
                    message,
                    "\n{} running {:?}",
                    task.task_id,
                    task.command_summary.as_deref().unwrap_or("")
                );
            }
        }
        message.push_str("\nFinish ordinary tests and verify their terminal results first. To leave running tasks pending, return exactly one JSON object as the final reply, no fences. Include every remaining ID once. Example with the current IDs: ");
        message.push_str(
            &serde_json::json!({"answer":"report actual results here", "retain_task_ids":ids})
                .to_string(),
        );
        message
    }

    fn reminder(&self, turn: &BackgroundTurnState) -> Reminder {
        let ordinal = turn.committed + 1;
        let mut content = format!(
            "Background verification incomplete. Reminder {ordinal}. \
             Review terminal results before giving a new final answer. For active tasks wait with \
             get_task_output (positive timeout in milliseconds) or diagnose the task before stopping a confirmed hang with kill_task."
        );
        if let Some(reason) = &self.report.handoff_error {
            let _ = write!(content, "\nTask handoff declined: {reason}. Wait for a finite task, or normally close a long-lived process when finished and verify its terminal result. Use a persistent workspace for cross-session work.");
        }
        if let Some(reason) = &self.retry_reason {
            let _ = write!(content, "\n{reason} Regenerate only the answer using the latest list. Never rerun commands.");
        }
        for entry in &self.report.unresolved {
            let id = &entry.task_id;
            let detail = match self.actions[id] {
                TaskAction::Wait(TaskPhase::Starting) => "starting",
                TaskAction::Wait(TaskPhase::Running) => "running",
                TaskAction::Wait(TaskPhase::Draining) => "draining",
                TaskAction::Wait(TaskPhase::Terminal) => "termination unconfirmed",
                TaskAction::Deliver | TaskAction::AwaitDelivery => {
                    "terminal result not yet delivered"
                }
            };
            let _ = write!(content, "\n{id}: {:?} ({detail})", entry.status);
        }
        Reminder {
            actions: self.actions.clone(),
            stall_rounds: self.stall_rounds.clone(),
            id: ReminderId {
                key: turn.key.clone(),
                ordinal,
            },
            content,
        }
    }
}

/// Render only lifecycle fields from the live registry, never raw wait errors.
pub(super) fn append_unverified(
    message: &mut String,
    id: &str,
    record: Option<&TaskRecordSnapshot>,
    timed_out: bool,
) {
    let _ = write!(message, "\nUnverified · {id} · ");
    let Some(record) = record else {
        message.push_str("task record unavailable");
        return;
    };
    let entry = report_entry(record);
    if let Some(reason) = entry.termination_reason {
        if reason == BackgroundReportTermination::Unknown {
            message.push_str("termination unknown");
        } else {
            let _ = write!(message, "{reason:?}");
        }
    } else {
        let _ = write!(message, "{:?}", record.phase);
    }
    if let Some(code) = entry.exit_code {
        let _ = write!(message, " exit {code}");
    }
    if let Some(signal) = entry.signal {
        let _ = write!(message, " signal {signal}");
    }
    if timed_out {
        message.push_str(" · cleanup unconfirmed (deadline reached)");
    } else if entry.cleanup_unconfirmed {
        message.push_str(" · cleanup unconfirmed");
    } else if record.phase == TaskPhase::Terminal {
        message.push_str(" · cleanup confirmed");
    }
    if entry.output_drain_incomplete {
        message.push_str(" · output drain incomplete");
    }
}

fn report_entry(t: &TaskRecordSnapshot) -> BackgroundTaskReportEntry {
    use protocol::BackgroundReportPhase as P;
    use BackgroundReportStatus as S;
    use BackgroundReportTermination as T;
    use TerminationReason as R;
    let mut exit_code = None;
    let mut signal = None;
    let (status, termination_reason) = if t.phase != TaskPhase::Terminal {
        (S::Running, None)
    } else {
        match t.termination {
            Some(R::Exited(code)) => {
                exit_code = Some(code);
                (
                    if code == 0 && !t.output_drain_incomplete && !t.cleanup_unconfirmed {
                        S::Completed
                    } else {
                        S::Failed
                    },
                    Some(T::Exited),
                )
            }
            Some(R::Signaled(sig)) => {
                signal = Some(sig);
                (S::Failed, Some(T::Signaled))
            }
            Some(R::TimedOut) => (S::TimedOut, Some(T::TimedOut)),
            Some(R::UserStopped) => (S::StoppedByUser, Some(T::UserStopped)),
            Some(R::ModelStopped) => (S::StoppedByModel, Some(T::ModelStopped)),
            Some(R::SessionClosed) => (S::SessionClosed, Some(T::SessionClosed)),
            Some(R::InterruptedOnRestart) => {
                (S::InterruptedOnRestart, Some(T::InterruptedOnRestart))
            }
            Some(R::WaitError(_)) => (S::Unknown, Some(T::WaitError)),
            Some(R::Unknown) | None => (S::Unknown, Some(T::Unknown)),
        }
    };
    BackgroundTaskReportEntry {
        task_id: t.id.clone(),
        origin_session_id: t.provenance.as_ref().map(|p| p.origin_session_id.clone()),
        origin_agent_path: t.provenance.as_ref().map(|p| p.origin_agent_path.clone()),
        status,
        phase: Some(match t.phase {
            TaskPhase::Starting => P::Starting,
            TaskPhase::Running => P::Running,
            TaskPhase::Draining => P::Draining,
            TaskPhase::Terminal => P::Terminal,
        }),
        command_summary: Some(protocol::background_command_summary(&t.command)),
        exit_code,
        signal,
        termination_reason,
        cleanup_unconfirmed: t.cleanup_unconfirmed,
        output_drain_incomplete: t.output_drain_incomplete,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReminderId {
    key: TurnKey,
    pub(super) ordinal: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Reminder {
    pub(super) stall_rounds: BTreeMap<String, u64>,
    pub actions: BTreeMap<String, TaskAction>,
    pub id: ReminderId,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BackgroundTurnState {
    pub(super) key: TurnKey,
    committed: u64,
    pending: Option<ReminderId>,
    pub(super) vetoed: Option<u64>,
    latest: Option<WorkSubmission>,
    pub(super) offered: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkSubmission {
    sample: u64,
    branch: u64,
    /// Only tasks in the committed handoff may still be running at submission.
    running: Vec<String>,
}

impl BackgroundTurnState {
    pub fn new(key: TurnKey) -> Self {
        Self {
            key,
            committed: 0,
            pending: None,
            vetoed: None,
            latest: None,
            offered: Vec::new(),
        }
    }

    /// Record only an accepted finish veto, never a speculative probe or wait.
    pub fn veto(&mut self, sample: u64) {
        self.vetoed = Some(sample.max(self.vetoed.unwrap_or_default()));
    }

    pub fn reserve(&mut self, id: &ReminderId) -> bool {
        if id.key != self.key || id.ordinal != self.committed + 1 {
            return false;
        }
        self.pending = Some(id.clone());
        true
    }

    pub fn reserved(&self, id: &ReminderId) -> bool {
        self.pending.as_ref() == Some(id)
    }

    pub fn release(&mut self, id: &ReminderId) {
        if self.pending.as_ref() == Some(id) {
            self.pending = None;
        }
    }

    /// Count reminders once per submitted request, independent of terminal delivery.
    pub fn submitted(
        &mut self,
        sample: u64,
        included: Option<&ReminderId>,
        cut: &TaskCheckSnapshot,
    ) {
        if self
            .latest
            .as_ref()
            .is_some_and(|last| last.sample >= sample)
        {
            return;
        }
        if included.is_some() && self.pending.as_ref() == included {
            self.committed += 1;
        }
        self.pending = None;
        self.latest = Some(WorkSubmission {
            sample,
            branch: cut.branch,
            running: cut.actions.keys().cloned().collect(),
        });
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TurnLimits {
    pub finish_policy: tools::FinishPolicy,
    pub intervening: bool,
    pub hard_stop: Option<BackgroundReportReason>,
}

#[derive(Debug)]
pub(super) enum CheckCause<'a> {
    /// Only the final answer channel supplies text. Paused fallback is None.
    Finish {
        sample: u64,
        final_text: Option<&'a str>,
    },
    Batch,
    HardLimit(BackgroundReportReason),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CheckDecision {
    Continue,
    Remind(Reminder),
    Allow,
    Error(BackgroundReportReason),
}

pub(super) fn evaluate(
    turn: &BackgroundTurnState,
    snapshot: &TaskCheckSnapshot,
    cause: &CheckCause<'_>,
    limits: &TurnLimits,
) -> CheckDecision {
    use CheckDecision::*;
    let stop = match cause {
        CheckCause::HardLimit(reason) => Some(*reason),
        _ => limits.hard_stop,
    };
    if !snapshot.actions.is_empty() || snapshot.retry_reason.is_some() {
        if let Some(reason) = stop {
            return Error(reason);
        }
        // Terminal publication is immutable. A recovered failure eligible
        // for a host notice instead has a delivery action.
        if snapshot
            .actions
            .values()
            .any(|action| *action == TaskAction::Wait(TaskPhase::Terminal))
        {
            return Error(BackgroundReportReason::DeliveryError);
        }
        if limits.intervening || matches!(cause, CheckCause::Batch) {
            return Continue;
        }
        return Remind(snapshot.reminder(turn));
    }
    if stop.is_none() && (limits.intervening || matches!(cause, CheckCause::Batch)) {
        return Continue;
    }
    if limits.finish_policy.blocks() {
        if let Some(boundary) = turn.vetoed {
            let valid = match (cause, &turn.latest) {
                (
                    CheckCause::Finish {
                        sample,
                        final_text: Some(text),
                    },
                    Some(last),
                ) => {
                    *sample > boundary
                        && *sample == last.sample
                        && !text.trim().is_empty()
                        && last.branch == snapshot.branch
                        && last.running.iter().all(|id| {
                            snapshot
                                .report
                                .handoffs
                                .iter()
                                .any(|r| r.task.task_id == *id)
                        })
                }
                _ => false,
            };
            if !valid {
                return Error(BackgroundReportReason::MissingReport);
            }
        }
    }
    // Preserve the caller's original outcome (including hard stops).
    Allow
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InputState {
    Empty,
    Ready,
    Leased,
    Editing,
    Ineligible,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct InputProbe {
    pub version: u64,
    pub state: InputState,
}

#[derive(Clone)]
pub struct InputTicket {
    pub(super) veto: Option<u64>,
    pub(super) key: TurnKey,
    pub(super) session: String,
    pub(super) local: InputProbe,
    pub(super) inbox: InboxProbe,
}

pub enum InputClaim {
    Granted(SteerLease),
    AgentOnly,
    BudgetDenied,
    Retry,
    Interrupted,
    Failed(String),
}

/// Refusal closes the turn without admitting input or requesting a correction.
/// Like a paused fallback, it cannot supply a fresh report after a veto.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReportChannel {
    Final,
    Fallback,
    Refusal,
}

pub struct BackgroundCheck {
    pub(super) session: String,
    pub(super) generation: u64,
    pub(super) turn: BackgroundTurnState,
    pub(super) sample: u64,
    pub(super) candidate: TurnOutcome,
    pub(super) hard_stop: Option<BackgroundReportReason>,
    pub(super) batch: bool,
    pub(super) block_limit_reached: bool,
    pub(super) cleanup_expired: bool,
    pub(super) channel: ReportChannel,
}

impl BackgroundCheck {
    pub(super) fn finish(
        ctx: &TurnCtx,
        turn: BackgroundTurnState,
        sample: u64,
        candidate: TurnOutcome,
        hard_stop: Option<BackgroundReportReason>,
    ) -> Self {
        Self {
            session: ctx.executor_session_id.clone(),
            generation: ctx
                .inbox_drainer
                .as_ref()
                .map_or(0, |d| d.runtime_generation()),
            turn,
            sample,
            candidate,
            hard_stop,
            batch: false,
            block_limit_reached: false,
            cleanup_expired: false,
            channel: ReportChannel::Final,
        }
    }
}

#[derive(Clone)]
pub struct EndTicket {
    pub(super) transfer: Option<Arc<tools::TransferReservation>>,
    pub(super) input: InputTicket,
    pub(super) revision: u64,
    pub(super) observation: super::tasks::CheckVersion,
    pub(super) frozen: Arc<FrozenTurn>,
}

pub enum BackgroundAnswer {
    ContinueInput(InputTicket),
    ContinueWithEvidence(Box<Evidence>),
    Ready(EndTicket),
    Interrupted,
    Failed(String),
}

pub struct Evidence {
    pub(super) cut: TaskCheckSnapshot,
    pub(super) reminder: Option<Reminder>,
    pub(super) input: InputTicket,
}

pub enum CommitAnswer {
    Transferred(Option<BackgroundReportReason>),
    /// One task was excluded from this answer. Re-read the remaining set
    /// without consuming the retry budget for conflicting global snapshots.
    Deferred,
    Retry,
    Interrupted,
    Committed(Arc<FrozenTurn>),
    Failed(String),
}

async fn exchange<T>(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    command: impl FnOnce(oneshot::Sender<T>) -> SessionCommand,
    interrupted: T,
    failed: impl FnOnce(String) -> T,
) -> T {
    if cancel.is_cancelled() {
        return interrupted;
    }
    let (tx, rx) = oneshot::channel();
    if ctx.cmd_tx.send(command(tx)).is_err() {
        return failed("session actor closed".into());
    }
    tokio::select! {
        biased;
        reply=rx=>reply.unwrap_or_else(|_|failed("session actor dropped background receipt".into())),
        _=cancel.cancelled()=>interrupted,
    }
}

impl TurnCtx {
    pub(super) async fn check_background_turn(
        &self,
        request: BackgroundCheck,
        cancel: &CancellationToken,
    ) -> BackgroundAnswer {
        exchange(
            self,
            cancel,
            |respond_to| SessionCommand::CheckBackgroundTurn {
                request: Box::new(request),
                respond_to,
            },
            BackgroundAnswer::Interrupted,
            BackgroundAnswer::Failed,
        )
        .await
    }

    pub(super) async fn commit_background_turn(
        &self,
        ticket: EndTicket,
        cancel: &CancellationToken,
    ) -> CommitAnswer {
        if let Some(transfer) = &ticket.transfer {
            tokio::select! {
                _=cancel.cancelled()=>return CommitAnswer::Interrupted,
                ready=tokio::time::timeout(tools::SHUTDOWN_BUDGET,transfer.prepare())=>{
                    if !matches!(ready,Ok(Ok(()))){transfer.decline();return CommitAnswer::Retry;}
                }
            }
        }
        exchange(
            self,
            cancel,
            |respond_to| SessionCommand::CommitBackgroundTurn {
                ticket: Box::new(ticket),
                respond_to,
            },
            CommitAnswer::Interrupted,
            CommitAnswer::Failed,
        )
        .await
    }

    pub(super) async fn claim_background_input(
        &self,
        input: InputTicket,
        cancel: &CancellationToken,
    ) -> InputClaim {
        exchange(
            self,
            cancel,
            |respond_to| SessionCommand::ClaimBackgroundInput { input, respond_to },
            InputClaim::Interrupted,
            InputClaim::Failed,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::super::tasks::{tests::dummy_snapshot, SessionTaskCoordinator};
    use super::*;
    use tools::{TaskCompleteEvent, TaskOrigin, TaskRegistry};

    #[test]
    fn bg_p0_external_incomplete_output_is_not_completed() {
        let mut record = dummy_snapshot("b-output", TerminationReason::Exited(0));
        record.output_drain_incomplete = true;
        let report = report_entry(&record);
        let notice = super::super::tasks::completion_to_notice_entry(
            &record.id,
            &TaskCompleteEvent {
                id: record.id.clone(),
                snapshot: record.clone(),
            },
        );
        assert_eq!((report.exit_code, notice.exit_code), (Some(0), Some(0)));
        assert_eq!(
            (report.status, notice.status),
            (
                BackgroundReportStatus::Failed,
                protocol::BackgroundTaskNoticeStatus::Failed
            )
        );
        assert!(notice
            .output_note
            .unwrap()
            .contains("output drain incomplete"));
    }

    #[test]
    fn bg_p0_finish_policy_limits() {
        use tools::FinishPolicy::*;
        assert_eq!(effective_block_limit(HeadlessBlock, None), Some(100));
        assert_eq!(effective_block_limit(HeadlessBlock, Some(6)), Some(6));
        assert_eq!(effective_block_limit(ChildBlock, Some(7)), Some(7));
        assert_eq!(effective_block_limit(InteractiveRoot, None), Some(100));
        assert_eq!(effective_block_limit(InteractiveRoot, Some(6)), Some(6));
        assert_eq!(effective_block_limit(InteractiveRoot, Some(150)), Some(150));
    }

    #[test]
    fn bg_p1_root_retention_defers_offer_until_delivery() {
        let registry = TaskRegistry::new();
        registry.set_owner_session_id("root");
        let id =
            registry.insert_test_task("service", Default::default(), tools::TaskStatus::Running);
        let service = registry.record_snapshot(&id).unwrap();
        let job = registry.insert_test_task("job", Default::default(), tools::TaskStatus::Running);
        let failed = registry
            .commit_terminal(&job, TerminationReason::Exited(7), false, false, None)
            .unwrap();
        let mut coordinator = SessionTaskCoordinator::new();
        coordinator.on_task_completed(TaskCompleteEvent {
            id: failed.id.clone(),
            snapshot: failed.clone(),
        });
        let records = [service, failed];
        let pending = coordinator.check_snapshot(Some("root"), &records);
        assert_eq!(pending.actions[&job], TaskAction::Deliver);
        assert!(pending.retention_offer(&registry).is_empty());
        let (draft, ids) = coordinator.reserve_next_batch(16, 16384).unwrap();
        let reserved = coordinator.check_snapshot(Some("root"), &records);
        assert_eq!(reserved.actions[&job], TaskAction::AwaitDelivery);
        assert!(reserved.retention_offer(&registry).is_empty());
        coordinator.commit_batch_delivered(&ids, &draft.delivery_id, 1, None, &registry);
        let delivered = coordinator.check_snapshot(Some("root"), &records);
        assert_eq!(delivered.retention_offer(&registry), [id]);
    }

    fn state(id: &str) -> BackgroundTurnState {
        BackgroundTurnState::new(TurnKey {
            prompt_id: id.into(),
            generation: 1,
        })
    }

    fn task(id: &str, phase: TaskPhase, detached: bool) -> TaskRecordSnapshot {
        let mut t = dummy_snapshot(id, TerminationReason::Exited(7));
        t.detached = detached;
        t.phase = phase;
        t.command = "cargo test --secret".into();
        if phase != TaskPhase::Terminal {
            t.termination = None;
            t.finished_at_ms = None;
        }
        t
    }

    fn snapshot(tasks: &[TaskRecordSnapshot]) -> TaskCheckSnapshot {
        SessionTaskCoordinator::new().check_snapshot(None, tasks)
    }

    fn finish(seq: u64, text: &str) -> CheckCause<'_> {
        CheckCause::Finish {
            sample: seq,
            final_text: Some(text),
        }
    }

    #[test]
    fn bg_p1_retention_protocol_rejects_stale_and_invalid_answers() {
        let ids = vec!["b-7".into(), "b-8".into()];
        let valid = r#"{"answer":"ok","retain_task_ids":["b-8","b-7"]}"#;
        assert_eq!(retention_answer(valid, &ids, &ids).unwrap(), "ok");
        assert!(retention_answer(valid, &ids[..1], &ids).is_err());
        assert!(retention_answer(valid, &ids, &[]).is_err());
        for invalid in [
            "b-7 b-8",
            "{}",
            r#"["ok",["b-7","b-8"]]"#,
            r#"{"answer":"ok","retain_task_ids":["b-7","b-7"]}"#,
            r#"{"answer":"ok","retain_task_ids":["b-7"]}"#,
            r#"{"answer":"ok","retain_task_ids":["b-7","foreign"]}"#,
            r#"{"answer":"ok","retain_task_ids":"b-7"}"#,
            r#"{"answer":"ok","retain_task_ids":["b-8","b-7"],"extra":true}"#,
            &format!("plain {valid}"),
            &format!("{valid}{valid}"),
            &format!("{}{}{}", "\x60\x60\x60", valid, "\x60\x60\x60"),
            &valid[..valid.len() - 1],
        ] {
            assert!(retention_answer(invalid, &ids, &ids).is_err(), "{invalid}");
        }
    }

    #[test]
    fn bg_contract_detached_frozen_phase() {
        for (phase, expected) in [
            (TaskPhase::Starting, "starting"),
            (TaskPhase::Running, "running"),
            (TaskPhase::Draining, "draining"),
        ] {
            let snap = snapshot(&[task("service", phase, true)]);
            let mut entry = serde_json::to_value(&snap.report.detached_running[0]).unwrap();
            assert_eq!(entry["phase"], expected);
            assert_eq!(entry["status"], "running");
            entry.as_object_mut().unwrap().remove("phase");
            let legacy: BackgroundTaskReportEntry = serde_json::from_value(entry.clone()).unwrap();
            assert_eq!(serde_json::to_value(legacy).unwrap(), entry);
        }
    }

    #[test]
    fn bg_contract_decision_table() {
        use TaskPhase::*;
        let mut turn = state("turn");
        let limits = TurnLimits {
            finish_policy: tools::FinishPolicy::HeadlessBlock,
            ..Default::default()
        };
        let mut records = vec![
            task("prior", Starting, false),
            task("running", Running, false),
            task("drain", Draining, false),
            task("unknown", Terminal, false),
            task("cleanup", Terminal, false),
            task("server", Running, true),
            task("failed", Terminal, true),
        ];
        records[3].termination = Some(TerminationReason::Unknown);
        records[4].cleanup_unconfirmed = true;
        for origin in [TaskOrigin::Unknown, TaskOrigin::CleanupOnly] {
            let mut t = task("foreground", Running, false);
            t.origin = origin;
            records.push(t);
        }
        let mut other = task("copy", Running, false);
        other.owner_session_id = Some("parent".into());
        records.push(other);
        let mut stale = task("discard", Running, false);
        stale.origin_branch_active = false;
        records.push(stale);
        let snap = snapshot(&records);
        assert_eq!(snap.report.unresolved.len(), 5);
        assert_eq!(snap.report.detached_running.len(), 1);
        assert_eq!(snap.report.detached_finished.len(), 1);
        let failed = &snap.report.detached_finished[0];
        assert_eq!(failed.exit_code, Some(7));
        assert_eq!(failed.command_summary.as_deref(), Some("cargo test"));
        assert_eq!(failed.status, BackgroundReportStatus::Failed);
        assert_eq!(
            evaluate(&turn, &snap, &finish(1, "fixed"), &limits),
            CheckDecision::Error(BackgroundReportReason::DeliveryError)
        );
        let pending = snapshot(&records[..3]);
        let decision = evaluate(&turn, &pending, &finish(1, "fixed"), &limits);
        let CheckDecision::Remind(ref reminder) = decision else {
            panic!()
        };
        for word in [
            "prior",
            "drain",
            "get_task_output",
            "positive timeout in milliseconds",
            "kill_task",
            "Reminder 1.",
        ] {
            assert!(reminder.content.contains(word));
        }
        assert_eq!(
            evaluate(&turn, &snapshot(&records[5..]), &finish(1, ""), &limits),
            CheckDecision::Allow
        );
        assert_eq!(
            evaluate(
                &turn,
                &pending,
                &finish(1, ""),
                &TurnLimits {
                    intervening: true,
                    ..limits
                }
            ),
            CheckDecision::Continue
        );
        assert_eq!(
            evaluate(
                &turn,
                &snap,
                &finish(1, ""),
                &TurnLimits {
                    finish_policy: tools::FinishPolicy::InteractiveRoot,
                    ..limits
                }
            ),
            CheckDecision::Error(BackgroundReportReason::DeliveryError)
        );
        let mut c = SessionTaskCoordinator::new();
        let registry = TaskRegistry::new();
        let done = [
            task("job", Terminal, false),
            task("service", Terminal, true),
        ];
        for t in &done {
            c.on_task_completed(TaskCompleteEvent {
                id: t.id.clone(),
                snapshot: t.clone(),
            });
        }
        let pending = c.check_snapshot(None, &done);
        assert_eq!(pending.actions["job"], TaskAction::Deliver);
        let (draft, ids) = c.reserve_next_batch(16, 16384).unwrap();
        assert_eq!(
            c.check_snapshot(None, &done).actions["job"],
            TaskAction::AwaitDelivery
        );
        c.commit_batch_delivered(&ids, &draft.delivery_id, 1, None, &registry);
        assert_eq!(ids, ["job"]);
        let (service_draft, service_ids) = c.reserve_next_batch(16, 16384).unwrap();
        assert_eq!(service_ids, ["service"]);
        c.commit_batch_delivered(&service_ids, &service_draft.delivery_id, 2, None, &registry);
        let delivered = c.check_snapshot(None, &done);
        assert!(delivered.actions.is_empty());
        assert_ne!(pending, delivered);
        assert_eq!(pending.report.unresolved[0].exit_code, Some(7));
        let seen = delivered;
        assert!(seen.report.detached_finished.is_empty());
        turn.veto(2);
        assert_eq!(
            evaluate(&turn, &seen, &finish(2, "old"), &limits),
            CheckDecision::Error(BackgroundReportReason::MissingReport)
        );
        turn.submitted(3, None, &seen);
        for cause in [
            finish(1, "old"),
            finish(3, "  "),
            CheckCause::Finish {
                sample: 3,
                final_text: None,
            },
        ] {
            let CheckDecision::Error(missing_answer) = evaluate(&turn, &seen, &cause, &limits)
            else {
                panic!()
            };
            assert_eq!(missing_answer, BackgroundReportReason::MissingReport);
        }
        let valid_failure_report_accepted =
            evaluate(&turn, &seen, &finish(3, "tests failed"), &limits) == CheckDecision::Allow;
        assert!(valid_failure_report_accepted);
    }

    #[test]
    fn bg_contract_reminder_limit() {
        assert_eq!(
            serde_json::from_str::<BackgroundReportReason>(r#""reminder_limit""#).unwrap(),
            BackgroundReportReason::ReminderLimit
        );
        check_reminder_sequence(4);
    }
    #[test]
    fn bg_p0_block_sequence_retry() {
        check_reminder_sequence(256);
    }
    fn check_reminder_sequence(attempts: u64) {
        let mut turn = state("one");
        let limits = TurnLimits {
            finish_policy: tools::FinishPolicy::HeadlessBlock,
            ..Default::default()
        };
        let mut reminder_counts = vec![];
        for i in 1..=attempts {
            let snap = snapshot(&[
                task("first", TaskPhase::Running, false),
                task("other", TaskPhase::Running, false),
            ]);
            assert_eq!(
                evaluate(&turn, &snap, &CheckCause::Batch, &limits),
                CheckDecision::Continue
            );
            let CheckDecision::Remind(r) = evaluate(&turn, &snap, &finish(i, "fixed"), &limits)
            else {
                panic!("missing reminder {i}")
            };
            assert!(r.content.contains("first") && r.content.contains("other"));
            assert!(r.content.contains(&format!("Reminder {i}.")));
            assert!(!state("new").reserve(&r.id));
            let before = turn.clone();
            assert!(turn.reserve(&r.id));
            assert!(turn.reserve(&r.id));
            turn.release(&r.id);
            assert_eq!(turn, before);
            assert!(turn.reserve(&r.id));
            turn.submitted(i, Some(&r.id), &snap);
            turn.submitted(i, Some(&r.id), &snap);
            reminder_counts.push(turn.committed);
            assert_eq!(turn.committed, i);
        }
        assert_eq!(reminder_counts[..4], [1, 2, 3, 4]);
        let snap = snapshot(&[
            task("x", TaskPhase::Running, false),
            task("y", TaskPhase::Terminal, false),
        ]);
        assert!(matches!(
            evaluate(&state("two"), &snap, &finish(1, ""), &limits),
            CheckDecision::Remind(_)
        ));
        for reason in [
            BackgroundReportReason::MaxTurns,
            BackgroundReportReason::Stationarity,
            BackgroundReportReason::ContextLimit,
            BackgroundReportReason::DeliveryError,
        ] {
            assert_eq!(
                evaluate(
                    &turn,
                    &snap,
                    &CheckCause::HardLimit(reason),
                    &TurnLimits {
                        intervening: true,
                        ..limits
                    }
                ),
                CheckDecision::Error(reason)
            );
        }
        // All tool batches share this decision, including mixed terminal and waiting tasks.
        assert_eq!(
            evaluate(&turn, &snap, &CheckCause::Batch, &limits),
            CheckDecision::Continue
        );
        turn.veto(attempts);
        let clear = snapshot(&[]);
        turn.submitted(attempts + 1, None, &clear);
        assert_eq!(
            evaluate(&turn, &clear, &finish(attempts + 1, "done"), &limits),
            CheckDecision::Allow
        );
    }
    #[test]
    fn bg_contract_submission_cut_survives_pruning() {
        let mut turn = state("turn");
        let active = snapshot(&[task("unfinished", TaskPhase::Running, false)]);
        turn.veto(1);
        turn.submitted(2, None, &active);
        assert_eq!(
            evaluate(
                &turn,
                &snapshot(&[]),
                &finish(2, "premature"),
                &TurnLimits {
                    finish_policy: tools::FinishPolicy::HeadlessBlock,
                    ..Default::default()
                }
            ),
            CheckDecision::Error(BackgroundReportReason::MissingReport)
        );
    }

    #[test]
    fn bg_contract_sidecar_alone_cannot_prove_observation() {
        let mut t = task("job", TaskPhase::Terminal, false);
        t.owner_session_id = Some("s".into());
        t.needs_model_delivery = false;
        let cut = SessionTaskCoordinator::new().check_snapshot(Some("s"), &[t]);
        assert_eq!(cut.actions.get("job"), Some(&TaskAction::Deliver));
    }
}
