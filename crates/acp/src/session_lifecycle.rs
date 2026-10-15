//! Real session/new and close. Later tasks extend this service in place.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::error::{AcpResult, ProtocolError};
use crate::factory::{
    execution_owner, SessionBindings, SessionFactory, SessionSetup, SessionStart,
};
use crate::limits::ServerLimits;
use crate::mcp::CancelResource;
use crate::resources::{CleanupReport, ResourceLease, ResourceRegistry};
use crate::session::SessionCell;
use crate::transport::ResourceOwner;

struct LiveSession {
    owner: ResourceOwner,
    leases: Vec<ResourceLease>,
}

struct LifecycleInner {
    factory: Arc<dyn SessionFactory>,
    resources: Arc<ResourceRegistry>,
    limits: ServerLimits,
    sessions: Mutex<HashMap<String, LiveSession>>,
    next_placeholder: AtomicU64,
}

#[derive(Clone)]
pub struct SessionLifecycleService {
    inner: Arc<LifecycleInner>,
}

impl SessionLifecycleService {
    pub fn from_factory(
        factory: Arc<dyn SessionFactory>,
        resources: Arc<ResourceRegistry>,
        limits: ServerLimits,
    ) -> Self {
        Self {
            inner: Arc::new(LifecycleInner {
                factory,
                resources,
                limits,
                sessions: Mutex::new(HashMap::new()),
                next_placeholder: AtomicU64::new(1),
            }),
        }
    }

    pub async fn create(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> AcpResult<SessionSetup> {
        let slot = self.insert_placeholder(start.context.connection)?;
        match self.create_reserved(start, bindings).await {
            Ok((id, live, setup)) => {
                let mut sessions = self.inner.sessions.lock().expect("sessions");
                sessions.remove(&slot);
                sessions.insert(id, live);
                Ok(setup)
            }
            Err(error) => {
                self.inner.sessions.lock().expect("sessions").remove(&slot);
                Err(error)
            }
        }
    }

    fn insert_placeholder(&self, connection: crate::transport::ConnectionId) -> AcpResult<String> {
        let mut sessions = self.inner.sessions.lock().expect("sessions");
        if sessions.len() >= self.inner.limits.resident_sessions {
            return Err(ProtocolError::internal("resident session limit"));
        }
        let id = self.inner.next_placeholder.fetch_add(1, Ordering::Relaxed);
        let key = format!("\u{0}resident-{id}");
        sessions.insert(
            key.clone(),
            LiveSession {
                owner: ResourceOwner {
                    connection,
                    execution: execution_owner("pending"),
                },
                leases: Vec::new(),
            },
        );
        Ok(key)
    }

    async fn create_reserved(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> AcpResult<(String, LiveSession, SessionSetup)> {
        let connection = start.context.connection;
        let cancel = bindings.cancel.clone();
        let attachments = bindings.mcp_bindings.len();
        let (resource, gate) = CancelResource::gated(cancel.clone());
        let pending = self.inner.resources.register(
            ResourceOwner {
                connection,
                execution: execution_owner("pending"),
            },
            Box::new(resource),
        )?;
        let created = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ProtocolError::new(
                ProtocolError::REQUEST_CANCELLED,
                "session create cancelled",
            )),
            result = self.inner.factory.create(start, bindings) => result,
        };
        let runtime = match created {
            Ok(runtime) if gate.disarm() && !cancel.is_cancelled() => runtime,
            Ok(_) => {
                drop(pending);
                return Err(ProtocolError::new(
                    ProtocolError::REQUEST_CANCELLED,
                    "session create cancelled",
                ));
            }
            Err(error) => {
                drop(pending);
                if cancel.is_cancelled() {
                    return Err(ProtocolError::new(
                        ProtocolError::REQUEST_CANCELLED,
                        "session create cancelled",
                    ));
                }
                return Err(error);
            }
        };
        // Success must not cancel the session token when this lease drops.
        drop(pending);
        let id = runtime.handle.session_id();
        let owner = ResourceOwner {
            connection,
            execution: execution_owner(id.clone()),
        };
        let mut leases = Vec::with_capacity(1 + attachments);
        leases.push(self.inner.resources.register(
            owner.clone(),
            Box::new(SessionCell::new(
                Arc::clone(&runtime.handle),
                cancel.child_token(),
            )),
        )?);
        for _ in 0..attachments {
            leases.push(self.inner.resources.register(
                owner.clone(),
                Box::new(CancelResource::new(cancel.child_token())),
            )?);
        }
        let new_response = session_new_body(&id);
        Ok((
            id,
            LiveSession { owner, leases },
            SessionSetup {
                session: Arc::new(runtime),
                new_response,
            },
        ))
    }

    pub async fn close(&self, id: &str) -> AcpResult<CleanupReport> {
        let live = self.inner.sessions.lock().expect("sessions").remove(id);
        let Some(live) = live else {
            return Err(ProtocolError::new(
                ProtocolError::RESOURCE_NOT_FOUND,
                "unknown session",
            ));
        };
        let report = self.inner.resources.cleanup(live.owner).await;
        drop(live.leases);
        Ok(report)
    }

    pub fn registry(&self) -> Arc<ResourceRegistry> {
        Arc::clone(&self.inner.resources)
    }

    pub fn session_count(&self) -> usize {
        self.inner.sessions.lock().expect("sessions").len()
    }

    pub fn contains(&self, id: &str) -> bool {
        self.inner
            .sessions
            .lock()
            .expect("sessions")
            .contains_key(id)
    }
}

fn session_new_body(session_id: &str) -> Value {
    json!({
        "sessionId": session_id,
        "configOptions": [],
        "availableCommands": [],
    })
}
