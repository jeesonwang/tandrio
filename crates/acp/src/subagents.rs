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
pub fn script_child_notify_faults(
    session: &std::path::Path,
    script: Vec<bool>,
) -> Arc<Mutex<Vec<Value>>> {
    let rejected = Arc::new(Mutex::new(Vec::new()));
    child_notify_faults()
        .lock()
        .expect("child notify faults")
        .insert(session.to_path_buf(), (script.into(), rejected.clone()));
    rejected
}
type NotifyFault = (std::collections::VecDeque<bool>, Arc<Mutex<Vec<Value>>>);
fn child_notify_faults() -> &'static Mutex<HashMap<std::path::PathBuf, NotifyFault>> {
    static FAULTS: std::sync::OnceLock<Mutex<HashMap<std::path::PathBuf, NotifyFault>>> =
        std::sync::OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(HashMap::new()))
}
fn reject_child_notify(session: &std::path::Path, update: &Value) -> bool {
    let mut faults = child_notify_faults().lock().expect("child notify faults");
    let rejected = faults.get_mut(session).is_some_and(|(queue, observed)| {
        let rejected = queue.pop_front().unwrap_or(false);
        // Only an installed test observer requests this immutable public
        // payload. Production has no fault entry or observer allocation.
        if rejected && Arc::strong_count(observed) > 1 {
            observed
                .lock()
                .expect("rejected update")
                .push(update.clone());
        }
        rejected
    });
    if faults
        .get(session)
        .is_some_and(|(queue, _)| queue.is_empty())
    {
        faults.remove(session);
    }
    rejected
}

#[derive(Clone, Default)]
struct SourceCursor {
    source: Option<protocol::DisplaySource>,
    generation: u64,
    start_epoch: u64,
    closed: bool,
}
impl SourceCursor {
    fn can_accept(
        &self,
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
        if matches!(event, SessionEvent::DisplayStarted { source: embedded, .. } if embedded != source)
        {
            return false;
        }
        if let SessionEvent::PromptStarted { prompt_id, .. } = event {
            return prompt_id == turn
                && self.source.as_ref().is_none_or(|previous| {
                    (source.history_epoch, generation) > (previous.history_epoch, self.generation)
                });
        }
        let Some(previous) = self.source.as_ref() else {
            return false;
        };
        if self.closed || self.generation != generation || previous.owner != source.owner {
            return false;
        }
        if let SessionEvent::TurnEnded { prompt_id, .. } = event {
            return prompt_id == turn && source.history_epoch == self.start_epoch;
        }
        source.history_epoch >= previous.history_epoch
    }
    fn accept(
        &mut self,
        native: &str,
        source: &protocol::DisplaySource,
        generation: u64,
        event: &SessionEvent,
    ) -> bool {
        if !self.can_accept(native, source, generation, event) {
            return false;
        }
        if matches!(event, SessionEvent::PromptStarted { .. }) {
            self.source = Some(source.clone());
            self.generation = generation;
            self.start_epoch = source.history_epoch;
            self.closed = false;
        } else if matches!(event, SessionEvent::TurnEnded { .. }) {
            self.closed = true;
        } else if self
            .source
            .as_ref()
            .is_some_and(|previous| source.history_epoch > previous.history_epoch)
        {
            self.source = Some(source.clone());
        }
        true
    }
}

enum ChildAssociation {
    Owned(tools::SubagentAssociation),
    Shared(Arc<shell::PresentationAssociation>),
}
impl std::ops::Deref for ChildAssociation {
    type Target = tools::SubagentAssociation;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Owned(a) => a,
            Self::Shared(a) => &a.association,
        }
    }
}
impl serde::Serialize for ChildAssociation {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&**self, serializer)
    }
}

// A background sender can outlive the child turn that created it. Do not
// retain that sender here: the actual process or an in-flight event owns it.
struct ChildBackgroundSource {
    call_id: String,
    source: Weak<shell::PresentationSource>,
    next: Option<Box<ChildBackgroundSource>>,
    _hold: protocol::ContentReservation,
}

pub(crate) fn child_background_source_storage_bytes(call_id_len: usize) -> usize {
    std::mem::size_of::<ChildBackgroundSource>()
        .saturating_add(call_id_len)
        // Weak references keep the source allocation header alive.
        .saturating_add(
            std::mem::size_of::<shell::PresentationSource>() + 2 * std::mem::size_of::<usize>(),
        )
}

struct Child {
    processing_retained: shell::EventRetainedOwner,
    association: ChildAssociation,
    wire: String,
    parent_wire: String,
    _reservation: protocol::ContentReservation,
    text_reservations: Vec<protocol::ContentReservation>,
    turn: Option<String>,
    source: SourceCursor,
    background: Option<Box<ChildBackgroundSource>>,
    v1: V1Events,
    v2: V2Events,
    text: String,
    announced: bool,
    transaction: Option<ChildTransaction>,
    translator_hold: Option<protocol::ContentReservation>,
    source_hold: Option<protocol::ContentReservation>,
    status_hold: Option<protocol::ContentReservation>,
    status_patch: Option<tools::SubagentStatusPatch>,
}
pub(crate) fn child_storage_bytes() -> usize {
    2 * std::mem::size_of::<Child>()
}
impl Drop for Child {
    fn drop(&mut self) {
        while let Some(mut entry) = self.background.take() {
            self.background = entry.next.take();
        }
    }
}
impl Child {
    fn prune_background(&mut self) {
        let mut slot = &mut self.background;
        while slot.is_some() {
            if slot
                .as_ref()
                .is_some_and(|entry| entry.source.strong_count() == 0)
            {
                *slot = slot.as_mut().expect("background entry").next.take();
            } else {
                slot = &mut slot.as_mut().expect("background entry").next;
            }
        }
    }

    fn accepts_background(
        &self,
        source: &protocol::DisplaySource,
        generation: u64,
        event: &SessionEvent,
        presentation: Option<&shell::EventPresentation>,
    ) -> bool {
        // A fresh snapshot of this exact source must accompany the packet.
        // Matching strings supplied by an unrelated envelope do not establish
        // that it came from this child's actual sender.
        if presentation
            .and_then(|value| value.source_weak(source, generation))
            .and_then(|weak| weak.upgrade())
            .is_none()
        {
            return false;
        }
        let call_id = match event {
            SessionEvent::ToolOutputDelta { call_id, .. }
            | SessionEvent::ToolOutputBytes { call_id, .. } => call_id,
            _ => return false,
        };
        let mut current = self.background.as_deref();
        while let Some(entry) = current {
            if entry.call_id == *call_id
                && entry.source.upgrade().is_some_and(|owned| {
                    owned.generation() == generation
                        && owned.display_source().owner == source.owner
                        && source.history_epoch >= owned.display_source().history_epoch
                })
            {
                return true;
            }
            current = entry.next.as_deref();
        }
        false
    }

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
    background_turn: Option<String>,
    background_registration: Option<Box<ChildBackgroundSource>>,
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
        let _identity = queue.reserve(&(
            &a.parent_history_path,
            &a.parent_native_id,
            &a.agent_id,
            &a.history_path,
            &a.native_id,
        ))?;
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
        self.merge_associations(root, children, tree).await
    }
    async fn refresh_target(
        &self,
        root: &SessionHandle,
        children: &mut HashMap<String, Child>,
        parent: &std::path::Path,
        id: &str,
        minimal: bool,
    ) -> AcpResult<()> {
        let Some(control) = root.subagent_control() else {
            return Ok(());
        };
        let tree = control
            .association(parent, id, minimal, self.budget.clone())
            .await
            .map_err(|_| failure())?;
        self.merge_associations(root, children, tree).await
    }
    async fn refresh_event(
        &self,
        root: &SessionHandle,
        children: &mut HashMap<String, Child>,
        event: &SessionEvent,
    ) -> AcpResult<()> {
        let mut parent = root.session_path();
        let mut current = event;
        loop {
            match current {
                SessionEvent::SubagentUpdated { snapshot } => {
                    return self
                        .refresh_target(root, children, &parent, &snapshot.agent_id, false)
                        .await;
                }
                SessionEvent::SubagentStatusChanged { patch } => {
                    let known = children.contains_key(&association_key(&parent, &patch.agent_id));
                    return if known {
                        Ok(())
                    } else {
                        self.refresh_target(root, children, &parent, &patch.agent_id, true)
                            .await
                    };
                }
                SessionEvent::SubagentTranscript {
                    agent_id,
                    event: inner,
                    ..
                } => {
                    let key = association_key(&parent, agent_id);
                    if children
                        .get(&key)
                        .is_none_or(|c| c.association.history_path.is_none())
                    {
                        self.refresh_target(root, children, &parent, agent_id, false)
                            .await?;
                    }
                    if matches!(
                        inner.as_ref(),
                        SessionEvent::SubagentUpdated { .. }
                            | SessionEvent::SubagentStatusChanged { .. }
                            | SessionEvent::SubagentTranscript { .. }
                    ) {
                        let Some(path) = children
                            .get(&key)
                            .and_then(|c| c.association.history_path.clone())
                        else {
                            return Ok(());
                        };
                        parent = path;
                        current = inner;
                    } else {
                        return Ok(());
                    }
                }
                _ => return Ok(()),
            }
        }
    }
    async fn merge_presentation(
        &self,
        root: &SessionHandle,
        children: &mut HashMap<String, Child>,
        presentation: &shell::EventPresentation,
    ) -> AcpResult<()> {
        for entry in &presentation.associations {
            self.merge_association(root, children, ChildAssociation::Shared(entry.clone()))
                .await?;
        }
        Ok(())
    }
    async fn merge_associations(
        &self,
        root: &SessionHandle,
        children: &mut HashMap<String, Child>,
        tree: tools::SubagentAssociations,
    ) -> AcpResult<()> {
        for a in tree.entries {
            self.merge_association(root, children, ChildAssociation::Owned(a))
                .await?;
        }
        Ok(())
    }
    async fn merge_association(
        &self,
        root: &SessionHandle,
        children: &mut HashMap<String, Child>,
        a: ChildAssociation,
    ) -> AcpResult<()> {
        let fork = if a.history_only {
            chat::SessionTransactions::read_fork_identities(
                &root.session_path(),
                Some(self.budget.clone()),
            )
            .map_err(|_| failure())?
        } else {
            None
        };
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
                chat::projection_allocation_bound(
                    &(
                        &a.parent_history_path,
                        &a.parent_native_id,
                        &a.agent_id,
                        &a.native_id,
                        &a.history_path,
                    ),
                    self.budget.snapshot().max_bytes,
                )
                .saturating_add(2 * std::mem::size_of::<Child>())
                .saturating_add(match &a {
                    ChildAssociation::Owned(a) => {
                        chat::projection_allocation_bound(a, self.budget.snapshot().max_bytes)
                            .saturating_add(a.snapshot.projection_bytes(false))
                    }
                    ChildAssociation::Shared(_) => 0,
                })
                .saturating_add(root.cwd().as_os_str().len())
                .saturating_add(2 * ("child-".len() + root.session_id().len() + 1 + 64)),
            )
            .map_err(|_| failure())?;
        let key = association_key(&a.parent_history_path, &a.agent_id);
        if let Some(child) = children.get_mut(&key) {
            child.association = a;
            child._reservation = reservation;
            child.status_patch = None;
            child.status_hold = None;
            return Ok(());
        }
        let wire = match &a {
            ChildAssociation::Shared(entry) => entry.projection_id.clone(),
            ChildAssociation::Owned(a) => self.wire(root, a).await?,
        };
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
                processing_retained: shell::EventRetainedOwner::new(root.processing_admission()),
                association: a,
                wire,
                parent_wire,
                _reservation: reservation,
                text_reservations: vec![],
                turn: None,
                source: SourceCursor::default(),
                background: None,
                v1,
                v2,
                text: String::new(),
                announced: false,
                transaction: None,
                translator_hold: None,
                source_hold: None,
                status_hold: None,
                status_patch: None,
            },
        );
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
                chat::projection_value_bound(&update, self.budget.snapshot().max_bytes)
                    .saturating_mul(2),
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
        if reject_child_notify(&root.session_path(), &update) {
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
                    &(
                        &child.association.snapshot.task_line,
                        &child.wire,
                        &child.parent_wire,
                    ),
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
        } else if let Some(title) = &a.snapshot.task_line {
            json!({"sessionUpdate":"tool_call_update","toolCallId":child.wire,"title":title})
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
        presentation: Option<&shell::EventPresentation>,
    ) -> AcpResult<Option<Vec<WriteTicket>>> {
        if !matches!(
            event,
            SessionEvent::SubagentUpdated { .. }
                | SessionEvent::SubagentStatusChanged { .. }
                | SessionEvent::SubagentTranscript { .. }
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
            if let SessionEvent::SubagentStatusChanged { patch } = current {
                break children.values().any(|child| {
                    child.association.parent_history_path == parent
                        && child.association.agent_id == patch.agent_id
                });
            }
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
                SessionEvent::SubagentStatusChanged { .. }
                | SessionEvent::SubagentTranscript { .. } => {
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
            if let Some(presentation) = presentation {
                self.merge_presentation(&root, &mut children, presentation)
                    .await?;
            } else {
                self.refresh_event(&root, &mut children, event).await?;
            }
        }
        let mut parent_path = root.session_path();
        let mut envelope = event;

        let (key, inner, snapshot) = loop {
            match envelope {
                SessionEvent::SubagentStatusChanged { patch } => {
                    break (
                        association_key(&parent_path, &patch.agent_id),
                        Some(envelope),
                        None,
                    )
                }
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
                            | SessionEvent::SubagentStatusChanged { .. }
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
        child.prune_background();
        // This marker has no projection or cursor mutation. In particular it
        // must not copy a preceding turn's arbitrarily long identity merely to
        // acknowledge a source that produced no frame.
        if matches!(inner, Some(SessionEvent::HistoryPosition { .. })) {
            return Ok(Some(vec![]));
        }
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
            // Freshness rejection does not depend on copying the newer turn's
            // source/metadata into a candidate for this obsolete token.
            let mut background_event = false;
            if let SessionEvent::SubagentTranscript {
                source: Some(source),
                generation,
                event,
                ..
            } = envelope
            {
                if !child.source.can_accept(
                    child.association.native_id.as_deref().unwrap_or(""),
                    source,
                    *generation,
                    event,
                ) {
                    if child.accepts_background(source, *generation, event, presentation) {
                        background_event = true;
                    } else {
                        return Ok(Some(vec![]));
                    }
                }
            }
            // Preflight all retained translation/candidate allocations before cloning.
            let hold = self
                .budget
                .try_reserve(
                    1,
                    event_allocation_bound(envelope, self.budget.snapshot().max_bytes)
                        .saturating_mul(2)
                        .saturating_add(
                            inner.map_or(0, |event| child.v2.retained_output_bound(event)),
                        )
                        .saturating_add(
                            if matches!(
                                inner,
                                Some(
                                    SessionEvent::TextDelta { .. }
                                        | SessionEvent::ReasoningDelta { .. }
                                )
                            ) {
                                chat::projection_allocation_bound(
                                    &child.text,
                                    self.budget.snapshot().max_bytes,
                                )
                            } else {
                                0
                            },
                        )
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
            // A background task registration follows the same exact paid
            // source as its real output observer and is committed atomically
            // with this ToolFinished transaction.
            let background_registration = match (inner, envelope, presentation) {
                (
                    Some(SessionEvent::ToolFinished {
                        call_id,
                        display: Some(tools::ToolDisplayData::Execute(display)),
                        ..
                    }),
                    SessionEvent::SubagentTranscript {
                        source: Some(source),
                        generation,
                        ..
                    },
                    Some(presentation),
                ) if display.task_id.is_some() => {
                    let bytes = child_background_source_storage_bytes(call_id.len());
                    let hold = self.budget.try_reserve(1, bytes).map_err(|_| failure())?;
                    let weak = presentation
                        .source_weak(source, *generation)
                        .ok_or_else(failure)?;
                    Some(Box::new(ChildBackgroundSource {
                        call_id: call_id.clone(),
                        source: weak,
                        next: None,
                        _hold: hold,
                    }))
                }
                (
                    Some(SessionEvent::ToolFinished {
                        display: Some(tools::ToolDisplayData::Execute(display)),
                        ..
                    }),
                    _,
                    _,
                ) if display.task_id.is_some() => return Err(failure()),
                _ => None,
            };
            let background_turn = if background_event {
                match envelope {
                    SessionEvent::SubagentTranscript {
                        source: Some(source),
                        ..
                    } => source.owner.turn_id.clone(),
                    _ => None,
                }
            } else {
                None
            };
            let mut source = child.source.clone();
            if !background_event {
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
                background_turn,
                background_registration,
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
                if (!child.announced || snapshot.is_some())
                    && !matches!(inner, Some(SessionEvent::SubagentStatusChanged { .. }))
                {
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
                        let hold = queue.reserve(&(
                            &a.parent_history_path,
                            &a.parent_native_id,
                            &a.agent_id,
                            &a.history_path,
                            &a.native_id,
                            source,
                            &child.wire,
                        ))?;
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
                    let direct_native = matches!(event, SessionEvent::SubagentStatusChanged { .. })
                        || (self.native
                            && matches!(
                                event,
                                SessionEvent::PromptStarted { .. } | SessionEvent::TextDelta { .. }
                            ));
                    // Native messages bypass both stateful translators. Their
                    // JSON output belongs to txn._hold; existing translator
                    // state and its owner are left intact.
                    let translated = if direct_native || root.processing_admission().is_some() {
                        self.translate_child(
                            child,
                            if txn.background_turn.is_some() {
                                &txn.background_turn
                            } else {
                                &txn.turn
                            },
                            event,
                        )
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
                        let translated = self.translate_child(
                            child,
                            if txn.background_turn.is_some() {
                                &txn.background_turn
                            } else {
                                &txn.turn
                            },
                            event,
                        );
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
                    let session = if matches!(event, SessionEvent::SubagentStatusChanged { .. })
                        && self.native
                    {
                        child.parent_wire.clone()
                    } else if self.native {
                        child.wire.clone()
                    } else {
                        root.session_id()
                    };
                    txn.tickets
                        .push(self.send(&root, &session, child, update.clone())?);
                    txn.next += 1;
                }
                if let SessionEvent::SubagentStatusChanged { patch } = event {
                    let guard = self
                        .budget
                        .try_reserve(0, patch.allocation_bytes())
                        .map_err(|_| failure())?;
                    // An immutable full snapshot may be shared by old sources.
                    // Keep only changed presentation fields in this paid overlay.
                    child.status_patch = Some(patch.clone());
                    child.status_hold = Some(guard);
                    child.announced = true;
                }
                if matches!(event, SessionEvent::TurnEnded { .. }) {
                    txn.turn = None;
                }
            }
            if let Some(mut registration) = txn.background_registration.take() {
                registration.next = child.background.take();
                child.background = Some(registration);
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
        if let SessionEvent::SubagentStatusChanged { patch } = event {
            return Ok(vec![status_update(
                &child.wire,
                patch,
                self.native,
                child.announced,
            )]);
        }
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
    /// Route a child callback to the same ACP session that displays its tool.
    /// Announcements are physically written before the client sees a callback,
    /// including each direct parent in a nested child chain.
    pub(crate) async fn execution_session(
        &self,
        owner: &protocol::ExecutionOwner,
    ) -> AcpResult<String> {
        let root = self.root()?;
        let root_id = root.session_id();
        if owner.session_id == root_id {
            return Ok(root_id);
        }
        if owner.executor_id.as_deref() != Some(owner.session_id.as_str()) {
            return Err(failure());
        }
        let (session, tickets) = {
            let mut children = self.children.lock().await;
            self.refresh(&root, &mut children).await?;
            let mut matches = children.iter().filter(|(_, child)| {
                child.association.native_id.as_deref() == Some(owner.session_id.as_str())
                    && !child.association.history_only
                    && child.association.cancellable
                    && child.association.active_turn_id.is_some()
            });
            let (key, child) = matches.next().ok_or_else(failure)?;
            if matches.next().is_some() {
                return Err(failure());
            }
            if !self.native {
                return Ok(root_id);
            }
            let session = child.wire.clone();
            let mut parent = child.parent_wire.clone();
            let mut chain = vec![key.clone()];
            while parent != root_id {
                let (parent_key, ancestor) = children
                    .iter()
                    .find(|(_, child)| child.wire == parent)
                    .ok_or_else(failure)?;
                if chain.contains(parent_key) {
                    return Err(failure());
                }
                chain.push(parent_key.clone());
                parent = ancestor.parent_wire.clone();
            }
            chain.reverse();
            let mut tickets = Vec::new();
            for key in chain {
                let child = children.get_mut(&key).ok_or_else(failure)?;
                // Sending a fresh target announcement also gives this request a
                // physical write barrier when an earlier announcement is queued.
                if !child.announced || child.wire == session {
                    tickets.extend(self.announce(&root, child)?);
                }
            }
            (session, tickets)
        };
        self.peer.barrier(&tickets).await?;
        Ok(session)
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
pub(crate) fn event_allocation_bound(event: &SessionEvent, limit: usize) -> usize {
    event_bound::<ValueBound>(event, limit)
}
pub(crate) fn event_wire_bound(event: &SessionEvent, limit: usize) -> usize {
    event_bound::<WireBound>(event, limit)
}
trait ProjectionBound {
    fn fields<T: serde::Serialize + ?Sized>(value: &T, limit: usize) -> usize;
    fn shape(json: &str, limit: usize) -> usize;
}
struct ValueBound;
impl ProjectionBound for ValueBound {
    fn fields<T: serde::Serialize + ?Sized>(value: &T, limit: usize) -> usize {
        chat::projection_value_bound(value, limit)
    }
    fn shape(json: &str, limit: usize) -> usize {
        chat::projection_shape_bounds(json, limit).0
    }
}
struct WireBound;
impl ProjectionBound for WireBound {
    fn fields<T: serde::Serialize + ?Sized>(value: &T, limit: usize) -> usize {
        chat::projection_wire_bound(value, limit)
    }
    fn shape(json: &str, limit: usize) -> usize {
        chat::projection_shape_bounds(json, limit).1
    }
}
fn event_bound<B: ProjectionBound>(event: &SessionEvent, limit: usize) -> usize {
    let dynamic = match event {
        SessionEvent::CommandsChanged { commands } => commands.iter().fold(0usize, |n, command| {
            n.saturating_add(B::fields(
                &(&command.name, &command.description, &command.hint),
                limit,
            ))
        }),
        SessionEvent::TextDelta { text }
        | SessionEvent::ReasoningDelta { text }
        | SessionEvent::Notice { text }
        | SessionEvent::Error { message: text } => B::fields(text, limit),
        SessionEvent::PromptStarted {
            prompt_id,
            text,
            skill_name,
        } => B::fields(&(prompt_id, text, skill_name), limit),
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
        } => B::fields(&(call_id, name, summary, display), limit),
        SessionEvent::ToolFinished {
            call_id,
            name,
            summary,
            preview,
            display,
            ..
        } => B::fields(&(call_id, name, summary, preview, display), limit),
        SessionEvent::ToolTerminalAvailable {
            call_id,
            terminal_id,
            ..
        } => B::fields(&(call_id, terminal_id), limit),
        SessionEvent::ToolOutputDelta {
            call_id,
            name,
            text,
        } => B::fields(&(call_id, name, text), limit)
            // v2 publishes both the suffix and full terminal snapshot as
            // base64, in addition to the raw tool content chunk.
            .saturating_add(text.len().div_ceil(3).saturating_mul(4).saturating_mul(2)),
        SessionEvent::ToolOutputBytes {
            call_id,
            name,
            text,
            bytes,
        } => B::fields(&(call_id, name, text), limit)
            .saturating_add(bytes.len().div_ceil(3).saturating_mul(4).saturating_mul(2)),
        SessionEvent::ToolPhaseChanged { call_id, .. } => B::fields(call_id, limit),
        SessionEvent::TodosUpdated {
            items, prompt_text, ..
        } => items
            .iter()
            .fold(B::fields(prompt_text, limit), |sum, item| {
                sum.saturating_add(B::fields(&(&item.id, &item.content), limit))
            }),
        SessionEvent::SkillInvocationUpdated {
            prompt_id,
            display,
            error,
            ..
        } => B::fields(&(prompt_id, display, error), limit),
        SessionEvent::PromptQueued { prompt_id, preview } => {
            B::fields(&(prompt_id, preview), limit)
        }
        SessionEvent::PromptSteered { prompt_id, text } => B::fields(&(prompt_id, text), limit),
        SessionEvent::PromptQueueState {
            running_prompt_id,
            running_key,
            queued,
        } => queued.iter().fold(
            B::fields(
                &(
                    running_prompt_id,
                    running_key.as_ref().map(|k| &k.prompt_id),
                ),
                limit,
            ),
            |sum, row| {
                row.image_spans.iter().fold(
                    sum.saturating_add(B::fields(
                        &(&row.prompt_id, &row.preview, &row.text),
                        limit,
                    )),
                    |sum, image| {
                        sum.saturating_add(B::fields(
                            &(&image.id, &image.placeholder, &image.image),
                            limit,
                        ))
                    },
                )
            },
        ),
        SessionEvent::ExtensionOperationUpdated {
            operation_id,
            error,
            ..
        } => B::fields(&(operation_id, error), limit),
        SessionEvent::McpServersUpdated {
            operation_id,
            servers,
            ..
        } => servers
            .iter()
            .fold(B::fields(operation_id, limit), |sum, server| {
                sum.saturating_add(B::fields(&(&server.name, &server.last_error), limit))
            }),
        SessionEvent::ToolCallWriting { name, .. } => B::fields(name, limit),
        SessionEvent::TurnEnded { prompt_id, outcome }
        | SessionEvent::PromptCompletedBeforeStart {
            prompt_id, outcome, ..
        } => {
            let body = match outcome {
                shell::TurnOutcome::Completed { .. } => 0,
                shell::TurnOutcome::Error { message }
                | shell::TurnOutcome::RejectedInteraction { message, .. } => {
                    B::fields(message, limit)
                }
                shell::TurnOutcome::WaitingUser { .. } => 0,
                shell::TurnOutcome::Steered { target_prompt_id } => {
                    B::fields(target_prompt_id, limit)
                }
                _ => 0,
            };
            B::fields(prompt_id, limit).saturating_add(body)
        }
        SessionEvent::DisplayStarted { id, source, .. }
        | SessionEvent::CompactionStarted { id, source, .. } => B::fields(&(id, source), limit),
        SessionEvent::CompactionFinished { id, error, .. } => B::fields(&(id, error), limit),
        SessionEvent::CompactionSummary { id, text, .. } => {
            // One stable id per 4096-byte summary chunk plus the final update.
            B::fields(&(id, text), limit)
                .saturating_add(B::fields(id, limit).saturating_mul(text.len() / 4096 + 1))
        }
        SessionEvent::CommandTerminal { id, name, .. } => B::fields(&(id, name), limit),
        SessionEvent::InteractionOpened { key } | SessionEvent::InteractionClosed { key } => {
            B::fields(key, limit)
        }
        SessionEvent::SubagentStatusChanged { patch } => B::fields(patch, limit),
        SessionEvent::SubagentUpdated { snapshot } => {
            B::fields(snapshot, limit).saturating_add(B::fields(
                &(
                    &snapshot.activity_name,
                    &snapshot.activity_summary,
                    &snapshot.follow_up,
                ),
                limit,
            ))
        }
        SessionEvent::SubagentTranscript {
            source,
            agent_id,
            event,
            ..
        } => B::fields(&(source, agent_id), limit).saturating_add(event_bound::<B>(event, limit)),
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
                        .saturating_add(B::fields(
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
                        .saturating_add(B::shape(CONFIG_CHOICE_SHAPE, limit))
                })
                .saturating_add(B::fields(
                    &(
                        &config.active_turn,
                        &config.unavailable_providers,
                        config.effort,
                        config.mode,
                    ),
                    limit,
                ))
        }
        SessionEvent::ForkBarrier { .. }
        | SessionEvent::OutputBarrier { .. }
        | SessionEvent::HistoryPosition { .. }
        | SessionEvent::StreamStarted
        | SessionEvent::Retrying { .. }
        | SessionEvent::Usage { .. }
        | SessionEvent::ModelWindows { .. }
        | SessionEvent::OperationStarted { .. }
        | SessionEvent::OperationFinished { .. }
        | SessionEvent::CompactionCompleted { .. }
        | SessionEvent::ImagesOmitted
        | SessionEvent::TurnPreparing { .. }
        | SessionEvent::Stopped { .. } => 0,
    };
    dynamic.saturating_add(event_shape_bound::<B>(event, limit))
}

// Fixed public DTO structure. Empty dynamic fields are counted separately by
// event_bound; these borrowed literals allocate no Value during admission.
const MESSAGE_SHAPE: &str = r#"{"sessionUpdate":"session_message_chunk","messageId":"","senderSessionId":"","recipientSessionId":"","content":{"type":"text","text":""}}"#;
const TOOL_SHAPE: &str = r#"{"sessionUpdate":"tool_call_update","toolCallId":"","title":"","kind":"execute","status":"in_progress","content":[{"type":"content","content":{"type":"text","text":""}}],"locations":[{"path":"","line":0}],"rawInput":{},"rawOutput":{}}"#;
const CHILD_SHAPE: &str = r#"{"sessionUpdate":"subagent_update","sessionId":"","title":"Subagent","description":"","capabilities":{"cancel":{}},"state":{"state":"running"}}"#;
const IDLE_SHAPE: &str = r#"{"sessionUpdate":"state_update","state":"idle","stopReason":"max_turn_requests","error":{"code":-2147483648,"message":"stationarity"}}"#;
const NOTICE_SHAPE: &str = r#"{"sessionUpdate":"notice","notice":{"severity":"warning","title":"Images omitted","description":"waiting for extensions"}}"#;
const USAGE_SHAPE: &str = r#"{"sessionUpdate":"usage_update","used":18446744073709551615,"size":18446744073709551615,"cost":{"amount":18446744073709551615,"currency":"USD"}}"#;
const TERMINAL_SHAPE: &str = r#"[{"sessionUpdate":"terminal_output_chunk","terminalId":"","data":""},{"sessionUpdate":"terminal_update","terminalId":"","output":{"data":""}},{"sessionUpdate":"tool_call_content_chunk","toolCallId":"","content":{"type":"content","content":{"type":"text","text":""}}}]"#;
const COMPACTION_SHAPE: &str = r#"{"sessionUpdate":"compaction_update","compactionId":"","status":"in_progress","summary":[{"type":"text","text":""}],"error":""}"#;
const CONFIG_CHOICE_SHAPE: &str = r#"{"value":"","name":""}"#;
const CONFIG_OPTION_SHAPE: &str = r#"{"id":"auto-compact","name":"Auto compact threshold","type":"select","currentValue":"","options":[]}"#;
const PLAN_ENTRY_SHAPE: &str = r#"{"content":"","priority":"high","status":"in_progress"}"#;
fn event_shape_bound<B: ProjectionBound>(event: &SessionEvent, limit: usize) -> usize {
    let shape = |s| B::shape(s, limit);
    match event {
        SessionEvent::CommandsChanged { commands } => {
            shape(r#"{"sessionUpdate":"available_commands_update","availableCommands":[]}"#)
                .saturating_add(
                commands
                    .iter()
                    .map(|command| {
                        if command.hint.is_some() {
                            shape(
                                r#"{"name":"","description":"","input":{"type":"text","hint":""}}"#,
                            )
                        } else {
                            shape(r#"{"name":"","description":""}"#)
                        }
                    })
                    .fold(0usize, usize::saturating_add),
            )
        }
        SessionEvent::TextDelta { .. } | SessionEvent::ReasoningDelta { .. } => {
            shape(MESSAGE_SHAPE).max(shape(TOOL_SHAPE))
        }
        SessionEvent::PromptStarted { .. } => {
            shape(MESSAGE_SHAPE).saturating_add(shape(IDLE_SHAPE))
        }
        SessionEvent::ToolCallPrepared { .. }
        | SessionEvent::ToolStarted { .. }
        | SessionEvent::ToolTerminalAvailable { .. }
        | SessionEvent::ToolFinished { .. }
        | SessionEvent::ToolPhaseChanged { .. }
        | SessionEvent::CommandTerminal { .. }
        | SessionEvent::SkillInvocationUpdated { .. } => shape(TOOL_SHAPE)
            .saturating_add(shape(TERMINAL_SHAPE))
            .saturating_add(shape(IDLE_SHAPE)),
        SessionEvent::ToolOutputDelta { .. } | SessionEvent::ToolOutputBytes { .. } => {
            shape(TERMINAL_SHAPE).max(shape(TOOL_SHAPE))
        }
        SessionEvent::TodosUpdated { items, .. } => shape(
            r#"{"sessionUpdate":"plan_update","content":{"type":"items","id":"plan","items":[]}}"#,
        )
        .saturating_add(items.len().saturating_mul(shape(PLAN_ENTRY_SHAPE))),
        SessionEvent::Usage { .. } | SessionEvent::ModelWindows { .. } => shape(USAGE_SHAPE),
        SessionEvent::Notice { .. }
        | SessionEvent::Error { .. }
        | SessionEvent::Retrying { .. }
        | SessionEvent::ImagesOmitted
        | SessionEvent::TurnPreparing { .. } => shape(NOTICE_SHAPE),
        SessionEvent::TurnEnded { .. } => shape(IDLE_SHAPE).max(shape(TOOL_SHAPE)),
        SessionEvent::PromptCompletedBeforeStart {
            report_idle: true, ..
        } => shape(MESSAGE_SHAPE).saturating_add(shape(IDLE_SHAPE)),
        SessionEvent::SubagentUpdated { .. } | SessionEvent::SubagentStatusChanged { .. } => {
            shape(CHILD_SHAPE).max(shape(TOOL_SHAPE))
        }
        SessionEvent::CompactionStarted { .. } | SessionEvent::CompactionFinished { .. } => {
            shape(COMPACTION_SHAPE)
        }
        SessionEvent::CompactionSummary { text, .. } => {
            shape(COMPACTION_SHAPE).saturating_mul(text.len() / 4096 + 1)
        }
        SessionEvent::InteractionOpened { .. } | SessionEvent::InteractionClosed { .. } => {
            shape(IDLE_SHAPE)
        }
        SessionEvent::ConfigCommitted { .. } => {
            // ConfigView has model/mode/effort/threshold rows; 3 modes, up to
            // 11 thresholds and the existing finite ThinkingLevel catalog.
            shape(r#"{"sessionUpdate":"config_option_update","configOptions":[],"currentModeId":"accept-edits"}"#)
                .saturating_add(shape(CONFIG_OPTION_SHAPE).saturating_mul(4))
                .saturating_add(shape(CONFIG_CHOICE_SHAPE).saturating_mul(3 + 11 + protocol::ThinkingLevel::ORDER.len()))
        }
        // These envelopes add no public DTO of their own. Their dynamic source
        // identities and actual nested DTO were already counted above.
        _ => 0,
    }
}

fn status_update(
    wire: &str,
    patch: &tools::SubagentStatusPatch,
    native: bool,
    announced: bool,
) -> Value {
    let running = matches!(
        patch.status,
        tools::SubagentStatus::Pending | tools::SubagentStatus::Running
    );
    if native {
        let mut update = json!({"sessionUpdate":"subagent_update","sessionId":wire,
            "capabilities": if patch.cancellable {json!({"cancel":{}})} else {Value::Null},
            "state":{"state":if running {"running"}else{"idle"}}});
        if let Some(message) = &patch.message {
            update["description"] = json!(message);
        }
        update
    } else {
        let mut update = json!({"sessionUpdate":if announced {"tool_call_update"}else{"tool_call"},
            "toolCallId":wire,"status":if running {"in_progress"} else if matches!(patch.status, tools::SubagentStatus::Completed) {"completed"}else{"failed"}});
        if !announced {
            update["title"] = json!("Subagent");
            update["kind"] = json!("other");
        }
        if let Some(message) = &patch.message {
            update["content"] =
                json!([{"type":"content","content":{"type":"text","text":message}}]);
        }
        update
    }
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
    #[test]
    fn fixed_dto_shapes_cover_real_translator_output_and_terminal_encoding() {
        let mut v1 = V1Events::default();
        let mut v2 = V2Events::default();
        let events = [
            SessionEvent::PromptStarted {
                prompt_id: "shape-turn".into(),
                text: "input".into(),
                skill_name: None,
            },
            SessionEvent::Usage {
                used_tokens: u64::MAX,
            },
            SessionEvent::ModelWindows {
                context_window: u64::MAX,
                max_completion_tokens: u32::MAX,
            },
            SessionEvent::TextDelta {
                text: "\0中文🙂".repeat(1024),
            },
            SessionEvent::ToolOutputDelta {
                call_id: "shape-terminal".into(),
                name: "bash".into(),
                text: "\0中文🙂".repeat(1024),
            },
            SessionEvent::ToolOutputBytes {
                call_id: "binary-terminal".into(),
                name: "bash".into(),
                text: "�".repeat(4096),
                bytes: vec![0xff; 4096],
            },
            SessionEvent::TurnEnded {
                prompt_id: "shape-turn".into(),
                outcome: shell::TurnOutcome::RejectedInteraction {
                    code: i32::MIN,
                    message: "\0detail".repeat(1024),
                },
            },
        ];
        for event in events {
            let bound = event_allocation_bound(&event, usize::MAX);
            let wire_bound = event_wire_bound(&event, usize::MAX);
            let one = v1.translate(&event).unwrap();
            let two = v2.translate(&event).unwrap();
            for (name, updates) in [
                ("v1", serde_json::to_value(one).unwrap()),
                ("v2", serde_json::to_value(two).unwrap()),
            ] {
                // The caller's Vec slot is separate from its individual DTOs.
                let updates = updates.as_array().unwrap();
                let actual = updates
                    .iter()
                    .map(|u| chat::projection_value_bound(u, usize::MAX))
                    .sum::<usize>();
                let wire = updates
                    .iter()
                    .map(|u| chat::projection_wire_bound(u, usize::MAX))
                    .sum::<usize>();
                assert!(
                    bound >= actual,
                    "{name} {:?}: owned {actual} > {bound}",
                    std::mem::discriminant(&event)
                );
                assert!(
                    wire_bound >= wire,
                    "{name} {:?}: wire {wire} > {wire_bound}",
                    std::mem::discriminant(&event)
                );
            }
        }
    }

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
    fn current_child_turn_advances_epoch_but_completes_at_its_original_source() {
        let mut cursor = SourceCursor::default();
        let start_source = source("turn", 1);
        let compacted_source = source("turn", 2);
        let text = SessionEvent::TextDelta {
            text: "after compact".into(),
        };
        assert!(cursor.accept("child", &start_source, 7, &start("turn")));
        assert!(
            cursor.accept("child", &compacted_source, 7, &text),
            "same turn can advance after a committed rewrite"
        );
        assert!(
            !cursor.accept("child", &start_source, 7, &text),
            "ordinary old-epoch output cannot reenter"
        );
        assert!(
            !cursor.accept("child", &source("turn", 3), 8, &text),
            "another generation cannot reenter"
        );
        assert!(
            !cursor.accept("child", &source("other", 3), 7, &text),
            "another turn cannot reenter"
        );
        assert!(
            cursor.accept(
                "child",
                &start_source,
                7,
                &SessionEvent::TurnEnded {
                    prompt_id: "turn".into(),
                    outcome: shell::TurnOutcome::Completed {
                        final_text: String::new()
                    },
                }
            ),
            "completion retains its prepaid start source"
        );
        assert!(
            !cursor.accept("child", &compacted_source, 7, &text),
            "ordinary output after completion remains stale"
        );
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
            let source = receiver.last_source().unwrap();
            assert_eq!(
                cursor.accept(
                    "child",
                    source.display_source(),
                    source.generation(),
                    &event
                ),
                accepted
            );
            receiver.finish_write();
        }
    }
}
