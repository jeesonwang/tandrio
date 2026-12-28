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

struct BookInner {
    source: ReverseSource,
    generation_cancel: CancellationToken,
    origins: BTreeMap<String, CancellationToken>,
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
                generation_cancel: CancellationToken::new(),
                origins: BTreeMap::new(),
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

    /// Acquire the cancellation token while the origin is still bound. A
    /// concurrent cancellation cannot slip between lookup and registration.
    pub fn bind_request(
        &self,
        origin: ReverseOrigin<'_>,
    ) -> Result<(ReverseScope, CancellationToken), ReverseBindError> {
        let mut inner = self.lock();
        inner.source.consumers = (self.consumer_count)();
        let scope = bind_reverse_scope(origin, &inner.source)?;
        let BookInner {
            origins,
            generation_cancel,
            ..
        } = &mut *inner;
        let parent = match origin {
            ReverseOrigin::Outbound(key) => origins
                .entry(key.to_owned())
                .or_insert_with(|| generation_cancel.child_token()),
            ReverseOrigin::Unassociated => generation_cancel,
        };
        Ok((scope, parent.child_token()))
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

    /// Only a transport failure with no recorded owner retires the generation.
    pub fn cancel_outer(&self, id: &Value) {
        let key = typed_id(id);
        let cancel = {
            let mut inner = self.lock();
            if inner.source.outbound.remove(&key).is_some() {
                inner.origins.remove(&key)
            } else {
                inner.source.generation = inner.source.generation.saturating_add(1);
                inner.source.outbound.clear();
                inner.origins.clear();
                Some(std::mem::take(&mut inner.generation_cancel))
            }
        };
        if let Some(cancel) = cancel {
            cancel.cancel();
        }
    }

    /// Only responses get rmcp's numeric-string fallback, after an exact match.
    /// Reverse requests and cancellation notifications keep their typed ids.
    pub fn finish_response(&self, id: &Value) {
        let mut inner = self.lock();
        let mut key = typed_id(id);
        if inner.source.outbound.remove(&key).is_none() {
            let Some(number) = id.as_str().and_then(|text| text.parse::<i64>().ok()) else {
                return;
            };
            key = format!("n:{number}");
            inner.source.outbound.remove(&key);
        }
        inner.origins.remove(&key);
    }

    /// A late reply or cancellation notification can only affect its own id.
    pub fn finish_registered(&self, id: &Value, cancelled: bool) {
        let key = typed_id(id);
        let cancel = {
            let mut inner = self.lock();
            inner.source.outbound.remove(&key);
            inner.origins.remove(&key)
        };
        if let Some(cancel) = cancel.filter(|_| cancelled) {
            cancel.cancel();
        }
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
    fn cancelled_origin_cannot_admit_a_late_reverse_request() {
        let book = ScopeBook::shared("docs", "sess", Arc::new(|| 1));
        let id = json!(1);
        let key = typed_id(&id);
        book.register_outbound(&id, Some("turn-a".into()));
        let (_, cancel) = book.bind_request(ReverseOrigin::Outbound(&key)).unwrap();
        book.cancel_outer(&id);
        assert_eq!(
            book.bind_request(ReverseOrigin::Outbound(&key))
                .unwrap_err(),
            ReverseBindError::UnboundOrigin
        );
        assert!(cancel.is_cancelled(), "request escaped its cancelled owner");
    }

    #[test]
    fn response_alias_cannot_shadow_an_exact_id_or_broaden_cancellation() {
        let book = ScopeBook::shared("docs", "sess", Arc::new(|| 1));
        book.register_outbound(&json!(7), None);
        book.register_outbound(&json!("7"), None);
        book.finish_response(&json!("7"));
        assert!(book.bind_request(ReverseOrigin::Outbound("s:7")).is_err());
        book.finish_registered(&json!("7"), true);
        assert!(book.bind_request(ReverseOrigin::Outbound("n:7")).is_ok());
    }

    #[test]
    fn origin_cancel_does_not_retire_other_pending_requests() {
        let book = ScopeBook::shared("docs", "sess", std::sync::Arc::new(|| 1));
        book.register_outbound(&json!(1), Some("turn-a".into()));
        book.register_outbound(&json!(2), Some("turn-b".into()));
        let (_, drop_this) = book
            .bind_request(ReverseOrigin::Outbound(&typed_id(&json!(1))))
            .unwrap();
        let (_, keep) = book
            .bind_request(ReverseOrigin::Outbound(&typed_id(&json!(2))))
            .unwrap();
        let generation = book.generation();
        book.cancel_outer(&json!(1));
        assert_eq!(book.generation(), generation);
        assert!(drop_this.is_cancelled());
        assert!(!keep.is_cancelled());
        let (_, loose) = book.bind_request(ReverseOrigin::Unassociated).unwrap();
        book.cancel_outer(&json!(99));
        assert!(book.generation() > generation);
        assert!(loose.is_cancelled());
        assert!(keep.is_cancelled());
    }
}
