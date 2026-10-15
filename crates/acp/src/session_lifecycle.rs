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
            }),
        }
    }

    pub async fn create(
        &self,
        start: SessionStart,
        bindings: SessionBindings,
    ) -> AcpResult<SessionSetup> {
        {
            let sessions = self.inner.sessions.lock().expect("sessions");
            if sessions.len() >= self.inner.limits.resident_sessions {
                return Err(ProtocolError::internal("resident session limit"));
            }
        }
        let connection = start.context.connection;
        let cancel = bindings.cancel.clone();
        let attachments = bindings.mcp_bindings.len();
        let pending = self.inner.resources.register(
            ResourceOwner {
                connection,
                execution: execution_owner("pending"),
            },
            Box::new(CancelResource::new(cancel.child_token())),
        )?;
        let runtime = match self.inner.factory.create(start, bindings).await {
            Ok(runtime) => runtime,
            Err(error) => {
                drop(pending);
                return Err(error);
            }
        };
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
        self.inner
            .sessions
            .lock()
            .expect("sessions")
            .insert(id, LiveSession { owner, leases });
        Ok(SessionSetup {
            session: Arc::new(runtime),
            new_response,
        })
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
