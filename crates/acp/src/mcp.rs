//! MCP attachments registered on the connection. Tool interaction stays in task 23.

use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::resources::{OwnedResource, ResourceCleanupError};

/// Cancels one registered attachment. The SDK responder is not stored here.
pub struct CancelResource {
    cancel: CancellationToken,
    done: AtomicBool,
}

impl CancelResource {
    pub fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            done: AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl OwnedResource for CancelResource {
    async fn cleanup(&mut self) -> Result<(), ResourceCleanupError> {
        if self.done.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.cancel.cancel();
        Ok(())
    }
}
