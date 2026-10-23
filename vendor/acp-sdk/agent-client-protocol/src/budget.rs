//! Neutral reserve and release hooks for SDK buffers.
//!
//! The SDK does not choose a byte quota. Callers admit bytes before they occupy
//! an internal queue or a batch aggregate and release them when the frame is
//! flushed or discarded.

use std::fmt;
use std::sync::Arc;

use agent_client_protocol_schema::v1::RequestId;

/// Why an outbound payload is occupying an SDK buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmitKind {
    /// A notification, correlated to a ticket by send order.
    Notification,
    /// An outgoing request.
    Request,
    /// A response, correlated by its JSON-RPC id via [`response_admit_key`].
    Response(String),
    /// Any other outbound frame, including an automatic error with no id.
    Other,
}

/// What one flushed frame confirmed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlushAccount {
    /// Notification messages in the frame.
    pub notifications: usize,
    /// Outgoing requests in the frame.
    pub requests: usize,
    /// Response id keys in the frame, confirmed together for a batch.
    pub responses: Vec<String>,
    /// Frames that are not a normal request, response, or notification.
    pub others: usize,
}

/// Completion published only by the owner of the physical outgoing driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportTermination {
    /// The physical sink acknowledged close.
    Closed,
    /// An unrecoverable physical output error ended the writer.
    Failed,
}

/// Process-neutral accounting. Implementations own the quota.
pub trait TransportBudgetHook: Send + Sync {
    /// Reserve `bytes` before they sit in an SDK queue or batch aggregate.
    ///
    /// The returned token rolls back this admission if the enqueue fails.
    fn admit(&self, kind: AdmitKind, bytes: usize) -> Result<u64, crate::Error>;

    /// Drop one admission that will not be flushed.
    fn rollback(&self, token: u64);

    /// A handler dispatch has started.
    fn begin_dispatch(&self);

    /// The matching dispatch returned.
    fn end_dispatch(&self);

    /// One frame left the physical writer. Response ids in a batch are confirmed together.
    fn flushed(&self, account: &FlushAccount);

    /// The frame will not be written. Release the same admissions `flushed` would pop.
    fn discarded(&self, account: &FlushAccount) {
        let _ = account;
    }

    /// The physical outgoing driver finished. Cancellation and future drop
    /// must not publish this receipt.
    fn transport_terminated(&self, reason: TransportTermination) {
        let _ = reason;
    }

    /// Reserve shared content bytes before an inbound line is parsed. `Ok(0)` means no hold.
    fn charge_raw(&self, bytes: usize) -> Result<u64, crate::Error> {
        let _ = bytes;
        Ok(0)
    }

    /// Release a [`Self::charge_raw`] hold. Token `0` is a no-op.
    fn release_raw(&self, token: u64) {
        let _ = token;
    }
}

/// Shared hook handle stored on a connection and its transport.
pub type SharedBudgetHook = Arc<dyn TransportBudgetHook>;

/// Debug-friendly optional hook so SDK structs can keep deriving `Debug`.
#[derive(Clone, Default)]
pub struct BudgetHook(Option<SharedBudgetHook>);

impl BudgetHook {
    /// Wrap a hook.
    #[must_use]
    pub fn new(hook: SharedBudgetHook) -> Self {
        Self(Some(hook))
    }

    /// Whether a hook is installed.
    #[must_use]
    pub fn is_set(&self) -> bool {
        self.0.is_some()
    }

    /// Clone the installed hook, if any.
    #[must_use]
    pub fn shared(&self) -> Option<SharedBudgetHook> {
        self.0.clone()
    }
}

impl fmt::Debug for BudgetHook {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BudgetHook")
            .field("set", &self.0.is_some())
            .finish()
    }
}

/// Stable id key for a response admission. Not a wire field.
#[must_use]
pub fn response_admit_key(id: &RequestId) -> String {
    match id {
        RequestId::Null => "null".to_string(),
        RequestId::Number(number) => format!("n:{number}"),
        RequestId::Str(text) => format!("s:{text}"),
    }
}
