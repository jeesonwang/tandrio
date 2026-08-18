use std::sync::Mutex;

use tokio::sync::mpsc;

use super::{SessionCommand, SessionEvent, SubscribeError};

#[derive(Debug)]
pub struct SessionHandle {
    cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    event_rx: Mutex<Option<mpsc::UnboundedReceiver<SessionEvent>>>,
}

impl SessionHandle {
    pub(crate) fn new(
        cmd_tx: mpsc::UnboundedSender<SessionCommand>,
        event_rx: mpsc::UnboundedReceiver<SessionEvent>,
    ) -> Self {
        Self {
            cmd_tx,
            event_rx: Mutex::new(Some(event_rx)),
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
}
