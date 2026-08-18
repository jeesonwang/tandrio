use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nanobuild_tools::PermissionHandle;
use tokio::sync::mpsc;

use super::{SessionCommand, SessionEvent, SubscribeError};

pub struct SessionHandle {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    event_rx: Mutex<Option<mpsc::UnboundedReceiver<SessionEvent>>>,
    session_id: String,
    cwd: PathBuf,
    session_path: PathBuf,
    #[allow(dead_code)]
    permission: Arc<dyn PermissionHandle>,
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
        event_rx: mpsc::UnboundedReceiver<SessionEvent>,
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
        }
    }

    pub fn send(&self, cmd: SessionCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn subscribe(&self) -> Result<mpsc::UnboundedReceiver<SessionEvent>, SubscribeError> {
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
}
