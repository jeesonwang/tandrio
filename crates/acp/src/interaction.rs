//! ACP elicitation. One object serves tools and MCP. It never fetches URLs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mcp::{
    McpElicitation, McpElicitationReply, McpElicitationScope, McpInteractionError,
    McpInteractionHandler, McpSource,
};
use protocol::{ContentBudget, ContentReservation, ExecutionOwner};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tools::implementations::ask_user::question_may_request_secret;
use tools::interaction::{
    format_questions_fallback, schema_is_secret, with_pattern_scope, FormSchema, InteractionError,
    InteractionHandle, InteractionNotifier, QuestionAnswer, QuestionItem, Sensitivity, UserAnswer,
    UserQuestion,
};

use crate::gateway::ClientPeer;
use crate::resources::{turn_key, TurnKey};
use crate::session::SessionPermit;
use crate::transport::{ClientMethod, ConnectionId, ResourceOwner};

/// An explicitly configured, HTTPS-only entry for an out-of-band login flow.
/// Consent to open it does not itself authenticate the connection.
#[derive(Clone, PartialEq, Eq)]
pub struct SecureEntryUrl(Arc<str>);

impl SecureEntryUrl {
    pub fn parse(value: &str) -> crate::AcpResult<Self> {
        let authority = value
            .strip_prefix("https://")
            .and_then(|rest| rest.split(['/', '?', '#']).next());
        if value.len() > 8192
            || value
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace())
            || authority.is_none_or(|part| part.is_empty() || part.contains('@'))
            || sampler::validate_http_url(value).is_err()
        {
            return Err(crate::ProtocolError::invalid_params(
                "invalid secure entry URL",
            ));
        }
        Ok(Self(Arc::from(value)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecureEntryUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecureEntryUrl([redacted])")
    }
}
static NEXT_ELICITATION: AtomicU64 = AtomicU64::new(1);

// Each node owns its id and reservation, so removing a slot cannot refund
// storage still retained in a Vec's spare capacity or in another snapshot.
struct UrlSlot {
    token: u64,
    id: String,
    consented: bool,
    mcp_owner: Option<McpUrlOwner>,
    next: Option<Box<UrlSlot>>,
    _storage: ContentReservation,
}

struct McpUrlOwner {
    source: McpSource,
    scope: McpElicitationScope,
    server_id: String,
}

#[derive(Default)]
struct UrlSlots {
    first: Option<Box<UrlSlot>>,
    len: usize,
}

impl UrlSlots {
    fn find(&self, id: &str) -> Option<&UrlSlot> {
        let mut current = self.first.as_deref();
        while let Some(slot) = current {
            if slot.id == id {
                return Some(slot);
            }
            current = slot.next.as_deref();
        }
        None
    }

    fn find_mcp(
        &self,
        source: &McpSource,
        scope: McpElicitationScope,
        id: &str,
    ) -> Option<&UrlSlot> {
        let mut current = self.first.as_deref();
        while let Some(slot) = current {
            if slot.mcp_owner.as_ref().is_some_and(|owner| {
                owner.source == *source && owner.scope == scope && owner.server_id == id
            }) {
                return Some(slot);
            }
            current = slot.next.as_deref();
        }
        None
    }

    fn find_mut(&mut self, token: u64) -> Option<&mut UrlSlot> {
        let mut current = self.first.as_deref_mut();
        while let Some(slot) = current {
            if slot.token == token {
                return Some(slot);
            }
            current = slot.next.as_deref_mut();
        }
        None
    }

    fn remove_connection(&mut self, source: &McpSource, connection: u64) {
        let mut link = &mut self.first;
        while link.is_some() {
            let matches = link.as_ref().is_some_and(|slot| {
                slot.mcp_owner.as_ref().is_some_and(|owner| {
                    owner.source == *source && owner.scope.connection == connection
                })
            });
            if matches {
                let mut removed = link.take().expect("matched slot");
                *link = removed.next.take();
                self.len -= 1;
            } else {
                link = &mut link.as_mut().expect("checked slot").next;
            }
        }
    }

    fn remove(&mut self, token: u64) {
        let mut link = &mut self.first;
        while link.is_some() {
            if link.as_ref().is_some_and(|slot| slot.token == token) {
                let mut removed = link.take().expect("matched slot");
                *link = removed.next.take();
                self.len -= 1;
                return;
            }
            link = &mut link.as_mut().expect("checked slot").next;
        }
    }
}

impl Drop for UrlSlots {
    fn drop(&mut self) {
        while let Some(mut slot) = self.first.take() {
            self.first = slot.next.take();
        }
    }
}

// A dropped request must retire its own unconsented slot even when its future
// is cancelled between dispatch and the client's answer.
struct PendingUrlSlot<'a> {
    slots: &'a Mutex<UrlSlots>,
    token: u64,
    pending: bool,
}
impl Drop for PendingUrlSlot<'_> {
    fn drop(&mut self) {
        if self.pending {
            self.slots
                .lock()
                .expect("url elicitation")
                .remove(self.token);
        }
    }
}

struct BoundTurn {
    generation: u64,
    cancel: CancellationToken,
}

struct ActiveInteraction<'a> {
    owner: &'a AcpInteraction,
    key: String,
    notifier: Option<Arc<dyn InteractionNotifier>>,
}
impl Drop for ActiveInteraction<'_> {
    fn drop(&mut self) {
        self.owner.close_key(&self.key, self.notifier.take());
    }
}

pub(crate) struct AcpInteraction {
    permit: Arc<SessionPermit>,
    peer: ClientPeer,
    connection: ConnectionId,
    capabilities: Value,
    secure_entry_url: Option<SecureEntryUrl>,
    shutdown: CancellationToken,
    notifier: Mutex<Option<Arc<dyn InteractionNotifier>>>,
    turns: Mutex<HashMap<TurnKey, BoundTurn>>,
    urls: Mutex<UrlSlots>,
    url_limit: usize,
    budget: Arc<ContentBudget>,
}

impl AcpInteraction {
    pub(crate) fn new(
        permit: Arc<SessionPermit>,
        peer: ClientPeer,
        connection: ConnectionId,
        capabilities: Value,
        secure_entry_url: Option<SecureEntryUrl>,
        shutdown: CancellationToken,
        budget: Arc<ContentBudget>,
    ) -> Self {
        let url_limit = peer.permissions_per_session();
        Self {
            permit,
            peer,
            connection,
            capabilities,
            secure_entry_url,
            shutdown,
            notifier: Mutex::new(None),
            turns: Mutex::new(HashMap::new()),
            urls: Mutex::new(UrlSlots::default()),
            url_limit,
            budget,
        }
    }

    fn form_capable(&self) -> bool {
        mode_present(&self.capabilities, "form")
    }

    fn url_capable(&self) -> bool {
        mode_present(&self.capabilities, "url")
    }

    fn session_id(&self) -> String {
        self.permit.id()
    }

    fn snapshot_turns(&self) -> Vec<(TurnKey, u64)> {
        self.turns
            .lock()
            .expect("interaction turns")
            .iter()
            .map(|(key, turn)| (key.clone(), turn.generation))
            .collect()
    }

    fn turns_live(&self, snapshot: &[(TurnKey, u64)]) -> bool {
        if snapshot.is_empty() {
            return true;
        }
        let turns = self.turns.lock().expect("interaction turns");
        snapshot.iter().all(|(key, generation)| {
            turns
                .get(key)
                .is_some_and(|turn| turn.generation == *generation && !turn.cancel.is_cancelled())
        })
    }

    fn fresh_id(&self) -> String {
        format!(
            "elicit-{}-{}",
            self.connection.raw(),
            NEXT_ELICITATION.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn open_key(&self) -> (String, Option<Arc<dyn InteractionNotifier>>) {
        let key = format!("elicitation:{}", self.fresh_id());
        let notifier = self.notifier.lock().expect("interaction notifier").clone();
        if let Some(notifier) = &notifier {
            notifier.opened(&key);
        }
        (key, notifier)
    }

    fn close_key(&self, key: &str, notifier: Option<Arc<dyn InteractionNotifier>>) {
        if let Some(notifier) = notifier {
            notifier.closed(key);
        }
    }

    fn active_interaction(&self) -> ActiveInteraction<'_> {
        let (key, notifier) = self.open_key();
        ActiveInteraction {
            owner: self,
            key,
            notifier,
        }
    }

    async fn request(
        &self,
        params: Value,
        cancel: CancellationToken,
    ) -> Result<Value, InteractionError> {
        let session_id = self.session_id();
        if session_id.is_empty() {
            return Err(InteractionError::Failed);
        }
        let owner = ResourceOwner::new(self.connection, session_id);
        // The reverse-RPC lease cancels its token on drop. That must not cancel the turn.
        let rpc_cancel = cancel.child_token();
        let pending = self.peer.request(
            ClientMethod::CreateElicitation,
            params,
            owner,
            rpc_cancel.clone(),
        );
        tokio::pin!(pending);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                rpc_cancel.cancel();
                Err(InteractionError::Cancelled)
            }
            _ = self.shutdown.cancelled() => {
                rpc_cancel.cancel();
                Err(InteractionError::Cancelled)
            }
            result = &mut pending => result.map_err(|_| {
                if cancel.is_cancelled() || rpc_cancel.is_cancelled() || self.shutdown.is_cancelled() {
                    InteractionError::Cancelled
                } else {
                    InteractionError::Failed
                }
            }),
        }
    }

    async fn ask_form(
        &self,
        message: &str,
        schema: &FormSchema,
        cancel: CancellationToken,
    ) -> Result<UserAnswer, InteractionError> {
        if !self.form_capable() {
            return Ok(UserAnswer::NeedsFollowUp {
                message: message.to_string(),
            });
        }
        let snapshot = self.snapshot_turns();
        let active = self.active_interaction();
        let params = json!({
            "mode": "form",
            "message": message,
            "sessionId": self.session_id(),
            "requestedSchema": schema.as_json(),
        });
        let validate_cancel = cancel.clone();
        let result = self.request(params, cancel).await;
        drop(active);
        let value = result?;
        if !self.turns_live(&snapshot) || self.shutdown.is_cancelled() {
            return Err(InteractionError::Cancelled);
        }
        match action_of(&value) {
            "accept" => {
                let content = value.get("content").cloned().unwrap_or(Value::Null);
                let conn = format!("acp:{}", self.connection.raw());
                let budget = Arc::clone(&self.budget);
                let schema = schema.clone();
                tokio::task::spawn_blocking(move || {
                    with_pattern_scope(&conn, Some(budget), validate_cancel, || {
                        schema.validate(&content)
                    })
                    .map(|()| UserAnswer::Accept(content))
                })
                .await
                .map_err(|_| InteractionError::ExecutorUnavailable)?
            }
            "decline" => Ok(UserAnswer::Decline),
            "cancel" => Ok(UserAnswer::Cancel),
            _ => Err(InteractionError::InvalidAnswer),
        }
    }

    async fn ask_questions(
        &self,
        questions: &[QuestionItem],
        cancel: CancellationToken,
    ) -> Result<UserAnswer, InteractionError> {
        let fallback = format_questions_fallback(questions);
        if !self.form_capable() {
            return Ok(UserAnswer::NeedsFollowUp { message: fallback });
        }
        let mut collected: Vec<Option<QuestionAnswer>> = vec![None; questions.len()];
        let mut pending: Vec<usize> = (0..questions.len()).collect();
        for attempt in 0..2 {
            let pending_items: Vec<QuestionItem> =
                pending.iter().map(|&idx| questions[idx].clone()).collect();
            let mut projected = project_questions_to_form(&pending_items)?;
            if attempt > 0 {
                projected.message = format!(
                    "Please complete the remaining question(s):\n\n{}",
                    projected.message
                );
            }
            match self
                .ask_form(&projected.message, &projected.schema, cancel.clone())
                .await?
            {
                UserAnswer::Decline => return Ok(UserAnswer::Decline),
                UserAnswer::Cancel => return Ok(UserAnswer::Cancel),
                UserAnswer::NeedsFollowUp { .. } => {
                    return Ok(UserAnswer::NeedsFollowUp { message: fallback })
                }
                UserAnswer::Accept(content) => {
                    match decode_projected_answers(&pending_items, &projected.sentinels, &content)?
                    {
                        DecodedProjection::Complete(answers) => {
                            for (local_idx, answer) in answers.into_iter().enumerate() {
                                collected[pending[local_idx]] = Some(answer);
                            }
                            let final_answers: Vec<QuestionAnswer> = collected
                                .into_iter()
                                .map(|ans| ans.ok_or(InteractionError::InvalidAnswer))
                                .collect::<Result<Vec<_>, _>>()?;
                            let reply = UserAnswer::Questions(final_answers);
                            UserQuestion::Questions {
                                questions: questions.to_vec(),
                                sensitivity: Sensitivity::Ordinary,
                            }
                            .validate_answer(&reply)?;
                            return Ok(reply);
                        }
                        DecodedProjection::Incomplete { answered, missing } => {
                            for (local_idx, answer) in answered {
                                collected[pending[local_idx]] = Some(answer);
                            }
                            if attempt == 0 && !missing.is_empty() {
                                pending = missing.into_iter().map(|i| pending[i]).collect();
                                continue;
                            }
                            return Err(InteractionError::InvalidAnswer);
                        }
                    }
                }
                UserAnswer::Questions(_) | UserAnswer::UrlAccepted { .. } => {
                    return Err(InteractionError::InvalidAnswer);
                }
            }
        }
        Err(InteractionError::InvalidAnswer)
    }

    pub(crate) fn clear_urls(&self) {
        *self.urls.lock().expect("url elicitation") = UrlSlots::default();
    }

    async fn ask_url(
        &self,
        message: &str,
        url: String,
        elicitation_id: String,
        cancel: CancellationToken,
        mcp_owner: Option<McpUrlOwner>,
    ) -> Result<UserAnswer, InteractionError> {
        if !self.url_capable() {
            return Err(InteractionError::UnsupportedMode);
        }
        if url.is_empty() || elicitation_id.is_empty() {
            return Err(InteractionError::InvalidParams);
        }
        let token = NEXT_ELICITATION.fetch_add(1, Ordering::Relaxed);
        let revoked = {
            let authority = self.peer.interactions.lock();
            let revoked = authority.revocation.clone();
            self.permit
                .while_live(|| {
                    let mut slots = self.urls.lock().expect("url elicitation");
                    if slots.find(&elicitation_id).is_some() {
                        return Err(InteractionError::InvalidParams);
                    }
                    if slots.len >= self.url_limit {
                        return Err(InteractionError::BudgetExceeded);
                    }
                    let owner_bytes = mcp_owner.as_ref().map_or(0, |owner| {
                        owner
                            .source
                            .server
                            .capacity()
                            .saturating_add(owner.source.session_id.capacity())
                            .saturating_add(owner.server_id.capacity())
                    });
                    let bytes = std::mem::size_of::<UrlSlot>()
                        .saturating_add(elicitation_id.len())
                        .saturating_add(owner_bytes);
                    let storage = self
                        .budget
                        .try_reserve(1, bytes)
                        .map_err(|_| InteractionError::BudgetExceeded)?;
                    slots.first = Some(Box::new(UrlSlot {
                        token,
                        id: elicitation_id.clone(),
                        consented: false,
                        mcp_owner,
                        next: slots.first.take(),
                        _storage: storage,
                    }));
                    slots.len += 1;
                    Ok(())
                })
                .unwrap_or(Err(InteractionError::Cancelled))?;
            revoked
        };
        let mut slot = PendingUrlSlot {
            slots: &self.urls,
            token,
            pending: true,
        };
        let snapshot = self.snapshot_turns();
        let active = self.active_interaction();
        let params = json!({
            "mode": "url",
            "message": message,
            "sessionId": self.session_id(),
            "elicitationId": elicitation_id,
            "url": url,
        });
        let result = tokio::select! {
            biased;
            _ = revoked.cancelled() => Err(InteractionError::Cancelled),
            result = self.request(params, cancel) => result,
        };
        drop(active);
        let value = result?;
        if !self.turns_live(&snapshot) || self.shutdown.is_cancelled() {
            return Err(InteractionError::Cancelled);
        }
        match action_of(&value) {
            "accept" => {
                let _authority = self.peer.interactions.lock();
                if revoked.is_cancelled() {
                    return Err(InteractionError::Cancelled);
                }
                let accepted = self
                    .permit
                    .while_live(|| {
                        let mut slots = self.urls.lock().expect("url elicitation");
                        if let Some(entry) = slots.find_mut(token) {
                            entry.consented = true;
                            true
                        } else {
                            false
                        }
                    })
                    .unwrap_or(false);
                if !accepted {
                    return Err(InteractionError::Cancelled);
                }
                slot.pending = false;
                Ok(UserAnswer::UrlAccepted { elicitation_id })
            }
            "decline" => Ok(UserAnswer::Decline),
            "cancel" => Ok(UserAnswer::Cancel),
            _ => Err(InteractionError::InvalidAnswer),
        }
    }
}

fn mode_present(capabilities: &Value, key: &str) -> bool {
    capabilities
        .get("elicitation")
        .and_then(|value| value.get(key))
        .is_some_and(|value| !value.is_null())
}

fn action_of(value: &Value) -> &str {
    value
        .get("action")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/action/action").and_then(Value::as_str))
        .unwrap_or("")
}

struct ProjectedQuestionForm {
    message: String,
    schema: FormSchema,
    sentinels: Vec<Option<String>>,
}

fn non_colliding_other_sentinel(item: &QuestionItem) -> String {
    let mut sentinel = "__other__".to_string();
    while item.options.iter().any(|opt| opt.label == sentinel) {
        sentinel.push('_');
    }
    sentinel
}

fn project_questions_to_form(
    questions: &[QuestionItem],
) -> Result<ProjectedQuestionForm, InteractionError> {
    let message = if questions.len() == 1 {
        questions[0].question.clone()
    } else {
        questions
            .iter()
            .enumerate()
            .map(|(i, q)| format!("{}. {}", i + 1, q.question))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    let mut sentinels = Vec::with_capacity(questions.len());
    for (i, q) in questions.iter().enumerate() {
        let key = format!("q{}", i + 1);
        let other_key = format!("q{}_other", i + 1);
        let mut choices: Vec<Value> = q
            .options
            .iter()
            .map(|opt| {
                json!({
                    "const": opt.label,
                    "title": opt.label,
                    "description": opt.description,
                })
            })
            .collect();
        if q.multi_select {
            sentinels.push(None);
            properties.insert(
                key,
                json!({
                    "type": "array",
                    "title": q.header,
                    "description": q.question,
                    "items": { "anyOf": choices },
                }),
            );
            properties.insert(
                other_key,
                json!({
                    "type": "string",
                    "title": format!("{} (Other)", q.header),
                    "description": "Optional custom answer",
                }),
            );
        } else {
            let sentinel = non_colliding_other_sentinel(q);
            choices.push(json!({
                "const": sentinel,
                "title": "Other",
                "description": "Type a custom answer below",
            }));
            sentinels.push(Some(sentinel));
            required.push(Value::String(key.clone()));
            properties.insert(
                key,
                json!({
                    "type": "string",
                    "title": q.header,
                    "description": q.question,
                    "oneOf": choices,
                }),
            );
            properties.insert(
                other_key,
                json!({
                    "type": "string",
                    "title": format!("{} (Other)", q.header),
                    "description": "Required if you selected Other; optional note otherwise",
                }),
            );
        }
    }
    let schema = FormSchema::new(json!({
        "type": "object",
        "properties": properties,
        "required": required,
    }))?;
    Ok(ProjectedQuestionForm {
        message,
        schema,
        sentinels,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum DecodedProjection {
    Complete(Vec<QuestionAnswer>),
    Incomplete {
        answered: Vec<(usize, QuestionAnswer)>,
        missing: Vec<usize>,
    },
}

fn decode_projected_answers(
    questions: &[QuestionItem],
    sentinels: &[Option<String>],
    content: &Value,
) -> Result<DecodedProjection, InteractionError> {
    let object = content.as_object().ok_or(InteractionError::InvalidAnswer)?;
    let mut answered = Vec::with_capacity(questions.len());
    let mut missing = Vec::new();
    for (i, sentinel) in sentinels.iter().enumerate() {
        let key = format!("q{}", i + 1);
        let other_key = format!("q{}_other", i + 1);
        let raw_other = match object.get(&other_key) {
            None => None,
            // Clients can submit an untouched optional text field as "".
            // The sentinel and final answer validation still require a choice.
            Some(Value::String(text)) => (!text.trim().is_empty()).then(|| text.trim().to_owned()),
            Some(_) => return Err(InteractionError::InvalidAnswer),
        };
        if let Some(sentinel) = sentinel {
            let choice = object
                .get(&key)
                .and_then(Value::as_str)
                .ok_or(InteractionError::InvalidAnswer)?;
            if choice == sentinel {
                let Some(text) = raw_other else {
                    missing.push(i);
                    continue;
                };
                answered.push((
                    i,
                    QuestionAnswer {
                        selected: Vec::new(),
                        other: Some(text),
                    },
                ));
            } else {
                answered.push((
                    i,
                    QuestionAnswer {
                        selected: vec![choice.to_string()],
                        other: raw_other,
                    },
                ));
            }
        } else {
            let selected = match object.get(&key) {
                None => Vec::new(),
                Some(Value::Array(items)) => items
                    .iter()
                    .map(|item| item.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
                    .ok_or(InteractionError::InvalidAnswer)?,
                Some(_) => return Err(InteractionError::InvalidAnswer),
            };
            if selected.is_empty() && raw_other.is_none() {
                missing.push(i);
                continue;
            }
            answered.push((
                i,
                QuestionAnswer {
                    selected,
                    other: raw_other,
                },
            ));
        }
    }
    if missing.is_empty() {
        Ok(DecodedProjection::Complete(
            answered.into_iter().map(|(_, a)| a).collect(),
        ))
    } else {
        Ok(DecodedProjection::Incomplete { answered, missing })
    }
}

fn contains_pattern(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.keys().any(|key| key == "pattern") || map.values().any(contains_pattern)
        }
        Value::Array(items) => items.iter().any(contains_pattern),
        _ => false,
    }
}

#[async_trait]
impl InteractionHandle for AcpInteraction {
    async fn ask(
        &self,
        question: UserQuestion,
        cancel: CancellationToken,
    ) -> Result<UserAnswer, InteractionError> {
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(InteractionError::Cancelled);
        }
        match question {
            UserQuestion::Questions {
                sensitivity: Sensitivity::Secret,
                ..
            } => {
                let entry = self
                    .secure_entry_url
                    .as_ref()
                    .filter(|_| self.url_capable())
                    .ok_or(InteractionError::SecureInteractionUnavailable)?;
                let elicitation_id = self.fresh_id();
                self.ask_url(
                    "Continue using the secure authentication page.",
                    entry.as_str().to_owned(),
                    elicitation_id,
                    cancel,
                    None,
                )
                .await
            }
            UserQuestion::Form {
                sensitivity: Sensitivity::Secret,
                message,
                ..
            }
            | UserQuestion::Url {
                sensitivity: Sensitivity::Secret,
                message,
                ..
            } => {
                let entry = self
                    .secure_entry_url
                    .as_ref()
                    .filter(|_| self.url_capable())
                    .ok_or(InteractionError::SecureInteractionUnavailable)?;
                let elicitation_id = self.fresh_id();
                self.ask_url(
                    &message,
                    entry.as_str().to_owned(),
                    elicitation_id,
                    cancel,
                    None,
                )
                .await
            }
            UserQuestion::Questions { questions, .. } => {
                self.ask_questions(&questions, cancel).await
            }
            UserQuestion::Form {
                message, schema, ..
            } => self.ask_form(&message, &schema, cancel).await,
            UserQuestion::Url {
                message,
                url,
                elicitation_id,
                ..
            } => {
                self.ask_url(&message, url, elicitation_id, cancel, None)
                    .await
            }
        }
    }

    fn bind_turn(&self, owner: &ExecutionOwner, generation: u64, cancel: &CancellationToken) {
        let Some(key) = turn_key(owner) else {
            return;
        };
        self.turns.lock().expect("interaction turns").insert(
            key,
            BoundTurn {
                generation,
                cancel: cancel.clone(),
            },
        );
    }

    fn clear_turn(&self, owner: &ExecutionOwner, generation: u64) {
        let Some(key) = turn_key(owner) else {
            return;
        };
        let mut turns = self.turns.lock().expect("interaction turns");
        if turns
            .get(&key)
            .is_some_and(|turn| turn.generation == generation)
        {
            turns.remove(&key);
            if turns.is_empty() {
                // No later request can borrow this finished turn. Requests
                // already open retain their own exact notifier until close.
                self.notifier.lock().expect("interaction notifier").take();
            }
        }
    }

    fn attach_notifier(&self, notifier: Arc<dyn InteractionNotifier>) {
        *self.notifier.lock().expect("interaction notifier") = Some(notifier);
    }

    fn has_consented_url(&self, elicitation_id: &str) -> bool {
        self.urls
            .lock()
            .expect("url elicitation")
            .find(elicitation_id)
            .is_some_and(|slot| slot.consented)
    }

    fn complete_url(&self, elicitation_id: &str) -> bool {
        let _authority = self.peer.interactions.lock();
        self.permit
            .while_live(|| {
                if self.shutdown.is_cancelled() {
                    return false;
                }
                let mut slots = self.urls.lock().expect("url elicitation");
                let Some(entry) = slots.find(elicitation_id).filter(|slot| slot.consented) else {
                    return false;
                };
                let token = entry.token;
                let id = entry.id.clone();
                if self
                    .peer
                    .notify("elicitation/complete", json!({"elicitationId": id}))
                    .is_err()
                {
                    return false;
                }
                slots.remove(token);
                true
            })
            .unwrap_or(false)
    }
}

impl AcpInteraction {
    async fn elicit_mcp(
        &self,
        source: McpSource,
        scope: Option<McpElicitationScope>,
        request: McpElicitation,
        cancel: CancellationToken,
    ) -> Result<McpElicitationReply, McpInteractionError> {
        if cancel.is_cancelled() {
            return Err(McpInteractionError::Cancelled);
        }
        let request_id = request.request_id().to_string();
        let decline = McpElicitationReply {
            request_id: request_id.clone(),
            action: "decline".into(),
            content: None,
        };
        match request {
            McpElicitation::Form {
                message,
                requested_schema,
                ..
            } => {
                if question_may_request_secret(&message)
                    || schema_is_secret(&requested_schema)
                    || contains_pattern(&requested_schema)
                {
                    return Err(McpInteractionError::Failed(
                        "unsupported elicitation schema".into(),
                    ));
                }
                if !self.form_capable() {
                    return Ok(decline);
                }
                let conn = format!("acp:{}", self.connection.raw());
                let budget = Some(Arc::clone(&self.budget));
                let schema_cancel = cancel.clone();
                let schema = tokio::task::spawn_blocking(move || {
                    with_pattern_scope(&conn, budget, schema_cancel, || {
                        FormSchema::new(requested_schema)
                    })
                })
                .await
                .map_err(|_| InteractionError::ExecutorUnavailable)
                .and_then(|res| res)
                .map_err(|err| {
                    McpInteractionError::Failed(
                        match err {
                            InteractionError::ExecutorUnavailable => "pattern executor unavailable",
                            InteractionError::BudgetExceeded => "interaction budget exceeded",
                            InteractionError::Cancelled => "interaction cancelled",
                            _ => "invalid elicitation schema",
                        }
                        .into(),
                    )
                })?;
                let answer = self
                    .ask(
                        UserQuestion::Form {
                            message,
                            schema,
                            sensitivity: Sensitivity::Ordinary,
                        },
                        cancel,
                    )
                    .await
                    .map_err(map_error)?;
                match answer {
                    UserAnswer::Accept(content) => Ok(McpElicitationReply {
                        request_id,
                        action: "accept".into(),
                        content: Some(content),
                    }),
                    UserAnswer::Decline
                    | UserAnswer::NeedsFollowUp { .. }
                    | UserAnswer::Questions(_)
                    | UserAnswer::UrlAccepted { .. } => Ok(decline),
                    UserAnswer::Cancel => Ok(McpElicitationReply {
                        request_id,
                        action: "cancel".into(),
                        content: None,
                    }),
                }
            }
            McpElicitation::Url {
                message,
                url,
                elicitation_id,
                ..
            } => {
                if !self.url_capable() || url.is_empty() || elicitation_id.is_empty() {
                    return Ok(decline);
                }
                let answer = if let Some(scope) = scope {
                    let owner = McpUrlOwner {
                        source,
                        scope,
                        server_id: elicitation_id,
                    };
                    self.ask_url(&message, url, self.fresh_id(), cancel, Some(owner))
                        .await
                } else {
                    self.ask_url(&message, url, elicitation_id, cancel, None)
                        .await
                }
                .map_err(map_error)?;
                match answer {
                    UserAnswer::UrlAccepted { .. } => Ok(McpElicitationReply {
                        request_id,
                        action: "accept".into(),
                        content: None,
                    }),
                    UserAnswer::Decline
                    | UserAnswer::NeedsFollowUp { .. }
                    | UserAnswer::Questions(_)
                    | UserAnswer::Accept(_) => Ok(decline),
                    UserAnswer::Cancel => Ok(McpElicitationReply {
                        request_id,
                        action: "cancel".into(),
                        content: None,
                    }),
                }
            }
        }
    }
}

#[async_trait]
impl McpInteractionHandler for AcpInteraction {
    async fn elicit(
        &self,
        source: McpSource,
        request: McpElicitation,
        cancel: CancellationToken,
    ) -> Result<McpElicitationReply, McpInteractionError> {
        self.elicit_mcp(source, None, request, cancel).await
    }

    async fn elicit_scoped(
        &self,
        source: McpSource,
        scope: McpElicitationScope,
        request: McpElicitation,
        cancel: CancellationToken,
    ) -> Result<McpElicitationReply, McpInteractionError> {
        self.elicit_mcp(source, Some(scope), request, cancel).await
    }

    fn connection_closed(&self, source: &McpSource, connection: u64) {
        self.urls
            .lock()
            .expect("url elicitation")
            .remove_connection(source, connection);
    }

    fn url_completed(&self, source: &McpSource, scope: McpElicitationScope, id: &str) -> bool {
        let _authority = self.peer.interactions.lock();
        self.permit
            .while_live(|| {
                if self.shutdown.is_cancelled() {
                    return false;
                }
                let mut slots = self.urls.lock().expect("url elicitation");
                let Some(slot) = slots
                    .find_mcp(source, scope, id)
                    .filter(|slot| slot.consented)
                else {
                    return false;
                };
                let token = slot.token;
                let acp_id = slot.id.clone();
                if self
                    .peer
                    .notify("elicitation/complete", json!({"elicitationId": acp_id}))
                    .is_err()
                {
                    return false;
                }
                slots.remove(token);
                true
            })
            .unwrap_or(false)
    }
}

fn map_error(error: InteractionError) -> McpInteractionError {
    match error {
        InteractionError::Cancelled => McpInteractionError::Cancelled,
        _ => McpInteractionError::Failed("interaction failed".into()),
    }
}

#[cfg(test)]
#[test]
fn optional_other_accepts_blank_fields_only_with_an_answer() {
    let questions: Vec<QuestionItem> = serde_json::from_value(json!([
        {"question":"Primary?","header":"Q1","options":[{"label":"A","description":"first"},{"label":"B","description":"second"}]},
        {"question":"More?","header":"Q2","multiSelect":true,"options":[{"label":"A","description":"first"},{"label":"B","description":"second"}]}
    ])).unwrap();
    let form = project_questions_to_form(&questions).unwrap();
    let decode = |body: Value| {
        form.schema.validate(&body).unwrap();
        decode_projected_answers(&questions, &form.sentinels, &body)
    };
    let answers = decode(json!({"q1":"A","q1_other":"","q2":["B"],"q2_other":"  "})).unwrap();
    assert_eq!(answers, decode(json!({"q1":"A","q2":["B"]})).unwrap());
    assert_eq!(
        decode(json!({"q1":"A","q1_other":"supplemental note","q2":["B"]})).unwrap(),
        DecodedProjection::Complete(vec![
            QuestionAnswer {
                selected: vec!["A".into()],
                other: Some("supplemental note".into()),
            },
            QuestionAnswer {
                selected: vec!["B".into()],
                other: None,
            },
        ])
    );
    assert_eq!(
        decode(json!({"q1":"__other__","q1_other":" ","q2":["B"]})).unwrap(),
        DecodedProjection::Incomplete {
            answered: vec![(
                1,
                QuestionAnswer {
                    selected: vec!["B".into()],
                    other: None,
                },
            )],
            missing: vec![0],
        }
    );
    assert_eq!(
        decode(json!({"q1":"A","q2":[],"q2_other":""})).unwrap(),
        DecodedProjection::Incomplete {
            answered: vec![(
                0,
                QuestionAnswer {
                    selected: vec!["A".into()],
                    other: None,
                },
            )],
            missing: vec![1],
        }
    );
}

#[cfg(test)]
mod secret_token_field_tests {
    use super::*;
    use std::time::Duration;

    struct RejectUnexpectedForm;
    impl InteractionNotifier for RejectUnexpectedForm {
        fn opened(&self, _: &str) {
            panic!("unexpected elicitation request");
        }
        fn closed(&self, _: &str) {}
    }

    fn schema(field: &str, field_type: &str) -> Value {
        json!({"type": "object", "properties": {(field): {"type": field_type}}})
    }

    async fn rejects_mcp_request(message: &str, requested_schema: Value) {
        let home = tempfile::tempdir().unwrap();
        let storage = crate::SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let shutdown = CancellationToken::new();
        let gateway = crate::Gateway::new(
            Arc::new(crate::ShellSessionFactory::new(storage.clone())),
            crate::AcpServerOptions {
                limits: crate::ServerLimits::default(),
                storage,
                workspace: crate::WorkspaceProfile {
                    namespace: "test".into(),
                    writable_roots: vec![],
                },
                shutdown: shutdown.clone(),
            },
        );
        let interaction = AcpInteraction::new(
            Arc::new(SessionPermit::default()),
            gateway.peer(),
            gateway.connection_id(),
            json!({"elicitation": {"form": {}}}),
            None,
            shutdown,
            ContentBudget::new(32, 64 * 1024),
        );
        interaction.attach_notifier(Arc::new(RejectUnexpectedForm));
        let request = McpElicitation::Form {
            request_id: "test".into(),
            message: message.into(),
            requested_schema,
        };
        let response = tokio::time::timeout(
            Duration::from_secs(1),
            interaction.elicit_mcp(
                McpSource {
                    server: "test".into(),
                    session_id: "test".into(),
                },
                None,
                request,
                CancellationToken::new(),
            ),
        )
        .await
        .expect("elicitation did not return");
        assert!(
            matches!(response, Err(McpInteractionError::Failed(message)) if message == "unsupported elicitation schema")
        );
    }

    #[tokio::test]
    async fn github_token_mcp_form_is_rejected_before_elicitation() {
        rejects_mcp_request("Enter credential", schema("github_token", "string")).await;
    }

    #[tokio::test]
    async fn api_key_mcp_form_still_rejected_before_elicitation() {
        rejects_mcp_request("Enter credential", schema("apiKey", "string")).await;
    }

    #[tokio::test]
    async fn secret_request_in_mcp_message_is_rejected_before_elicitation() {
        for message in [
            "Could you share the provider API key so I can connect?",
            "Could I have your API key?",
            "能否给我你的密码？",
            "What is the code from your authenticator app?",
            "请输入你的验证码",
            "我的验证码是什么？",
            "你的验证码多少？",
            "Please provide an explanation of how your password is spelled.",
            "Could you provide an example of how to spell your password?",
            "Do not reveal your password. What are its characters?",
        ] {
            rejects_mcp_request(message, schema("value", "string")).await;
        }
    }

    #[tokio::test]
    async fn secret_label_in_mcp_schema_is_rejected_before_elicitation() {
        for title in [
            "API key",
            "One-time code",
            "Your one-time verification code",
        ] {
            rejects_mcp_request(
                "Provide the requested details",
                json!({"type":"object","properties":{
                    "value":{"type":"string","title":title}
                }}),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn verification_fields_in_mcp_are_rejected_before_elicitation() {
        for field in ["otp", "one_time_code", "verification_code"] {
            rejects_mcp_request("Provide the requested details", schema(field, "string")).await;
        }
    }
}

#[cfg(test)]
mod source_owner_tests {
    use super::*;

    struct RecordingNotifier {
        source: Arc<shell::PresentationSource>,
        calls: Arc<Mutex<Vec<(String, bool)>>>,
    }
    impl InteractionNotifier for RecordingNotifier {
        fn opened(&self, _: &str) {
            self.calls.lock().unwrap().push((
                self.source.display_source().owner.turn_id.clone().unwrap(),
                true,
            ));
        }
        fn closed(&self, _: &str) {
            self.calls.lock().unwrap().push((
                self.source.display_source().owner.turn_id.clone().unwrap(),
                false,
            ));
        }
    }

    #[tokio::test]
    async fn paid_source_interaction_request_keeps_its_notifier_across_new_turn_and_clear() {
        let home = tempfile::tempdir().unwrap();
        let storage = crate::SessionStorageLayout {
            root: home.path().to_path_buf(),
        };
        let shutdown = CancellationToken::new();
        let gateway = crate::Gateway::new(
            Arc::new(crate::ShellSessionFactory::new(storage.clone())),
            crate::AcpServerOptions {
                limits: crate::ServerLimits::default(),
                storage,
                workspace: crate::WorkspaceProfile {
                    namespace: "source-notifier".into(),
                    writable_roots: vec![],
                },
                shutdown: shutdown.clone(),
            },
        );
        let budget = ContentBudget::new(32, 64 * 1024);
        let admission = shell::EventProcessingAdmission::new(budget.clone(), |_, _| {
            shell::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 0,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = shell::session_event_channel();
        sender.bind_identity("session", "executor", &home.path().join("identity"), 7);
        let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let interaction = AcpInteraction::new(
            Arc::new(SessionPermit::default()),
            gateway.peer(),
            gateway.connection_id(),
            Value::Null,
            None,
            shutdown.clone(),
            budget.clone(),
        );
        let calls = Arc::new(Mutex::new(Vec::new()));
        let owner = |turn: &str| ExecutionOwner {
            session_id: "session".into(),
            executor_id: Some("executor".into()),
            turn_id: Some(turn.into()),
        };
        sender.set_turn("A");
        sender
            .send(shell::SessionEvent::Notice { text: "A".into() })
            .unwrap();
        receiver.recv().await.unwrap();
        let a = receiver.last_source().unwrap();
        let weak_a = Arc::downgrade(&a);
        receiver.finish_write();
        interaction.bind_turn(&owner("A"), 1, &CancellationToken::new());
        interaction.attach_notifier(Arc::new(RecordingNotifier {
            source: a,
            calls: calls.clone(),
        }));
        let (key_a, request_a) = interaction.open_key();
        sender.set_turn("B");
        sender
            .send(shell::SessionEvent::Notice { text: "B".into() })
            .unwrap();
        receiver.recv().await.unwrap();
        let b = receiver.last_source().unwrap();
        let weak_b = Arc::downgrade(&b);
        receiver.finish_write();
        interaction.bind_turn(&owner("B"), 2, &CancellationToken::new());
        interaction.attach_notifier(Arc::new(RecordingNotifier {
            source: b,
            calls: calls.clone(),
        }));
        interaction.clear_turn(&owner("A"), 1);
        assert!(
            weak_a.upgrade().is_some(),
            "old request remains a real source owner after its cache is replaced"
        );
        let (key_b, request_b) = interaction.open_key();
        interaction.close_key(&key_a, request_a);
        assert!(
            weak_a.upgrade().is_none(),
            "old source retires only when its actual request owner closes"
        );
        interaction.clear_turn(&owner("B"), 1);
        assert!(
            interaction.notifier.lock().unwrap().is_some(),
            "stale clear cannot remove B's callback"
        );
        interaction.clear_turn(&owner("B"), 2);
        assert!(interaction.notifier.lock().unwrap().is_none());
        assert!(
            weak_b.upgrade().is_some(),
            "B request still owns its source after cache retirement"
        );
        interaction.close_key(&key_b, request_b);
        assert!(weak_b.upgrade().is_none());
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                ("A".into(), true),
                ("B".into(), true),
                ("A".into(), false),
                ("B".into(), false)
            ]
        );
        drop((interaction, sender, receiver, admission));
        assert_eq!(budget.snapshot().bytes, 0);
        shutdown.cancel();
    }
}
