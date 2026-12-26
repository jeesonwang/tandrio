//! Child sessions share the root's one receiver and ordered writer, never its turn lease.
use crate::events::{V1Events, V2Events};
use crate::gateway::ClientPeer;
use crate::{AcpResult, ProtocolError, ProtocolFlavor, WriteTicket};
use agent_client_protocol::schema::{v1, v2};
use serde_json::{json, Value};
use shell::{EventWriteToken, SessionEvent, SessionHandle};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

#[cfg(test)]
thread_local! {
    static BEFORE_PARENT_WIRE_RESERVE:
        std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static BEFORE_SHARED_WIRE_RESERVE:
        std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Deterministic admission fault seam, scoped to a real root journal.
#[cfg(any(test, feature = "test-support"))]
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
#[cfg(any(test, feature = "test-support"))]
type NotifyFault = (std::collections::VecDeque<bool>, Arc<Mutex<Vec<Value>>>);
#[cfg(any(test, feature = "test-support"))]
fn child_notify_faults() -> &'static Mutex<HashMap<std::path::PathBuf, NotifyFault>> {
    static FAULTS: std::sync::OnceLock<Mutex<HashMap<std::path::PathBuf, NotifyFault>>> =
        std::sync::OnceLock::new();
    FAULTS.get_or_init(|| Mutex::new(HashMap::new()))
}
#[cfg(any(test, feature = "test-support"))]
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
#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn reject_child_notify(_session: &std::path::Path, _update: &Value) -> bool {
    false
}

fn received_report(event: &SessionEvent) -> bool {
    matches!(event, SessionEvent::AgentMessageReceived { .. })
        && crate::events::background_report(event).is_some()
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
        if source.owner.session_id != native || source.owner.executor_id.as_deref() != Some(native)
        {
            return false;
        }
        // A grandchild result belongs to this inbox even after the recipient
        // went idle. It cannot reopen a turn or authorize late model output.
        let turn = source.owner.turn_id.as_deref().filter(|s| !s.is_empty());
        if received_report(event) {
            return self.source.as_ref().map_or(turn.is_none(), |previous| {
                source.history_epoch >= previous.history_epoch
                    && match turn {
                        None => generation >= self.generation,
                        Some(_) => generation == self.generation && previous.owner == source.owner,
                    }
            });
        }
        let Some(turn) = turn else {
            return false;
        };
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
        if received_report(event) {
            return true;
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
    Owned(Box<tools::SubagentAssociation>),
    Shared(Arc<shell::PresentationAssociation>),
}

// Keep an owned tree entry inline until its independent child storage is paid.
// Shared presentations already own their allocation and retain that same Arc.
trait ChildAssociationInput {
    fn association(&self) -> &tools::SubagentAssociation;
    fn storage_bytes(&self, limit: usize) -> usize;
    fn into_stored(self) -> ChildAssociation;
}
impl ChildAssociationInput for tools::SubagentAssociation {
    fn association(&self) -> &tools::SubagentAssociation {
        self
    }
    fn storage_bytes(&self, limit: usize) -> usize {
        chat::projection_allocation_bound(self, limit)
            .saturating_add(self.snapshot.projection_bytes(false))
            .saturating_add(std::mem::size_of::<tools::SubagentAssociation>())
    }
    fn into_stored(self) -> ChildAssociation {
        ChildAssociation::Owned(Box::new(self))
    }
}
impl ChildAssociationInput for Arc<shell::PresentationAssociation> {
    fn association(&self) -> &tools::SubagentAssociation {
        &self.association
    }
    fn storage_bytes(&self, _limit: usize) -> usize {
        0
    }
    fn into_stored(self) -> ChildAssociation {
        ChildAssociation::Shared(self)
    }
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
    _wire_extra: Option<protocol::ContentReservation>,
    _parent_wire_extra: Option<protocol::ContentReservation>,
    _reservation: protocol::ContentReservation,
    text_reservations: Vec<protocol::ContentReservation>,
    turn: Option<String>,
    source: SourceCursor,
    background: Option<Box<ChildBackgroundSource>>,
    v1: V1Events,
    v2: V2Events,
    text: String,
    announced: bool,
    last_native_announcement: Option<[u8; 32]>,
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
    terminal_refs: Vec<tools::TerminalReferenceAck>,
    translation_error: Option<ProtocolError>,
    next: usize,
    tickets: Vec<WriteTicket>,
    committed: bool,
    _hold: protocol::ContentReservation,
}

impl Drop for ChildTransaction {
    fn drop(&mut self) {
        for r in self.terminal_refs.drain(..) {
            r.confirm(tools::TerminalPresentationStatus::Discarded);
        }
    }
}

struct ChildReceipt {
    _hold: protocol::ContentReservation,
    token: EventWriteToken,
    receipts: Vec<shell::SubagentWriteReceipt>,
    terminal_refs: Vec<tools::TerminalReferenceAck>,
    tickets: Option<Vec<WriteTicket>>,
    emitted: bool,
}

#[derive(Default)]
struct ReplayPending {
    tickets: Vec<WriteTicket>,
    content: Vec<protocol::ContentReservation>,
}

// Flattening child tools into the root tool namespace can make two independent
// owners claim the same ID. Budget each distinct borrowed index entry before
// insertion; repeated transcript chunks do not grow either map.
struct GenericToolIds<'a> {
    root: &'a HashMap<String, protocol::ContentReservation>,
    owners: HashMap<&'a str, (Option<&'a str>, protocol::ContentReservation)>,
    aliases: HashMap<(&'a str, &'a str), (String, protocol::ContentReservation)>,
    next: usize,
}

impl<'a> GenericToolIds<'a> {
    fn from_history(
        root: &'a HashMap<String, protocol::ContentReservation>,
        rows: &'a [protocol::DisplayRecord],
        children: &'a HashMap<String, Child>,
        budget: &Arc<protocol::ContentBudget>,
    ) -> AcpResult<Self> {
        let mut ids = Self {
            root,
            owners: HashMap::new(),
            aliases: HashMap::new(),
            next: 0,
        };
        // Root calls and declared child identities take precedence over ordinary
        // child tools. Within the latter, journal order breaks ties.
        let scoped_calls = rows
            .iter()
            .filter(|r| r.payload["acpChild"] == 1)
            .filter_map(|r| {
                let owner = r.payload["childSessionId"].as_str()?;
                let id = r.payload["update"]["toolCallId"].as_str()?;
                (owner != id).then_some((id, Some(owner)))
            });
        for (id, owner) in children
            .values()
            .map(|c| c.wire.as_str())
            .map(|id| (id, None))
            .chain(scoped_calls)
        {
            if ids.owners.contains_key(id) {
                continue;
            }
            // Allow for spare hash buckets and growth while the old table lives.
            let bytes =
                4 * std::mem::size_of::<(&str, Option<&str>, protocol::ContentReservation)>();
            let hold = budget.try_reserve(0, bytes).map_err(|_| failure())?;
            ids.owners.insert(id, (owner, hold));
        }
        Ok(ids)
    }

    fn resolve(
        &mut self,
        owner: &'a str,
        id: &'a str,
        budget: &Arc<protocol::ContentBudget>,
    ) -> AcpResult<Option<&str>> {
        if id == owner
            || (!self.root.contains_key(id)
                && self
                    .owners
                    .get(id)
                    .is_none_or(|(original, _)| *original == Some(owner)))
        {
            return Ok(None);
        }
        let key = (owner, id);
        if !self.aliases.contains_key(&key) {
            let bytes = 4
                * std::mem::size_of::<((&str, &str), String, protocol::ContentReservation)>()
                + 64;
            let hold = budget.try_reserve(0, bytes).map_err(|_| failure())?;
            let alias = self.next_alias()?;
            self.aliases.insert(key, (alias, hold));
        }
        Ok(self.aliases.get(&key).map(|(alias, _)| alias.as_str()))
    }
    fn occupied(&self, id: &str) -> bool {
        self.root.contains_key(id) || self.owners.contains_key(id)
    }

    fn next_alias(&mut self) -> AcpResult<String> {
        loop {
            let candidate = format!("acp-replay-tool-{}", self.next);
            self.next = self.next.checked_add(1).ok_or_else(failure)?;
            if !self.occupied(&candidate) {
                return Ok(candidate);
            }
        }
    }
}

/// One registry is shared by the event consumer and permission routing.
pub(crate) struct SubagentProjection {
    root: Mutex<Weak<SessionHandle>>,
    pending: Mutex<Vec<WriteTicket>>,
    receipts: Mutex<Vec<ChildReceipt>>,
    replay_pending: Mutex<ReplayPending>,
    flavor: ProtocolFlavor,
    native: bool,
    // Flattened v1 shares one display for both terminal and inbox routes.
    // Keep only recent canonical message fingerprints, never task payloads.
    recent_reports: Mutex<[Option<[u8; 32]>; 64]>,
    agent_events: bool,
    peer: ClientPeer,
    budget: Arc<protocol::ContentBudget>,
    children: tokio::sync::Mutex<HashMap<String, Child>>,
    journal: Mutex<Option<Arc<crate::projection::JournalQueue>>>,
}
impl SubagentProjection {
    pub(crate) fn new(
        flavor: ProtocolFlavor,
        native: bool,
        agent_events: bool,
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
            recent_reports: Mutex::new([None; 64]),
            agent_events,
            peer,
            budget,
            children: tokio::sync::Mutex::new(HashMap::new()),
            journal: Mutex::new(None),
        }
    }
    // Either producer can arrive first. Record only an admitted notification,
    // so a failed write can retry the same prepared update.
    pub(crate) fn send_report_once(
        &self,
        event: &SessionEvent,
        child_id: Option<&str>,
        send: impl FnOnce() -> AcpResult<WriteTicket>,
    ) -> AcpResult<Option<WriteTicket>> {
        if self.native {
            return send().map(Some);
        }
        let mut hash = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
        match (event, child_id) {
            (SessionEvent::TurnEnded { prompt_id, .. }, Some(id)) => {
                hash.update(b"turn-result:");
                hash.update(id.as_bytes());
                hash.update(b":");
                hash.update(prompt_id.as_bytes());
            }
            (SessionEvent::AgentMessageReceived { message_id, .. }, _)
                if !message_id.is_empty() =>
            {
                hash.update(message_id.as_bytes());
            }
            _ => return send().map(Some),
        }
        let mut key = [0; 32];
        key.copy_from_slice(hash.finish().as_ref());
        let mut recent = self.recent_reports.lock().expect("report identities");
        if recent.contains(&Some(key)) {
            return Ok(None);
        }
        let ticket = send()?;
        recent.rotate_right(1);
        recent[0] = Some(key);
        Ok(Some(ticket))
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
        cache: &mut Option<chat::ProjectionAssociationSnapshot>,
        prepaid_wire: usize,
    ) -> AcpResult<(String, Option<protocol::ContentReservation>)> {
        let session = root.session_path();
        let journal = chat::ProjectionJournal::open(&session).map_err(|_| failure())?;
        // Retry a stale witness once. If the path keeps changing, use the
        // original fully funded read/append route.
        for _ in 0..2 {
            if cache.is_none() {
                *cache = chat::ProjectionJournal::association_snapshot(&session, &self.budget)
                    .map_err(|_| failure())?;
            }
            let Some(snapshot) = cache.as_mut() else {
                break;
            };
            match snapshot.lookup_for_append(&a.parent_history_path, &a.agent_id, &self.budget) {
                Ok(chat::ProjectionAssociationLookup::Stale) => {
                    *cache = None;
                    continue;
                }
                Ok(chat::ProjectionAssociationLookup::Absent)
                | Ok(chat::ProjectionAssociationLookup::AppendCandidate) => {}
                Ok(chat::ProjectionAssociationLookup::Found(id)) => {
                    let extra = id.len().saturating_sub(prepaid_wire);
                    match self.budget.try_reserve_shared_bytes(extra) {
                        Ok(hold) => return Ok((id.to_owned(), Some(hold))),
                        Err(_) => {
                            *cache = None;
                            break;
                        }
                    }
                }
                Err(_) => return Err(failure()),
            }
            let queue = self
                .journal
                .lock()
                .expect("child journal")
                .clone()
                .ok_or_else(failure)?;
            let _identity = match queue.reserve(&(
                &a.parent_history_path,
                &a.parent_native_id,
                &a.agent_id,
                &a.history_path,
                &a.native_id,
            )) {
                Ok(hold) => hold,
                Err(_) => {
                    // reserve only fails on budget exhaustion, before a write.
                    *cache = None;
                    break;
                }
            };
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
            if journal
                .append_public_once_if_snapshot(
                    &format!("association-{wire}"),
                    protocol::DisplayKind::ChildSession,
                    &source,
                    &payload,
                    &self.budget,
                    snapshot,
                )
                .map_err(|_| failure())?
            {
                return Ok((wire, None));
            }
            *cache = None;
        }
        let (rows, _reservation) =
            chat::ProjectionJournal::snapshot_reserved(&session, &self.budget)
                .map_err(|_| failure())?;
        for row in rows {
            let p = &row.payload;
            if p["acpChildAssociation"] == 1
                && p["parentPath"].as_str() == a.parent_history_path.to_str()
                && p["agentId"] == a.agent_id
            {
                if let Some(id) = p["wireId"].as_str() {
                    let copy = self
                        .budget
                        .try_reserve_shared_bytes(id.len().saturating_sub(prepaid_wire))
                        .map_err(|_| failure())?;
                    return Ok((id.into(), Some(copy)));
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
        Ok((wire, None))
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
                        .refresh_target(root, children, &parent, &snapshot.session_id, false)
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
            self.merge_association(root, children, entry.clone())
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
        let mut cache = None;
        for a in tree.entries {
            self.merge_association_cached(root, children, a, &mut cache)
                .await?;
        }
        Ok(())
    }
    async fn merge_association<A: ChildAssociationInput>(
        &self,
        root: &SessionHandle,
        children: &mut HashMap<String, Child>,
        input: A,
    ) -> AcpResult<()> {
        self.merge_association_cached(root, children, input, &mut None)
            .await
    }
    async fn merge_association_cached<A: ChildAssociationInput>(
        &self,
        root: &SessionHandle,
        children: &mut HashMap<String, Child>,
        input: A,
        cache: &mut Option<chat::ProjectionAssociationSnapshot>,
    ) -> AcpResult<()> {
        let a = input.association();
        let fork = if a.history_only {
            let result = chat::SessionTransactions::read_fork_identities(
                &root.session_path(),
                Some(self.budget.clone()),
            );
            match result {
                Err(chat::ChatError::ContentBudgetExceeded) if cache.take().is_some() => {
                    chat::SessionTransactions::read_fork_identities(
                        &root.session_path(),
                        Some(self.budget.clone()),
                    )
                }
                other => other,
            }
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
        let reservation_bytes = chat::projection_allocation_bound(
            &(
                &a.parent_history_path,
                &a.parent_native_id,
                &a.agent_id,
                &a.native_id,
                &a.history_path,
            ),
            self.budget.snapshot().max_bytes,
        )
        .saturating_add(child_storage_bytes())
        .saturating_add(input.storage_bytes(self.budget.snapshot().max_bytes))
        .saturating_add(root.cwd().as_os_str().len())
        .saturating_add(2 * ("child-".len() + root.session_id().len() + 1 + 64));
        let reservation = match self.budget.try_reserve(1, reservation_bytes) {
            Err(_) if cache.take().is_some() => self.budget.try_reserve(1, reservation_bytes),
            other => other,
        }
        .map_err(|_| failure())?;
        // Declared after its reservation so error/cancellation drops storage first.
        let a = input.into_stored();
        let key = association_key(&a.parent_history_path, &a.agent_id);
        if let Some(child) = children.get_mut(&key) {
            child.association = a;
            child._reservation = reservation;
            child.status_patch = None;
            child.status_hold = None;
            return Ok(());
        }
        let (wire, wire_extra) = match &a {
            ChildAssociation::Shared(entry) => {
                let allowance = "child-".len() + root.session_id().len() + 1 + 64;
                let extra = entry.projection_id.len().saturating_sub(allowance);
                #[cfg(test)]
                BEFORE_SHARED_WIRE_RESERVE.with(|hook| {
                    if let Some(hook) = hook.borrow_mut().take() {
                        hook();
                    }
                });
                let hold = match self.budget.try_reserve_shared_bytes(extra) {
                    Err(_) if cache.take().is_some() => self.budget.try_reserve_shared_bytes(extra),
                    result => result,
                }
                .map_err(|_| failure())?;
                (entry.projection_id.clone(), Some(hold))
            }
            ChildAssociation::Owned(a) => {
                let allowance = "child-".len() + root.session_id().len() + 1 + 64;
                self.wire(root, a, cache, allowance).await?
            }
        };
        let (parent_wire, parent_wire_extra) = if a.parent_history_path == root.session_path()
            && a.parent_native_id == root.session_id()
        {
            (root.session_id(), None)
        } else {
            let parent = children
                .values()
                .find(|c| {
                    (a.parent_history_path != root.session_path()
                        && c.association.history_path.as_ref() == Some(&a.parent_history_path))
                        || (a.parent_history_path == root.session_path()
                            && (c.association.agent_id == a.parent_native_id
                                || c.association.native_id.as_deref()
                                    == Some(a.parent_native_id.as_str())))
                })
                .ok_or_else(failure)?;
            let allowance = "child-".len() + root.session_id().len() + 1 + 64;
            let extra = parent.wire.len().saturating_sub(allowance);
            #[cfg(test)]
            BEFORE_PARENT_WIRE_RESERVE.with(|hook| {
                if let Some(hook) = hook.borrow_mut().take() {
                    hook();
                }
            });
            let hold = match self.budget.try_reserve_shared_bytes(extra) {
                Err(_) if cache.take().is_some() => self.budget.try_reserve_shared_bytes(extra),
                result => result,
            }
            .map_err(|_| failure())?;
            (parent.wire.clone(), Some(hold))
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
                _wire_extra: wire_extra,
                _parent_wire_extra: parent_wire_extra,
                _reservation: reservation,
                text_reservations: vec![],
                turn: None,
                source: SourceCursor::default(),
                background: None,
                v1,
                v2,
                text: String::new(),
                announced: false,
                last_native_announcement: None,
                transaction: None,
                translator_hold: None,
                source_hold: None,
                status_hold: None,
                status_patch: None,
            },
        );
        Ok(())
    }
    fn child_default_turn_id(child: &Child) -> Option<String> {
        child
            .turn
            .clone()
            .or_else(|| child.association.active_turn_id.clone())
            .or_else(|| child.association.snapshot.last_turn_id.clone())
    }

    fn attach_tandrio_meta(
        &self,
        update: &mut Value,
        child: &Child,
        root_session_id: &str,
        turn_id: Option<&str>,
    ) {
        if !self.agent_events {
            return;
        }
        let kind = update["sessionUpdate"].as_str();
        if !matches!(
            kind,
            Some("subagent_update" | "tool_call" | "tool_call_update")
        ) {
            return;
        }
        let snap = &child.association.snapshot;
        let root_id = if snap.root_session_id.is_empty() {
            root_session_id
        } else {
            snap.root_session_id.as_str()
        };
        let mut tandrio = json!({
            "version": 1,
            "agentPath": snap.canonical_path,
            "rootSessionId": root_id,
            "parentSessionId": snap.parent_session_id,
            "sessionId": snap.session_id,
        });
        if let Some(turn_id) = turn_id {
            tandrio["turnId"] = json!(turn_id);
        }
        if let Some(tool_call_id) = update["toolCallId"].as_str() {
            tandrio["toolCallId"] = json!(tool_call_id);
        }
        let meta = update
            .as_object_mut()
            .expect("update is object")
            .entry("_meta")
            .or_insert_with(|| json!({}));
        if !meta.is_object() {
            *meta = json!({});
        }
        meta.as_object_mut()
            .expect("_meta is object")
            .insert("tandrio".to_string(), tandrio);
    }

    fn validate_wire_update(&self, update: Value) -> AcpResult<Value> {
        match self.flavor {
            ProtocolFlavor::V1 => serde_json::to_value(
                serde_json::from_value::<v1::SessionUpdate>(update).map_err(|_| failure())?,
            ),
            ProtocolFlavor::V2 => serde_json::to_value(
                serde_json::from_value::<v2::SessionUpdate>(update).map_err(|_| failure())?,
            ),
        }
        .map_err(|_| failure())
    }

    fn send(
        &self,
        root: &SessionHandle,
        session: &str,
        child: &Child,
        update: Value,
        turn_id: Option<&str>,
        transient_report: bool,
    ) -> AcpResult<WriteTicket> {
        let mut wire_update = update.clone();
        if self.agent_events {
            self.attach_tandrio_meta(&mut wire_update, child, &root.session_id(), turn_id);
        }
        let reserve_value = if self.agent_events {
            &wire_update
        } else {
            &update
        };
        let _encoding = self
            .budget
            .try_reserve(
                1,
                chat::projection_value_bound(reserve_value, self.budget.snapshot().max_bytes)
                    .saturating_mul(2),
            )
            .map_err(|_| failure())?;
        // Validate against the selected official schema before persisting or publishing.
        let update = self.validate_wire_update(update)?;
        let wire_update = if self.agent_events {
            self.validate_wire_update(wire_update)?
        } else {
            update.clone()
        };
        let notify = || {
            if reject_child_notify(&root.session_path(), &update) {
                return Err(failure());
            }
            let ticket = self.peer.notify(
                "session/update",
                json!({"sessionId":session,"update":wire_update}),
            )?;
            self.pending.lock().expect("child writes").push(ticket);
            Ok(ticket)
        };
        // Like root notices, these are live diagnostics. Journaling them as
        // child output would replay them as answers or opaque attachments.
        if transient_report {
            return notify();
        }
        let queue = self
            .journal
            .lock()
            .expect("child journal")
            .clone()
            .ok_or_else(failure)?;
        let hold = queue.reserve(&(&update, session, &child.wire, turn_id))?;
        let mut record_payload = json!({
            "acpChild": 1,
            "flavor": self.flavor.version(),
            "sessionId": session,
            "childSessionId": child.wire,
            "update": update.clone(),
        });
        if let Some(tid) = turn_id {
            record_payload["turnId"] = json!(tid);
        }
        let row = queue.prepare_child(&root.session_path(), record_payload, hold)?;
        let ticket = notify()?;
        queue.commit(row);
        Ok(ticket)
    }
    fn native_announcement_payload(child: &Child) -> Value {
        let a = &child.association;
        let mut update = json!({"sessionUpdate":"subagent_update","sessionId":child.wire,"title":a.snapshot.task_line,"capabilities":if a.cancellable {json!({"cancel":{}})}else{Value::Null},"state":{"state":if a.cancellable {"running"}else{"idle"}}});
        if let Some(message) = &a.snapshot.message {
            update["description"] = json!(message);
        }
        update
    }
    fn native_announcement_digest(update: &Value) -> [u8; 32] {
        let bytes = serde_json::to_vec(update).unwrap_or_default();
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &bytes);
        let mut out = [0u8; 32];
        out.copy_from_slice(digest.as_ref());
        out
    }
    fn announce(
        &self,
        root: &SessionHandle,
        child: &mut Child,
        turn_id_override: Option<&str>,
    ) -> AcpResult<Vec<WriteTicket>> {
        let _prepared = self
            .budget
            .try_reserve(
                1,
                chat::projection_allocation_bound(
                    &(
                        &child.association.snapshot.task_line,
                        &child.association.snapshot.message,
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
            Self::native_announcement_payload(child)
        } else if !child.announced {
            json!({"sessionUpdate":"tool_call","toolCallId":child.wire,"title":a.snapshot.task_line.clone().unwrap_or_else(||"Subagent".into()),"status":"in_progress","kind":"other","content":[]})
        } else if let Some(title) = &a.snapshot.task_line {
            json!({"sessionUpdate":"tool_call_update","toolCallId":child.wire,"title":title})
        } else {
            return Ok(vec![]);
        };
        let native_digest = self
            .native
            .then(|| Self::native_announcement_digest(&update));
        let parent = if self.native {
            child.parent_wire.clone()
        } else {
            root.session_id()
        };
        let effective_turn_id = turn_id_override
            .map(str::to_owned)
            .or_else(|| Self::child_default_turn_id(child));
        let ticket = self.send(
            root,
            &parent,
            child,
            update,
            effective_turn_id.as_deref(),
            false,
        )?;
        child.announced = true;
        child.last_native_announcement = native_digest;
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
                        association_key(&parent_path, &snapshot.session_id),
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
            let terminal_ref_bytes = if self.flavor == ProtocolFlavor::V1
                && matches!(
                    inner,
                    Some(
                        SessionEvent::ToolOutputDelta { .. } | SessionEvent::ToolOutputBytes { .. }
                    )
                ) {
                tools::terminal_reference_metadata_bytes()
            } else {
                0
            };
            let hold = self
                .budget
                .try_reserve(
                    1,
                    event_allocation_bound(envelope, self.budget.snapshot().max_bytes)
                        .saturating_mul(2)
                        .saturating_add(inner.map_or(0, |event| match self.flavor {
                            ProtocolFlavor::V1 => child.v1.retained_output_bound(event),
                            ProtocolFlavor::V2 => child.v2.retained_output_bound(event),
                        }))
                        .saturating_add(terminal_ref_bytes)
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
            let ref_slots = usize::from(
                self.flavor == ProtocolFlavor::V1
                    && matches!(
                        inner,
                        Some(
                            SessionEvent::ToolOutputDelta { .. }
                                | SessionEvent::ToolOutputBytes { .. }
                        )
                    ),
            );
            let receipt_hold = self.receipt_hold(event, 0, ref_slots)?;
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
                terminal_refs: Vec::new(),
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
                    terminal_refs: Vec::new(),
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
                    let redundant_native_snapshot = self.native
                        && child.announced
                        && snapshot.is_some()
                        && child.last_native_announcement
                            == Some(Self::native_announcement_digest(
                                &Self::native_announcement_payload(child),
                            ));
                    if !redundant_native_snapshot {
                        let announce_turn =
                            txn.background_turn.clone().or_else(|| txn.turn.clone());
                        txn.tickets.extend(self.announce(
                            &root,
                            child,
                            announce_turn.as_deref(),
                        )?);
                    }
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
                            &root.cwd(),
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
                        let output_bound = match self.flavor {
                            ProtocolFlavor::V1 => child.v1.retained_output_bound(event),
                            ProtocolFlavor::V2 => child.v2.retained_output_bound(event),
                        };
                        let state_hold = self
                            .budget
                            .try_reserve(
                                1,
                                retained
                                    .saturating_mul(4)
                                    .saturating_add(output_bound)
                                    .saturating_add(
                                        event_allocation_bound(
                                            event,
                                            self.budget.snapshot().max_bytes,
                                        )
                                        .saturating_mul(4),
                                    ),
                            )
                            .map_err(|_| failure())?;
                        child.translator_hold = Some(state_hold);
                        let translated = self.translate_child(
                            &root.cwd(),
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
                                if let Ok((_, refs)) = translated {
                                    for r in refs {
                                        r.confirm(tools::TerminalPresentationStatus::Discarded);
                                    }
                                }
                                let error = failure();
                                txn.translation_error = Some(error.clone());
                                return Err(error);
                            }
                        }
                        translated
                    };
                    match translated {
                        Ok((updates, refs)) => {
                            txn.updates = Some(updates);
                            txn.terminal_refs.extend(refs);
                        }
                        Err(error) => {
                            txn.translation_error = Some(error.clone());
                            return Err(error);
                        }
                    }
                }
                let event_turn_id = txn
                    .background_turn
                    .clone()
                    .or_else(|| txn.turn.clone())
                    .or_else(|| Self::child_default_turn_id(child));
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
                    let report = crate::events::background_report(event).is_some()
                        && matches!(
                            update["sessionUpdate"].as_str(),
                            Some("agent_message_chunk" | "notice")
                        );
                    let send = || {
                        self.send(
                            &root,
                            &session,
                            child,
                            update.clone(),
                            event_turn_id.as_deref(),
                            report,
                        )
                    };
                    if report {
                        txn.tickets.extend(self.send_report_once(
                            event,
                            Some(&child.association.agent_id),
                            send,
                        )?);
                    } else {
                        txn.tickets.push(send()?);
                    }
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
                    child.last_native_announcement = None;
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
                receipt.terminal_refs = std::mem::take(&mut txn.terminal_refs);
            }
            Ok(Some(txn.tickets.clone()))
        })();
        child.transaction = Some(txn);
        child.update_retained();
        result
    }

    fn translate_child(
        &self,
        cwd: &std::path::Path,
        child: &mut Child,
        turn: &Option<String>,
        event: &SessionEvent,
    ) -> AcpResult<(Vec<Value>, Vec<tools::TerminalReferenceAck>)> {
        if let SessionEvent::SubagentStatusChanged { patch } = event {
            return Ok((
                vec![status_update(
                    &child.wire,
                    patch,
                    self.native,
                    child.announced,
                )],
                Vec::new(),
            ));
        }
        let inbox_report = received_report(event);
        if turn.is_none() && !inbox_report && !matches!(event, SessionEvent::DisplayStarted { .. })
        {
            return Ok((vec![], Vec::new()));
        }
        if self.native || inbox_report {
            return match event {
                SessionEvent::PromptStarted {
                    prompt_id, text, ..
                } => Ok((
                    vec![
                        json!({"sessionUpdate":"session_message","messageId":format!("{}-{prompt_id}-input",child.wire),"senderSessionId":child.parent_wire,"recipientSessionId":child.wire,"content":[{"type":"text","text":text}]}),
                    ],
                    Vec::new(),
                )),
                SessionEvent::TextDelta { text } => Ok((
                    vec![
                        json!({"sessionUpdate":"session_message_chunk","messageId":format!("{}-{}-output",child.wire,turn.as_deref().unwrap_or("")),"senderSessionId":child.wire,"recipientSessionId":child.parent_wire,"content":{"type":"text","text":text}}),
                    ],
                    Vec::new(),
                )),
                _ => match self.flavor {
                    ProtocolFlavor::V1 => {
                        child.v1.prepare_translation(event)?;
                        let (updates, refs) = child.v1.translate_prepared_with_refs(cwd, event)?;
                        let updates = updates
                            .into_iter()
                            .map(serde_json::to_value)
                            .collect::<Result<_, _>>()
                            .map_err(|_| failure())?;
                        Ok((updates, refs))
                    }
                    ProtocolFlavor::V2 => Ok((
                        child
                            .v2
                            .translate(event)?
                            .into_iter()
                            .map(serde_json::to_value)
                            .collect::<Result<_, _>>()
                            .map_err(|_| failure())?,
                        Vec::new(),
                    )),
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
                Ok((vec![update], Vec::new()))
            }
            SessionEvent::TurnEnded { outcome, .. } => {
                // Flattened v1 tool content replaces the whole answer. Emit the
                // report separately, including turns with no parent mail.
                let mut updates = child
                    .v1
                    .translate(cwd, event)?
                    .into_iter()
                    .map(serde_json::to_value)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| failure())?;
                updates.push(json!({"sessionUpdate":"tool_call_update","toolCallId":child.wire,
                    "status":if matches!(outcome,shell::TurnOutcome::Completed{..}){"completed"}else{"failed"}}));
                Ok((updates, Vec::new()))
            }
            _ => {
                child.v1.prepare_translation(event)?;
                let (updates, refs) = child.v1.translate_prepared_with_refs(cwd, event)?;
                let updates = updates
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
                    .collect::<Vec<_>>();
                let refs = if updates.is_empty() {
                    for r in refs {
                        r.confirm(tools::TerminalPresentationStatus::Discarded);
                    }
                    Vec::new()
                } else {
                    refs
                };
                Ok((updates, refs))
            }
        }
    }

    fn receipt_hold(
        &self,
        event: &SessionEvent,
        tickets: usize,
        terminal_refs: usize,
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
                        terminal_refs.saturating_mul(tools::terminal_reference_metadata_bytes()),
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
        let hold = self.receipt_hold(event, tickets.len(), 0)?;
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
            terminal_refs: Vec::new(),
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
            for r in receipt.terminal_refs {
                r.confirm(if receipt.emitted {
                    tools::TerminalPresentationStatus::Written
                } else {
                    tools::TerminalPresentationStatus::Discarded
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
            for r in receipt.terminal_refs {
                r.confirm(if written {
                    tools::TerminalPresentationStatus::Written
                } else {
                    tools::TerminalPresentationStatus::Discarded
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

    pub(crate) fn root_tool_ids(
        &self,
        updates: &[Value],
    ) -> AcpResult<HashMap<String, protocol::ContentReservation>> {
        let mut ids = HashMap::new();
        if !self.native {
            for id in updates.iter().filter_map(|u| u["toolCallId"].as_str()) {
                if ids.contains_key(id) {
                    continue;
                }
                let bytes = id.len().saturating_add(
                    4 * std::mem::size_of::<(String, protocol::ContentReservation)>(),
                );
                let hold = self.budget.try_reserve(0, bytes).map_err(|_| failure())?;
                ids.insert(id.to_owned(), hold);
            }
        }
        Ok(ids)
    }

    async fn replay_tree(
        &self,
        root: &SessionHandle,
    ) -> AcpResult<tokio::sync::MutexGuard<'_, HashMap<String, Child>>> {
        let mut children = self.children.lock().await;
        self.flush_replay().await?;
        self.refresh(root, &mut children).await?;
        Ok(children)
    }

    pub(crate) async fn replay(
        &self,
        root_tools: &HashMap<String, protocol::ContentReservation>,
        send_root: impl std::future::Future<Output = AcpResult<()>>,
    ) -> AcpResult<usize> {
        let root = self.root()?;
        let mut children = if root_tools.is_empty() {
            send_root.await?;
            self.replay_tree(&root).await?
        } else {
            // Both identities are durable. Validate the exact tree we will emit
            // before writing any root frames into their shared generic namespace.
            let tree = self.replay_tree(&root).await?;
            if tree
                .values()
                .any(|child| root_tools.contains_key(&child.wire))
            {
                return Err(ProtocolError::invalid_request(
                    "generic replay cannot represent a shared root tool and child session ID",
                ));
            }
            send_root.await?;
            tree
        };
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
        // Lift the first generic declaration into the ordered tree preamble.
        // Native status rows are partial patches; retain the latest description
        // while declaring the restored (idle) tree.
        let mut generic_declarations = HashMap::new();
        let mut descriptions = HashMap::new();
        for (index, row) in rows.iter().enumerate() {
            if row.payload["acpChild"] != 1 {
                continue;
            }
            let update = &row.payload["update"];
            match update["sessionUpdate"].as_str() {
                Some("tool_call") if !self.native => {
                    if let Some(id) = row.payload["childSessionId"]
                        .as_str()
                        .filter(|id| update["toolCallId"] == *id)
                    {
                        generic_declarations.entry(id).or_insert(index);
                    }
                }
                Some("subagent_update") if self.native => {
                    if let (Some(id), Some(description)) =
                        (update["sessionId"].as_str(), update.get("description"))
                    {
                        descriptions.insert(id, description);
                    }
                }
                _ => {}
            }
        }
        // Legacy native histories may have no ACP public journal. Announce the
        // complete typed tree in direct-parent order before projecting any body.
        let mut recorded = std::collections::HashSet::new();
        for key in &order {
            let child = children.get_mut(key).expect("tree child");
            let mut update = if self.native {
                let mut update = json!({"sessionUpdate":"subagent_update","sessionId":child.wire,"title":child.association.snapshot.task_line,"capabilities":null,"state":{"state":"idle"}});
                if let Some(description) = descriptions.get(child.wire.as_str()) {
                    update["description"] = (*description).clone();
                }
                update
            } else if let Some(&index) = generic_declarations.get(child.wire.as_str()) {
                let first = &rows[index].payload["update"];
                json!({"sessionUpdate":"tool_call","toolCallId":child.wire,"title":first["title"],"kind":first["kind"]})
            } else {
                json!({"sessionUpdate":"tool_call","toolCallId":child.wire,"title":child.association.snapshot.task_line.clone().unwrap_or_else(||"Subagent".into()),"kind":"other","status":"completed"})
            };
            let initial_turn_id = Self::child_default_turn_id(child);
            self.attach_tandrio_meta(
                &mut update,
                child,
                &root.session_id(),
                initial_turn_id.as_deref(),
            );
            self.replay_send(json!({"sessionId":if self.native{child.parent_wire.clone()}else{root.session_id()},"update":update})).await?;
            count += 1;
            child.announced = true;
        }
        let mut converters = HashMap::new();
        let mut generic_text: HashMap<String, String> = HashMap::new();
        let mut generic_ids = if self.native {
            None
        } else {
            Some(GenericToolIds::from_history(
                root_tools,
                &rows,
                &children,
                &self.budget,
            )?)
        };
        for row in &rows {
            if row.payload["acpChild"] != 1 {
                continue;
            }
            let mut update = row.payload["update"].clone();
            let kind = update["sessionUpdate"].as_str().unwrap_or("").to_string();
            if kind == "subagent_update" {
                continue;
            }
            let owner = row.payload["childSessionId"].as_str();
            let session = owner
                .or_else(|| row.payload["sessionId"].as_str())
                .ok_or_else(failure)?;
            // Generic clients persisted child text as replacement tool content.
            // Recover its child identity before changing protocol/capability mode.
            if self.native {
                if let Some(child) = children
                    .values()
                    .find(|c| update["toolCallId"] == c.wire && owner.is_none_or(|id| id == c.wire))
                {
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
            let matched_child_key = children
                .iter()
                .find(|(_, c)| {
                    c.wire == session || (owner.is_none() && update["toolCallId"] == c.wire)
                })
                .map(|(k, _)| k.clone());
            if let Some(ref child_key) = matched_child_key {
                let child = &children[child_key];
                recorded.insert(child.wire.clone());
                if !self.native
                    && kind == "tool_call"
                    && owner == Some(child.wire.as_str())
                    && update["toolCallId"] == child.wire
                {
                    update["sessionUpdate"] = json!("tool_call_update");
                }
            }
            if let (Some(ids), Some(owner), Some(id)) = (
                &mut generic_ids,
                owner,
                row.payload["update"]["toolCallId"].as_str(),
            ) {
                if let Some(alias) = ids.resolve(owner, id, &self.budget)? {
                    update["toolCallId"] = json!(alias);
                }
            }
            if !self.native && matches!(kind.as_str(), "session_message" | "session_message_chunk")
            {
                // v1 tool contents replace prior contents; accumulate streamed
                // child messages instead of losing earlier chunks on replay.
                let text = generic_text.entry(session.to_owned()).or_default();
                text.push_str(&message_text(&update));
                update = json!({"sessionUpdate":"tool_call_update","toolCallId":session,"status":"completed","content":[{"type":"content","content":{"type":"text","text":text}}]});
                if let Some(ref child_key) = matched_child_key {
                    let row_turn_id = row.payload.get("turnId").and_then(|v| v.as_str());
                    self.attach_tandrio_meta(
                        &mut update,
                        &children[child_key],
                        &root.session_id(),
                        row_turn_id,
                    );
                }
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
                let row_turn_id = row.payload.get("turnId").and_then(|v| v.as_str());
                for mut update in updates {
                    if let Some(ref child_key) = matched_child_key {
                        self.attach_tandrio_meta(
                            &mut update,
                            &children[child_key],
                            &root.session_id(),
                            row_turn_id,
                        );
                    }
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
                .replay_association_transcript(&child.association, &self.budget)
                .map_err(|_| failure())?;
            self.replay_pending
                .lock()
                .expect("child replay")
                .content
                .push(hold);
            let mut calls: HashMap<
                &str,
                std::collections::VecDeque<(String, protocol::ContentReservation)>,
            > = HashMap::new();
            let mut slot_results: HashMap<(usize, usize), &protocol::ToolResultItem> =
                HashMap::new();
            {
                let mut open_slots: HashMap<&str, std::collections::VecDeque<(usize, usize)>> =
                    HashMap::new();
                let mut saw_result = false;
                for (idx, item) in items.iter().enumerate() {
                    match item {
                        protocol::ConversationItem::User(_) if !item.is_environment_context() => {
                            open_slots.clear();
                            saw_result = false;
                        }
                        protocol::ConversationItem::TurnAborted(_) => {
                            open_slots.clear();
                            saw_result = false;
                        }
                        protocol::ConversationItem::Assistant(assistant) => {
                            if saw_result {
                                open_slots.clear();
                                saw_result = false;
                            }
                            for (slot, call) in assistant.tool_calls.iter().enumerate() {
                                open_slots
                                    .entry(call.id.as_str())
                                    .or_default()
                                    .push_back((idx, slot));
                            }
                        }
                        protocol::ConversationItem::ToolResult(result) => {
                            saw_result = true;
                            if let Some(pos) = open_slots
                                .get_mut(result.tool_call_id.as_str())
                                .and_then(|q| q.pop_front())
                            {
                                slot_results.insert(pos, result);
                            }
                        }
                        _ => {}
                    }
                }
            }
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
                        for (slot, call) in assistant.tool_calls.iter().enumerate() {
                            // Keep the same funded projected ID for the declaration and result.
                            let bytes = child.wire.len().saturating_add(
                                128 + 4 * std::mem::size_of::<(
                                    &str,
                                    String,
                                    protocol::ContentReservation,
                                )>(),
                            );
                            let hold = self.budget.try_reserve(0, bytes).map_err(|_| failure())?;
                            let mut id = format!("{}-history-tool-{tool_ordinal}", child.wire);
                            tool_ordinal += 1;
                            if let Some(ids) = &mut generic_ids {
                                if ids.occupied(&id) {
                                    id = ids.next_alias()?;
                                }
                            }
                            let matched_result = slot_results.get(&(index, slot)).copied();
                            let update = crate::history::replay_tool_call_json(
                                &root.cwd(),
                                &id,
                                call,
                                matched_result,
                                false,
                            );
                            updates.extend(converter.convert(&update, self.flavor, &id)?);
                            calls
                                .entry(call.id.as_str())
                                .or_default()
                                .push_back((id, hold));
                        }
                    }
                    protocol::ConversationItem::ToolResult(result) => {
                        if let Some((id, _)) = calls
                            .get_mut(result.tool_call_id.as_str())
                            .and_then(|q| q.pop_front())
                        {
                            let update = json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":if result.ok==Some(false){"failed"}else{"completed"},"content":[{"type":"content","content":{"type":"text","text":result.content}}]});
                            updates.extend(converter.convert(&update, self.flavor, &id)?);
                        }
                    }
                    _ => {}
                }
                for mut update in updates {
                    self.attach_tandrio_meta(&mut update, child, &root.session_id(), None);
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
                    tickets.extend(self.announce(&root, child, None)?);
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
        // AcpPermission validates the exact execution owner and checkpoint
        // generation in its live-turn registry after routing.
        if child.association.history_only
            || !child.association.cancellable
            || child.association.active_turn_id.is_none()
        {
            return Err(failure());
        }
        if !child.announced {
            self.announce(&root, child, None)?;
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
        let target = child.association.snapshot.canonical_path.clone();
        drop(children);
        root.subagent_control()
            .ok_or_else(failure)?
            .cancel_agent(&target)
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
        SessionEvent::BackgroundWakeStarted { turn_id, .. } => B::fields(turn_id, limit),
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
        SessionEvent::ToolCallReconciled {
            call_id,
            provider_call_id,
        } => B::fields(&(call_id, provider_call_id), limit),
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
        SessionEvent::TurnEnded {
            prompt_id, outcome, ..
        }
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
            B::fields(prompt_id, limit)
                .saturating_add(body)
                .saturating_add(
                    crate::events::background_report(event)
                        .map_or(0, |report| B::fields(report, limit)),
                )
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
        SessionEvent::AgentMessageReceived {
            message_id,
            sender_path,
            body,
            background_tasks,
            ..
        } => B::fields(&(message_id, sender_path, body), limit).saturating_add(
            background_tasks
                .as_ref()
                .map_or(0, |report| B::fields(report, limit)),
        ),
        SessionEvent::SubagentStatusChanged { patch } => B::fields(patch, limit),
        SessionEvent::SubagentUpdated { snapshot } => {
            B::fields(snapshot, limit).saturating_add(B::fields(
                &(
                    &snapshot.activity_name,
                    &snapshot.activity_summary,
                    &snapshot.task_line,
                    &snapshot.message,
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
                                (
                                    &endpoint.prompt_cache.pinned_key,
                                    &endpoint.prompt_cache.session_header,
                                    &endpoint.prompt_cache_overrides.prompt_cache_key,
                                    &endpoint.prompt_cache_overrides.prompt_cache_session_header,
                                ),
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
        | SessionEvent::ReasoningStarted
        | SessionEvent::ReasoningFinished { .. }
        | SessionEvent::Retrying { .. }
        | SessionEvent::RetryAttemptStarted { .. }
        | SessionEvent::Usage { .. }
        | SessionEvent::ModelWindows { .. }
        | SessionEvent::OperationStarted { .. }
        | SessionEvent::OperationFinished { .. }
        | SessionEvent::CompactionCompleted { .. }
        | SessionEvent::ImagesOmitted
        | SessionEvent::TurnPreparing { .. }
        | SessionEvent::Stopped { .. }
        | SessionEvent::TaskStarted { .. }
        | SessionEvent::TaskCompleted { .. }
        | SessionEvent::EffectivePermissionModeChanged { .. } => 0,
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
    // One standard v1 chunk or v2 notice in addition to the terminal state.
    // The structured fields above pay for each task and its formatted labels.
    let report_shape = || {
        if crate::events::background_report(event).is_some() {
            shape(MESSAGE_SHAPE)
                .saturating_add(chat::NATIVE_FALLBACK_DISPLAY_ID_BYTES)
                .max(shape(NOTICE_SHAPE))
                .saturating_add("Background tasks · ".len())
        } else {
            0
        }
    };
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
        SessionEvent::BackgroundWakeStarted { .. } => shape(IDLE_SHAPE),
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
        SessionEvent::TurnEnded { .. } => shape(IDLE_SHAPE)
            .max(shape(TOOL_SHAPE))
            .saturating_add(report_shape()),
        SessionEvent::AgentMessageReceived { .. } => report_shape(),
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
        tools::AgentStatus::PendingInit | tools::AgentStatus::Running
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
            "toolCallId":wire,"status":if running {"in_progress"} else if matches!(patch.status, tools::AgentStatus::Completed) {"completed"}else{"failed"}});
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn flattened_tool_ids_share_one_paid_alias_per_colliding_owner() {
        let rows: Vec<_> = [
            (None, "acp-replay-tool-0"),
            (Some("child-a"), "shared"),
            (Some("child-b"), "shared"),
            (Some("child-c"), "shared"),
        ].into_iter().enumerate().map(|(n, (owner, id))| protocol::DisplayRecord {
            id: format!("row-{n}"),
            kind: protocol::DisplayKind::Tool,
            source: protocol::DisplaySource {
                owner: crate::factory::execution_owner("root"),
                history_epoch: 0,
            },
            payload: json!({"acpChild":u8::from(owner.is_some()),"childSessionId":owner,"update":{"sessionUpdate":"tool_call","toolCallId":id}}),
        }).collect();
        let children = HashMap::new();
        let budget = protocol::ContentBudget::new(10, 8192);
        let root = HashMap::from([(
            "acp-replay-tool-0".into(),
            budget.try_reserve(0, 0).unwrap(),
        )]);
        let mut ids = GenericToolIds::from_history(&root, &rows, &children, &budget).unwrap();
        let index_bytes = budget.snapshot().bytes;
        assert!(index_bytes > 0);
        assert_eq!(ids.resolve("child-a", "shared", &budget).unwrap(), None);
        let tight = budget.try_reserve(0, 8192 - index_bytes).unwrap();
        assert!(ids.resolve("child-b", "shared", &budget).is_err());
        drop(tight);
        assert_eq!(
            ids.resolve("child-b", "shared", &budget).unwrap(),
            Some("acp-replay-tool-1")
        );
        let charged = budget.snapshot().bytes;
        assert!(charged > index_bytes);
        for _ in 0..128 {
            assert_eq!(
                ids.resolve("child-b", "shared", &budget).unwrap(),
                Some("acp-replay-tool-1")
            );
        }
        assert_eq!(budget.snapshot().bytes, charged);
        assert_eq!(
            ids.resolve("child-c", "shared", &budget).unwrap(),
            Some("acp-replay-tool-2")
        );
        drop(ids);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    fn association_fixture(
        budget: Arc<protocol::ContentBudget>,
    ) -> (tempfile::TempDir, SessionHandle, SubagentProjection) {
        association_fixture_with_home(budget, tempfile::tempdir().unwrap())
    }

    fn association_fixture_with_home(
        budget: Arc<protocol::ContentBudget>,
        home: tempfile::TempDir,
    ) -> (tempfile::TempDir, SessionHandle, SubagentProjection) {
        let storage = chat::SessionStorageLayout {
            root: home.path().into(),
        };
        let gateway = crate::Gateway::new(
            Arc::new(crate::ShellSessionFactory::new(storage.clone())),
            crate::AcpServerOptions {
                limits: crate::ServerLimits::default(),
                storage,
                workspace: crate::WorkspaceProfile {
                    namespace: "native".into(),
                    writable_roots: vec![],
                },
                shutdown: tokio_util::sync::CancellationToken::new(),
            },
        );
        let (native, path) = chat::create_session_file(home.path()).unwrap();
        let (commands, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let (_sender, events) = shell::session_event_channel();
        let root = SessionHandle::from_parts(
            commands,
            events,
            native,
            home.path().into(),
            path,
            Arc::new(tools::AtomicPermission::deny_by_default()),
        );
        let projection = SubagentProjection::new(
            ProtocolFlavor::V1,
            true,
            false,
            gateway.peer(),
            budget.clone(),
        );
        projection.bind_journal(Arc::new(crate::projection::JournalQueue::new(budget)));
        (home, root, projection)
    }

    fn owned_association(root: &SessionHandle) -> tools::SubagentAssociation {
        serde_json::from_value(json!({
            "parent_history_path": root.session_path(),
            "parent_native_id": root.session_id(),
            "agent_id": "child",
            "native_id": "child-native",
            "history_path": null,
            "history_only": false,
            "cancellable": false,
            "active_turn_id": null,
            "snapshot": {
                "root_session_id": root.session_id(),
                "session_id": "child",
                "parent_session_id": root.session_id(),
                "canonical_path": "/root/child",
                "task_name": "child",
                "role_name": "worker",
                "status": "completed",
                "resident": false,
                "resumable": false,
                "last_turn_id": null,
                "message": null,
                "result_truncated": false,
                "session_path": null,
                "reload_failure": null,
                "task_line": "association storage",
                "segment_started_at": null
            }
        }))
        .unwrap()
    }

    fn expected_association_bytes(root: &SessionHandle, a: &tools::SubagentAssociation) -> usize {
        let limit = 8 * 1024 * 1024;
        // Independent owners: identity copies, map storage, cwd and wire copies,
        // the owned dynamic projection, and the new Box's inline payload.
        chat::projection_allocation_bound(
            &(
                &a.parent_history_path,
                &a.parent_native_id,
                &a.agent_id,
                &a.native_id,
                &a.history_path,
            ),
            limit,
        ) + 2 * std::mem::size_of::<Child>()
            + root.cwd().as_os_str().len()
            + 2 * ("child-".len() + root.session_id().len() + 1 + 64)
            + chat::projection_allocation_bound(a, limit)
            + a.snapshot.projection_bytes(false)
            + std::mem::size_of::<tools::SubagentAssociation>()
    }

    struct ObservedOwned {
        value: tools::SubagentAssociation,
        budget: Arc<protocol::ContentBudget>,
        conversions: Arc<AtomicUsize>,
        charged: Arc<AtomicUsize>,
    }
    impl ChildAssociationInput for ObservedOwned {
        fn association(&self) -> &tools::SubagentAssociation {
            &self.value
        }
        fn storage_bytes(&self, limit: usize) -> usize {
            self.value.storage_bytes(limit)
        }
        fn into_stored(self) -> ChildAssociation {
            self.charged
                .store(self.budget.snapshot().bytes, Ordering::SeqCst);
            self.conversions.fetch_add(1, Ordering::SeqCst);
            // Exercise the production owned conversion, including its real Box.
            self.value.into_stored()
        }
    }

    #[tokio::test]
    async fn cached_history_wire_holds_credit_and_keeps_first_match() {
        let budget = protocol::ContentBudget::new(100, 8 * 1024 * 1024);
        let (_home, root, projection) = association_fixture(budget.clone());
        let association = owned_association(&root);
        let journal = chat::ProjectionJournal::open(&root.session_path()).unwrap();
        let source = protocol::DisplaySource {
            owner: crate::factory::execution_owner(root.session_id()),
            history_epoch: 0,
        };
        let long = "a".repeat(4096);
        let payload = |wire: &str| {
            json!({
                "acpChildAssociation": 1,
                "parentPath": association.parent_history_path,
                "agentId": association.agent_id,
                "wireId": wire,
            })
        };
        journal
            .append_public_once(
                "one",
                protocol::DisplayKind::ChildSession,
                &source,
                &payload(&long),
                &budget,
            )
            .unwrap();
        journal
            .append_public_once(
                "two",
                protocol::DisplayKind::ChildSession,
                &source,
                &payload("second"),
                &budget,
            )
            .unwrap();
        let before = budget.snapshot();
        let prepaid = budget.try_reserve_shared_bytes(3000).unwrap();
        let mut cache = None;
        let (actual, hold) = projection
            .wire(&root, &association, &mut cache, prepaid.bytes())
            .await
            .unwrap();
        assert_eq!(actual, long);
        assert!(hold.as_ref().is_some_and(|hold| {
            hold.bytes() + prepaid.bytes() >= actual.capacity()
                && hold.bytes() == actual.len() - prepaid.bytes()
        }));
        drop((actual, hold, cache, prepaid));
        assert_eq!(budget.snapshot(), before);
    }

    #[tokio::test]
    async fn cached_history_yields_credit_before_admitting_child() {
        let budget = protocol::ContentBudget::new(100, 8 * 1024 * 1024);
        let (_home, root, projection) = association_fixture(budget.clone());
        let journal = chat::ProjectionJournal::open(&root.session_path()).unwrap();
        let source = protocol::DisplaySource {
            owner: crate::factory::execution_owner(root.session_id()),
            history_epoch: 0,
        };
        journal
            .append_public_once(
                "history",
                protocol::DisplayKind::ChildSession,
                &source,
                &json!({"unrelated":"payload".repeat(500)}),
                &budget,
            )
            .unwrap();
        let mut cache =
            chat::ProjectionJournal::association_snapshot(&root.session_path(), &budget).unwrap();
        assert!(cache.is_some());
        let required = expected_association_bytes(&root, &owned_association(&root));
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes - required + 1)
            .unwrap();
        let conversions = Arc::new(AtomicUsize::new(0));
        let charged = Arc::new(AtomicUsize::new(0));
        let input = ObservedOwned {
            value: owned_association(&root),
            budget: budget.clone(),
            conversions: conversions.clone(),
            charged,
        };
        let mut children = projection.children.lock().await;
        let _ = projection
            .merge_association_cached(&root, &mut children, input, &mut cache)
            .await;
        assert!(cache.is_none());
        assert_eq!(conversions.load(Ordering::SeqCst), 1);
        drop((children, pressure, cache));
    }

    #[tokio::test]
    async fn cached_wire_releases_snapshot_before_retrying_full_budget() {
        let budget = protocol::ContentBudget::new(100, 8 * 1024 * 1024);
        let (_home, root, projection) = association_fixture(budget.clone());
        let journal = chat::ProjectionJournal::open(&root.session_path()).unwrap();
        let source = protocol::DisplaySource {
            owner: crate::factory::execution_owner(root.session_id()),
            history_epoch: 0,
        };
        journal
            .append_public_once(
                "history",
                protocol::DisplayKind::ChildSession,
                &source,
                &json!({"unrelated":"payload".repeat(200)}),
                &budget,
            )
            .unwrap();
        let mut cache =
            chat::ProjectionJournal::association_snapshot(&root.session_path(), &budget).unwrap();
        assert!(cache.is_some());
        let before = std::fs::read(chat::projection_path(&root.session_path())).unwrap();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve_shared_bytes(state.max_bytes - state.bytes)
            .unwrap();
        let association = owned_association(&root);
        assert!(projection
            .wire(&root, &association, &mut cache, 0)
            .await
            .is_err());
        assert!(cache.is_none(), "queue admission must release the snapshot");
        assert_eq!(
            std::fs::read(chat::projection_path(&root.session_path())).unwrap(),
            before
        );
        drop(pressure);
        let (wire, hold) = projection
            .wire(&root, &association, &mut cache, 0)
            .await
            .unwrap();
        let (rows, rows_hold) =
            chat::ProjectionJournal::snapshot_reserved(&root.session_path(), &budget).unwrap();
        assert_eq!(
            rows.iter()
                .filter(|row| row.payload["wireId"] == wire)
                .count(),
            1
        );
        drop((wire, hold, rows, rows_hold, cache));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn concurrent_stale_association_snapshots_return_one_durable_wire() {
        const MODE: &str = "TANDRIO_ACP_ASSOCIATION_CHILD_MODE";
        const DIRECTORY: &str = "TANDRIO_ACP_ASSOCIATION_CHILD_DIR";
        if let Some(mode) = std::env::var_os(MODE) {
            let task_dir = std::path::PathBuf::from(std::env::var_os(DIRECTORY).unwrap());
            if mode == "timeout-probe" {
                std::fs::write(task_dir.join("probe-started"), b"started").unwrap();
                std::thread::sleep(std::time::Duration::from_secs(30));
                return;
            }
            assert_eq!(mode, "run");
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()
                .unwrap()
                .block_on(concurrent_stale_association_child(&task_dir));
            std::fs::write(task_dir.join("child-complete"), b"ok").unwrap();
            return;
        }

        struct ChildGuard(Option<std::process::Child>);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                if let Some(child) = self.0.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        fn run_child(
            dir: &std::path::Path,
            mode: &str,
            limit: std::time::Duration,
        ) -> std::io::Result<Option<std::process::ExitStatus>> {
            let child = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "subagents::tests::concurrent_stale_association_snapshots_return_one_durable_wire",
                ])
                .env(MODE, mode)
                .env(DIRECTORY, dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()?;
            let mut guard = ChildGuard(Some(child));
            let start = std::time::Instant::now();
            loop {
                let child = guard.0.as_mut().unwrap();
                if let Some(status) = child.try_wait()? {
                    guard.0.take();
                    return Ok(Some(status));
                }
                if start.elapsed() >= limit {
                    let _ = child.kill();
                    child.wait()?;
                    guard.0.take();
                    return Ok(None);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        let task_dir = tempfile::tempdir().unwrap();
        let timed_out = run_child(
            task_dir.path(),
            "timeout-probe",
            std::time::Duration::from_secs(2),
        );
        let probe_started = task_dir.path().join("probe-started").is_file();
        let result = run_child(task_dir.path(), "run", std::time::Duration::from_secs(20));
        let child_complete = task_dir.path().join("child-complete").is_file();
        let cleanup = task_dir.close();
        assert!(cleanup.is_ok(), "fixture directory cleanup failed");
        assert!(
            matches!(timed_out, Ok(None)) && probe_started,
            "child timeout was not reaped"
        );
        assert!(
            matches!(result, Ok(Some(status)) if status.success()) && child_complete,
            "concurrent child failed or timed out"
        );
    }

    async fn concurrent_stale_association_child(task_dir: &std::path::Path) {
        let budget = protocol::ContentBudget::new(128, 8 * 1024 * 1024);
        let home = tempfile::tempdir_in(task_dir).unwrap();
        let (_home, root, projection) = association_fixture_with_home(budget.clone(), home);
        let root = Arc::new(root);
        let projection = Arc::new(projection);
        let journal = chat::ProjectionJournal::open(&root.session_path()).unwrap();
        let source = protocol::DisplaySource {
            owner: crate::factory::execution_owner(root.session_id()),
            history_epoch: 0,
        };
        let workspace = journal.prepare_append_workspace(&budget).unwrap();
        let payload = json!({"unrelated": "history"});
        let prepared = journal
            .prepare_public_append(
                "seed",
                protocol::DisplayKind::ChildSession,
                &source,
                &payload,
                &budget,
                Some(workspace.clone()),
            )
            .unwrap();
        journal
            .append_public_once_prepared(
                "seed",
                protocol::DisplayKind::ChildSession,
                &source,
                &payload,
                &prepared,
            )
            .unwrap();
        let association = owned_association(&root);
        let first = chat::ProjectionJournal::association_snapshot(&root.session_path(), &budget)
            .unwrap()
            .unwrap();
        let second = chat::ProjectionJournal::association_snapshot(&root.session_path(), &budget)
            .unwrap()
            .unwrap();
        for snapshot in [&first, &second] {
            assert!(matches!(
                snapshot.lookup_for_append(
                    &association.parent_history_path,
                    &association.agent_id,
                    &budget,
                ),
                Ok(chat::ProjectionAssociationLookup::AppendCandidate)
            ));
        }
        let gate = Arc::new(tokio::sync::Barrier::new(3));
        let mut tasks = tokio::task::JoinSet::new();
        for snapshot in [first, second] {
            let root = root.clone();
            let projection = projection.clone();
            let association = association.clone();
            let gate = gate.clone();
            tasks.spawn(async move {
                gate.wait().await;
                let mut snapshot = Some(snapshot);
                projection.wire(&root, &association, &mut snapshot, 0).await
            });
        }
        // The barrier synchronizes the start; it does not prove overlap inside wire.
        gate.wait().await;
        let mut results = Vec::new();
        while let Some(result) = tasks.join_next().await {
            results.push(result.unwrap().unwrap());
        }
        assert_eq!(results.len(), 2);
        assert!(results[0].0 == results[1].0, "wire identities differ");
        let (rows, rows_hold) =
            chat::ProjectionJournal::snapshot_reserved(&root.session_path(), &budget).unwrap();
        assert_eq!(
            rows.iter()
                .filter(|row| row.payload["acpChildAssociation"] == 1
                    && row.payload["agentId"] == association.agent_id)
                .count(),
            1
        );
        assert!(rows.iter().any(|row| row.payload["wireId"] == results[0].0));
        drop((rows, rows_hold, results, prepared, workspace));
        projection.retire().await;
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test]
    async fn cached_parent_wire_releases_credit_after_durable_append() {
        let budget = protocol::ContentBudget::new(128, 16 * 1024 * 1024);
        let (_home, root, projection) = association_fixture(budget.clone());
        let journal = chat::ProjectionJournal::open(&root.session_path()).unwrap();
        let source = protocol::DisplaySource {
            owner: crate::factory::execution_owner(root.session_id()),
            history_epoch: 0,
        };
        let long_wire = "p".repeat(4096);
        let mut parent = owned_association(&root);
        let parent_path = root.cwd().join("parent.jsonl");
        parent.history_path = Some(parent_path.clone());
        let workspace = journal.prepare_append_workspace(&budget).unwrap();
        let payload = json!({
            "acpChildAssociation": 1,
            "parentPath": parent.parent_history_path,
            "agentId": parent.agent_id,
            "wireId": long_wire,
        });
        let prepared = journal
            .prepare_public_append(
                "parent",
                protocol::DisplayKind::ChildSession,
                &source,
                &payload,
                &budget,
                Some(workspace.clone()),
            )
            .unwrap();
        journal
            .append_public_once_prepared(
                "parent",
                protocol::DisplayKind::ChildSession,
                &source,
                &payload,
                &prepared,
            )
            .unwrap();
        let mut children = projection.children.lock().await;
        projection
            .merge_association(&root, &mut children, parent)
            .await
            .unwrap();
        let mut cache =
            chat::ProjectionJournal::association_snapshot(&root.session_path(), &budget).unwrap();
        assert!(cache.is_some());

        let pressure = Arc::new(Mutex::new(None));
        let slot = pressure.clone();
        let ledger = budget.clone();
        BEFORE_PARENT_WIRE_RESERVE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let state = ledger.snapshot();
                *slot.lock().unwrap() = Some(
                    ledger
                        .try_reserve_shared_bytes(state.max_bytes - state.bytes)
                        .unwrap(),
                );
            }));
        });
        let mut grandchild = owned_association(&root);
        grandchild.parent_history_path = parent_path;
        grandchild.agent_id = "grandchild".into();
        grandchild.snapshot.session_id = "grandchild".into();
        projection
            .merge_association_cached(&root, &mut children, grandchild, &mut cache)
            .await
            .unwrap();
        assert!(
            cache.is_none(),
            "parent copy must reclaim optional cache credit"
        );
        let child = children
            .values()
            .find(|child| child.association.agent_id == "grandchild")
            .unwrap();
        assert_eq!(child.parent_wire, long_wire);
        assert!(child
            ._parent_wire_extra
            .as_ref()
            .is_some_and(|hold| hold.bytes() > 0));
        drop(pressure.lock().unwrap().take());
        let (rows, rows_hold) =
            chat::ProjectionJournal::snapshot_reserved(&root.session_path(), &budget).unwrap();
        assert_eq!(
            rows.iter()
                .filter(|row| row.payload["agentId"] == "grandchild")
                .count(),
            1
        );
        drop((rows, rows_hold, children, cache, prepared, workspace));
        projection.retire().await;
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn child_association_storage_is_indirect() {
        assert!(
            std::mem::size_of::<ChildAssociation>() <= 2 * std::mem::size_of::<usize>(),
            "each child slot must retain only an association pointer and discriminant"
        );
    }

    #[tokio::test]
    async fn owned_association_converts_only_after_bytes_and_items_admit() {
        for items_full in [false, true] {
            let budget = protocol::ContentBudget::new(100, 8 * 1024 * 1024);
            let (_home, root, projection) = association_fixture(budget.clone());
            let conversions = Arc::new(AtomicUsize::new(0));
            let charged = Arc::new(AtomicUsize::new(0));
            let input = || ObservedOwned {
                value: owned_association(&root),
                budget: budget.clone(),
                conversions: conversions.clone(),
                charged: charged.clone(),
            };
            let pressure = budget
                .try_reserve(
                    if items_full { 100 } else { 0 },
                    if items_full { 0 } else { 8 * 1024 * 1024 },
                )
                .unwrap();
            let before = budget.snapshot();
            let mut children = projection.children.lock().await;
            assert!(projection
                .merge_association(&root, &mut children, input())
                .await
                .is_err());
            assert_eq!(conversions.load(Ordering::SeqCst), 0);
            assert_eq!(budget.snapshot(), before);
            assert!(children.is_empty());
            drop(pressure);
            let expected = expected_association_bytes(&root, &owned_association(&root));
            projection
                .merge_association(&root, &mut children, input())
                .await
                .unwrap();
            assert_eq!(conversions.load(Ordering::SeqCst), 1);
            assert_eq!(charged.load(Ordering::SeqCst), expected);
            assert_eq!(
                children.values().next().unwrap()._reservation.bytes(),
                expected
            );
            drop(children);
            projection.retire().await;
            assert_eq!(budget.snapshot().bytes, 0);
            assert_eq!(budget.snapshot().items, 0);
        }
    }

    #[tokio::test]
    async fn owned_replacement_requires_box_payload_and_retires_previous_storage() {
        let budget = protocol::ContentBudget::new(100, 8 * 1024 * 1024);
        let (_home, root, projection) = association_fixture(budget.clone());
        let mut children = projection.children.lock().await;
        projection
            .merge_association(&root, &mut children, owned_association(&root))
            .await
            .unwrap();
        let original = budget.snapshot();
        let mut replacement = owned_association(&root);
        replacement.snapshot.task_line = Some("replacement storage".into());
        replacement.snapshot.activity_summary = Some("live nonserialized activity".into());
        let expected = expected_association_bytes(&root, &replacement);
        let pressure = budget
            .try_reserve(0, original.max_bytes - original.bytes - expected + 1)
            .unwrap();
        let full = budget.snapshot();
        assert!(projection
            .merge_association(&root, &mut children, replacement.clone())
            .await
            .is_err());
        assert_eq!(budget.snapshot(), full);
        assert_eq!(
            children
                .values()
                .next()
                .unwrap()
                .association
                .snapshot
                .task_line
                .as_deref(),
            Some("association storage")
        );
        drop(pressure);
        projection
            .merge_association(&root, &mut children, replacement)
            .await
            .unwrap();
        assert_eq!(budget.snapshot().bytes, expected);
        assert_eq!(budget.snapshot().items, 1);
        assert_eq!(
            children
                .values()
                .next()
                .unwrap()
                .association
                .snapshot
                .activity_summary
                .as_deref(),
            Some("live nonserialized activity")
        );
        drop(children);
        projection.retire().await;
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }

    #[tokio::test]
    async fn owned_association_failed_parent_resolution_releases_admitted_storage() {
        let budget = protocol::ContentBudget::new(100, 8 * 1024 * 1024);
        let (_home, root, projection) = association_fixture(budget.clone());
        let mut value = owned_association(&root);
        value.parent_history_path = root.cwd().join("unregistered-parent.jsonl");
        let expected = expected_association_bytes(&root, &value);
        let conversions = Arc::new(AtomicUsize::new(0));
        let charged = Arc::new(AtomicUsize::new(0));
        let mut children = projection.children.lock().await;
        assert!(projection
            .merge_association(
                &root,
                &mut children,
                ObservedOwned {
                    value,
                    budget: budget.clone(),
                    conversions: conversions.clone(),
                    charged: charged.clone(),
                }
            )
            .await
            .is_err());
        assert_eq!(conversions.load(Ordering::SeqCst), 1);
        assert_eq!(charged.load(Ordering::SeqCst), expected);
        assert!(children.is_empty());
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }

    #[tokio::test]
    async fn owned_association_storage_bound_preserves_saturation() {
        let budget = protocol::ContentBudget::new(100, 8 * 1024 * 1024);
        let (_home, root, _projection) = association_fixture(budget);
        assert_eq!(owned_association(&root).storage_bytes(0), usize::MAX);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shared_long_historical_wire_releases_cache_at_full_budget() {
        use crate::SessionFactory;
        let home = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let root_started = started.clone();
        let release = Arc::new(tokio::sync::Notify::new());
        let sampler_release = release.clone();
        let storage = chat::SessionStorageLayout {
            root: home.path().into(),
        };
        let factory = Arc::new(
            crate::ShellSessionFactory::new(storage.clone())
                .with_subagents()
                .with_route(shell::RouteSnapshot {
                    route_name: "local".into(),
                    model_id: "fixture".into(),
                    endpoint: sampler::EndpointUpdate {
                        base_url: "http://unused.invalid/v1".into(),
                        api_key: None,
                        api_backend: protocol::ApiBackend::ChatCompletions,
                        auth_scheme: protocol::AuthScheme::None,
                        headers: vec![],
                        header_values: Default::default(),
                        command_cwd: None,
                        query_params: vec![],
                        model: "fixture".into(),
                        context_window: 8192,
                        max_completion_tokens: 1024,
                        context_window_overridden: true,
                        max_completion_tokens_overridden: true,
                        model_discovery: false,
                        models_url: None,
                        models_inherit_request_config: false,
                        prompt_cache: Default::default(),
                        prompt_cache_overrides: Default::default(),
                        include_stream_options: false,
                        accepts_images: false,
                        parallel_tool_calls: None,
                        parallel_tool_calls_overridden: false,
                    },
                    reasoning: false,
                    startup_thinking: None,
                    thinking_map: Default::default(),
                    parallel_tool_calls: None,
                })
                .with_sampler_factory(move || {
                    sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                        started: started.clone(),
                        release: sampler_release.clone(),
                        events: vec![],
                    }])
                    .0
                }),
        );
        let gateway = crate::Gateway::new(
            factory.clone(),
            crate::AcpServerOptions {
                limits: crate::ServerLimits::default(),
                storage,
                workspace: crate::WorkspaceProfile {
                    namespace: "native".into(),
                    writable_roots: vec![],
                },
                shutdown: tokio_util::sync::CancellationToken::new(),
            },
        );
        *gateway.inner.capabilities.lock().unwrap() = json!({"subagents": {}});
        let bindings = gateway
            .inner
            .bindings_with_roots(home.path().into(), vec![])
            .unwrap();
        let start = gateway.inner.start_for(bindings.workspace.clone());
        let runtime = factory.create(start, bindings).await.unwrap();
        let root = runtime.handle;
        let mut receiver = root.subscribe().unwrap();
        let prompt = root.submit_prompt("parent checkpoint".into()).unwrap();
        prompt.accepted.await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), root_started.notified())
            .await
            .unwrap();
        let control = root.subagent_control().unwrap();
        let spawned = control
            .spawn_agent(
                "worker",
                "prepaid association".into(),
                None,
                Some(tools::ForkTurns::None),
                None,
                None,
                None,
                "call-prepaid",
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
        let child_session_id = control
            .snapshots()
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.canonical_path == spawned.task_name)
            .unwrap()
            .session_id;
        let releaser = tokio::spawn(async move {
            loop {
                release.notify_waiters();
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let close = control.shutdown_descendants();
        tokio::pin!(close);
        let close = tokio::time::timeout(std::time::Duration::from_secs(12), async {
        loop {
            tokio::select! {
                result = &mut close => break result.map(|_| ()).map_err(|_| "child fixture close failed"),
                event = receiver.recv() => {
                    let Some(event) = event else { break Err("receiver closed during fixture teardown") };
                    let mut event = &event;
                    loop {
                        match event {
                            SessionEvent::SubagentTranscript { written, event: inner, .. } => {
                                if let Some(receipt) = written {
                                    receipt.confirm(shell::SubagentWriteStatus::Discarded);
                                }
                                event = inner;
                            }
                            SessionEvent::OutputBarrier { receipt } => {
                                receipt.confirm();
                                break;
                            }
                            _ => break,
                        }
                    }
                    if let Some(token) = receiver.last_write_token() {
                        receiver.finish_write_token(token);
                    }
                }
            }
        }
        }).await;
        releaser.abort();
        assert!(releaser.await.unwrap_err().is_cancelled());
        close
            .expect("fixture close timed out")
            .expect("fixture close failed");
        let mut snapshot = control
            .snapshots()
            .await
            .unwrap()
            .into_iter()
            .find(|snapshot| snapshot.session_id == child_session_id)
            .unwrap();
        snapshot.task_line = Some("shared-long-wire-marker".into());
        let budget = gateway.inner.content.clone();
        let long_wire = "w".repeat(4096);
        let journal = chat::ProjectionJournal::open(&root.session_path()).unwrap();
        let source = protocol::DisplaySource {
            owner: crate::factory::execution_owner(root.session_id()),
            history_epoch: 0,
        };
        journal
            .append_public_once(
                "shared-historical-wire",
                protocol::DisplayKind::ChildSession,
                &source,
                &json!({
                    "acpChildAssociation": 1,
                    "parentPath": root.session_path(),
                    "agentId": child_session_id,
                    "wireId": long_wire,
                    "padding": "p".repeat(8192),
                }),
                &budget,
            )
            .unwrap();
        root.frozen_event_sender_for_test()
            .unwrap()
            .send(SessionEvent::SubagentUpdated { snapshot })
            .unwrap();
        let (presentation, workspace) =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let event = receiver.recv().await.unwrap();
                    if matches!(&event, SessionEvent::SubagentUpdated { snapshot }
                        if snapshot.task_line.as_deref() == Some("shared-long-wire-marker"))
                    {
                        let token = receiver.last_write_token();
                        break (
                            receiver.processing_presentation(token).unwrap(),
                            receiver.processing_workspace(token).unwrap(),
                        );
                    }
                }
            })
            .await
            .unwrap();
        let entry = presentation.associations[0].clone();
        assert_eq!(entry.projection_id, long_wire);
        let projection = SubagentProjection::new(
            ProtocolFlavor::V1,
            true,
            false,
            gateway.peer(),
            budget.clone(),
        );
        projection.bind_journal(Arc::new(crate::projection::JournalQueue::new(
            budget.clone(),
        )));
        let mut cache =
            chat::ProjectionJournal::association_snapshot(&root.session_path(), &budget).unwrap();
        assert!(cache.is_some());
        let pressure = Arc::new(Mutex::new(None));
        let slot = pressure.clone();
        let ledger = budget.clone();
        let mut children = projection.children.lock().await;
        BEFORE_SHARED_WIRE_RESERVE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let state = ledger.snapshot();
                *slot.lock().unwrap() = Some(
                    ledger
                        .try_reserve_shared_bytes(state.max_bytes - state.bytes)
                        .unwrap(),
                );
            }));
        });
        protocol::with_content_workspace(Some(workspace.clone()), async {
            projection
                .merge_association_cached(&root, &mut children, entry.clone(), &mut cache)
                .await
        })
        .await
        .unwrap();
        assert!(
            cache.is_none(),
            "Shared wire must reclaim optional cache credit"
        );
        let stored = children.values().next().unwrap();
        assert!(
            matches!(&stored.association, ChildAssociation::Shared(a) if Arc::ptr_eq(a, &entry))
        );
        assert_eq!(stored.wire, long_wire);
        assert!(stored
            ._wire_extra
            .as_ref()
            .is_some_and(|hold| hold.bytes() > 0));
        drop(pressure.lock().unwrap().take());
        drop(children);
        projection.retire().await;
        drop((entry, presentation, workspace, receiver));
        root.shutdown_subagents().await.unwrap();
        root.shutdown().await.unwrap();
        root.shutdown_history().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shared_association_uses_prepaid_event_at_full_content_budget() {
        use crate::SessionFactory;
        let home = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let root_started = started.clone();
        let storage = chat::SessionStorageLayout {
            root: home.path().into(),
        };
        let factory = Arc::new(
            crate::ShellSessionFactory::new(storage.clone())
                .with_subagents()
                .with_route(shell::RouteSnapshot {
                    route_name: "local".into(),
                    model_id: "fixture".into(),
                    endpoint: sampler::EndpointUpdate {
                        base_url: "http://unused.invalid/v1".into(),
                        api_key: None,
                        api_backend: protocol::ApiBackend::ChatCompletions,
                        auth_scheme: protocol::AuthScheme::None,
                        headers: vec![],
                        header_values: Default::default(),
                        command_cwd: None,
                        query_params: vec![],
                        model: "fixture".into(),
                        context_window: 8192,
                        max_completion_tokens: 1024,
                        context_window_overridden: true,
                        max_completion_tokens_overridden: true,
                        model_discovery: false,
                        models_url: None,
                        models_inherit_request_config: false,
                        prompt_cache: Default::default(),
                        prompt_cache_overrides: Default::default(),
                        include_stream_options: false,
                        accepts_images: false,
                        parallel_tool_calls: None,
                        parallel_tool_calls_overridden: false,
                    },
                    reasoning: false,
                    startup_thinking: None,
                    thinking_map: Default::default(),
                    parallel_tool_calls: None,
                })
                .with_sampler_factory(move || {
                    sampler::scripted_handle(vec![sampler::ScriptedResponse::Gated {
                        started: started.clone(),
                        release: Arc::new(tokio::sync::Notify::new()),
                        events: vec![],
                    }])
                    .0
                }),
        );
        let gateway = crate::Gateway::new(
            factory.clone(),
            crate::AcpServerOptions {
                limits: crate::ServerLimits::default(),
                storage,
                workspace: crate::WorkspaceProfile {
                    namespace: "native".into(),
                    writable_roots: vec![],
                },
                shutdown: tokio_util::sync::CancellationToken::new(),
            },
        );
        *gateway.inner.capabilities.lock().unwrap() = json!({"subagents": {}});
        let bindings = gateway
            .inner
            .bindings_with_roots(home.path().into(), vec![])
            .unwrap();
        let start = gateway.inner.start_for(bindings.workspace.clone());
        let runtime = factory.create(start, bindings).await.unwrap();
        let root = runtime.handle;
        let mut receiver = root.subscribe().unwrap();
        let prompt = root.submit_prompt("parent checkpoint".into()).unwrap();
        prompt.accepted.await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), root_started.notified())
            .await
            .unwrap();
        let control = root.subagent_control().unwrap();
        let spawned = control
            .spawn_agent(
                "worker",
                "prepaid association".into(),
                None,
                Some(tools::ForkTurns::None),
                None,
                None,
                None,
                "call-prepaid-shared",
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap();
        let child_session_id = control
            .snapshots()
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.canonical_path == spawned.task_name)
            .unwrap()
            .session_id;
        // Use a real manager-prepared source, retaining its actual receipt. No
        // receipt is confirmed by this association-only consumer.
        let (start_event, presentation, workspace) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            async {
                loop {
                    let event = receiver.recv().await.unwrap();
                    if matches!(&event, SessionEvent::SubagentTranscript { agent_id, event, .. }
                        if agent_id == &child_session_id && matches!(event.as_ref(), SessionEvent::PromptStarted { .. }))
                    {
                        let token = receiver.last_write_token();
                        break (
                            event,
                            receiver.processing_presentation(token).unwrap(),
                            receiver.processing_workspace(token).unwrap(),
                        );
                    }
                }
            },
        )
        .await
        .unwrap();
        let snapshot = control
            .snapshots()
            .await
            .unwrap()
            .into_iter()
            .find(|snapshot| snapshot.session_id == child_session_id)
            .unwrap();
        root.frozen_event_sender_for_test()
            .unwrap()
            .send(SessionEvent::SubagentUpdated { snapshot })
            .unwrap();
        let (replacement_presentation, replacement_workspace) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            async {
                loop {
                    let event = receiver.recv().await.unwrap();
                    if matches!(&event, SessionEvent::SubagentUpdated { snapshot } if snapshot.session_id == child_session_id) {
                        let token = receiver.last_write_token();
                        break (
                            receiver.processing_presentation(token).unwrap(),
                            receiver.processing_workspace(token).unwrap(),
                        );
                    }
                }
            },
        )
        .await
        .unwrap();
        let budget = gateway.inner.content.clone();
        let projection = SubagentProjection::new(
            ProtocolFlavor::V1,
            true,
            false,
            gateway.peer(),
            budget.clone(),
        );
        projection.bind_journal(Arc::new(crate::projection::JournalQueue::new(
            budget.clone(),
        )));
        let entry = presentation.associations[0].clone();
        let replacement = replacement_presentation.associations[0].clone();
        assert!(!Arc::ptr_eq(&entry, &replacement));
        assert_eq!(entry.storage_bytes(budget.snapshot().max_bytes), 0);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(state.max_items - state.items, state.max_bytes - state.bytes)
            .unwrap();
        let full = budget.snapshot();
        assert_eq!(full.bytes, full.max_bytes);
        assert_eq!(full.items, full.max_items);
        let mut children = projection.children.lock().await;
        assert!(
            protocol::with_content_workspace(Some(workspace.clone()), async {
                projection
                    .merge_presentation(&root, &mut children, &presentation)
                    .await
            })
            .await
            .is_err(),
            "ordinary child sources prepay bytes but still acquire the existing child item"
        );
        assert!(children.is_empty());
        assert_eq!(budget.snapshot(), full);
        drop(pressure);
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        let full = budget.snapshot();
        assert_eq!(full.bytes, full.max_bytes);
        protocol::with_content_workspace(Some(workspace.clone()), async {
            projection
                .merge_presentation(&root, &mut children, &presentation)
                .await
        })
        .await
        .expect("the actual source already paid its Shared association storage");
        let key = association_key(&entry.association.parent_history_path, &child_session_id);
        let stored = &children[&key];
        assert!(
            matches!(&stored.association, ChildAssociation::Shared(a) if Arc::ptr_eq(a, &entry))
        );
        let shared_bytes = stored._reservation.bytes();
        let owned_bytes = expected_association_bytes(&root, &entry.association);
        assert_eq!(
            owned_bytes - shared_bytes,
            chat::projection_allocation_bound(&entry.association, 8 * 1024 * 1024)
                + entry.association.snapshot.projection_bytes(false)
                + std::mem::size_of::<tools::SubagentAssociation>(),
            "Shared must not acquire an owned projection or Box payload charge"
        );
        assert_eq!(budget.snapshot().bytes, full.bytes);
        assert_eq!(budget.snapshot().items, full.items + 1);
        let full = budget.snapshot();
        let item_pressure = budget.try_reserve(full.max_items - full.items, 0).unwrap();
        let items_full = budget.snapshot();
        assert!(
            protocol::with_content_workspace(Some(replacement_workspace.clone()), async {
                projection
                    .merge_association(&root, &mut children, replacement.clone())
                    .await
            })
            .await
            .is_err()
        );
        assert!(
            matches!(&children[&key].association, ChildAssociation::Shared(a) if Arc::ptr_eq(a, &entry))
        );
        assert_eq!(children[&key]._reservation.bytes(), shared_bytes);
        assert_eq!(budget.snapshot(), items_full);
        drop(item_pressure);
        // Replacing the same identity at full quota needs the new source's
        // workspace, not the old child's still-live reservation.
        assert!(projection
            .merge_association(&root, &mut children, entry.clone())
            .await
            .is_err());
        assert!(
            matches!(&children[&key].association, ChildAssociation::Shared(a) if Arc::ptr_eq(a, &entry))
        );
        assert_eq!(budget.snapshot(), full);
        drop(pressure);
        let owned = entry.association.clone();
        projection
            .merge_association(&root, &mut children, owned)
            .await
            .unwrap();
        assert!(matches!(
            children[&key].association,
            ChildAssociation::Owned(_)
        ));
        projection
            .merge_association(&root, &mut children, replacement.clone())
            .await
            .unwrap();
        assert!(
            matches!(&children[&key].association, ChildAssociation::Shared(a) if Arc::ptr_eq(a, &replacement))
        );
        drop(children);
        let original_witness = Arc::downgrade(&entry);
        let witness = Arc::downgrade(&replacement);
        drop((
            entry,
            presentation,
            workspace,
            replacement,
            replacement_presentation,
            replacement_workspace,
            start_event,
            receiver,
        ));
        root.shutdown_subagents().await.unwrap();
        root.shutdown().await.unwrap();
        root.shutdown_history().await.unwrap();
        drop((control, root, runtime.journal, factory));
        assert!(
            original_witness.upgrade().is_none(),
            "successful replacement releases the previous shared owner after its sources retire"
        );
        assert!(
            witness.upgrade().is_some(),
            "the stored child retains the prepaid association after source retirement"
        );
        let held = budget.snapshot().bytes;
        assert!(held >= shared_bytes);
        projection.retire().await;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while witness.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("child and actual manager owners must finish retirement");
        assert!(budget.snapshot().bytes < held);
    }

    #[tokio::test]
    async fn bg_contract_flattened_completion_keeps_answer_and_idle_nested_reports() {
        let budget = protocol::ContentBudget::new(100, 8 * 1024 * 1024);
        let (_home, root, mut projection) = association_fixture(budget);
        projection.native = false;
        let mut children = HashMap::new();
        projection
            .merge_association(&root, &mut children, owned_association(&root))
            .await
            .unwrap();
        let child = children.values_mut().next().unwrap();
        let report = protocol::BackgroundTaskReport {
            owner_agent_path: "/root/child".into(),
            reason: Some(protocol::BackgroundReportReason::MissingReport),
            ..Default::default()
        };
        let end = SessionEvent::TurnEnded {
            prompt_id: "turn".into(),
            outcome: shell::TurnOutcome::Completed {
                final_text: "real answer".into(),
            },
            report: Some(Arc::new(report.clone())),
        };
        let turn = Some("turn".to_string());
        let cwd = root.cwd();
        let text = SessionEvent::TextDelta {
            text: "real answer".into(),
        };
        projection
            .translate_child(&cwd, child, &turn, &text)
            .unwrap();
        let (updates, _) = projection
            .translate_child(&cwd, child, &turn, &end)
            .unwrap();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0]["sessionUpdate"], "agent_message_chunk");
        assert!(updates[0].to_string().contains("missing_report"));
        assert_eq!(updates[1]["status"], "completed");
        assert!(updates[1].get("content").is_none());
        assert_eq!(child.text, "real answer");

        let mail = SessionEvent::AgentMessageReceived {
            message_id: "turn-result:child:turn".into(),
            sender_path: report.owner_agent_path.clone(),
            body: String::new(),
            truncated: false,
            is_result: true,
            background_tasks: Some(report),
        };
        assert!(projection
            .send_report_once(&end, Some("child"), || Err(failure()))
            .is_err());
        let ticket = WriteTicket { id: 1 };
        assert_eq!(
            projection
                .send_report_once(&mail, None, || Ok(ticket))
                .unwrap(),
            Some(ticket)
        );
        assert_eq!(
            projection
                .send_report_once(&end, Some("child"), || panic!("duplicate"))
                .unwrap(),
            None
        );

        let mut cursor = SourceCursor::default();
        let mut owner = source("parent", 1);
        assert!(cursor.accept("child", &owner, 7, &start("parent")));
        cursor.closed = true;
        assert!(cursor.accept("child", &owner, 7, &mail));
        assert!(!cursor.can_accept("child", &owner, 6, &mail));
        assert!(!cursor.can_accept("child", &owner, 7, &text));
        owner.owner.turn_id = None;
        assert!(cursor.accept("child", &owner, 7, &mail));
        assert!(!cursor.can_accept("other", &owner, 7, &mail));
        assert!(cursor.closed);
        for (flavor, native, kind) in [
            (ProtocolFlavor::V1, false, "agent_message_chunk"),
            (ProtocolFlavor::V2, true, "notice"),
        ] {
            projection.flavor = flavor;
            projection.native = native;
            let (updates, _) = projection
                .translate_child(&cwd, child, &None, &mail)
                .unwrap();
            assert_eq!(updates.len(), 1);
            assert_eq!(updates[0]["sessionUpdate"], kind);
            assert!(updates[0].to_string().contains("missing_report"));
        }
    }

    #[test]
    fn bg_contract_root_quarantine_notice_reaches_both_acp_versions() {
        let text = "/root/worker quarantined 1 background task of unknown origin. \
                    Quarantined tasks may still be running and are excluded from verification for this turn. \
                    Check /tasks for details.";
        let notice = SessionEvent::Notice { text: text.into() };
        let v1 = V1Events::default()
            .translate(std::path::Path::new("/workspace"), &notice)
            .unwrap();
        let v2 = V2Events::default().translate(&notice).unwrap();
        for wire in [
            serde_json::to_string(&v1).unwrap(),
            serde_json::to_string(&v2).unwrap(),
        ] {
            assert_eq!(wire.matches(text).count(), 1, "{wire}");
        }
    }

    #[test]
    fn bg_contract_acp_reports_are_standalone_bounded_updates_before_idle() {
        let report: protocol::BackgroundTaskReport = serde_json::from_value(json!({
            "owner_agent_path": "/root/build",
            "reason": "reminder_limit",
            "unresolved": [{"task_id":"b-check", "status":"running",
                "command_summary":"cargo test --token SECRET"}],
            "detached_running": [{"task_id":"b-service", "status":"running"}],
            "detached_finished": [{"task_id":"b-done", "status":"failed",
                "exit_code":7, "cleanup_unconfirmed":true, "output_drain_incomplete":true},
                {"task_id":"\"\\中文".repeat(2048), "status":"completed", "exit_code":0}]
        }))
        .unwrap();
        let mut v1 = V1Events::default();
        let mut v2 = V2Events::default();
        let cwd = std::path::Path::new("/workspace");
        let _ = v2.translate(&start("turn")).unwrap();
        let mut message = SessionEvent::AgentMessageReceived {
            message_id: "msg".into(),
            sender_path: report.owner_agent_path.clone(),
            body: "UNTRUSTED BODY".into(),
            truncated: false,
            is_result: false,
            background_tasks: Some(report.clone()),
        };
        assert!(v1.translate(cwd, &message).unwrap().is_empty());
        assert!(v2.translate(&message).unwrap().is_empty());
        if let SessionEvent::AgentMessageReceived { is_result, .. } = &mut message {
            *is_result = true;
        }
        let end = SessionEvent::TurnEnded {
            prompt_id: "turn".into(),
            outcome: shell::TurnOutcome::Empty,
            report: Some(Arc::new(report)),
        };
        for event in [message, end] {
            let one = serde_json::to_value(v1.translate(cwd, &event).unwrap()).unwrap();
            let two = serde_json::to_value(v2.translate(&event).unwrap()).unwrap();
            assert_eq!(one.as_array().unwrap().len(), 1);
            assert_eq!(one[0]["sessionUpdate"], "agent_message_chunk");
            assert_ne!(one[0]["messageId"], "agent");
            assert_eq!(two[0]["sessionUpdate"], "notice");
            if matches!(event, SessionEvent::TurnEnded { .. }) {
                assert_eq!(two.as_array().unwrap().len(), 2);
                assert_eq!(two[1]["state"], "idle");
            } else {
                assert_eq!(two.as_array().unwrap().len(), 1);
            }
            for updates in [one, two] {
                let rendered = updates.to_string();
                for field in [
                    "/root/build",
                    "reminder_limit",
                    "b-check",
                    "cargo test",
                    "b-service",
                    "b-done",
                    "exit 7",
                    "cleanup unconfirmed",
                    "output drain incomplete",
                ] {
                    assert_eq!(rendered.matches(field).count(), 1, "{field}");
                }
                assert!(!rendered.contains("SECRET") && !rendered.contains("UNTRUSTED BODY"));
                let rows = updates.as_array().unwrap();
                let owned: usize = rows
                    .iter()
                    .map(|u| chat::projection_value_bound(u, usize::MAX))
                    .sum();
                let wire: usize = rows
                    .iter()
                    .map(|u| chat::projection_wire_bound(u, usize::MAX))
                    .sum();
                assert!(event_allocation_bound(&event, usize::MAX) >= owned);
                assert!(event_wire_bound(&event, usize::MAX) >= wire);
            }
            assert_eq!(event_allocation_bound(&event, 128), usize::MAX);
            assert_eq!(event_wire_bound(&event, 128), usize::MAX);
        }
    }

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
            shell::CacheUsageSnapshot::default().event(u64::MAX),
            SessionEvent::ModelWindows {
                context_window: u64::MAX,
                context_window_known: true,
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
                report: None,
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
            let one = v1
                .translate(std::path::Path::new("/workspace"), &event)
                .unwrap();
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
                    report: None,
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
                report: None,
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
