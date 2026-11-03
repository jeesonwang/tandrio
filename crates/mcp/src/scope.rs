//! Bind a reverse MCP request to the outer call that actually owns it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReverseScope {
    pub connection: String,
    pub generation: u64,
    pub session_id: String,
    pub turn: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundScope {
    pub generation: u64,
    pub turn: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ReverseSource {
    pub connection: String,
    pub generation: u64,
    pub session_id: String,
    pub consumers: usize,
    pub outbound: BTreeMap<String, OutboundScope>,
}

#[derive(Clone, Copy, Debug)]
pub enum ReverseOrigin<'a> {
    Outbound(&'a str),
    Unassociated,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReverseBindError {
    UnboundOrigin,
    AmbiguousConsumer,
    Retired,
}

pub fn typed_id(id: &Value) -> String {
    match id {
        Value::Number(number) => format!("n:{number}"),
        Value::String(text) => format!("s:{text}"),
        other => format!("o:{other}"),
    }
}

/// HTTP `OutboundRequest` must match a scope recorded before send.
/// Unassociated stdio/legacy requests stay on the source connection with `turn = None`.
/// A shared tunnel with more than one consumer and no target is rejected.
pub fn bind_reverse_scope(
    origin: ReverseOrigin<'_>,
    source: &ReverseSource,
) -> Result<ReverseScope, ReverseBindError> {
    match origin {
        ReverseOrigin::Outbound(key) => {
            let saved = source
                .outbound
                .get(key)
                .ok_or(ReverseBindError::UnboundOrigin)?;
            if saved.generation != source.generation {
                return Err(ReverseBindError::Retired);
            }
            Ok(ReverseScope {
                connection: source.connection.clone(),
                generation: saved.generation,
                session_id: source.session_id.clone(),
                turn: saved.turn.clone(),
            })
        }
        ReverseOrigin::Unassociated => {
            if source.consumers != 1 {
                return Err(ReverseBindError::AmbiguousConsumer);
            }
            Ok(ReverseScope {
                connection: source.connection.clone(),
                generation: source.generation,
                session_id: source.session_id.clone(),
                turn: None,
            })
        }
    }
}

/// Turn recorded on the outbound request before it is sent. Not a later guess.
#[derive(Clone, Debug)]
pub struct OutboundTurn(pub Option<String>);

struct PendingReverse {
    cancel: CancellationToken,
    outbound: Option<String>,
}

struct BookInner {
    source: ReverseSource,
    pending: BTreeMap<String, PendingReverse>,
    #[allow(dead_code)]
    precise: bool,
}

/// Per-connection scope book. Outbound ids are registered before the bytes leave.
pub struct ScopeBook {
    inner: Mutex<BookInner>,
    consumer_count: Arc<dyn Fn() -> usize + Send + Sync>,
}

impl ScopeBook {
    pub fn shared(
        server: &str,
        session_id: &str,
        precise: bool,
        consumer_count: Arc<dyn Fn() -> usize + Send + Sync>,
    ) -> Arc<Self> {
        let consumers = consumer_count();
        Arc::new(Self {
            consumer_count,
            inner: Mutex::new(BookInner {
                source: ReverseSource {
                    connection: format!("mcp:{server}:{session_id}"),
                    generation: 1,
                    session_id: session_id.to_string(),
                    consumers,
                    outbound: BTreeMap::new(),
                },
                pending: BTreeMap::new(),
                precise,
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BookInner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub fn register_outbound(&self, id: &Value, turn: Option<String>) {
        let mut inner = self.lock();
        let generation = inner.source.generation;
        inner
            .source
            .outbound
            .insert(typed_id(id), OutboundScope { generation, turn });
    }

    pub fn bind(&self, origin: ReverseOrigin<'_>) -> Result<ReverseScope, ReverseBindError> {
        let mut inner = self.lock();
        inner.source.consumers = (self.consumer_count)();
        bind_reverse_scope(origin, &inner.source)
    }

    /// Keep generation and consumer ownership stable until the callback has
    /// admitted its derived notification. An unassociated shared stream is
    /// refused rather than guessed to belong to one consumer.
    pub fn with_bound<T>(
        &self,
        origin: ReverseOrigin<'_>,
        apply: impl FnOnce(ReverseScope) -> T,
    ) -> Result<T, ReverseBindError> {
        let mut inner = self.lock();
        inner.source.consumers = (self.consumer_count)();
        let scope = bind_reverse_scope(origin, &inner.source)?;
        let result = apply(scope);
        drop(inner);
        Ok(result)
    }

    pub fn generation(&self) -> u64 {
        self.lock().source.generation
    }

    pub fn track(&self, reverse_id: &Value, outbound: Option<String>, cancel: CancellationToken) {
        self.lock()
            .pending
            .insert(typed_id(reverse_id), PendingReverse { cancel, outbound });
    }

    pub fn finish_reverse(&self, reverse_id: &Value) {
        self.lock().pending.remove(&typed_id(reverse_id));
    }

    /// Normal completion only drops that outbound id.
    /// A cancel retires the generation only when this request has no recorded origin.
    /// An origin cancels the pending reverse requests bound to that id.
    pub fn on_outer_end(&self, id: &Value, cancelled: bool) {
        let key = typed_id(id);
        let mut inner = self.lock();
        let has_origin = inner.source.outbound.contains_key(&key);
        if cancelled && !has_origin {
            inner.source.generation = inner.source.generation.saturating_add(1);
            inner.source.outbound.clear();
            for pending in inner.pending.values() {
                pending.cancel.cancel();
            }
            inner.pending.clear();
            return;
        }
        if cancelled {
            let doomed: Vec<String> = inner
                .pending
                .iter()
                .filter(|(_, pending)| pending.outbound.as_deref() == Some(key.as_str()))
                .map(|(key, _)| key.clone())
                .collect();
            for pending_key in doomed {
                if let Some(pending) = inner.pending.remove(&pending_key) {
                    pending.cancel.cancel();
                }
            }
        }
        inner.source.outbound.remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn source(consumers: usize) -> ReverseSource {
        let mut outbound = BTreeMap::new();
        outbound.insert(
            typed_id(&json!(1)),
            OutboundScope {
                generation: 3,
                turn: Some("turn-a".into()),
            },
        );
        ReverseSource {
            connection: "conn-a".into(),
            generation: 3,
            session_id: "sess".into(),
            consumers,
            outbound,
        }
    }

    #[test]
    fn outbound_scope_is_exact_and_unassociated_has_no_turn() {
        let owned = source(1);
        let bound = bind_reverse_scope(ReverseOrigin::Outbound(&typed_id(&json!(1))), &owned)
            .expect("known outbound");
        assert_eq!(bound.turn.as_deref(), Some("turn-a"));
        assert!(
            bind_reverse_scope(ReverseOrigin::Outbound(&typed_id(&json!("1"))), &owned).is_err()
        );
        let independent = bind_reverse_scope(ReverseOrigin::Unassociated, &owned).expect("stdio");
        assert_eq!(independent.turn, None);
        assert_eq!(independent.connection, "conn-a");
        let shared = source(2);
        assert!(bind_reverse_scope(ReverseOrigin::Unassociated, &shared).is_err());
    }

    #[test]
    fn origin_cancel_does_not_retire_other_pending_requests() {
        let book = ScopeBook::shared("docs", "sess", false, std::sync::Arc::new(|| 1));
        book.register_outbound(&json!(1), Some("turn-a".into()));
        book.register_outbound(&json!(2), Some("turn-b".into()));
        let keep = CancellationToken::new();
        let drop_this = CancellationToken::new();
        book.track(
            &json!("rev-a"),
            Some(typed_id(&json!(1))),
            drop_this.clone(),
        );
        book.track(&json!("rev-b"), Some(typed_id(&json!(2))), keep.clone());
        let generation = book.generation();
        book.on_outer_end(&json!(1), true);
        assert_eq!(book.generation(), generation);
        assert!(drop_this.is_cancelled());
        assert!(!keep.is_cancelled());
        let loose = CancellationToken::new();
        book.track(&json!("rev-c"), None, loose.clone());
        book.on_outer_end(&json!(99), true);
        assert!(book.generation() > generation);
        assert!(loose.is_cancelled());
    }
}
