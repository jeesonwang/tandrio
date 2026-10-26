//! ACP elicitation. One object serves tools and MCP. It never fetches URLs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use mcp::{
    McpElicitation, McpElicitationReply, McpInteractionError, McpInteractionHandler, McpSource,
};
use protocol::{ContentBudget, ExecutionOwner};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tools::interaction::{
    with_pattern_scope, FormSchema, InteractionError, InteractionHandle, InteractionNotifier,
    Sensitivity, UserAnswer, UserQuestion,
};

use crate::gateway::ClientPeer;
use crate::resources::{turn_key, TurnKey};
use crate::session::SessionPermit;
use crate::transport::{ClientMethod, ConnectionId, ResourceOwner};

const SECURE_ENTRY_URL: &str = "https://nanobuild.invalid/secure-elicitation";
static NEXT_ELICITATION: AtomicU64 = AtomicU64::new(1);

struct UrlSlot {
    id: String,
    consented: bool,
}

struct BoundTurn {
    generation: u64,
    cancel: CancellationToken,
}

pub(crate) struct AcpInteraction {
    permit: Arc<SessionPermit>,
    peer: ClientPeer,
    connection: ConnectionId,
    capabilities: Value,
    shutdown: CancellationToken,
    notifier: Mutex<Option<Arc<dyn InteractionNotifier>>>,
    turns: Mutex<HashMap<TurnKey, BoundTurn>>,
    urls: Mutex<Vec<UrlSlot>>,
    budget: Arc<ContentBudget>,
}

impl AcpInteraction {
    pub(crate) fn new(
        permit: Arc<SessionPermit>,
        peer: ClientPeer,
        connection: ConnectionId,
        capabilities: Value,
        shutdown: CancellationToken,
        budget: Arc<ContentBudget>,
    ) -> Self {
        Self {
            permit,
            peer,
            connection,
            capabilities,
            shutdown,
            notifier: Mutex::new(None),
            turns: Mutex::new(HashMap::new()),
            urls: Mutex::new(Vec::new()),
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
        if let Some(notifier) = &notifier { notifier.opened(&key); }
        (key, notifier)
    }

    fn close_key(&self, key: &str, notifier: Option<Arc<dyn InteractionNotifier>>) {
        if let Some(notifier) = notifier { notifier.closed(key); }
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
        let (key, notifier) = self.open_key();
        let params = json!({
            "mode": "form",
            "message": message,
            "sessionId": self.session_id(),
            "requestedSchema": schema.as_json(),
        });
        let validate_cancel = cancel.clone();
        let result = self.request(params, cancel).await;
        self.close_key(&key, notifier);
        let value = result?;
        if !self.turns_live(&snapshot) || self.shutdown.is_cancelled() {
            return Err(InteractionError::Cancelled);
        }
        match action_of(&value) {
            "accept" => {
                let content = value.get("content").cloned().unwrap_or(Value::Null);
                with_pattern_scope(
                    &format!("acp:{}", self.connection.raw()),
                    Some(Arc::clone(&self.budget)),
                    validate_cancel,
                    || schema.validate(&content),
                )?;
                Ok(UserAnswer::Accept(content))
            }
            "decline" => Ok(UserAnswer::Decline),
            "cancel" => Ok(UserAnswer::Cancel),
            _ => Err(InteractionError::InvalidAnswer),
        }
    }

    async fn ask_url(
        &self,
        message: &str,
        url: String,
        elicitation_id: String,
        cancel: CancellationToken,
    ) -> Result<UserAnswer, InteractionError> {
        if !self.url_capable() {
            return Err(InteractionError::UnsupportedMode);
        }
        if url.is_empty() || elicitation_id.is_empty() {
            return Err(InteractionError::InvalidParams);
        }
        {
            let mut slots = self.urls.lock().expect("url elicitation");
            if slots.iter().any(|slot| slot.id == elicitation_id) {
                return Err(InteractionError::InvalidParams);
            }
            slots.push(UrlSlot {
                id: elicitation_id.clone(),
                consented: false,
            });
        }
        let snapshot = self.snapshot_turns();
        let (key, notifier) = self.open_key();
        let params = json!({
            "mode": "url",
            "message": message,
            "sessionId": self.session_id(),
            "elicitationId": elicitation_id,
            "url": url,
        });
        let result = self.request(params, cancel).await;
        self.close_key(&key, notifier);
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                self.urls
                    .lock()
                    .expect("url elicitation")
                    .retain(|slot| slot.id != elicitation_id);
                return Err(error);
            }
        };
        if !self.turns_live(&snapshot) || self.shutdown.is_cancelled() {
            self.urls
                .lock()
                .expect("url elicitation")
                .retain(|slot| slot.id != elicitation_id);
            return Err(InteractionError::Cancelled);
        }
        match action_of(&value) {
            "accept" => {
                if let Some(slot) = self
                    .urls
                    .lock()
                    .expect("url elicitation")
                    .iter_mut()
                    .find(|slot| slot.id == elicitation_id)
                {
                    slot.consented = true;
                }
                Ok(UserAnswer::UrlAccepted { elicitation_id })
            }
            "decline" => {
                self.urls
                    .lock()
                    .expect("url elicitation")
                    .retain(|slot| slot.id != elicitation_id);
                Ok(UserAnswer::Decline)
            }
            "cancel" => {
                self.urls
                    .lock()
                    .expect("url elicitation")
                    .retain(|slot| slot.id != elicitation_id);
                Ok(UserAnswer::Cancel)
            }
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

fn schema_is_secret(schema: &Value) -> bool {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| properties.keys().any(|name| secret_name(name)))
}

fn secret_name(name: &str) -> bool {
    let name = name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect::<String>();
    matches!(
        name.as_str(),
        "apikey"
            | "token"
            | "password"
            | "secret"
            | "credential"
            | "accesstoken"
            | "refreshtoken"
            | "authorization"
    ) || name.contains("password")
        || name.contains("secret")
        || name.contains("apikey")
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
                if !self.url_capable() {
                    return Err(InteractionError::InvalidParams);
                }
                let elicitation_id = self.fresh_id();
                self.ask_url(
                    &message,
                    SECURE_ENTRY_URL.to_string(),
                    elicitation_id,
                    cancel,
                )
                .await
            }
            UserQuestion::Form {
                message, schema, ..
            } => self.ask_form(&message, &schema, cancel).await,
            UserQuestion::Url {
                message,
                url,
                elicitation_id,
                ..
            } => self.ask_url(&message, url, elicitation_id, cancel).await,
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
            .iter()
            .any(|slot| slot.id == elicitation_id && slot.consented)
    }

    fn complete_url(&self, elicitation_id: &str) -> bool {
        let mut slots = self.urls.lock().expect("url elicitation");
        let Some(index) = slots
            .iter()
            .position(|slot| slot.id == elicitation_id && slot.consented)
        else {
            return false;
        };
        let id = slots[index].id.clone();
        if self
            .peer
            .notify("elicitation/complete", json!({"elicitationId": id}))
            .is_err()
        {
            return false;
        }
        slots.remove(index);
        true
    }
}

#[async_trait]
impl McpInteractionHandler for AcpInteraction {
    async fn elicit(
        &self,
        _source: McpSource,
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
                if schema_is_secret(&requested_schema) || contains_pattern(&requested_schema) {
                    return Err(McpInteractionError::Failed(
                        "unsupported elicitation schema".into(),
                    ));
                }
                if !self.form_capable() {
                    return Ok(decline);
                }
                let schema = with_pattern_scope(
                    &format!("acp:{}", self.connection.raw()),
                    Some(Arc::clone(&self.budget)),
                    cancel.clone(),
                    || FormSchema::new(requested_schema),
                )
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
                let answer = self
                    .ask(
                        UserQuestion::Url {
                            message,
                            url,
                            elicitation_id,
                            sensitivity: Sensitivity::Ordinary,
                        },
                        cancel,
                    )
                    .await
                    .map_err(map_error)?;
                match answer {
                    UserAnswer::UrlAccepted { .. } => Ok(McpElicitationReply {
                        request_id,
                        action: "accept".into(),
                        content: None,
                    }),
                    UserAnswer::Decline
                    | UserAnswer::NeedsFollowUp { .. }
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

fn map_error(error: InteractionError) -> McpInteractionError {
    match error {
        InteractionError::Cancelled => McpInteractionError::Cancelled,
        _ => McpInteractionError::Failed("interaction failed".into()),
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
            self.calls.lock().unwrap().push((self.source.display_source().owner.turn_id.clone().unwrap(), true));
        }
        fn closed(&self, _: &str) {
            self.calls.lock().unwrap().push((self.source.display_source().owner.turn_id.clone().unwrap(), false));
        }
    }

    #[tokio::test]
    async fn paid_source_interaction_request_keeps_its_notifier_across_new_turn_and_clear() {
        let home = tempfile::tempdir().unwrap();
        let storage = crate::SessionStorageLayout { root: home.path().to_path_buf() };
        let shutdown = CancellationToken::new();
        let gateway = crate::Gateway::new(Arc::new(crate::ShellSessionFactory::new(storage.clone())), crate::AcpServerOptions {
            limits: crate::ServerLimits::default(), storage,
            workspace: crate::WorkspaceProfile { namespace: "source-notifier".into(), writable_roots: vec![] },
            shutdown: shutdown.clone(),
        });
        let budget = ContentBudget::new(32, 64 * 1024);
        let admission = shell::EventProcessingAdmission::new(budget.clone(), |_, _| shell::EventProcessingEstimate { workspace_items: 0,
            workspace_bytes: 0, retained_growth: 0,
        }).unwrap();
        let (sender, mut receiver) = shell::session_event_channel();
        sender.bind_identity("session", "executor", &home.path().join("identity"), 7);
        let sender = sender.with_policy(shell::EventDeliveryPolicy::ReliablePrepared(budget.clone(), admission.clone()));
        let interaction = AcpInteraction::new(Arc::new(SessionPermit::default()), gateway.peer(), gateway.connection_id(),
            Value::Null, shutdown.clone(), budget.clone());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let owner = |turn: &str| ExecutionOwner { session_id: "session".into(), executor_id: Some("executor".into()), turn_id: Some(turn.into()) };
        sender.set_turn("A");
        sender.send(shell::SessionEvent::Notice { text: "A".into() }).unwrap();
        receiver.recv().await.unwrap();
        let a = receiver.last_source().unwrap();
        let weak_a = Arc::downgrade(&a);
        receiver.finish_write();
        interaction.bind_turn(&owner("A"), 1, &CancellationToken::new());
        interaction.attach_notifier(Arc::new(RecordingNotifier { source: a, calls: calls.clone() }));
        let (key_a, request_a) = interaction.open_key();
        sender.set_turn("B");
        sender.send(shell::SessionEvent::Notice { text: "B".into() }).unwrap();
        receiver.recv().await.unwrap();
        let b = receiver.last_source().unwrap();
        let weak_b = Arc::downgrade(&b);
        receiver.finish_write();
        interaction.bind_turn(&owner("B"), 2, &CancellationToken::new());
        interaction.attach_notifier(Arc::new(RecordingNotifier { source: b, calls: calls.clone() }));
        interaction.clear_turn(&owner("A"), 1);
        assert!(weak_a.upgrade().is_some(), "old request remains a real source owner after its cache is replaced");
        let (key_b, request_b) = interaction.open_key();
        interaction.close_key(&key_a, request_a);
        assert!(weak_a.upgrade().is_none(), "old source retires only when its actual request owner closes");
        interaction.clear_turn(&owner("B"), 1);
        assert!(interaction.notifier.lock().unwrap().is_some(), "stale clear cannot remove B's callback");
        interaction.clear_turn(&owner("B"), 2);
        assert!(interaction.notifier.lock().unwrap().is_none());
        assert!(weak_b.upgrade().is_some(), "B request still owns its source after cache retirement");
        interaction.close_key(&key_b, request_b);
        assert!(weak_b.upgrade().is_none());
        assert_eq!(*calls.lock().unwrap(), vec![("A".into(), true), ("B".into(), true), ("A".into(), false), ("B".into(), false)]);
        drop((interaction, sender, receiver, admission));
        assert_eq!(budget.snapshot().bytes, 0);
        shutdown.cancel();
    }
}
