//! One live ACP session. The history lease stays inside the chat actor.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use chat::{ProjectionJournal, SessionDescriptor};
use shell::SessionHandle;
use tokio_util::sync::CancellationToken;

use crate::resources::{OwnedResource, ResourceCleanupError, ResourceId};

pub struct RuntimeSession {
    pub handle: Arc<SessionHandle>,
    pub descriptor: SessionDescriptor,
    pub journal: ProjectionJournal,
}

/// Registered session. Cleanup asks the shell handle to stop; it does not take
/// another history lease.
pub struct SessionCell {
    id: ResourceId,
    handle: Arc<SessionHandle>,
    cancel: CancellationToken,
    closed: AtomicBool,
}

impl SessionCell {
    pub fn new(handle: Arc<SessionHandle>, cancel: CancellationToken) -> Self {
        Self {
            id: ResourceId::raw_zero(),
            handle,
            cancel,
            closed: AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl OwnedResource for SessionCell {
    async fn cleanup(&mut self) -> Result<(), ResourceCleanupError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.cancel.cancel();
        self.handle
            .shutdown()
            .await
            .map_err(|message| ResourceCleanupError::new(self.id, message))
    }
}
