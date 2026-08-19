use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use nanobuild_tools::{PermissionDecision, PermissionHandle};

pub struct HeadlessPermission {
    bypass: AtomicBool,
}

impl HeadlessPermission {
    pub fn new(bypass: bool) -> Self {
        Self {
            bypass: AtomicBool::new(bypass),
        }
    }
}

#[async_trait]
impl PermissionHandle for HeadlessPermission {
    async fn request(&self, _name: &str, _summary: &str) -> PermissionDecision {
        PermissionDecision::Cancelled
    }

    fn set_bypass(&self, on: bool) {
        self.bypass.store(on, Ordering::SeqCst);
    }

    fn bypass(&self) -> bool {
        self.bypass.load(Ordering::SeqCst)
    }
}
