//! A client terminal remains owned until its reference has a real writer receipt.
use std::sync::Arc;

use protocol::ContentReservation;
use tokio::sync::watch;

use crate::BackendError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalPresentationStatus {
    Written,
    Discarded,
}

#[derive(Clone)]
pub struct TerminalPresentationAck {
    sender: watch::Sender<Option<TerminalPresentationStatus>>,
    _hold: Option<Arc<ContentReservation>>,
}

#[derive(Clone)]
pub struct TerminalPresentation {
    receiver: watch::Receiver<Option<TerminalPresentationStatus>>,
    _hold: Option<Arc<ContentReservation>>,
}

impl std::fmt::Debug for TerminalPresentationAck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalPresentationAck")
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for TerminalPresentation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalPresentation")
            .finish_non_exhaustive()
    }
}

impl TerminalPresentation {
    pub fn channel(hold: Option<ContentReservation>) -> (TerminalPresentationAck, Self) {
        let (sender, receiver) = watch::channel(None);
        let hold = hold.map(Arc::new);
        (
            TerminalPresentationAck {
                sender,
                _hold: hold.clone(),
            },
            Self {
                receiver,
                _hold: hold,
            },
        )
    }

    /// A dropped producer is unconfirmed, never a successful write.
    pub async fn settled(&self) -> Option<TerminalPresentationStatus> {
        let mut receiver = self.receiver.clone();
        loop {
            if let Some(status) = *receiver.borrow_and_update() {
                return Some(status);
            }
            if receiver.changed().await.is_err() {
                return None;
            }
        }
    }
}

impl TerminalPresentationAck {
    pub fn confirm(&self, status: TerminalPresentationStatus) {
        self.sender.send_if_modified(|current| {
            if current.is_some() {
                false
            } else {
                *current = Some(status);
                true
            }
        });
    }
}

pub trait TerminalObserver: Send + Sync {
    /// Enqueue a reference and return its independent physical-write receipt.
    fn created(&self, terminal_id: &str) -> Result<TerminalPresentation, Box<BackendError>>;
}
