//! Test-only writer observation, independent of the SDK's admission tickets.
use futures::io::AsyncWrite;
use serde_json::Value;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

pub(crate) const MAX_FRAME: usize = 256 * 1024;
pub(crate) const MAX_OBSERVATIONS: usize = 256;
const MAX_IDENTIFIER: usize = 256;

#[derive(Default)]
struct Observations {
    flushed: Vec<(String, Value)>,
    invalid: bool,
    active_writers: usize,
}

#[derive(Clone)]
pub struct Observer {
    connection: acp::ConnectionId,
    version: u32,
    state: Arc<Mutex<Observations>>,
}

impl Observer {
    pub fn new(connection: acp::ConnectionId, version: u32) -> Self {
        Self {
            connection,
            version,
            state: Arc::new(Mutex::new(Observations::default())),
        }
    }
    pub fn writer<W>(&self, inner: W) -> ObservedWriter<W> {
        ObservedWriter {
            inner,
            observer: self.clone(),
            pending: Vec::new(),
            failed: false,
            active: false,
        }
    }
    pub fn observed(
        &self,
        connection: acp::ConnectionId,
        version: u32,
        method: &str,
        id: &Value,
    ) -> bool {
        if connection != self.connection || version != self.version {
            return false;
        }
        let state = self.state.lock().unwrap();
        if state.invalid || state.active_writers != 0 {
            return false;
        }
        let mut matches = state
            .flushed
            .iter()
            .filter(|(_, candidate)| candidate == id);
        matches.next().is_some_and(|(actual, _)| actual == method) && matches.next().is_none()
    }
}

pub struct ObservedWriter<W> {
    inner: W,
    observer: Observer,
    pending: Vec<u8>,
    failed: bool,
    active: bool,
}
impl<W> ObservedWriter<W> {
    #[cfg(test)]
    pub(crate) fn inner_mut_for_test(&mut self) -> &mut W {
        &mut self.inner
    }
    fn invalidate(&mut self) {
        self.failed = true;
        self.pending.clear();
        let mut state = self.observer.state.lock().unwrap();
        state.invalid = true;
        state.flushed.clear();
        if self.active {
            state.active_writers = state.active_writers.saturating_sub(1);
            self.active = false;
        }
    }
    fn begin_frame(&mut self) -> bool {
        let mut state = self.observer.state.lock().unwrap();
        if state.invalid {
            return false;
        }
        if !self.active {
            let Some(active) = state.active_writers.checked_add(1) else {
                state.invalid = true;
                return false;
            };
            state.active_writers = active;
            self.active = true;
        }
        true
    }
}
impl<W> Drop for ObservedWriter<W> {
    fn drop(&mut self) {
        if self.active {
            self.invalidate();
        }
    }
}
impl<W: AsyncWrite + Unpin> AsyncWrite for ObservedWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.failed || bytes.len() > MAX_FRAME.saturating_sub(self.pending.len()) {
            self.invalidate();
            return Poll::Ready(Err(io::Error::other("observer frame limit")));
        }
        if !bytes.is_empty() && !self.begin_frame() {
            self.invalidate();
            return Poll::Ready(Err(io::Error::other("observer invalidated")));
        }
        match Pin::new(&mut self.inner).poll_write(cx, bytes) {
            Poll::Ready(Ok(count)) => {
                if count == 0 && !bytes.is_empty() {
                    self.invalidate();
                }
                self.pending.extend_from_slice(&bytes[..count]);
                Poll::Ready(Ok(count))
            }
            Poll::Ready(Err(error)) => {
                self.invalidate();
                Poll::Ready(Err(error))
            }
            Poll::Pending => Poll::Pending,
        }
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.failed || self.observer.state.lock().unwrap().invalid {
            return Poll::Ready(Err(io::Error::other("observer invalidated")));
        }
        match Pin::new(&mut self.inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                if self.pending.is_empty() {
                    if self.active {
                        self.invalidate();
                        return Poll::Ready(Err(io::Error::other("observer incomplete frame")));
                    }
                    return Poll::Ready(Ok(()));
                }
                if !self.pending.ends_with(b"\n") {
                    self.invalidate();
                    return Poll::Ready(Err(io::Error::other("observer incomplete frame")));
                }
                let value: Value = match serde_json::from_slice(&self.pending) {
                    Ok(value) => value,
                    Err(_) => {
                        self.invalidate();
                        return Poll::Ready(Err(io::Error::other("observer invalid frame")));
                    }
                };
                self.pending.clear();
                let messages: &[Value] = match &value {
                    Value::Array(items) => items,
                    _ => std::slice::from_ref(&value),
                };
                let mut found = Vec::new();
                let mut invalid = false;
                for message in messages {
                    if let (Some(method), Some(id)) = (
                        message.get("method").and_then(Value::as_str),
                        message.get("id"),
                    ) {
                        let valid_id =
                            id.is_i64() || id.as_str().is_some_and(|id| id.len() <= MAX_IDENTIFIER);
                        if !valid_id
                            || method.len() > MAX_IDENTIFIER
                            || found.len() >= MAX_OBSERVATIONS
                        {
                            invalid = true;
                            break;
                        }
                        found.push((method.to_owned(), id.clone()));
                    }
                }
                let mut state = self.observer.state.lock().unwrap();
                if state.invalid
                    || !self.active
                    || state.active_writers == 0
                    || invalid
                    || found.len() > MAX_OBSERVATIONS.saturating_sub(state.flushed.len())
                {
                    drop(state);
                    self.invalidate();
                    return Poll::Ready(Err(io::Error::other("observer result limit")));
                }
                state.flushed.extend(found);
                state.active_writers -= 1;
                drop(state);
                self.active = false;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => {
                self.invalidate();
                Poll::Ready(Err(error))
            }
            Poll::Pending => Poll::Pending,
        }
    }
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.inner).poll_close(cx) {
            Poll::Ready(Err(error)) => {
                self.invalidate();
                Poll::Ready(Err(error))
            }
            Poll::Ready(Ok(())) => {
                if self.active {
                    self.invalidate();
                }
                Poll::Ready(Ok(()))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}
