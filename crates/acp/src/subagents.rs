//! Child sessions share the root's one receiver and ordered writer, never its turn lease.
use crate::events::{V1Events, V2Events};
use crate::gateway::ClientPeer;
use crate::{AcpResult, ProtocolError, ProtocolFlavor, WriteTicket};
use agent_client_protocol::schema::{v1, v2};
use serde_json::{json, Value};
use shell::{SessionEvent, SessionHandle};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

#[derive(Default)]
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
    /// Body updates of the in-flight envelope that already have a ticket.
    body_sent: usize,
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
        self.children.lock().await.clear();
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
                && p["parentPath"]
                    == serde_json::to_value(&a.parent_history_path).map_err(|_| failure())?
                && p["agentId"] == a.agent_id
            {
                if let Some(id) = p["wireId"].as_str() {
                    return Ok(id.into());
                }
            }
        }
        let source = protocol::DisplaySource {
            owner: crate::factory::execution_owner(root.session_id()),
            history_epoch: 0,
        };
        let key = serde_json::to_string(&(&a.parent_history_path, a.agent_id.as_str()))
            .map_err(|_| failure())?;
        let id = journal
            .legacy_id(&key, protocol::DisplayKind::ChildSession, source.clone())
            .map_err(|_| failure())?;
        let wire = format!("child-{}-{id}", root.session_id());
        let parent_path = &a.parent_history_path;
        journal.append_public(protocol::DisplayKind::ChildSession,source,json!({"acpChildAssociation":1,"parentPath":parent_path,"parentNative":a.parent_native_id,"agentId":a.agent_id,"historyPath":a.history_path,"nativeId":a.native_id,"wireId":wire})).map_err(|_|failure())?;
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

            let key = association_key(&a.parent_history_path, &a.agent_id);
            if let Some(child) = children.get_mut(&key) {
                let hold = self
                    .budget
                    .try_reserve(
                        1,
                        chat::projection_allocation_bound(&a, self.budget.snapshot().max_bytes),
                    )
                    .map_err(|_| failure())?;
                child.association = a;
                child._reservation = hold;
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
            let reservation = self
                .budget
                .try_reserve(
                    1,
                    chat::projection_allocation_bound(&a, self.budget.snapshot().max_bytes),
                )
                .map_err(|_| failure())?;
            let mut v2 = V2Events::default();
            v2.set_cwd(root.cwd());
            children.insert(
                key,
                Child {
                    association: a,
                    wire,
                    parent_wire,
                    _reservation: reservation,
                    text_reservations: vec![],
                    turn: None,
                    source: SourceCursor::default(),
                    v1: V1Events::default(),
                    v2,
                    text: String::new(),
                    announced: false,
                    body_sent: 0,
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
        let ticket = self.peer.notify(
            "session/update",
            json!({"sessionId":session,"update":update.clone()}),
        )?;
        self.pending
            .lock()
            .expect("child writes")
            .push(ticket.clone());
        // Notify already published this update. Persist afterward so a rejected
        // notify leaves nothing for a retry to append again.
        let payload = json!({"acpChild":1,"flavor":self.flavor.version(),"sessionId":session,"childSessionId":child.wire,"update":update});
        if let Some(queue) = self.journal.lock().expect("child journal").clone() {
            queue.remember_child(&root.session_path(), payload);
        }
        Ok(ticket)
    }
    fn announce(&self, root: &SessionHandle, child: &mut Child) -> AcpResult<Vec<WriteTicket>> {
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
    pub(crate) async fn event(&self, event: &SessionEvent) -> AcpResult<Option<Vec<WriteTicket>>> {
        if !matches!(
            event,
            SessionEvent::SubagentUpdated { .. } | SessionEvent::SubagentTranscript { .. }
        ) {
            return Ok(None);
        }
        let root = self.root()?;
        let mut children = self.children.lock().await;
        self.refresh(&root, &mut children).await?;
        let mut parent_path = root.session_path();
        let mut envelope = event;
        let mut ancestors = Vec::new();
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
                        ancestors.push(key);
                        envelope = inner;
                    } else {
                        break (key, Some(inner.as_ref()), None);
                    }
                }
                _ => return Ok(Some(vec![])),
            }
        };
        let mut parent_tickets = Vec::new();
        for key in ancestors {
            if let Some(parent) = children.get_mut(&key) {
                if !parent.announced {
                    parent_tickets.extend(self.announce(&root, parent)?);
                }
            }
        }
        let Some(child) = children.get_mut(&key) else {
            return Ok(Some(parent_tickets));
        };
        if let SessionEvent::SubagentTranscript {
            source: Some(source),
            generation,
            event,
            ..
        } = envelope
        {
            if !child.source.accept(
                child.association.native_id.as_deref().unwrap_or(""),
                source,
                *generation,
                event,
            ) {
                return Ok(Some(parent_tickets));
            }
        }
        let mut tickets = parent_tickets;
        if !child.announced || snapshot.is_some() {
            tickets.extend(self.announce(&root, child)?);
        }
        let Some(event) = inner else {
            return Ok(Some(tickets));
        };
        if let SessionEvent::PromptStarted { prompt_id, .. } = event {
            child.turn = Some(prompt_id.clone());
            let a = &child.association;
            let source = child.source.source.as_ref().ok_or_else(failure)?;
            chat::ProjectionJournal::open(&root.session_path()).and_then(|journal|journal.append_public(protocol::DisplayKind::ChildSession,protocol::DisplaySource{owner:crate::factory::execution_owner(root.session_id()),history_epoch:0},json!({"acpChildAssociation":1,"parentPath":a.parent_history_path,"parentNative":a.parent_native_id,"agentId":a.agent_id,"historyPath":a.history_path,"nativeId":a.native_id,"executorId":source.owner.executor_id,"turnId":source.owner.turn_id,"historyEpoch":source.history_epoch,"generation":child.source.generation,"wireId":child.wire}))).map_err(|_|failure())?;
        }
        if child.turn.is_none() && !matches!(event, SessionEvent::DisplayStarted { .. }) {
            return Ok(Some(tickets));
        }
        if let SessionEvent::TurnEnded { prompt_id, .. } = event {
            if child.turn.as_deref() != Some(prompt_id) {
                return Ok(Some(tickets));
            }
        }
        if self.native {
            let updates: Vec<Value> = match event {
                SessionEvent::PromptStarted {
                    prompt_id, text, ..
                } => vec![
                    json!({"sessionUpdate":"session_message","messageId":format!("{}-{prompt_id}-input",child.wire),"senderSessionId":child.parent_wire,"recipientSessionId":child.wire,"content":[{"type":"text","text":text}]}),
                ],
                SessionEvent::TextDelta { text } => vec![
                    json!({"sessionUpdate":"session_message_chunk","messageId":format!("{}-{}-output",child.wire,child.turn.as_deref().unwrap_or("")),"senderSessionId":child.wire,"recipientSessionId":child.parent_wire,"content":{"type":"text","text":text}}),
                ],
                _ => match self.flavor {
                    ProtocolFlavor::V1 => child
                        .v1
                        .translate(event)?
                        .into_iter()
                        .map(serde_json::to_value)
                        .collect::<Result<_, _>>()
                        .map_err(|_| failure())?,
                    ProtocolFlavor::V2 => child
                        .v2
                        .translate(event)?
                        .into_iter()
                        .map(serde_json::to_value)
                        .collect::<Result<_, _>>()
                        .map_err(|_| failure())?,
                },
            };
            let sent = child.body_sent;
            for (index, update) in updates.into_iter().enumerate().skip(sent) {
                tickets.push(self.send(&root, &child.wire, child, update)?);
                child.body_sent = index + 1;
            }
            child.body_sent = 0;
        } else {
            match event {
                SessionEvent::TextDelta { text } | SessionEvent::ReasoningDelta { text } => {
                    if child.body_sent == 0 {
                        let mut rendered = child.text.clone();
                        rendered.push_str(text);
                        tickets.push(self.send(&root,&root.session_id(),child,json!({"sessionUpdate":"tool_call_update","toolCallId":child.wire,"status":"in_progress","content":[{"type":"content","content":{"type":"text","text":rendered}}]}))?);
                        child.text_reservations.push(
                            self.budget
                                .try_reserve(0, text.len().saturating_mul(2))
                                .map_err(|_| failure())?,
                        );
                        child.text = rendered;
                        child.body_sent = 1;
                    }
                    child.body_sent = 0;
                }
                SessionEvent::TurnEnded { outcome, .. } => {
                    if child.body_sent == 0 {
                        tickets.push(self.send(&root,&root.session_id(),child,json!({"sessionUpdate":"tool_call_update","toolCallId":child.wire,"status":if matches!(outcome,shell::TurnOutcome::Completed{..}){"completed"}else{"failed"}}))?);
                    }
                    child.body_sent = 0;
                }
                _ => {
                    let mut index = 0usize;
                    for update in child.v1.translate(event)? {
                        let update = serde_json::to_value(update).map_err(|_| failure())?;
                        if update["sessionUpdate"]
                            .as_str()
                            .is_some_and(|k| k.starts_with("tool_call"))
                        {
                            if index >= child.body_sent {
                                tickets.push(self.send(
                                    &root,
                                    &root.session_id(),
                                    child,
                                    update,
                                )?);
                                child.body_sent = index + 1;
                            }
                            index += 1;
                        }
                    }
                    child.body_sent = 0;
                }
            }
        }
        if matches!(event, SessionEvent::TurnEnded { .. }) {
            child.turn = None;
        }
        Ok(Some(tickets))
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
