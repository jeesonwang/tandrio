use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nanobuild_tools::{PermissionHandle, SessionPolicy};
use nanobuild_types::ConversationItem;
use tokio::sync::{mpsc, oneshot};

use super::{SessionCommand, SessionEventReceiver, SubscribeError};

pub struct SessionHandle {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    event_rx: Mutex<Option<SessionEventReceiver>>,
    session_id: String,
    cwd: PathBuf,
    session_path: PathBuf,
    #[allow(dead_code)]
    permission: Arc<dyn PermissionHandle>,
    policy: SessionPolicy,
}

impl fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHandle")
            .field("session_id", &self.session_id)
            .field("cwd", &self.cwd)
            .field("session_path", &self.session_path)
            .finish_non_exhaustive()
    }
}

impl SessionHandle {
    pub fn from_parts(
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        event_rx: SessionEventReceiver,
        session_id: String,
        cwd: PathBuf,
        session_path: PathBuf,
        permission: Arc<dyn PermissionHandle>,
    ) -> Self {
        Self {
            cmd_tx,
            event_rx: Mutex::new(Some(event_rx)),
            session_id,
            cwd,
            session_path,
            permission,
            policy: SessionPolicy::default(),
        }
    }

    pub(crate) fn with_session_policy(mut self, policy: SessionPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn policy(&self) -> &SessionPolicy {
        &self.policy
    }

    pub fn send(&self, cmd: SessionCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn subscribe(&self) -> Result<SessionEventReceiver, SubscribeError> {
        self.event_rx
            .lock()
            .expect("session subscribe")
            .take()
            .ok_or(SubscribeError::AlreadySubscribed)
    }

    pub fn session_id(&self) -> String {
        self.session_id.clone()
    }

    pub fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }

    pub fn session_path(&self) -> PathBuf {
        self.session_path.clone()
    }

    pub async fn items(&self) -> Result<Vec<ConversationItem>, String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::GetItems { respond_to: tx });
        rx.await.map_err(|_| "session actor closed".to_string())?
    }

    pub async fn delete(&self) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.send(SessionCommand::Delete { respond_to: tx });
        rx.await.map_err(|_| "session actor closed".to_string())?
    }
}
