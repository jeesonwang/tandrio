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
use tools::{ObservationProof, TaskPhase, TaskRecordSnapshot, TerminationReason};

pub(super) const MAX_BACKGROUND_TASK_REMINDERS_PER_TURN: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TaskAction {
    Wait(TaskPhase),
    Deliver,
    AwaitDelivery,
    Show,
}

/// Structural versions cover only decision inputs. Growing logs do not
/// invalidate a check, while even a reservation or proof change does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TaskCheckSnapshot {
    pub branch: u64,
    pub report: BackgroundTaskReport,
    pub actions: BTreeMap<String, TaskAction>,
    pub observed: BTreeMap<String, ObservationProof>,
    task_version: BTreeMap<String, (TaskPhase, bool, DeliveryState)>,
}

impl TaskCheckSnapshot {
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
        if can_observe {
            // Sidecars mirror observations. Only the coordinator has validated
            // them against the current branch and durable submission receipts.
            let observed = local.and_then(|r| r.observed.as_ref()).filter(
                |o| matches!(&delivery, DeliveryState::Delivered { proof } if proof == &o.delivery),
            );
            if let Some(o) = observed.filter(|o| {
                o.delivery.task_id == t.id
                    && o.delivery.owner_session_id == t.owner_session_id
                    && t.owner_session_id
                        .as_ref()
                        .is_none_or(|id| *id == o.anchor.session_id)
                    && o.anchor.submit_seq > 0
                    && o.delivery.branch <= o.anchor.branch_id
                    && o.anchor.branch_id <= self.branch
            }) {
                if !t.detached {
                    self.observed.insert(t.id.clone(), o.clone());
                }
                return;
            }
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
        let action = if !can_observe {
            TaskAction::Wait(t.phase)
        } else {
            match delivery {
                DeliveryState::Reserved { .. } => TaskAction::AwaitDelivery,
                DeliveryState::Delivered { .. } => TaskAction::Show,
                DeliveryState::Pending => TaskAction::Deliver,
                DeliveryState::DiscardedBranch => {
                    unreachable!("discarded tasks filtered before projection")
                }
            }
        };
        self.actions.insert(t.id.clone(), action);
    }

    fn reminder(&self, turn: &BackgroundTurnState) -> Reminder {
        let ordinal = turn.committed + 1;
        let remaining = MAX_BACKGROUND_TASK_REMINDERS_PER_TURN - ordinal;
        let mut content = format!(
            "Background verification incomplete. Reminder {ordinal}/{MAX_BACKGROUND_TASK_REMINDERS_PER_TURN}, {remaining} remaining. \
             Review terminal results before giving a new final answer. For active tasks wait with \
             get_task_output (positive timeout in milliseconds) or stop with kill_task if appropriate."
        );
        for entry in &self.report.unresolved {
            let id = &entry.task_id;
            let detail = match self.actions[id] {
                TaskAction::Wait(TaskPhase::Starting) => "starting",
                TaskAction::Wait(TaskPhase::Running) => "running",
                TaskAction::Wait(TaskPhase::Draining) => "draining",
                TaskAction::Wait(TaskPhase::Terminal) => "termination unconfirmed",
                TaskAction::Deliver | TaskAction::AwaitDelivery | TaskAction::Show => {
                    "review result"
                }
            };
            let _ = write!(content, "\n{id}: {:?} ({detail})", entry.status);
        }
        Reminder {
            id: ReminderId {
                key: turn.key.clone(),
                ordinal,
            },
            content,
        }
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
                    if code == 0 { S::Completed } else { S::Failed },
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
    ordinal: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Reminder {
    pub id: ReminderId,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct BackgroundTurnState {
    pub(super) key: TurnKey,
    committed: u8,
    pending: Option<ReminderId>,
    pub(super) vetoed: Option<u64>,
    latest: Option<WorkSubmission>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkSubmission {
    sample: u64,
    branch: u64,
    /// None permanently disqualifies a sample submitted with blockers.
    visible: Option<BTreeMap<String, ObservationProof>>,
}

impl BackgroundTurnState {
    pub fn new(key: TurnKey) -> Self {
        Self {
            key,
            committed: 0,
            pending: None,
            vetoed: None,
            latest: None,
        }
    }

    /// Record only an accepted finish veto, never a speculative probe or wait.
    pub fn veto(&mut self, sample: u64) {
        self.vetoed = Some(sample.max(self.vetoed.unwrap_or_default()));
    }

    pub fn reserve(&mut self, id: &ReminderId) -> bool {
        if id.key != self.key
            || id.ordinal != self.committed + 1
            || id.ordinal > MAX_BACKGROUND_TASK_REMINDERS_PER_TURN
        {
            return false;
        }
        self.pending = Some(id.clone());
        true
    }

    pub fn release(&mut self, id: &ReminderId) {
        if self.pending.as_ref() == Some(id) {
            self.pending = None;
        }
    }

    /// Use a strictly increasing work sample number and the cut including
    /// observations settled by this submission. Never refresh it on response.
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
            visible: cut.actions.is_empty().then(|| cut.observed.clone()),
        });
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TurnLimits {
    pub background_task_auto_wake: bool,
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
    Batch {
        no_progress: bool,
    },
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
    if !limits.background_task_auto_wake && !snapshot.actions.is_empty() {
        if let Some(reason) = stop {
            return Error(reason);
        }
        if limits.intervening || matches!(cause, CheckCause::Batch { no_progress: false }) {
            return Continue;
        }
        if turn.committed >= MAX_BACKGROUND_TASK_REMINDERS_PER_TURN {
            return Error(BackgroundReportReason::ReminderLimit);
        }
        return Remind(snapshot.reminder(turn));
    }
    if stop.is_none() && (limits.intervening || matches!(cause, CheckCause::Batch { .. })) {
        return Continue;
    }
    if !limits.background_task_auto_wake {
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
                        && last.visible.as_ref().is_some_and(|visible| {
                            snapshot
                                .observed
                                .iter()
                                .all(|(id, proof)| visible.get(id) == Some(proof))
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
    pub(super) batch: Option<bool>,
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
            batch: None,
            channel: ReportChannel::Final,
        }
    }
}

#[derive(Clone)]
pub struct EndTicket {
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
    use tools::{
        TaskCompleteEvent, TaskObservation, TaskOperation, TaskOrigin, TaskRegistry,
        TaskVisibleProof, WaitReason,
    };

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
        let limits = TurnLimits::default();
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
        let decision = evaluate(&turn, &snap, &finish(1, "fixed"), &limits);
        let CheckDecision::Remind(ref reminder) = decision else {
            panic!()
        };
        for word in [
            "prior",
            "drain",
            "get_task_output",
            "positive timeout in milliseconds",
            "kill_task",
            "2 remaining",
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
                &snap,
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
                    background_task_auto_wake: true,
                    ..limits
                }
            ),
            CheckDecision::Allow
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
        assert_eq!(delivered.actions["job"], TaskAction::Show);
        assert_ne!(pending, delivered);
        turn.veto(1);
        turn.submitted(2, None, &delivered);
        let proofs = ids
            .iter()
            .chain(&service_ids)
            .map(|id| match &c.get_task(id).unwrap().delivery {
                DeliveryState::Delivered { proof } => proof.clone(),
                _ => panic!(),
            })
            .collect();
        let batch = c.begin_observation("s", "turn", "req", proofs).unwrap();
        let mut ack = batch.anchor.clone();
        ack.submit_seq = 1;
        c.settle_observation(&batch, ack, &registry);
        let seen = c.check_snapshot(None, &done);
        assert!(seen.report.detached_finished.is_empty());
        let mixed = c.check_snapshot(None, &[done[0].clone(), task("waiting", Running, false)]);
        let repeated = TaskObservation {
            reason: WaitReason::Completed,
            wait_timed_out: false,
            terminal: Some(TerminationReason::Exited(7)),
            visible_proof: Some(TaskVisibleProof {
                offset: 0,
                line: "exit 7".into(),
            }),
            ..wait("job")
        };
        assert!(matches!(
            evaluate(
                &turn,
                &mixed,
                &CheckCause::after_batch(&mixed, &[repeated, wait("waiting")]),
                &limits
            ),
            CheckDecision::Remind(_)
        ));
        let exit_seven_observed = seen.observed.contains_key("job")
            && delivered.report.unresolved[0].exit_code == Some(7);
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
        assert!(exit_seven_observed && valid_failure_report_accepted);
    }

    fn wait(id: &str) -> TaskObservation {
        TaskObservation {
            operation: TaskOperation::GetTaskOutput,
            task_id: id.into(),
            timeout_ms: 1,
            reason: WaitReason::Deadline,
            wait_timed_out: true,
            detached: false,
            cleanup_unconfirmed: false,
            output_drain_incomplete: false,
            terminal: None,
            exit_code: None,
            visible_proof: None,
            tool_call_id: None,
            bridged: false,
            display_id: None,
            batch_id: None,
            assistant_offset: None,
            raw_index: None,
        }
    }

    #[test]
    fn bg_contract_reminder_limit() {
        let mut turn = state("one");
        let limits = TurnLimits::default();
        let mut reminders_per_attempt = vec![];
        let mut fourth = None;
        for i in 1..=4 {
            let id = format!("b-{i}");
            let snap = snapshot(&[
                task(&id, TaskPhase::Running, false),
                task("other", TaskPhase::Running, false),
            ]);
            let cause = if i == 1 {
                finish(1, "fixed")
            } else {
                CheckCause::after_batch(&snap, &[wait(&id), wait("other")])
            };
            let decision = evaluate(&turn, &snap, &cause, &limits);
            if let CheckDecision::Remind(r) = decision {
                assert!(!state("new").reserve(&r.id));
                let before_reservation = turn.clone();
                assert!(turn.reserve(&r.id));
                assert!(turn.reserve(&r.id));
                turn.release(&r.id);
                let after_failed_submit = turn.clone();
                assert_eq!(after_failed_submit, before_reservation);
                assert!(turn.reserve(&r.id));
                turn.submitted(i, Some(&r.id), &snap);
                turn.submitted(i, Some(&r.id), &snap);
            } else if let CheckDecision::Error(reason) = decision {
                fourth = Some(reason);
            }
            reminders_per_attempt.push(turn.committed);
        }
        assert_eq!(reminders_per_attempt, [1, 2, 3, 3]);
        let fourth_failure = fourth.unwrap();
        assert_eq!(fourth_failure, BackgroundReportReason::ReminderLimit);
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
        let mut done = wait("y");
        done.reason = WaitReason::Completed;
        done.wait_timed_out = false;
        done.terminal = Some(TerminationReason::Exited(7));
        done.visible_proof = Some(TaskVisibleProof {
            offset: 0,
            line: "exit 7".into(),
        });
        let check = |batch: &[TaskObservation]| {
            evaluate(
                &turn,
                &snap,
                &CheckCause::after_batch(&snap, batch),
                &limits,
            )
        };
        for reason in [
            WaitReason::DeadlineWithOutput,
            WaitReason::ProgressUnknown,
            WaitReason::SuspectedStall,
        ] {
            let observation = TaskObservation {
                reason,
                ..wait("y")
            };
            assert_eq!(
                check(std::slice::from_ref(&observation)),
                CheckDecision::Continue
            );
            if reason == WaitReason::DeadlineWithOutput {
                assert_eq!(check(&[wait("x"), observation]), CheckDecision::Continue);
            }
        }
        assert_eq!(check(&[wait("x"), done.clone()]), CheckDecision::Continue);
        done.visible_proof = None;
        assert_eq!(
            check(&[wait("x"), done]),
            CheckDecision::Error(BackgroundReportReason::ReminderLimit)
        );
        for reason in [
            WaitReason::Cancelled,
            WaitReason::Snapshot,
            WaitReason::NotFound,
            WaitReason::Unconfirmed,
        ] {
            assert_eq!(
                check(&[TaskObservation {
                    reason,
                    wait_timed_out: false,
                    ..wait("x")
                }]),
                CheckDecision::Continue
            );
        }
        assert_eq!(
            check(&[
                TaskObservation {
                    timeout_ms: 0,
                    ..wait("x")
                },
                TaskObservation {
                    detached: true,
                    ..wait("x")
                }
            ]),
            CheckDecision::Continue
        );
        assert_eq!(check(&[]), CheckDecision::Continue);
        turn.veto(3);
        let clear = snapshot(&[]);
        turn.submitted(4, None, &clear);
        assert_eq!(
            evaluate(&turn, &clear, &finish(4, "done"), &limits),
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
                &TurnLimits::default()
            ),
            CheckDecision::Error(BackgroundReportReason::MissingReport)
        );
    }

    #[test]
    fn bg_contract_sidecar_alone_cannot_prove_observation() {
        let mut t = task("job", TaskPhase::Terminal, false);
        t.owner_session_id = Some("s".into());
        t.observed = Some(ObservationProof {
            delivery: tools::DeliveryProof {
                owner_session_id: t.owner_session_id.clone(),
                branch: 0,
                task_id: t.id.clone(),
                prompt_index: None,
                kind: tools::DeliveryProofKind::Notice {
                    delivery_id: "d".into(),
                    notice_seq: 1,
                },
            },
            anchor: tools::SubmissionAnchor {
                session_id: "s".into(),
                branch_id: 0,
                turn_id: "old".into(),
                request_id: "r".into(),
                submit_seq: 1,
            },
        });
        let cut = SessionTaskCoordinator::new().check_snapshot(Some("s"), &[t]);
        assert_eq!(cut.actions.get("job"), Some(&TaskAction::Deliver));
    }
}
