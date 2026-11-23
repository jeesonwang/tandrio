use super::{Channel, TransportFrame};
use crate::{ConnectTo, ConnectionDriver, Error, budget::SharedBudgetHook, role::Role};
use futures::{Stream, channel::mpsc};
use futures::{
    StreamExt,
    future::{self, Either},
};
use std::{future::Future, pin::pin};
use std::{
    pin::Pin,
    task::{Context, Poll},
};

pub(crate) struct NotificationOwner {
    hook: SharedBudgetHook,
    token: Option<u64>,
}

impl std::fmt::Debug for NotificationOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotificationOwner").finish_non_exhaustive()
    }
}

impl NotificationOwner {
    pub fn new(hook: SharedBudgetHook, token: u64) -> Self {
        Self {
            hook,
            token: Some(token),
        }
    }

    pub fn belongs_to(&self, hook: &SharedBudgetHook) -> bool {
        std::sync::Arc::ptr_eq(&self.hook, hook)
    }

    pub fn written(mut self) {
        if let Some(token) = self.token.take() {
            self.hook.notification_written(token);
        }
    }
}

impl Drop for NotificationOwner {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            self.hook.rollback(token);
        }
    }
}

pub(crate) struct RoutedFrame {
    pub frame: TransportFrame,
    pub(super) receipt: FrameReceipt,
}

impl RoutedFrame {
    pub fn sdk_response(frame: TransportFrame) -> Self {
        Self {
            frame,
            receipt: FrameReceipt::SdkResponse,
        }
    }

    /// An endpoint without a physical writer cannot accept an owned frame.
    pub fn into_unowned(self) -> Result<TransportFrame, Error> {
        if matches!(
            self.receipt,
            FrameReceipt::Notification(_) | FrameReceipt::Responses(_)
        ) {
            return Err(crate::util::internal_error(
                "endpoint cannot retain frame ownership",
            ));
        }
        Ok(self.frame)
    }
}

impl From<TransportFrame> for RoutedFrame {
    fn from(frame: TransportFrame) -> Self {
        Self {
            frame,
            receipt: FrameReceipt::Unowned,
        }
    }
}

pub(super) enum FrameReceipt {
    Unowned,
    SdkResponse,
    Notification(NotificationOwner),
    Responses(ResponseOwner),
}

pub(super) struct ResponseOwner {
    hook: SharedBudgetHook,
    tokens: Vec<u64>,
    content: u64,
}

impl ResponseOwner {
    pub fn from_claim(hook: SharedBudgetHook, tokens: Vec<u64>) -> Self {
        Self {
            hook,
            tokens,
            content: 0,
        }
    }

    pub fn belongs_to(&self, hook: &SharedBudgetHook) -> bool {
        std::sync::Arc::ptr_eq(&self.hook, hook)
    }

    pub fn written(mut self) -> Result<(), Error> {
        self.tokens.sort_unstable();
        self.hook.responses_written(&self.tokens)?;
        self.tokens.clear();
        Ok(())
    }

    fn admit(&mut self, message: &super::RawJsonRpcMessage) -> Result<(), Error> {
        use super::{RawJsonRpcMessage, RawJsonRpcResponse};
        let RawJsonRpcMessage::Response(response) = message else {
            return Err(crate::util::internal_error(
                "expected a response-only frame",
            ));
        };
        let id = match response {
            RawJsonRpcResponse::Result { id, .. } | RawJsonRpcResponse::Error { id, .. } => id,
        };
        let mut count = CountBytes(std::mem::size_of::<Self>() + 2 * std::mem::size_of::<u64>());
        serde_json::to_writer(&mut count, message).map_err(Error::into_internal_error)?;
        let token = self
            .hook
            .admit_exact_response(crate::budget::response_admit_key(id), count.0)?;
        self.tokens.push(token);
        Ok(())
    }
}

impl Drop for ResponseOwner {
    fn drop(&mut self) {
        for token in self.tokens.drain(..) {
            self.hook.rollback(token);
        }
        if self.content != 0 {
            drop(std::mem::take(&mut self.tokens));
            self.hook.release_raw(self.content);
        }
    }
}

struct CountBytes(usize);

impl std::io::Write for CountBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A raw JSON-RPC response or response batch admitted by its originating hook.
///
/// The frame cannot be changed after admission. Dropping it before the
/// physical writer flushes it cancels its exact response admissions.
/// Bare frames preserve neither source identity nor admission for reused IDs.
/// Use this type and an ownership-capable channel for such frames.
pub struct AdmittedResponseFrame(RoutedFrame);

impl AdmittedResponseFrame {
    /// Admit a single response or a batch containing only responses.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid frame or when the hook declines admission.
    pub fn new(frame: TransportFrame, hook: SharedBudgetHook) -> Result<Self, Error> {
        use super::TransportBatchEntry;
        use std::mem::size_of;

        let mut resident = size_of::<RoutedFrame>();
        let mut wire = CountBytes(0);
        let members = match &frame {
            TransportFrame::Single(message) => {
                resident = resident.saturating_add(response_storage(message)?);
                serde_json::to_writer(&mut wire, message).map_err(Error::into_internal_error)?;
                1
            }
            TransportFrame::Batch(batch) => {
                resident = resident.saturating_add(
                    batch
                        .rest
                        .capacity()
                        .saturating_mul(size_of::<TransportBatchEntry>()),
                );
                for entry in batch.entries() {
                    let TransportBatchEntry::Message(message) = entry else {
                        return Err(crate::util::internal_error(
                            "expected a response-only frame",
                        ));
                    };
                    resident = resident.saturating_add(response_storage(message)?);
                }
                serde_json::to_writer(&mut wire, batch).map_err(Error::into_internal_error)?;
                batch.len()
            }
            TransportFrame::Malformed { .. } => {
                return Err(crate::util::internal_error(
                    "expected a response-only frame",
                ));
            }
        };
        // Include physical serialization growth and newline insertion in
        // addition to the resident payload and the exact-capacity token vector.
        let content = resident
            .saturating_add(wire.0.saturating_mul(6).saturating_add(512))
            .saturating_add(members.saturating_mul(size_of::<u64>()));
        let content = hook.charge_raw(content)?;
        let mut routed = RoutedFrame {
            frame,
            receipt: FrameReceipt::Responses(ResponseOwner {
                hook,
                tokens: Vec::with_capacity(members),
                content,
            }),
        };
        let FrameReceipt::Responses(owner) = &mut routed.receipt else {
            unreachable!("response frame has a response owner");
        };
        match &routed.frame {
            TransportFrame::Single(message) => owner.admit(message)?,
            TransportFrame::Batch(batch) => {
                for entry in batch.entries() {
                    let super::TransportBatchEntry::Message(message) = entry else {
                        return Err(crate::util::internal_error(
                            "expected a response-only frame",
                        ));
                    };
                    owner.admit(message)?;
                }
            }
            TransportFrame::Malformed { .. } => {
                return Err(crate::util::internal_error(
                    "expected a response-only frame",
                ));
            }
        }
        Ok(Self(routed))
    }
}

fn response_storage(message: &super::RawJsonRpcMessage) -> Result<usize, Error> {
    use super::{RawJsonRpcMessage, RawJsonRpcResponse};
    use crate::schema::v1::RequestId;

    let RawJsonRpcMessage::Response(response) = message else {
        return Err(crate::util::internal_error(
            "expected a response-only frame",
        ));
    };
    let (id, body) = match response {
        RawJsonRpcResponse::Result { id, result } => (id, json_storage(result)),
        RawJsonRpcResponse::Error { id, error } => (
            id,
            std::mem::size_of::<super::RawJsonRpcError>()
                .saturating_add(error.message.capacity())
                .saturating_add(error.data.value().map_or(0, json_storage))
                .saturating_add(object_storage(&error.extra)),
        ),
    };
    let id_storage = match id {
        RequestId::Str(id) => id.len().saturating_add(2 * std::mem::size_of::<usize>()),
        _ => 0,
    };
    Ok(body.saturating_add(id_storage))
}

// Match the connection's Value accounting for strings, owned array capacity,
// and object nodes. This pass borrows the DOM and allocates no serialization.
fn json_storage(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    let owned = match value {
        Value::String(value) => value.capacity(),
        Value::Array(values) => values.iter().fold(
            values
                .capacity()
                .saturating_mul(std::mem::size_of::<Value>()),
            |sum, value| sum.saturating_add(json_storage(value)),
        ),
        Value::Object(values) => object_storage(values),
        _ => 0,
    };
    std::mem::size_of::<Value>().saturating_add(owned)
}

fn object_storage(values: &serde_json::Map<String, serde_json::Value>) -> usize {
    values.iter().fold(0usize, |sum, (key, value)| {
        sum.saturating_add(128)
            .saturating_add(key.capacity())
            .saturating_add(json_storage(value))
    })
}

pub(crate) enum Receiver {
    Raw(mpsc::UnboundedReceiver<TransportFrame>),
    Owned(mpsc::UnboundedReceiver<RoutedFrame>),
}
impl Receiver {
    pub fn close(&mut self) {
        match self {
            Self::Raw(r) => r.close(),
            Self::Owned(r) => r.close(),
        }
    }
}
impl Stream for Receiver {
    type Item = RoutedFrame;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<RoutedFrame>> {
        match &mut *self {
            Self::Raw(r) => Pin::new(r).poll_next(cx).map(|v| v.map(Into::into)),
            Self::Owned(r) => Pin::new(r).poll_next(cx),
        }
    }
}

pub(crate) enum Sender {
    Raw(mpsc::UnboundedSender<TransportFrame>),
    Owned(mpsc::UnboundedSender<RoutedFrame>),
}
impl From<mpsc::UnboundedSender<TransportFrame>> for Sender {
    fn from(raw: mpsc::UnboundedSender<TransportFrame>) -> Self {
        Self::Raw(raw)
    }
}
impl Sender {
    pub fn unbounded_send(&self, frame: impl Into<RoutedFrame>) -> Result<(), Error> {
        let frame = frame.into();
        match self {
            Self::Raw(tx) => tx
                .unbounded_send(frame.into_unowned()?)
                .map_err(|_| crate::util::internal_error("raw output closed")),
            Self::Owned(tx) => tx
                .unbounded_send(frame)
                .map_err(|_| crate::util::internal_error("owned output closed")),
        }
    }
}

/// SDK transport endpoint that can preserve non-wire accounting across built-in relays.
#[doc(hidden)]
pub struct RoutedChannel {
    pub(crate) rx: Receiver,
    pub(crate) tx: Sender,
}
impl From<Channel> for RoutedChannel {
    fn from(c: Channel) -> Self {
        Self {
            rx: Receiver::Raw(c.rx),
            tx: Sender::Raw(c.tx),
        }
    }
}
impl RoutedChannel {
    /// Send an admitted response frame to a physical writer.
    ///
    /// # Errors
    ///
    /// Returns an error if the endpoint is closed or cannot retain ownership.
    pub fn send_response_frame(&self, frame: AdmittedResponseFrame) -> Result<(), Error> {
        self.tx.unbounded_send(frame.0)
    }

    pub(crate) fn duplex() -> (Self, Self) {
        let (a, b) = mpsc::unbounded();
        let (c, d) = mpsc::unbounded();
        (
            Self {
                rx: Receiver::Owned(b),
                tx: Sender::Owned(c),
            },
            Self {
                rx: Receiver::Owned(d),
                tx: Sender::Owned(a),
            },
        )
    }
}
impl<R: Role> ConnectTo<R> for RoutedChannel {
    async fn connect_to(self, peer: impl ConnectTo<R::Counterpart>) -> Result<(), Error> {
        let (peer, driver) = peer.into_routed_channel_and_future();
        self.connect_endpoint(peer, driver).await
    }
    fn into_routed_channel_and_future(self) -> (RoutedChannel, Option<ConnectionDriver>) {
        (self, None)
    }
}

impl RoutedChannel {
    pub(super) async fn connect_endpoint(
        self,
        peer: Self,
        driver: Option<ConnectionDriver>,
    ) -> Result<(), Error> {
        let passive = driver.is_none();
        let outgoing = Box::pin(
            Self {
                rx: peer.rx,
                tx: self.tx,
            }
            .copy_with_driver_until(driver, futures::future::pending()),
        );
        let incoming = Box::pin(
            Self {
                rx: self.rx,
                tx: peer.tx,
            }
            .copy_with_driver_until(None, futures::future::pending()),
        );
        if passive {
            futures::try_join!(outgoing, incoming)?;
            return Ok(());
        }
        match futures::future::select(outgoing, incoming).await {
            futures::future::Either::Left((result, _)) => result,
            futures::future::Either::Right((result, outgoing)) => {
                result?;
                outgoing.await
            }
        }
    }
}

impl RoutedChannel {
    pub(crate) async fn copy_with_driver_until(
        mut self,
        mut driver: Option<crate::ConnectionDriver>,
        stop_delivery: impl Future<Output = ()>,
    ) -> Result<(), crate::Error> {
        let mut stop_delivery = pin!(stop_delivery);
        let mut delivering = true;
        let mut done = false;
        loop {
            let event = future::poll_fn(|cx| {
                if delivering && stop_delivery.as_mut().poll(cx).is_ready() {
                    delivering = false;
                }
                // Driver errors remain authoritative even when stop or EOF is ready.
                if !done
                    && let Some(driver) = driver.as_mut()
                    && let std::task::Poll::Ready(result) = std::pin::Pin::new(driver).poll(cx)
                {
                    return std::task::Poll::Ready(Either::Left(result));
                }
                if !delivering && driver.is_none() {
                    return std::task::Poll::Ready(Either::Right(None));
                }
                self.rx.poll_next_unpin(cx).map(Either::Right)
            })
            .await;
            let frame = match event {
                Either::Left(result) => {
                    result?;
                    done = true;
                    self.rx.close();
                    continue;
                }
                Either::Right(frame) => frame,
            };
            let Some(frame) = frame else {
                break;
            };
            if delivering {
                self.tx.unbounded_send(frame)?;
            }
        }
        // Propagate this half-close before waiting for a still-running driver.
        drop(self);
        if !done && let Some(driver) = driver {
            driver.await?;
        }
        Ok(())
    }
}
