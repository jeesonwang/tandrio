//! Child sessions share the root's one receiver and ordered writer, never its turn lease.
use crate::events::{V1Events, V2Events};
use crate::gateway::ClientPeer;
use crate::{AcpResult, ProtocolError, ProtocolFlavor, WriteTicket};
use agent_client_protocol::schema::{v1, v2};
use serde_json::{json, Value};
use shell::{EventWriteToken, SessionEvent, SessionHandle};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

/// Deterministic admission fault seam, scoped to a real root journal.
#[doc(hidden)]
pub fn script_child_notify_faults(session: &std::path::Path, script: Vec<bool>) {
    child_notify_faults()
        .lock()
        .expect("child notify faults")
        .insert(session.to_path_buf(), script.into());
}
fn child_notify_faults(
) -> &'static Mutex<HashMap<std::path::PathBuf, std::collections::VecDeque<bool>>> {
    static FAULTS: std::sync::OnceLock<
        Mutex<HashMap<std::path::PathBuf, std::collections::VecDeque<bool>>>,
    > = std::sync::OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn reject_child_notify(session: &std::path::Path) -> bool {
    let mut faults = child_notify_faults().lock().expect("child notify faults");
    let rejected = faults
        .get_mut(session)
        .and_then(|q| q.pop_front())
        .unwrap_or(false);
    if faults.get(session).is_some_and(|q| q.is_empty()) {
        faults.remove(session);
    }
    rejected
}

#[derive(Clone, Default)]
struct SourceCursor {
    source: Option<protocol::DisplaySource>,
    generation: u64,
    closed: bool,
}
impl SourceCursor {
    fn accept(
        &mut self,
        native: &str,
        source: &protocol::DisplaySource,
        generation: u64,
        event: &SessionEvent,
    ) -> bool {
        let Some(turn) = source.owner.turn_id.as_deref().filter(|s| !s.is_empty()) else {
            return false;
        };
        if source.owner.session_id != native || source.owner.executor_id.as_deref() != Some(native)
        {
            return false;
        }
        if let SessionEvent::DisplayStarted {
            source: embedded, ..
        } = event
        {
            if embedded != source {
                return false;
            }
        }
        if let SessionEvent::PromptStarted { prompt_id, .. } = event {
            if prompt_id != turn {
                return false;
            }
            if let Some(previous) = &self.source {
                if (source.history_epoch, generation) <= (previous.history_epoch, self.generation) {
                    return false;
                }
            }
            self.source = Some(source.clone());
            self.generation = generation;
            self.closed = false;
            return true;
        }
        if self.closed || self.source.as_ref() != Some(source) || self.generation != generation {
            return false;
        }
        if let SessionEvent::TurnEnded { prompt_id, .. } = event {
            if prompt_id != turn {
                return false;
            }
            self.closed = true;
        }
        true
    }
}

struct Child {
    processing_retained: shell::EventRetainedOwner,
    association: tools::SubagentAssociation,
    wire: String,
    parent_wire: String,
    _reservation: protocol::ContentReservation,
    text_reservations: Vec<protocol::ContentReservation>,
    turn: Option<String>,
    source: SourceCursor,
    v1: V1Events,
    v2: V2Events,
    text: String,
    announced: bool,
    transaction: Option<ChildTransaction>,
    translator_hold: Option<protocol::ContentReservation>,
    source_hold: Option<protocol::ContentReservation>,
}
impl Child {
    fn update_retained(&mut self) {
        // V1/V2 publish their own actual retained state. This owner accounts
        // only the separate generic transcript and immutable projection ids.
        let source = self.source.source.as_ref().map_or(0, |source| {
            source.owner.session_id.capacity()
                + source
                    .owner
                    .executor_id
                    .as_ref()
                    .map_or(0, String::capacity)
                + source.owner.turn_id.as_ref().map_or(0, String::capacity)
        });
        self.processing_retained.replace(
            self.text.capacity()
                + self.wire.capacity()
                + self.parent_wire.capacity()
                + self.turn.as_ref().map_or(0, String::capacity)
                + source,
        );
    }
}
struct ChildTransaction {
    token: EventWriteToken,
    source: SourceCursor,
    turn: Option<String>,
    source_hold: Option<protocol::ContentReservation>,
    announcement_done: bool,
    association_done: bool,
    association: Option<crate::projection::PreparedRow>,
    updates: Option<Vec<Value>>,
    translation_error: Option<ProtocolError>,
    next: usize,
    tickets: Vec<WriteTicket>,
    committed: bool,
    _hold: protocol::ContentReservation,
}

struct ChildReceipt {
    _hold: protocol::ContentReservation,
    token: EventWriteToken,
    receipts: Vec<shell::SubagentWriteReceipt>,
    tickets: Option<Vec<WriteTicket>>,
    emitted: bool,
}

#[derive(Default)]
struct ReplayPending {
    tickets: Vec<WriteTicket>,
    content: Vec<protocol::ContentReservation>,
}

/// One registry is shared by the event consumer and permission routing.
pub(crate) struct SubagentProjection {
    root: Mutex<Weak<SessionHandle>>,
    pending: Mutex<Vec<WriteTicket>>,
    receipts: Mutex<Vec<ChildReceipt>>,
    replay_pending: Mutex<ReplayPending>,
    flavor: ProtocolFlavor,
    native: bool,
    peer: ClientPeer,
    budget: Arc<protocol::ContentBudget>,
    children: tokio::sync::Mutex<HashMap<String, Child>>,
    journal: Mutex<Option<Arc<crate::projection::JournalQueue>>>,
}
impl SubagentProjection {
    pub(crate) fn new(
        flavor: ProtocolFlavor,
        native: bool,
        peer: ClientPeer,
        budget: Arc<protocol::ContentBudget>,
    ) -> Self {
        Self {
            pending: Mutex::new(vec![]),
            receipts: Mutex::new(vec![]),
            replay_pending: Mutex::new(ReplayPending::default()),
            root: Mutex::new(Weak::new()),
            flavor,
            native,
            peer,
            budget,
            children: tokio::sync::Mutex::new(HashMap::new()),
            journal: Mutex::new(None),
        }
    }
    pub(crate) fn bind_journal(&self, queue: Arc<crate::projection::JournalQueue>) {
        *self.journal.lock().expect("child journal") = Some(queue);
    }
    // Only after actor, event consumer and history writer have confirmed stop.
    pub(crate) async fn retire(&self) {
        *self.children.lock().await = HashMap::new();
        self.pending.lock().expect("child writes").clear();
        *self.root.lock().expect("child root") = Weak::new();
    }
    pub(crate) fn take_pending(&self) -> Vec<WriteTicket> {
        std::mem::take(&mut *self.pending.lock().expect("child writes"))
    }
    pub(crate) fn bind(&self, root: &Arc<SessionHandle>) {
        *self.root.lock().expect("child root") = Arc::downgrade(root);
    }
    fn root(&self) -> AcpResult<Arc<SessionHandle>> {
        self.root
            .lock()
            .expect("child root")
            .upgrade()
            .ok_or_else(|| ProtocolError::internal("child owner unavailable"))
    }
    async fn wire(
        &self,
        root: &SessionHandle,
        a: &tools::SubagentAssociation,
    ) -> AcpResult<String> {
        let journal = chat::ProjectionJournal::open(&root.session_path()).map_err(|_| failure())?;
        let (rows, _reservation) =
            chat::ProjectionJournal::snapshot_reserved(&root.session_path(), &self.budget)
                .map_err(|_| failure())?;
        for row in rows {
            let p = &row.payload;
            if p["acpChildAssociation"] == 1
                && p["parentPath"].as_str() == a.parent_history_path.to_str()
                && p["agentId"] == a.agent_id
            {
                if let Some(id) = p["wireId"].as_str() {
                    return Ok(id.into());
                }
            }
        }
        let queue = self
            .journal
            .lock()
            .expect("child journal")
            .clone()
            .ok_or_else(failure)?;
        let _identity = queue.reserve(a)?;
        let source = protocol::DisplaySource {
            owner: crate::factory::execution_owner(root.session_id()),
            history_epoch: 0,
        };
        let key = serde_json::to_string(&(&a.parent_history_path, a.agent_id.as_str()))
            .map_err(|_| failure())?;
        let wire = format!(
            "child-{}-{}",
            root.session_id(),
            chat::ProjectionJournal::public_association_id(&key)
        );
        let payload = json!({"acpChildAssociation":1,"parentPath":a.parent_history_path,"parentNative":a.parent_native_id,"agentId":a.agent_id,"historyPath":a.history_path,"nativeId":a.native_id,"wireId":wire});
        journal
            .append_public_once(
                &format!("association-{wire}"),
                protocol::DisplayKind::ChildSession,
                &source,
                &payload,
                &self.budget,
            )
            .map_err(|_| failure())?;
        Ok(wire)
    }
    async fn refresh(
        &self,
        root: &SessionHandle,
        children: &mut HashMap<String, Child>,
    ) -> AcpResult<()> {
        let Some(control) = root.subagent_control() else {
            return Ok(());
        };
        let tree = control
            .associations(Some(self.budget.clone()))
            .await
            .map_err(|_| failure())?;
        let fork = chat::SessionTransactions::read_fork_identities(
            &root.session_path(),
            Some(self.budget.clone()),
        )
        .map_err(|_| failure())?;
        for a in tree.entries {
            if a.history_only {
                if let (Some(fork), Some(path)) = (&fork, &a.history_path) {
                    if !fork.native_sessions.iter().any(|n| {
                        &n.target_path == path
                            && n.target_native == a.native_id.clone().unwrap_or_default()
                            && n.target_parent.as_deref() == Some(&a.parent_native_id)
                    }) {
                        return Err(failure());
                    }
                }
            }

            // Association/map-key/wire/cwd allocations are independent of the
            // manager's tree snapshot. Reserve their owner before constructing.
            let reservation = self
                .budget
                .try_reserve(
                    1,
                    chat::projection_allocation_bound(&a, self.budget.snapshot().max_bytes)
                        .saturating_add(16384),
                )
                .map_err(|_| failure())?;
            let key = association_key(&a.parent_history_path, &a.agent_id);
            if let Some(child) = children.get_mut(&key) {
                child.association = a;
                child._reservation = reservation;
                continue;
            }
            let wire = self.wire(root, &a).await?;
            let parent_wire = if a.parent_history_path == root.session_path() {
                root.session_id()
            } else {
                children
                    .values()
                    .find(|c| c.association.history_path.as_ref() == Some(&a.parent_history_path))
                    .map(|c| c.wire.clone())
                    .ok_or_else(failure)?
            };
            let mut v2 = V2Events::default();
            v2.set_cwd(root.cwd());
            v2.bind_processing(root.processing_admission());
            let mut v1 = V1Events::default();
            v1.bind_processing(root.processing_admission());
            children.insert(
                key,
                Child {
                    processing_retained: shell::EventRetainedOwner::new(
                        root.processing_admission(),
                    ),
                    association: a,
                    wire,
                    parent_wire,
                    _reservation: reservation,
                    text_reservations: vec![],
                    turn: None,
                    source: SourceCursor::default(),
                    v1,
                    v2,
                    text: String::new(),
                    announced: false,
                    transaction: None,
                    translator_hold: None,
                    source_hold: None,
                },
            );
        }
        Ok(())
    }
    fn send(
        &self,
        root: &SessionHandle,
        session: &str,
        child: &Child,
        update: Value,
    ) -> AcpResult<WriteTicket> {
        let _encoding = self
            .budget
            .try_reserve(
                1,
                chat::projection_allocation_bound(&update, self.budget.snapshot().max_bytes),
            )
            .map_err(|_| failure())?;
        // Validate against the selected official schema before persisting or publishing.
        let update = match self.flavor {
            ProtocolFlavor::V1 => serde_json::to_value(
                serde_json::from_value::<v1::SessionUpdate>(update).map_err(|_| failure())?,
            ),
            ProtocolFlavor::V2 => serde_json::to_value(
                serde_json::from_value::<v2::SessionUpdate>(update).map_err(|_| failure())?,
            ),
        }
        .map_err(|_| failure())?;
        let queue = self
            .journal
            .lock()
            .expect("child journal")
            .clone()
            .ok_or_else(failure)?;
        let hold = queue.reserve(&(&update, session, &child.wire))?;
        let row = queue.prepare_child(&root.session_path(),
            json!({"acpChild":1,"flavor":self.flavor.version(),"sessionId":session,"childSessionId":child.wire,"update":update.clone()}), hold)?;
        if reject_child_notify(&root.session_path()) {
            return Err(failure());
        }
        let ticket = self.peer.notify(
            "session/update",
            json!({"sessionId":session,"update":update}),
        )?;
        self.pending.lock().expect("child writes").push(ticket);
        queue.commit(row);
        Ok(ticket)
    }
    fn announce(&self, root: &SessionHandle, child: &mut Child) -> AcpResult<Vec<WriteTicket>> {
        let _prepared = self
            .budget
            .try_reserve(
                1,
                chat::projection_allocation_bound(
                    &child.association,
                    self.budget.snapshot().max_bytes,
                )
                .saturating_add(2048),
            )
            .map_err(|_| failure())?;
        let a = &child.association;
        let update = if self.native {
            json!({"sessionUpdate":"subagent_update","sessionId":child.wire,"title":a.snapshot.task_line,"capabilities":if a.cancellable {json!({"cancel":{}})}else{Value::Null},"state":{"state":if a.cancellable {"running"}else{"idle"}}})
        } else if !child.announced {
            json!({"sessionUpdate":"tool_call","toolCallId":child.wire,"title":a.snapshot.task_line.clone().unwrap_or_else(||"Subagent".into()),"status":"in_progress","kind":"other","content":[]})
        } else {
            return Ok(vec![]);
        };
        let parent = if self.native {
            child.parent_wire.clone()
        } else {
            root.session_id()
        };
        let ticket = self.send(root, &parent, child, update)?;
        child.announced = true;
        Ok(vec![ticket])
    }
    pub(crate) async fn event(
        &self,
        event: &SessionEvent,
        token: Option<EventWriteToken>,
    ) -> AcpResult<Option<Vec<WriteTicket>>> {
        if !matches!(
            event,
            SessionEvent::SubagentUpdated { .. } | SessionEvent::SubagentTranscript { .. }
        ) {
            return Ok(None);
        }
        let token = token.ok_or_else(failure)?;
        let root = self.root()?;
        let mut children = self.children.lock().await;
        // A live transcript's history/native/parent mapping is immutable after
        // creation. Updates and unknown descendants refresh the manager tree;
        // permission/cancellation entry points always refresh independently.
        let root_path = root.session_path();
        let mut parent = root_path.as_path();
        let mut current = event;
        let known_transcript = loop {
            let SessionEvent::SubagentTranscript {
                agent_id,
                event: inner,
                ..
            } = current
            else {
                break false;
            };
            let Some(child) = children.values().find(|child| {
                child.association.parent_history_path == parent
                    && child.association.agent_id == *agent_id
            }) else {
                break false;
            };
            match inner.as_ref() {
                SessionEvent::SubagentUpdated { .. } => break false,
                SessionEvent::SubagentTranscript { .. } => {
                    let Some(path) = child.association.history_path.as_deref() else {
                        break false;
                    };
                    parent = path;
                    current = inner;
                }
                _ => break true,
            }
        };
        if !known_transcript
            && !children.values().any(|child| {
                child
                    .transaction
                    .as_ref()
                    .is_some_and(|txn| txn.token == token)
            })
        {
            self.refresh(&root, &mut children).await?;
        }
        let mut parent_path = root.session_path();
        let mut envelope = event;

        let (key, inner, snapshot) = loop {
            match envelope {
                SessionEvent::SubagentUpdated { snapshot } => {
                    break (
                        association_key(&parent_path, &snapshot.agent_id),
                        None,
                        Some(snapshot),
                    )
                }
                SessionEvent::SubagentTranscript {
                    agent_id,
                    event: inner,
                    source: Some(source),
                    generation,
                    ..
                } => {
                    let key = association_key(&parent_path, agent_id);
                    let Some(child) = children.get(&key) else {
                        return Ok(Some(vec![]));
                    };
                    if source.owner.session_id
                        != child.association.native_id.clone().unwrap_or_default()
                        || source.owner.executor_id.as_deref()
                            != Some(source.owner.session_id.as_str())
                    {
                        return Ok(Some(vec![]));
                    }
                    if matches!(
                        inner.as_ref(),
                        SessionEvent::SubagentUpdated { .. }
                            | SessionEvent::SubagentTranscript { .. }
                    ) {
                        if child.source.source.as_ref() != Some(source)
                            || child.source.generation != *generation
                        {
                            return Ok(Some(vec![]));
                        }
                        let Some(path) = &child.association.history_path else {
                            return Ok(Some(vec![]));
                        };
                        parent_path = path.clone();
                        // A committed source requires its first announcement to
                        // have been admitted. Nested envelopes cannot announce
                        // an ancestor before its own exact transaction commits.
                        debug_assert!(child.announced);
                        envelope = inner;
                    } else {
                        break (key, Some(inner.as_ref()), None);
                    }
                }
                _ => return Ok(Some(vec![])),
            }
        };
        let Some(child) = children.get_mut(&key) else {
            return Ok(Some(vec![]));
        };
        if let Some(txn) = &child.transaction {
            if txn.token != token && !txn.committed {
                return Err(failure());
            }
            if txn.token == token && txn.committed {
                return Ok(Some(txn.tickets.clone()));
            }
        }
        if child
            .transaction
            .as_ref()
            .is_none_or(|txn| txn.token != token)
        {
            // Preflight all retained translation/candidate allocations before cloning.
            let hold = self
                .budget
                .try_reserve(
                    1,
                    event_allocation_bound(envelope, self.budget.snapshot().max_bytes)
                        .saturating_add(child.v2.retained_bytes().saturating_mul(16))
                        .saturating_add(chat::projection_allocation_bound(
                            &child.text,
                            self.budget.snapshot().max_bytes,
                        ))
                        .saturating_add(
                            chat::projection_allocation_bound(
                                &(&child.turn, &child.wire, &child.parent_wire),
                                self.budget.snapshot().max_bytes,
                            )
                            .saturating_mul(4),
                        ),
                )
                .map_err(|_| failure())?;
            let incoming = match envelope {
                SessionEvent::SubagentTranscript { source, .. } => source.as_ref(),
                _ => None,
            };
            // This owner follows the committed cursor after the transaction's
            // update cache retires. Source + turn are independent live strings.
            let source_hold = self
                .budget
                .try_reserve(
                    1,
                    chat::projection_allocation_bound(
                        &(&child.source.source, &child.turn, incoming),
                        self.budget.snapshot().max_bytes,
                    )
                    .saturating_add(1024),
                )
                .map_err(|_| failure())?;
            let mut source = child.source.clone();
            if let SessionEvent::SubagentTranscript {
                source: Some(incoming),
                generation,
                event,
                ..
            } = envelope
            {
                if !source.accept(
                    child.association.native_id.as_deref().unwrap_or(""),
                    incoming,
                    *generation,
                    event,
                ) {
                    return Ok(Some(vec![]));
                }
            }
            let mut turn = child.turn.clone();
            if let Some(SessionEvent::PromptStarted { prompt_id, .. }) = inner {
                turn = Some(prompt_id.clone());
            }
            let receipt_hold = self.receipt_hold(event, 0)?;
            child.transaction = Some(ChildTransaction {
                token,
                source,
                turn,
                source_hold: Some(source_hold),
                announcement_done: false,
                association_done: false,
                association: None,
                updates: None,
                translation_error: None,
                next: 0,
                tickets: vec![],
                committed: false,
                _hold: hold,
            });
            let mut receipts = Vec::new();
            let mut current = event;
            while let SessionEvent::SubagentTranscript { written, event, .. } = current {
                if let Some(receipt) = written {
                    receipts.push(receipt.clone());
                }
                current = event;
            }
            self.receipts
                .lock()
                .expect("child receipts")
                .push(ChildReceipt {
                    _hold: receipt_hold,
                    token,
                    receipts,
                    tickets: None,
                    emitted: false,
                });
        }
        // No await while this transaction is temporarily removed: every return
        // below restores the same exact owner, including the unsent suffix.
        let mut txn = child.transaction.take().expect("child transaction");
        let result = (|| {
            if !txn.announcement_done {
                if !child.announced || snapshot.is_some() {
                    txn.tickets.extend(self.announce(&root, child)?);
                }
                txn.announcement_done = true;
            }
            if let Some(event) = inner {
                if matches!(event, SessionEvent::PromptStarted { .. }) && !txn.association_done {
                    let queue = self
                        .journal
                        .lock()
                        .expect("child journal")
                        .clone()
                        .ok_or_else(failure)?;
                    if txn.association.is_none() {
                        let a = &child.association;
                        let source = txn.source.source.as_ref().ok_or_else(failure)?;
                        let hold = queue.reserve(&(a, source, &child.wire))?;
                        txn.association = Some(queue.prepare_child(&root.session_path(),
                            json!({"acpChildAssociation":1,"parentPath":a.parent_history_path,"parentNative":a.parent_native_id,"agentId":a.agent_id,"historyPath":a.history_path,"nativeId":a.native_id,"executorId":source.owner.executor_id,"turnId":source.owner.turn_id,"historyEpoch":source.history_epoch,"generation":txn.source.generation,"wireId":child.wire}), hold)?);
                    }
                    queue.append_prepared(
                        &root.session_path(),
                        txn.association.as_ref().expect("association"),
                    )?;
                    txn.association.take();
                    txn.association_done = true;
                }
                if let Some(error) = &txn.translation_error {
                    return Err(error.clone());
                }
                if txn.updates.is_none() {
                    let direct_native = self.native
                        && matches!(
                            event,
                            SessionEvent::PromptStarted { .. } | SessionEvent::TextDelta { .. }
                        );
                    // Native messages bypass both stateful translators. Their
                    // JSON output belongs to txn._hold; existing translator
                    // state and its owner are left intact.
                    let translated = if direct_native {
                        self.translate_child(child, &txn.turn, event)
                    } else {
                        let retained = child
                            .v1
                            .retained_bytes()
                            .saturating_add(child.v2.retained_bytes());
                        let state_hold = self
                            .budget
                            .try_reserve(
                                1,
                                retained.saturating_mul(4).saturating_add(
                                    event_allocation_bound(event, self.budget.snapshot().max_bytes)
                                        .saturating_mul(4),
                                ),
                            )
                            .map_err(|_| failure())?;
                        child.translator_hold = Some(state_hold);
                        let translated = self.translate_child(child, &txn.turn, event);
                        let state_bytes = child
                            .v1
                            .retained_bytes()
                            .saturating_add(child.v2.retained_bytes());
                        match child
                            .translator_hold
                            .as_mut()
                            .expect("translator reservation")
                            .split(1, state_bytes)
                        {
                            Ok(retained) => child.translator_hold = Some(retained),
                            Err(_) => {
                                let error = failure();
                                txn.translation_error = Some(error.clone());
                                return Err(error);
                            }
                        }
                        translated
                    };
                    match translated {
                        Ok(updates) => txn.updates = Some(updates),
                        Err(error) => {
                            txn.translation_error = Some(error.clone());
                            return Err(error);
                        }
                    }
                }
                let updates = txn.updates.as_ref().expect("translated envelope");
                while txn.next < updates.len() {
                    let update = &updates[txn.next];
                    let _copy = self
                        .budget
                        .try_reserve(
                            1,
                            chat::projection_allocation_bound(
                                update,
                                self.budget.snapshot().max_bytes,
                            ),
                        )
                        .map_err(|_| failure())?;
                    let session = if self.native {
                        child.wire.clone()
                    } else {
                        root.session_id()
                    };
                    txn.tickets
                        .push(self.send(&root, &session, child, update.clone())?);
                    txn.next += 1;
                }
                if matches!(event, SessionEvent::TurnEnded { .. }) {
                    txn.turn = None;
                }
            }
            child.source = std::mem::take(&mut txn.source);
            child.turn = txn.turn.take();
            child.source_hold = txn.source_hold.take();
            txn.committed = true;
            if let Some(receipt) = self
                .receipts
                .lock()
                .expect("child receipts")
                .iter_mut()
                .find(|r| r.token == token)
            {
                receipt.tickets = Some(txn.tickets.clone());
                receipt.emitted = !txn.tickets.is_empty();
            }
            Ok(Some(txn.tickets.clone()))
        })();
        child.transaction = Some(txn);
        child.update_retained();
        result
    }

    fn translate_child(
        &self,
        child: &mut Child,
        turn: &Option<String>,
        event: &SessionEvent,
    ) -> AcpResult<Vec<Value>> {
        if turn.is_none() && !matches!(event, SessionEvent::DisplayStarted { .. }) {
            return Ok(vec![]);
        }
        if self.native {
            return match event {
                SessionEvent::PromptStarted {
                    prompt_id, text, ..
                } => Ok(vec![
                    json!({"sessionUpdate":"session_message","messageId":format!("{}-{prompt_id}-input",child.wire),"senderSessionId":child.parent_wire,"recipientSessionId":child.wire,"content":[{"type":"text","text":text}]}),
                ]),
                SessionEvent::TextDelta { text } => Ok(vec![
                    json!({"sessionUpdate":"session_message_chunk","messageId":format!("{}-{}-output",child.wire,turn.as_deref().unwrap_or("")),"senderSessionId":child.wire,"recipientSessionId":child.parent_wire,"content":{"type":"text","text":text}}),
                ]),
                _ => match self.flavor {
                    ProtocolFlavor::V1 => child
                        .v1
                        .translate(event)?
                        .into_iter()
                        .map(serde_json::to_value)
                        .collect::<Result<_, _>>()
                        .map_err(|_| failure()),
                    ProtocolFlavor::V2 => child
                        .v2
                        .translate(event)?
                        .into_iter()
                        .map(serde_json::to_value)
                        .collect::<Result<_, _>>()
                        .map_err(|_| failure()),
                },
            };
        }
        match event {
            SessionEvent::TextDelta { text } | SessionEvent::ReasoningDelta { text } => {
                let hold = self
                    .budget
                    .try_reserve(
                        1,
                        child
                            .text
                            .len()
                            .saturating_add(text.len())
                            .saturating_mul(8)
                            .saturating_add(4096),
                    )
                    .map_err(|_| failure())?;
                let mut rendered = child.text.clone();
                rendered.push_str(text);
                let update = json!({"sessionUpdate":"tool_call_update","toolCallId":child.wire,"status":"in_progress","content":[{"type":"content","content":{"type":"text","text":rendered}}]});
                child.text = rendered;
                child.text_reservations.clear();
                child.text_reservations.push(hold);
                Ok(vec![update])
            }
            SessionEvent::TurnEnded { outcome, .. } => Ok(vec![
                json!({"sessionUpdate":"tool_call_update","toolCallId":child.wire,"status":if matches!(outcome,shell::TurnOutcome::Completed{..}){"completed"}else{"failed"}}),
            ]),
            _ => Ok(child
                .v1
                .translate(event)?
                .into_iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| failure())?
                .into_iter()
                .filter(|u| {
                    u["sessionUpdate"]
                        .as_str()
                        .is_some_and(|k| k.starts_with("tool_call"))
                })
                .collect()),
        }
    }

    fn receipt_hold(
        &self,
        event: &SessionEvent,
        tickets: usize,
    ) -> AcpResult<protocol::ContentReservation> {
        let mut depth = 0usize;
        let mut inner = event;
        while let SessionEvent::SubagentTranscript { event, .. } = inner {
            depth = depth.saturating_add(1);
            inner = event;
        }
        let updates = if let SessionEvent::CompactionSummary { text, .. } = inner {
            text.len() / 4096 + 4
        } else {
            4
        };
        // Vec capacity growth <= 2x, including the registry slot, cloned Arc
        // handles and the complete ticket list. No payload copy lives here.
        self.budget
            .try_reserve(
                1,
                1024usize
                    .saturating_add(
                        depth
                            .saturating_mul(2 * std::mem::size_of::<shell::SubagentWriteReceipt>()),
                    )
                    .saturating_add(
                        tickets
                            .max(updates)
                            .saturating_mul(2 * std::mem::size_of::<WriteTicket>()),
                    ),
            )
            .map_err(|_| failure())
    }

    pub(crate) fn retain_complete_receipt(
        &self,
        token: Option<EventWriteToken>,
        event: &SessionEvent,
        tickets: &[WriteTicket],
    ) -> AcpResult<()> {
        let Some(token) = token else {
            return Ok(());
        };
        let mut pending = self.receipts.lock().expect("child receipts");
        if pending.iter().any(|r| r.token == token) {
            return Ok(());
        }
        let hold = self.receipt_hold(event, tickets.len())?;
        let mut receipts = Vec::new();
        let mut envelope = event;
        while let SessionEvent::SubagentTranscript { written, event, .. } = envelope {
            if let Some(receipt) = written {
                receipts.push(receipt.clone());
            }
            envelope = event;
        }
        pending.push(ChildReceipt {
            _hold: hold,
            token,
            receipts,
            tickets: Some(tickets.to_vec()),
            emitted: !tickets.is_empty(),
        });
        Ok(())
    }

    pub(crate) async fn confirm_receipt(&self, token: Option<EventWriteToken>) {
        let mut children = self.children.lock().await;
        for child in children.values_mut() {
            if child
                .transaction
                .as_ref()
                .is_some_and(|t| Some(t.token) == token && t.committed)
            {
                child.transaction.take();
            }
        }
        let mut receipts = self.receipts.lock().expect("child receipts");
        if let Some(index) = receipts
            .iter()
            .position(|r| Some(r.token) == token && r.tickets.is_some())
        {
            let receipt = receipts.remove(index);
            if receipts.is_empty() {
                *receipts = Vec::new();
            }
            for r in receipt.receipts {
                r.confirm(if receipt.emitted {
                    shell::SubagentWriteStatus::Written
                } else {
                    shell::SubagentWriteStatus::Discarded
                });
            }
        }
    }

    pub(crate) async fn settle_receipts(&self, terminated: bool) -> AcpResult<()> {
        let tickets = {
            let receipts = self.receipts.lock().expect("child receipts");
            if !terminated && receipts.iter().any(|r| r.tickets.is_none()) {
                return Err(failure());
            }
            receipts
                .iter()
                .flat_map(|r| r.tickets.iter().flatten().copied())
                .collect::<Vec<_>>()
        };
        if !terminated {
            self.peer.barrier(&tickets).await?;
        }
        let receipts = std::mem::take(&mut *self.receipts.lock().expect("child receipts"));
        for receipt in receipts {
            let written = receipt.emitted
                && receipt.tickets.as_ref().is_some_and(|tickets| {
                    tickets
                        .iter()
                        .all(|ticket| self.peer.ticket_written(*ticket))
                });
            for r in receipt.receipts {
                r.confirm(if written {
                    shell::SubagentWriteStatus::Written
                } else {
                    shell::SubagentWriteStatus::Discarded
                });
            }
        }
        Ok(())
    }

    /// Every replay branch admits through the same bounded batch. Tickets and
    /// source holds are retained on partial admission or write failure so close
    /// can retry confirmation before retiring this owner.
    async fn replay_send(&self, params: Value) -> AcpResult<()> {
        let ticket = self.peer.notify("session/update", params)?;
        let batch = {
            let mut pending = self.replay_pending.lock().expect("child replay");
            pending.tickets.push(ticket);
            (pending.tickets.len() >= 16).then(|| pending.tickets.clone())
        };
        if let Some(batch) = batch {
            self.peer.barrier(&batch).await?;
            self.replay_pending
                .lock()
                .expect("child replay")
                .tickets
                .clear();
        }
        Ok(())
    }

    pub(crate) async fn finish_replay(&self) -> AcpResult<()> {
        // Serialize retirement with the owner still projecting the snapshot.
        // A written batch alone does not mean the remaining source was dropped.
        let _children = self.children.lock().await;
        self.flush_replay().await
    }

    async fn flush_replay(&self) -> AcpResult<()> {
        let tickets = self
            .replay_pending
            .lock()
            .expect("child replay")
            .tickets
            .clone();
        self.peer.barrier(&tickets).await?;
        *self.replay_pending.lock().expect("child replay") = ReplayPending::default();
        Ok(())
    }

    pub(crate) async fn replay(&self) -> AcpResult<usize> {
        let root = self.root()?;
        let mut children = self.children.lock().await;
        self.flush_replay().await?;
        self.refresh(&root, &mut children).await?;
        let (rows, guard) =
            chat::ProjectionJournal::snapshot_reserved(&root.session_path(), &self.budget)
                .map_err(|_| failure())?;
        self.replay_pending
            .lock()
            .expect("child replay")
            .content
            .push(guard);
        let mut count = 0;
        let mut order: Vec<_> = children.keys().cloned().collect();
        order.sort_by_key(|key| {
            children[key]
                .association
                .parent_history_path
                .components()
                .count()
        });
        // Legacy native histories may have no ACP public journal. Announce the
        // complete typed tree in direct-parent order before projecting any body.
        for key in &order {
            let child = children.get_mut(key).expect("tree child");
            child.association.cancellable = false;
            let update = if self.native {
                json!({"sessionUpdate":"subagent_update","sessionId":child.wire,"title":child.association.snapshot.task_line,"capabilities":null,"state":{"state":"idle"}})
            } else {
                json!({"sessionUpdate":"tool_call","toolCallId":child.wire,"title":child.association.snapshot.task_line.clone().unwrap_or_else(||"Subagent".into()),"kind":"other","status":"completed"})
            };
            self.replay_send(json!({"sessionId":if self.native{child.parent_wire.clone()}else{root.session_id()},"update":update})).await?;
            count += 1;
            child.announced = true;
        }
        let mut recorded = std::collections::HashSet::new();
        let mut converters = HashMap::new();
        let mut generic_text: HashMap<String, String> = HashMap::new();
        for row in rows {
            if row.payload["acpChild"] != 1 {
                continue;
            }
            let mut update = row.payload["update"].clone();
            let kind = update["sessionUpdate"].as_str().unwrap_or("").to_string();
            if kind == "subagent_update" {
                continue;
            }
            let session = row.payload["childSessionId"]
                .as_str()
                .or_else(|| row.payload["sessionId"].as_str())
                .ok_or_else(failure)?;
            // Generic clients persisted child text as replacement tool content.
            // Recover its child identity before changing protocol/capability mode.
            if self.native {
                if let Some(child) = children.values().find(|c| update["toolCallId"] == c.wire) {
                    recorded.insert(child.wire.clone());
                    let blocks: Vec<Value> = update["content"]
                        .as_array()
                        .map(|blocks| {
                            blocks
                                .iter()
                                .filter(|b| b["type"] == "content")
                                .map(|b| b["content"].clone())
                                .collect()
                        })
                        .unwrap_or_default();
                    if !blocks.is_empty() {
                        self.replay_send(json!({"sessionId":child.wire,"update":{"sessionUpdate":"session_message","messageId":format!("{}-transcript",child.wire),"senderSessionId":child.wire,"recipientSessionId":child.parent_wire,"content":blocks}})).await?;
                        count += 1;
                    }
                    continue;
                }
            }
            if let Some(child) = children
                .values()
                .find(|c| c.wire == session || update["toolCallId"] == c.wire)
            {
                recorded.insert(child.wire.clone());
            }
            if !self.native && matches!(kind.as_str(), "session_message" | "session_message_chunk")
            {
                // v1 tool contents replace prior contents; accumulate streamed
                // child messages instead of losing earlier chunks on replay.
                let text = generic_text.entry(session.to_owned()).or_default();
                text.push_str(&message_text(&update));
                update = json!({"sessionUpdate":"tool_call_update","toolCallId":session,"status":"completed","content":[{"type":"content","content":{"type":"text","text":text}}]});
                self.replay_send(json!({"sessionId":root.session_id(),"update":update}))
                    .await?;
                count += 1;
            } else {
                let updates = if row.payload["flavor"].as_u64()
                    != Some(self.flavor.version() as u64)
                    && !matches!(kind.as_str(), "session_message" | "session_message_chunk")
                {
                    let cross = converters.entry(session.to_owned()).or_insert_with(|| {
                        crate::projection::CrossProjection::with_cwd(root.cwd())
                    });
                    let mut updates = cross.convert(&update, self.flavor, &row.id)?;
                    updates.extend(cross.flush()?);
                    updates
                } else {
                    vec![update]
                };
                for update in updates {
                    self.replay_send(json!({"sessionId":if self.native{session.to_string()}else{root.session_id()},"update":update})).await?;
                    count += 1;
                }
            }
        }
        // A history-only node is read through the manager's bounded, ownership
        // checked reader. This never starts an actor or acquires its resident slot.
        for key in order {
            let child = &children[&key];
            if recorded.contains(&child.wire) || child.association.history_path.is_none() {
                continue;
            }
            let control = root.subagent_control().ok_or_else(failure)?;
            let (items, hold) = control
                .association_transcript(&child.association, &self.budget)
                .map_err(|_| failure())?;
            self.replay_pending
                .lock()
                .expect("child replay")
                .content
                .push(hold);
            let mut calls = HashMap::new();
            let mut tool_ordinal = 0;
            let mut converter = crate::projection::CrossProjection::with_cwd(root.cwd());
            for (index, item) in items.iter().enumerate() {
                let mut updates = Vec::new();
                match item {
                    protocol::ConversationItem::User(user) => {
                        if self.native {
                            updates.push(json!({"sessionUpdate":"session_message","messageId":format!("{}-history-{index}",child.wire),"senderSessionId":child.parent_wire,"recipientSessionId":child.wire,"content":[{"type":"text","text":user.content}]}));
                        }
                    }
                    protocol::ConversationItem::Assistant(assistant) => {
                        if !assistant.content.is_empty() {
                            updates.push(if self.native{json!({"sessionUpdate":"session_message","messageId":format!("{}-history-{index}",child.wire),"senderSessionId":child.wire,"recipientSessionId":child.parent_wire,"content":[{"type":"text","text":assistant.content}]})}else{json!({"sessionUpdate":"tool_call_update","toolCallId":child.wire,"status":"completed","content":[{"type":"content","content":{"type":"text","text":assistant.content}}]})});
                        }
                        for call in &assistant.tool_calls {
                            let id = format!("{}-history-tool-{tool_ordinal}", child.wire);
                            tool_ordinal += 1;
                            calls.insert(call.id.clone(), id.clone());
                            let update = json!({"sessionUpdate":"tool_call","toolCallId":id,"title":call.name,"kind":"other","status":"pending","rawInput":serde_json::from_str::<Value>(&call.arguments).unwrap_or_else(|_|Value::String(call.arguments.clone()))});
                            updates.extend(converter.convert(&update, self.flavor, &id)?);
                        }
                    }
                    protocol::ConversationItem::ToolResult(result) => {
                        if let Some(id) = calls.get(&result.tool_call_id) {
                            let update = json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":if result.ok==Some(false){"failed"}else{"completed"},"content":[{"type":"content","content":{"type":"text","text":result.content}}]});
                            updates.extend(converter.convert(&update, self.flavor, id)?);
                        }
                    }
                    _ => {}
                }
                for update in updates {
                    self.replay_send(json!({"sessionId":if self.native{child.wire.clone()}else{root.session_id()},"update":update})).await?;
                    count += 1;
                }
            }
        }
        self.flush_replay().await?;
        Ok(count)
    }
    pub(crate) async fn permission_session(
        &self,
        preview: &tools::PermissionPreview,
    ) -> AcpResult<String> {
        let root = self.root()?;
        let Some(agent) = preview.source_agent_id.as_deref() else {
            return Ok(root.session_id());
        };
        let owner = preview.execution_owner.as_ref().ok_or_else(failure)?;
        let mut children = self.children.lock().await;
        self.refresh(&root, &mut children).await?;
        let child = children
            .values_mut()
            .find(|c| {
                c.association.agent_id == agent
                    && c.association.native_id.as_deref() == Some(owner.session_id.as_str())
            })
            .ok_or_else(failure)?;
        // Permission execution turn ids are native checkpoint indices, whereas
        // transcript turn ids are prompt UUIDs. AcpPermission validates the exact
        // execution owner and generation in its live-turn registry after routing.
        if child.association.history_only
            || !child.association.cancellable
            || child.association.active_turn_id.is_none()
        {
            return Err(failure());
        }
        if !child.announced {
            self.announce(&root, child)?;
        }
        Ok(if self.native {
            child.wire.clone()
        } else {
            root.session_id()
        })
    }
    pub(crate) async fn cancel_declared_child(&self, id: &str) -> AcpResult<bool> {
        if !self.native {
            return Ok(false);
        }
        let root = self.root()?;
        let mut children = self.children.lock().await;
        if !children.values().any(|c| c.wire == id && c.announced) {
            return Ok(false);
        }
        self.refresh(&root, &mut children).await?;
        let Some(child) = children.values().find(|c| {
            c.wire == id && c.announced && c.association.cancellable && !c.association.history_only
        }) else {
            return Ok(false);
        };
        let agent = child.association.agent_id.clone();
        drop(children);
        root.subagent_control()
            .ok_or_else(failure)?
            .interrupt(&agent)
            .await
            .map_err(|_| failure())?;
        Ok(true)
    }
}
/// Preflight the actual fields used by both translators, without formatting
/// Debug (EndpointUpdate deliberately redacts allocations). The JSON counter
/// covers string escaping, container nodes and the retained update copies
/// (a terminal delta produces three updates). The temporary display/diff/typed
/// translator working set is admitted separately before invoking it.
/// Existing terminal snapshot/chunks and message IDs are charged separately
/// from the incoming event by the transaction and translator owners.
fn event_allocation_bound(event: &SessionEvent, limit: usize) -> usize {
    fn fields<T: serde::Serialize + ?Sized>(value: &T, limit: usize) -> usize {
        chat::projection_allocation_bound(value, limit)
    }
    let dynamic =
        match event {
            SessionEvent::TextDelta { text }
            | SessionEvent::ReasoningDelta { text }
            | SessionEvent::Notice { text }
            | SessionEvent::Error { message: text } => fields(text, limit),
            SessionEvent::PromptStarted {
                prompt_id, text, ..
            } => fields(&(prompt_id, text), limit),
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
            } => fields(&(call_id, name, summary, display), limit),
            SessionEvent::ToolFinished {
                call_id,
                name,
                summary,
                preview,
                display,
                ..
            } => fields(&(call_id, name, summary, preview, display), limit),
            SessionEvent::ToolOutputDelta {
                call_id,
                name,
                text,
            } => fields(&(call_id, name, text), limit),
            SessionEvent::ToolPhaseChanged { call_id, .. } => fields(call_id, limit),
            SessionEvent::TodosUpdated { items, .. } => items.iter().fold(0usize, |total, item| {
                total
                    .saturating_add(fields(&item.content, limit))
                    .saturating_add(1024)
            }),
            SessionEvent::SkillInvocationUpdated {
                prompt_id,
                display,
                error,
                ..
            } => fields(
                &(prompt_id, display.as_ref().map(|d| &d.name), error),
                limit,
            ),
            SessionEvent::DisplayStarted { id, .. }
            | SessionEvent::CompactionStarted { id, .. } => fields(id, limit),
            SessionEvent::CompactionFinished { id, error, .. } => fields(&(id, error), limit),
            SessionEvent::CompactionSummary { id, text, .. } => {
                // One stable id per 4096-byte summary chunk plus the final update.
                fields(&(id, text), limit)
                    .saturating_add(fields(id, limit).saturating_mul(text.len() / 4096 + 1))
            }
            SessionEvent::CommandTerminal { id, name, .. } => fields(&(id, name), limit),
            SessionEvent::InteractionOpened { key } | SessionEvent::InteractionClosed { key } => {
                fields(key, limit)
            }
            SessionEvent::SubagentUpdated { snapshot } => fields(snapshot, limit),
            SessionEvent::SubagentTranscript {
                source,
                agent_id,
                event,
                ..
            } => fields(&(source, agent_id), limit)
                .saturating_add(event_allocation_bound(event, limit)),
            SessionEvent::ConfigCommitted { config } => {
                // ConfigView builds both SDK catalogs and LegacyModelState clones
                // route endpoints. Count private bytes but never render/log them.
                config
                    .routes
                    .iter()
                    .chain(std::iter::once(&config.route))
                    .fold(0usize, |total, route| {
                        let endpoint = &route.endpoint;
                        total
                            .saturating_add(fields(
                                &(
                                    &route.route_name,
                                    &route.model_id,
                                    &route.thinking_map,
                                    &endpoint.base_url,
                                    &endpoint.api_key,
                                    &endpoint.headers,
                                    &endpoint.query_params,
                                    &endpoint.model,
                                    &endpoint.models_url,
                                ),
                                limit,
                            ))
                            .saturating_add(8192)
                    })
            }
            SessionEvent::PromptCompletedBeforeStart { .. }
            | SessionEvent::ForkBarrier { .. }
            | SessionEvent::HistoryPosition { .. }
            | SessionEvent::StreamStarted
            | SessionEvent::ToolCallWriting { .. }
            | SessionEvent::Retrying { .. }
            | SessionEvent::PromptQueued { .. }
            | SessionEvent::PromptQueueState { .. }
            | SessionEvent::PromptSteered { .. }
            | SessionEvent::TurnEnded { .. }
            | SessionEvent::Usage { .. }
            | SessionEvent::ModelWindows { .. }
            | SessionEvent::OperationStarted { .. }
            | SessionEvent::OperationFinished { .. }
            | SessionEvent::CompactionCompleted { .. }
            | SessionEvent::ImagesOmitted
            | SessionEvent::ExtensionOperationUpdated { .. }
            | SessionEvent::McpServersUpdated { .. }
            | SessionEvent::TurnPreparing { .. }
            | SessionEvent::Stopped { .. } => 0,
        };
    dynamic.saturating_add(16384)
}

fn failure() -> ProtocolError {
    ProtocolError::internal("child projection unavailable")
}

fn association_key(path: &std::path::Path, id: &str) -> String {
    serde_json::to_string(&(path, id)).expect("path/id key")
}

fn message_text(update: &Value) -> String {
    update["content"]["text"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            update["content"].as_array().map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn source(turn: &str, epoch: u64) -> protocol::DisplaySource {
        protocol::DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "child".into(),
                executor_id: Some("child".into()),
                turn_id: Some(turn.into()),
            },
            history_epoch: epoch,
        }
    }
    fn start(turn: &str) -> SessionEvent {
        SessionEvent::PromptStarted {
            prompt_id: turn.into(),
            text: String::new(),
            skill_name: None,
        }
    }
    #[test]
    fn late_child_turn_generation_and_epoch_cannot_reenter_projection() {
        let mut cursor = SourceCursor::default();
        let a = source("a", 0);
        let b = source("b", 0);
        let text = SessionEvent::TextDelta {
            text: "late".into(),
        };
        assert!(!cursor.accept("child", &a, 1, &text));
        assert!(cursor.accept("child", &a, 1, &start("a")));
        assert!(cursor.accept("child", &a, 1, &text));
        assert!(cursor.accept(
            "child",
            &a,
            1,
            &SessionEvent::TurnEnded {
                prompt_id: "a".into(),
                outcome: shell::TurnOutcome::Completed {
                    final_text: String::new()
                }
            }
        ));
        assert!(!cursor.accept("child", &a, 1, &text));
        assert!(cursor.accept("child", &b, 2, &start("b")));
        assert!(!cursor.accept("child", &a, 1, &text));
        assert!(!cursor.accept("child", &a, 2, &text));
        assert!(!cursor.accept("child", &b, 1, &text));
        assert!(!cursor.accept("child", &source("c", 0), 3, &text));
        assert!(!cursor.accept("child", &a, 1, &start("a")));
        let c = source("c", 1);
        assert!(cursor.accept("child", &c, 3, &start("c")));
        assert!(!cursor.accept("child", &b, 4, &start("b")));
        assert!(!cursor.accept("other-child", &c, 3, &text));
    }
    #[tokio::test]
    async fn actual_delayed_worker_envelope_keeps_old_source_and_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let budget = protocol::ContentBudget::new(100, 1024 * 1024);
        let (sender, mut receiver) = shell::session_event_channel();
        sender.bind_identity("child", "child", &dir.path().join("child.jsonl"), 0);
        let sender = sender.with_policy(shell::EventDeliveryPolicy::Reliable(budget));
        sender.set_turn_generation("old", 7);
        let old = sender.scoped_turn("old", 7);
        sender.set_turn_generation("new", 8);
        let current = sender.scoped_turn("new", 8);
        let mut cursor = SourceCursor::default();
        current.send(start("new")).unwrap();
        current
            .send(SessionEvent::TextDelta {
                text: "new body".into(),
            })
            .unwrap();
        old.send(start("old")).unwrap();
        old.send(SessionEvent::TextDelta {
            text: "late body".into(),
        })
        .unwrap();
        for accepted in [true, true, false, false] {
            let event = receiver.recv().await.unwrap();
            let (source, generation) = receiver.last_source().unwrap();
            assert_eq!(
                cursor.accept("child", &source, generation, &event),
                accepted
            );
            receiver.finish_write();
        }
    }
}
