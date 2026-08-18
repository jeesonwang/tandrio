use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use nanobuild_tools::{PermissionDecision, PermissionHandle};
use tokio::sync::{mpsc, oneshot};

pub struct PermissionAsk {
    pub name: String,
    pub summary: String,
    pub reply: oneshot::Sender<PermissionDecision>,
}

pub struct InteractivePermission {
    bypass: AtomicBool,
    asks: mpsc::UnboundedSender<PermissionAsk>,
}

impl InteractivePermission {
    pub fn pair() -> (Arc<Self>, mpsc::UnboundedReceiver<PermissionAsk>) {
        let (asks, rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                bypass: AtomicBool::new(false),
                asks,
            }),
            rx,
        )
    }

    pub fn set_bypass(&self, on: bool) {
        self.bypass.store(on, Ordering::SeqCst);
    }

    pub fn bypass(&self) -> bool {
        self.bypass.load(Ordering::SeqCst)
    }

    pub async fn request(&self, name: &str, summary: &str) -> PermissionDecision {
        <Self as PermissionHandle>::request(self, name, summary).await
    }
}

#[async_trait]
impl PermissionHandle for InteractivePermission {
    async fn request(&self, name: &str, summary: &str) -> PermissionDecision {
        let (reply, rx) = oneshot::channel();
        if self
            .asks
            .send(PermissionAsk {
                name: name.to_string(),
                summary: summary.to_string(),
                reply,
            })
            .is_err()
        {
            return PermissionDecision::Cancelled;
        }
        rx.await.unwrap_or(PermissionDecision::Cancelled)
    }

    fn set_bypass(&self, on: bool) {
        self.bypass.store(on, Ordering::SeqCst);
    }

    fn bypass(&self) -> bool {
        self.bypass.load(Ordering::SeqCst)
    }
}
