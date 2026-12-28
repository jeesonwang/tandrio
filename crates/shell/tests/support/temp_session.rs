//! Keep a temporary workspace alive while a test owns the session handle.

use shell::SessionHandle;
use tempfile::TempDir;

pub(crate) struct TempSession {
    handle: SessionHandle,
    _workspace: TempDir,
}

impl TempSession {
    pub(crate) fn new(handle: SessionHandle, workspace: TempDir) -> Self {
        Self {
            handle,
            _workspace: workspace,
        }
    }

    pub(crate) async fn close(self) {
        retire_test_session(&self.handle).await;
    }
}

// A queued Shutdown alone can race the final ledger write with TempDir::drop.
pub(crate) async fn retire_test_session(handle: &SessionHandle) {
    let report = handle.retire().await.expect("retire test session");
    assert!(report.is_clean(), "{report:?}");
}

impl std::ops::Deref for TempSession {
    type Target = SessionHandle;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}
