//! MCP attachments registered on the connection. Tool interaction stays in task 23.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::resources::{OwnedResource, ResourceCleanupError};

/// Cancels one registered attachment. The SDK responder is not stored here.
pub struct CancelResource {
    cancel: CancellationToken,
    done: AtomicBool,
    armed: Arc<AtomicBool>,
}

/// Wins against cleanup. `disarm` returns false when cleanup already fired.
pub(crate) struct CancelGate {
    armed: Arc<AtomicBool>,
}

impl CancelGate {
    pub(crate) fn disarm(&self) -> bool {
        self.armed.swap(false, Ordering::SeqCst)
    }
}

impl CancelResource {
    pub fn new(cancel: CancellationToken) -> Self {
        Self::gated(cancel).0
    }

    pub(crate) fn gated(cancel: CancellationToken) -> (Self, CancelGate) {
        let armed = Arc::new(AtomicBool::new(true));
        (
            Self {
                cancel,
                done: AtomicBool::new(false),
                armed: Arc::clone(&armed),
            },
            CancelGate { armed },
        )
    }
}

#[async_trait]
impl OwnedResource for CancelResource {
    async fn cleanup(&mut self) -> Result<(), ResourceCleanupError> {
        if self.done.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if self.armed.swap(false, Ordering::SeqCst) {
            self.cancel.cancel();
        }
        Ok(())
    }
}
