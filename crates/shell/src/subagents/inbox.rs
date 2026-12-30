use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Weak};

use super::model::ModelProhibitions;
use super::store::PendingResultMail;
use protocol::{AgentMessageDraft, AgentMessageKind};
use tokio::sync::Notify;
use tools::AgentMessageMode;

/// Governs when an accepted inter-agent message enters the recipient's model input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeliveryTiming {
    Note,
    Steer,
    Queue,
}

impl From<AgentMessageMode> for DeliveryTiming {
    fn from(mode: AgentMessageMode) -> Self {
        match mode {
            AgentMessageMode::Note => Self::Note,
            AgentMessageMode::Steer => Self::Steer,
            AgentMessageMode::Queue => Self::Queue,
        }
    }
}

/// One accepted, sequenced envelope waiting in a node's in-memory inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEnvelope {
    pub seq: u64,
    pub timing: DeliveryTiming,
    pub draft: AgentMessageDraft,
    pub(super) mail_id: Option<uuid::Uuid>,
    pub(super) prohibited: ModelProhibitions,
}

impl AgentEnvelope {
    // Only spawn's initial instruction is born with a turn ID. It represents
    // the running turn even when preparation has not reached the first drain.
    pub(super) fn is_initial_task(&self) -> bool {
        self.draft.kind == AgentMessageKind::Followup && self.draft.turn_id.is_some()
    }
}

#[derive(Clone)]
pub(super) struct BudgetWake {
    pub _listener: Arc<dyn Fn() + Send + Sync>,
}
impl std::fmt::Debug for BudgetWake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BudgetWake")
    }
}

/// Per-node in-memory inbox that survives runtime eviction and reload within a process.
#[derive(Debug, Clone)]
pub struct NodeInbox {
    pub(super) revision: u64,
    next_seq: u64,
    pending: VecDeque<AgentEnvelope>,
    pub(super) reports: std::collections::BTreeMap<u64, PendingResultMail>,
    pub(super) cleanup: HashSet<uuid::Uuid>,
    pub(super) waiting: Option<BudgetWake>,
    task_preview: Option<u64>,
}

impl Default for NodeInbox {
    fn default() -> Self {
        Self {
            revision: 0,
            next_seq: 1,
            pending: VecDeque::new(),
            reports: Default::default(),
            cleanup: Default::default(),
            waiting: None,
            task_preview: None,
        }
    }
}

impl NodeInbox {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enqueue(&mut self, draft: AgentMessageDraft, timing: DeliveryTiming) -> u64 {
        self.enqueue_followup(draft, timing, ModelProhibitions::default())
    }

    pub(super) fn enqueue_followup(
        &mut self,
        draft: AgentMessageDraft,
        timing: DeliveryTiming,
        prohibited: ModelProhibitions,
    ) -> u64 {
        let seq = self.reserve_seq();
        self.insert(AgentEnvelope {
            seq,
            draft,
            timing,
            mail_id: None,
            prohibited,
        });
        seq
    }

    pub(super) fn reserve_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        seq
    }

    pub(super) fn restore_high_water(&mut self, high: u64) {
        self.next_seq = self.next_seq.max(high.saturating_add(1));
    }

    pub(super) fn enqueue_reserved(
        &mut self,
        seq: u64,
        draft: AgentMessageDraft,
        timing: DeliveryTiming,
        mail_id: Option<uuid::Uuid>,
    ) {
        self.insert(AgentEnvelope {
            seq,
            draft,
            timing,
            mail_id,
            prohibited: Default::default(),
        });
    }

    fn insert(&mut self, envelope: AgentEnvelope) {
        let seq = envelope.seq;
        self.restore_high_water(seq);
        let pos = self.pending.partition_point(|env| env.seq < seq);
        if self.pending.get(pos).is_some_and(|e| e.seq == seq) {
            return;
        }
        self.revision = self.revision.wrapping_add(1);
        self.pending.insert(pos, envelope);
    }

    pub(super) fn accept_mail(&mut self, mail: PendingResultMail, recovered: bool) {
        let seq = mail.identity.inbox_seq;
        if mail.original.background_tasks.is_some() {
            self.reports.insert(seq, mail.clone());
            // Recovered versions are reconciled by the live writer before delivery.
            if recovered {
                return;
            }
        }
        self.enqueue_reserved(
            seq,
            mail.original,
            DeliveryTiming::Note,
            Some(mail.identity.uuid),
        );
    }

    pub(super) fn park_report(&mut self, mail: PendingResultMail) {
        let seq = mail.identity.inbox_seq;
        self.revision = self.revision.wrapping_add(1);
        self.pending.retain(|env| env.seq != seq);
        self.reports.insert(seq, mail);
    }

    pub(super) fn include_retries(&self, batch: &mut Vec<AgentEnvelope>) {
        for (&seq, mail) in &self.reports {
            if !batch.iter().any(|e| e.seq == seq) && self.pending_message(seq).is_none() {
                batch.push(AgentEnvelope {
                    seq,
                    draft: mail.original.clone(),
                    timing: DeliveryTiming::Note,
                    mail_id: Some(mail.identity.uuid),
                    prohibited: Default::default(),
                });
            }
        }
        batch.sort_by_key(|env| env.seq);
    }

    pub(crate) fn pending_message(&self, seq: u64) -> Option<&AgentMessageDraft> {
        self.pending
            .iter()
            .find(|env| env.seq == seq)
            .map(|env| &env.draft)
    }

    /// Returns envelopes eligible for the requested drain boundary in acceptance sequence order
    /// without removing them until [`Self::commit_delivered`] runs.
    pub fn pending_for_drain(
        &self,
        for_running_turn: bool,
        close_if_empty: bool,
    ) -> Vec<AgentEnvelope> {
        if !for_running_turn {
            return self.pending.iter().cloned().collect();
        }
        if close_if_empty && !self.has_pending_steer() {
            return Vec::new();
        }
        self.pending
            .iter()
            .filter(|env| matches!(env.timing, DeliveryTiming::Note | DeliveryTiming::Steer))
            .cloned()
            .collect()
    }

    /// Returns leading non-`Followup` envelopes (`Message` and `TurnResult`) in acceptance
    /// sequence order for an idle non-wake flush (`wake_if_idle: false`), never consuming
    /// uncommitted or held `Followup`s and preserving strict `seq` order on `.jsonl`.
    pub fn pending_for_idle_non_wake_drain(&self) -> Vec<AgentEnvelope> {
        self.pending
            .iter()
            .take_while(|env| env.draft.kind != AgentMessageKind::Followup)
            .cloned()
            .collect()
    }

    /// Removes envelopes whose acceptance sequences were durably persisted to `ChatActor`,
    /// preserving exact acceptance order of any held envelopes (e.g. `Queue` items).
    pub fn commit_delivered(&mut self, delivered_seqs: &[u64]) {
        if delivered_seqs.is_empty() {
            return;
        }
        let delivered: HashSet<u64> = delivered_seqs.iter().copied().collect();
        self.revision = self.revision.wrapping_add(1);
        self.pending.retain(|env| !delivered.contains(&env.seq));
        for seq in delivered_seqs {
            self.reports.remove(seq);
        }
        if self
            .task_preview
            .is_some_and(|seq| delivered.contains(&seq))
        {
            self.task_preview = None;
        }
    }

    pub(super) fn contains_queued_followup(&self, id: &str) -> bool {
        self.pending.iter().any(|env| {
            env.draft.kind == AgentMessageKind::Followup
                && env.draft.message_id == id
                && !env.is_initial_task()
        })
    }

    /// Show a claimed task or committed steer only while its envelope exists.
    /// A late commit cannot replace a newer preview or resurrect cancelled mail.
    pub(super) fn preview_task(&mut self, seq: u64) {
        if self.task_preview.is_none_or(|prior| seq > prior) && self.pending_message(seq).is_some()
        {
            self.task_preview = Some(seq);
        }
    }

    pub(super) fn task_preview(&self) -> Option<&AgentMessageDraft> {
        self.pending_message(self.task_preview?)
    }

    pub fn has_pending_followup(&self) -> bool {
        self.pending_followup_count() > 0
    }

    pub fn has_any_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Counts pending follow-up tasks (`Followup`), keeping `Message` and `TurnResult` out.
    pub fn pending_followup_count(&self) -> usize {
        self.pending
            .iter()
            .filter(|env| env.draft.kind == AgentMessageKind::Followup)
            .count()
    }

    pub fn has_pending_steer(&self) -> bool {
        self.pending
            .iter()
            .any(|env| env.timing == DeliveryTiming::Steer)
    }

    pub fn first_pending_followup(&self) -> Option<&AgentEnvelope> {
        self.pending
            .iter()
            .find(|env| env.draft.kind == AgentMessageKind::Followup)
    }

    pub fn peek_body(&self, message_id: Option<&str>) -> Option<String> {
        if let Some(id) = message_id {
            return self
                .pending
                .iter()
                .find(|env| env.draft.message_id == id)
                .map(|env| env.draft.body.clone());
        }
        self.first_pending_followup()
            .map(|env| env.draft.body.clone())
    }

    pub(super) fn discard_followup(&mut self, message_id: &str) {
        if self
            .task_preview()
            .is_some_and(|draft| draft.message_id == message_id)
        {
            self.task_preview = None;
        }
        self.revision = self.revision.wrapping_add(1);
        self.pending.retain(|env| {
            env.draft.kind != AgentMessageKind::Followup || env.draft.message_id != message_id
        });
    }

    /// Return only pending tasks, in acceptance order. Passive mail keeps its sequence.
    pub(super) fn take_pending_followups(&mut self) -> Vec<AgentEnvelope> {
        self.task_preview = None;
        let mut tasks = Vec::new();
        let mut mail = VecDeque::new();
        for env in self.pending.drain(..) {
            if env.draft.kind == AgentMessageKind::Followup {
                tasks.push(env);
            } else {
                mail.push_back(env);
            }
        }
        self.revision = self.revision.wrapping_add(1);
        self.pending = mail;
        tasks
    }

    /// Drop queued work while preserving passive messages.
    pub fn clear_pending_followups(&mut self) {
        self.task_preview = None;
        self.pending
            .retain(|env| env.draft.kind != AgentMessageKind::Followup);
    }

    pub fn pending_envelopes(&self) -> Vec<AgentEnvelope> {
        self.pending.iter().cloned().collect()
    }
}

/// Summary-only activity entry observed by `wait_agent` without consuming inbox bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityEvent {
    pub activity_seq: u64,
    pub inbox_seq: Option<u64>,
    pub message_id: Option<String>,
    pub sender_path: String,
    pub kind: AgentMessageKind,
    pub turn_id: Option<String>,
    pub summary: String,
}

/// Dual-cursor activity log decoupling `wait_agent` observation from inbox body consumption
/// and `ChatActor` transcript `notice_seq`.
#[derive(Debug)]
pub struct NodeActivityLog {
    next_activity_seq: u64,
    cursor: u64,
    events: Vec<ActivityEvent>,
    stall_validity: HashMap<u64, Weak<()>>,
    seen_message_ids: HashSet<String>,
    notify: Arc<Notify>,
}

impl Default for NodeActivityLog {
    fn default() -> Self {
        Self {
            next_activity_seq: 1,
            cursor: 0,
            events: Vec::new(),
            stall_validity: HashMap::new(),
            seen_message_ids: HashSet::new(),
            notify: Arc::new(Notify::new()),
        }
    }
}

impl NodeActivityLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(
        &mut self,
        inbox_seq: Option<u64>,
        message_id: Option<String>,
        sender_path: impl Into<String>,
        kind: AgentMessageKind,
        turn_id: Option<String>,
        summary: impl Into<String>,
    ) -> u64 {
        let activity_seq = self.next_activity_seq;
        self.next_activity_seq = self.next_activity_seq.saturating_add(1);
        self.events.push(ActivityEvent {
            activity_seq,
            inbox_seq,
            message_id,
            sender_path: sender_path.into(),
            kind,
            turn_id,
            summary: summary.into(),
        });
        self.notify.notify_waiters();
        activity_seq
    }

    // Only the task holds a strong reference. Output, a new alert, or
    // termination revokes an unread alert without a callback into this log.
    pub(super) fn push_stall(&mut self, path: String, summary: String, validity: Weak<()>) {
        self.prune_stalls();
        if validity.strong_count() != 0 {
            let seq = self.push(None, None, path, AgentMessageKind::Message, None, summary);
            self.stall_validity.insert(seq, validity);
        }
    }

    fn prune_stalls(&mut self) {
        if self.stall_validity.is_empty() {
            return;
        }
        self.events.retain(|ev| {
            if self
                .stall_validity
                .get(&ev.activity_seq)
                .is_some_and(|v| v.strong_count() == 0)
            {
                self.stall_validity.remove(&ev.activity_seq);
                return false;
            }
            true
        });
        self.stall_validity.retain(|seq, _| *seq > self.cursor);
    }

    fn unread(&self, ev: &ActivityEvent) -> bool {
        ev.activity_seq > self.cursor
            && self
                .stall_validity
                .get(&ev.activity_seq)
                .is_none_or(|valid| valid.strong_count() != 0)
    }

    pub fn peek_unobserved(&self) -> Vec<ActivityEvent> {
        self.events
            .iter()
            .filter(|ev| self.unread(ev))
            .cloned()
            .collect()
    }

    pub fn commit_observed_up_to(&mut self, max_seq: u64) {
        if max_seq <= self.cursor {
            return;
        }
        self.cursor = max_seq;
        self.prune_stalls();
        self.events.retain(|ev| ev.activity_seq > self.cursor);
        self.prune_seen_message_ids();
    }

    #[cfg(test)]
    pub fn claim_new(&mut self) -> Vec<ActivityEvent> {
        let claimed = self.peek_unobserved();
        if let Some(last) = claimed.last() {
            self.commit_observed_up_to(last.activity_seq);
        }
        claimed
    }

    /// Retire cancelled deliveries without advancing past unrelated unread mail.
    pub(super) fn retire_followups(&mut self, dropped: &[AgentEnvelope]) {
        if dropped.is_empty() {
            return;
        }
        let ids: HashSet<_> = dropped
            .iter()
            .map(|env| env.draft.message_id.as_str())
            .collect();
        self.events.retain(|event| {
            event.kind != AgentMessageKind::Followup
                || !event
                    .message_id
                    .as_deref()
                    .is_some_and(|id| ids.contains(id))
        });
        self.prune_seen_message_ids();
        self.mark_delivered_seen_for_messages(&[]);
    }

    pub fn notify_wake(&self) {
        self.notify.notify_waiters();
    }

    /// Resolves `delivered_message_ids` via recorded `message_id -> inbox_seq` (strictly
    /// independent of `ChatActor` `notice_seq`), remembers out-of-order delivered IDs across
    /// turns while an earlier item is held, and advances `cursor` only through the contiguous
    /// unobserved prefix whose `inbox_seq` is present and `<= max_seen_inbox_seq` AND whose
    /// `message_id` was recorded as delivered.
    /// Never skips held `Queue` items, `inbox_seq == None` (sibling summaries), or newer undelivered mail.
    pub fn mark_delivered_seen_for_messages(&mut self, delivered_message_ids: &[String]) {
        self.prune_stalls();
        if !delivered_message_ids.is_empty() {
            let incoming: HashSet<&str> =
                delivered_message_ids.iter().map(String::as_str).collect();
            for ev in &self.events {
                if ev.activity_seq <= self.cursor {
                    continue;
                }
                if let Some(id) = ev.message_id.as_deref() {
                    if incoming.contains(id) {
                        self.seen_message_ids.insert(id.to_string());
                    }
                }
            }
        }
        if self.seen_message_ids.is_empty() {
            return;
        }
        let Some(max_seen_inbox_seq) = self
            .events
            .iter()
            .filter(|ev| ev.activity_seq > self.cursor)
            .filter(|ev| {
                ev.message_id
                    .as_deref()
                    .is_some_and(|id| self.seen_message_ids.contains(id))
            })
            .filter_map(|ev| ev.inbox_seq)
            .max()
        else {
            self.prune_seen_message_ids();
            return;
        };

        for ev in &self.events {
            if ev.activity_seq <= self.cursor {
                continue;
            }
            let sampled_inbox_event = ev.inbox_seq.is_some_and(|seq| seq <= max_seen_inbox_seq)
                && ev
                    .message_id
                    .as_deref()
                    .is_some_and(|id| self.seen_message_ids.contains(id));
            if sampled_inbox_event {
                self.cursor = ev.activity_seq;
            } else {
                break;
            }
        }
        self.events.retain(|ev| ev.activity_seq > self.cursor);
        self.prune_seen_message_ids();
    }

    fn prune_seen_message_ids(&mut self) {
        if self.seen_message_ids.is_empty() {
            return;
        }
        let cursor = self.cursor;
        let unobserved_ids: HashSet<&str> = self
            .events
            .iter()
            .filter(|ev| ev.activity_seq > cursor)
            .filter_map(|ev| ev.message_id.as_deref())
            .collect();
        self.seen_message_ids
            .retain(|id| unobserved_ids.contains(id.as_str()));
    }

    pub fn has_unobserved(&self) -> bool {
        self.events.iter().rev().any(|ev| self.unread(ev))
    }

    pub fn notify(&self) -> Arc<Notify> {
        Arc::clone(&self.notify)
    }

    #[cfg(test)]
    pub fn cursor(&self) -> u64 {
        self.cursor
    }
}

#[cfg(test)]
mod tests {
    use protocol::{AgentMessageDraft, AgentMessageKind};

    use super::{DeliveryTiming, NodeActivityLog, NodeInbox};

    fn draft(message_id: &str, kind: AgentMessageKind) -> AgentMessageDraft {
        AgentMessageDraft {
            message_id: message_id.to_string(),
            sender_session_id: "sess-parent".to_string(),
            sender_path: "/root".to_string(),
            recipient_session_id: "sess-child".to_string(),
            recipient_path: "/root/build".to_string(),
            kind,
            turn_id: None,
            status: None,
            body: format!("body-{message_id}"),
            background_tasks: None,
            truncated: false,
        }
    }

    #[test]
    fn bg_contract_mail_identity() {
        let mut inbox = NodeInbox::new();
        inbox.reserve_seq();
        let seq = inbox.reserve_seq();
        let later = inbox.enqueue(
            draft("later", AgentMessageKind::Message),
            DeliveryTiming::Note,
        );
        for _ in 0..2 {
            inbox.enqueue_reserved(
                seq,
                draft("result", AgentMessageKind::TurnResult),
                DeliveryTiming::Note,
                None,
            );
        }
        assert_eq!(
            inbox
                .pending_for_idle_non_wake_drain()
                .iter()
                .map(|e| e.seq)
                .collect::<Vec<_>>(),
            [2, later]
        );
        inbox.restore_high_water(90);
        assert_eq!(inbox.reserve_seq(), 91);
    }

    #[test]
    fn inbox_timing_holds_queue_until_turn_end_and_close_requires_steer_to_continue() {
        let mut inbox = NodeInbox::default();
        let s1 = inbox.enqueue(
            draft("m-note", AgentMessageKind::Message),
            DeliveryTiming::Note,
        );
        let s2 = inbox.enqueue(
            draft("m-queue", AgentMessageKind::Followup),
            DeliveryTiming::Queue,
        );
        let s3 = inbox.enqueue(
            draft("m-steer", AgentMessageKind::Followup),
            DeliveryTiming::Steer,
        );

        assert_eq!(inbox.pending_followup_count(), 2);
        assert!(inbox.has_pending_followup());
        assert!(inbox.has_any_pending());

        // Steer keeps this turn open. Deliver all eligible items by acceptance sequence.
        let on_close: Vec<u64> = inbox
            .pending_for_drain(true, true)
            .into_iter()
            .map(|e| e.seq)
            .collect();
        assert_eq!(on_close, vec![s1, s3]);

        // Mid-turn safe point (close_if_empty = false) drains Note + Steer in seq order, holding Queue.
        let mid_turn: Vec<u64> = inbox
            .pending_for_drain(true, false)
            .into_iter()
            .map(|e| e.seq)
            .collect();
        assert_eq!(mid_turn, vec![s1, s3]);
        inbox.commit_delivered(&mid_turn);
        assert!(inbox.has_pending_followup()); // m-queue still pending!
        assert_eq!(inbox.pending_followup_count(), 1);

        // Enqueue a TurnResult/Note while only Queue + Note remain: closing turn must NOT stay open without Steer.
        let s4 = inbox.enqueue(
            draft("m-result", AgentMessageKind::TurnResult),
            DeliveryTiming::Note,
        );
        assert_eq!(inbox.pending_followup_count(), 1); // TurnResult/Message stay out of followup count.
        assert!(inbox.pending_for_drain(true, true).is_empty());

        // Next idle turn drains m-queue and m-result in exact acceptance sequence order.
        let next_turn: Vec<u64> = inbox
            .pending_for_drain(false, false)
            .into_iter()
            .map(|e| e.seq)
            .collect();
        assert_eq!(next_turn, vec![s2, s4]);
        inbox.commit_delivered(&next_turn);
        assert!(!inbox.has_pending_followup());
        assert!(!inbox.has_any_pending());
    }

    #[test]
    fn dual_cursor_wait_does_not_consume_inbox_body_or_spin() {
        // Part 1: claim_new advances activity_cursor without consuming NodeInbox body or spinning.
        let mut inbox = NodeInbox::default();
        let mut log = NodeActivityLog::default();

        let s1 = inbox.enqueue(
            draft("msg-1", AgentMessageKind::TurnResult),
            DeliveryTiming::Note,
        );
        let s2 = inbox.enqueue(
            draft("msg-2", AgentMessageKind::Message),
            DeliveryTiming::Note,
        );
        log.push(
            Some(s1),
            Some("msg-1".to_string()),
            "/root/build",
            AgentMessageKind::TurnResult,
            Some("turn-1".to_string()),
            "build finished",
        );
        log.push(
            Some(s2),
            Some("msg-2".to_string()),
            "/root/review",
            AgentMessageKind::Message,
            None,
            "note from review",
        );

        assert!(log.has_unobserved());
        let first_claim = log.claim_new();
        assert_eq!(first_claim.len(), 2);
        assert_eq!(first_claim[0].inbox_seq, Some(s1));
        assert_eq!(first_claim[1].inbox_seq, Some(s2));
        assert!(!log.has_unobserved());

        // Second claim_new must return empty (does not spin).
        assert!(log.claim_new().is_empty());

        // NodeInbox still retains full bodies until commit_delivered.
        let pending = inbox.pending_for_drain(false, false);
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].draft.body, "body-msg-1");
        assert_eq!(pending[1].draft.body, "body-msg-2");
        inbox.commit_delivered(&[s1, s2]);
        assert!(!inbox.has_any_pending());

        // Part 2: mark_delivered_seen_for_messages resolves message_id -> inbox_seq independently
        // of ChatActor notice_seq, advancing only through contiguous sampled prefix and never
        // skipping inbox_seq == None sibling summaries or newer undelivered inbox_seq.
        let mut log2 = NodeActivityLog::default();
        // Pretend ChatActor notice_seq was pushed to 42 by prior BackgroundTaskNotices or forked history;
        // inbox_seq remains local (1, 2) and strictly decoupled.
        log2.push(
            Some(1),
            Some("msg-1".to_string()),
            "/root/build",
            AgentMessageKind::TurnResult,
            Some("turn-a".to_string()),
            "result 1",
        );
        log2.push(
            None,
            None,
            "/root/sibling",
            AgentMessageKind::TurnResult,
            Some("turn-sib".to_string()),
            "sibling summary only",
        );
        log2.push(
            Some(2),
            Some("msg-2".to_string()),
            "/root/review",
            AgentMessageKind::Message,
            None,
            "newer undelivered mail",
        );

        // Sampling msg-1 advances cursor past activity 1 (inbox_seq=1) ONLY; stops before inbox_seq=None!
        log2.mark_delivered_seen_for_messages(&["msg-1".to_string()]);
        assert!(log2.has_unobserved());
        let remaining = log2.claim_new();
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].inbox_seq, None);
        assert_eq!(remaining[1].inbox_seq, Some(2));

        // Sibling summary at the very front blocks mark_delivered_seen_for_messages from skipping it.
        let mut log3 = NodeActivityLog::default();
        log3.push(
            None,
            None,
            "/root/sibling",
            AgentMessageKind::TurnResult,
            Some("turn-sib".to_string()),
            "sibling summary first",
        );
        log3.push(
            Some(1),
            Some("msg-1".to_string()),
            "/root/build",
            AgentMessageKind::TurnResult,
            Some("turn-a".to_string()),
            "result 1",
        );
        log3.push(
            Some(2),
            Some("msg-2".to_string()),
            "/root/review",
            AgentMessageKind::Message,
            None,
            "result 2",
        );

        log3.mark_delivered_seen_for_messages(&["msg-1".to_string()]);
        let after_blocked = log3.claim_new();
        assert_eq!(after_blocked.len(), 3);
        assert_eq!(after_blocked[0].inbox_seq, None);

        // When no sibling summary blocks prefix, sampling msg-1 stops cleanly before msg-2 (newer undelivered).
        let mut log4 = NodeActivityLog::default();
        log4.push(
            Some(1),
            Some("msg-1".to_string()),
            "/root/build",
            AgentMessageKind::TurnResult,
            Some("turn-a".to_string()),
            "result 1",
        );
        log4.push(
            Some(2),
            Some("msg-2".to_string()),
            "/root/review",
            AgentMessageKind::Message,
            None,
            "result 2",
        );
        log4.mark_delivered_seen_for_messages(&["msg-1".to_string()]);
        let unseen = log4.claim_new();
        assert_eq!(unseen.len(), 1);
        assert_eq!(unseen[0].message_id.as_deref(), Some("msg-2"));
    }

    #[tokio::test]
    async fn activity_log_notify_wakes_subscribed_waiter_without_lost_wakeup() {
        let mut log = NodeActivityLog::default();
        let notify = log.notify();
        let notified = notify.notified();
        tokio::pin!(notified);
        let _ = notified.as_mut().enable();

        // Push happens AFTER enable() and BEFORE awaiting notified.
        log.push(
            Some(1),
            Some("msg-wake".to_string()),
            "/root/worker",
            AgentMessageKind::TurnResult,
            Some("turn-1".to_string()),
            "done",
        );

        notified.await;
        assert!(log.has_unobserved());
        let events = log.claim_new();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message_id.as_deref(), Some("msg-wake"));
    }

    #[test]
    fn mark_delivered_seen_stops_before_held_queue_when_interleaved_note_queue_steer_drain() {
        let mut inbox = NodeInbox::default();
        let mut log = NodeActivityLog::default();

        let s1 = inbox.enqueue(draft("m1", AgentMessageKind::Message), DeliveryTiming::Note);
        let s2 = inbox.enqueue(
            draft("m2", AgentMessageKind::Followup),
            DeliveryTiming::Queue,
        );
        let s3 = inbox.enqueue(
            draft("m3", AgentMessageKind::Followup),
            DeliveryTiming::Steer,
        );

        let a1 = log.push(
            Some(s1),
            Some("m1".to_string()),
            "/root",
            AgentMessageKind::Message,
            None,
            "note m1",
        );
        let _a2 = log.push(
            Some(s2),
            Some("m2".to_string()),
            "/root",
            AgentMessageKind::Followup,
            None,
            "queue m2",
        );
        let a3 = log.push(
            Some(s3),
            Some("m3".to_string()),
            "/root",
            AgentMessageKind::Followup,
            None,
            "steer m3",
        );

        // Mid-turn safe point drains Note(1) and Steer(3), leaving Queue(2) held in inbox.
        let mid_turn: Vec<u64> = inbox
            .pending_for_drain(true, false)
            .into_iter()
            .map(|e| e.seq)
            .collect();
        assert_eq!(mid_turn, vec![s1, s3]);
        inbox.commit_delivered(&mid_turn);

        // Sampling submits m1 and m3. Cursor advances past a1, but MUST stop before held Queue(m2)!
        log.mark_delivered_seen_for_messages(&[
            "unrelated-inherited-id".to_string(),
            "m1".to_string(),
            "m3".to_string(),
        ]);
        assert_eq!(log.cursor(), a1);
        assert!(log.has_unobserved());
        assert_eq!(log.seen_message_ids.len(), 1);
        assert!(log.seen_message_ids.contains("m3"));

        // Subsequent idle turn drains ONLY m2 (m1 and m3 were already committed) and passes ONLY &["m2"].
        // NodeActivityLog must remember m3 was already sampled and advance cursor past BOTH m2 and m3!
        let next_turn: Vec<u64> = inbox
            .pending_for_drain(false, false)
            .into_iter()
            .map(|e| e.seq)
            .collect();
        assert_eq!(next_turn, vec![s2]);
        inbox.commit_delivered(&next_turn);
        log.mark_delivered_seen_for_messages(&["m2".to_string()]);
        assert_eq!(log.cursor(), a3);
        assert!(!log.has_unobserved());
        assert!(log.claim_new().is_empty());
        assert!(log.seen_message_ids.is_empty());
    }

    #[test]
    fn activity_log_prunes_observed_prefix_on_cursor_advance() {
        let mut log = NodeActivityLog::default();
        log.push(
            Some(1),
            Some("m1".to_string()),
            "/root/a",
            AgentMessageKind::Message,
            None,
            "m1",
        );
        log.push(
            Some(2),
            Some("m2".to_string()),
            "/root/b",
            AgentMessageKind::TurnResult,
            Some("t1".to_string()),
            "m2",
        );
        log.mark_delivered_seen_for_messages(&["m1".to_string()]);
        assert_eq!(
            log.events.len(),
            1,
            "mark_delivered_seen_for_messages must prune events <= cursor"
        );
        let claimed = log.claim_new();
        assert_eq!(claimed.len(), 1);
        assert!(
            log.events.is_empty(),
            "claim_new must prune all observed events <= cursor"
        );
    }
}
