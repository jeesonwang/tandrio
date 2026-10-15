//! Real session/new and close. Later tasks extend this service in place.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::error::{AcpResult, ProtocolError};
use crate::factory::{
    execution_owner, SessionBindings, SessionFactory, SessionSetup, SessionStart,
};
use crate::limits::ServerLimits;
use crate::mcp::CancelResource;
use crate::resources::{CleanupReport, ResourceLease, ResourceRegistry};
use crate::session::{SessionCell, SessionLinks};
use crate::transport::ResourceOwner;

struct LiveSession {
    owner: ResourceOwner,
    leases: Vec<ResourceLease>,
    cell: SessionCell,
}

struct Sessions {
    live: HashMap<String, LiveSession>,
    inflight: usize,
}

struct LifecycleInner {
    factory: Arc<dyn SessionFactory>,
    resources: Arc<ResourceRegistry>,
    limits: ServerLimits,
    links: SessionLinks,
    sessions: Mutex<Sessions>,
}

/// One in-flight `create`. Drop releases the slot. The success path disarms
/// before inserting the factory id so Drop cannot free that slot.
struct ResidentSlot {
    inner: Arc<LifecycleInner>,
    armed: bool,
}

impl Drop for ResidentSlot {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let mut sessions = self.inner.sessions.lock().expect("sessions");
        sessions.inflight = sessions.inflight.saturating_sub(1);
    }
}

impl ResidentSlot {
    fn publish(&mut self, id: String, live: LiveSession) {
        self.armed = false;
        let mut sessions = self.inner.sessions.lock().expect("sessions");
        sessions.inflight = sessions.inflight.saturating_sub(1);
        sessions.live.insert(id, live);
    }
}

#[derive(Clone)]
pub struct SessionLifecycleService {
    inner: Arc<LifecycleInner>,
}

impl SessionLifecycleService {
    pub(crate) fn from_factory(
        factory: Arc<dyn SessionFactory>,
        resources: Arc<ResourceRegistry>,
        limits: ServerLimits,
        links: SessionLinks,
    ) -> Self {
        Self {
            inner: Arc::new(LifecycleInner {
                factory,
                resources,
                limits,
                links,
                sessions: Mutex::new(Sessions {
                    live: HashMap::new(),
                    inflight: 0,
                }),
            }),
        }
    }

    pub async fn create(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> AcpResult<SessionSetup> {
        let mut slot = self.reserve_slot()?;
        let (id, live, setup) = self.create_reserved(start, bindings).await?;
        slot.publish(id, live);
        Ok(setup)
    }

    fn reserve_slot(&self) -> AcpResult<ResidentSlot> {
        let mut sessions = self.inner.sessions.lock().expect("sessions");
        if sessions.live.len() + sessions.inflight >= self.inner.limits.resident_sessions {
            return Err(ProtocolError::internal("resident session limit"));
        }
        sessions.inflight += 1;
        drop(sessions);
        Ok(ResidentSlot {
            inner: Arc::clone(&self.inner),
            armed: true,
        })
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
        let permission_slot = bindings.permission_slot.clone();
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
        if let Some(permit) = permission_slot {
            permit.bind(id.clone());
        }
        let owner = ResourceOwner {
            connection,
            execution: execution_owner(id.clone()),
        };
        let cell = SessionCell::new(
            Arc::clone(&runtime.handle),
            cancel.child_token(),
            self.inner.links.clone(),
        );
        let mut leases = Vec::with_capacity(1 + attachments);
        leases.push(
            self.inner
                .resources
                .register(owner.clone(), Box::new(cell.clone()))?,
        );
        for _ in 0..attachments {
            leases.push(self.inner.resources.register(
                owner.clone(),
                Box::new(CancelResource::new(cancel.child_token())),
            )?);
        }
        let new_response = session_new_body(&id);
        Ok((
            id,
            LiveSession {
                owner,
                leases,
                cell,
            },
            SessionSetup {
                session: Arc::new(runtime),
                new_response,
            },
        ))
    }

    pub async fn close(&self, id: &str) -> AcpResult<CleanupReport> {
        let live = self
            .inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .remove(id);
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
        let sessions = self.inner.sessions.lock().expect("sessions");
        sessions.live.len() + sessions.inflight
    }

    pub fn contains(&self, id: &str) -> bool {
        self.inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .contains_key(id)
    }

    pub fn session(&self, id: &str) -> Option<SessionCell> {
        self.inner
            .sessions
            .lock()
            .expect("sessions")
            .live
            .get(id)
            .map(|live| live.cell.clone())
    }
}

fn session_new_body(session_id: &str) -> Value {
    json!({
        "sessionId": session_id,
        "configOptions": [],
        "availableCommands": [],
    })
}
