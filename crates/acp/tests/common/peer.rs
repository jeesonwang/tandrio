//! Raw JSON-RPC peer. The agent side is the real SDK; this side only writes frames.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::task::AbortOnDropHandle;

use super::trace::Trace;

pub struct Peer {
    writer: Box<dyn tokio::io::AsyncWrite + Unpin + Send + Sync>,
    _reader: AbortOnDropHandle<()>,
    write_in_progress: bool,
    write_abandoned: bool,
    incoming: mpsc::UnboundedReceiver<PeerEvent>,
    buffer: VecDeque<Value>,
    trace: Trace,
    complete_frame_times: Vec<Option<Instant>>,
    next_id: u64,
    sent_count: usize,
    first_sent: Option<Vec<u8>>,
    sent_provenance: Option<Vec<Vec<u8>>>,
    sent_at_dispatch: Option<Vec<usize>>,
    shutdown_succeeded: bool,
    clean_eof: bool,
    complete_frames: bool,
    reader_complete: Arc<AtomicBool>,
    strict_reader_complete: Arc<AtomicBool>,
    pub crlf: bool,
}

/// A single resumable test-client response. A cancelled poll retains the
/// exact byte offset accepted by the duplex stream.
pub struct PendingReply(std::io::Cursor<Vec<u8>>);

impl PendingReply {
    async fn write_to(
        &mut self,
        writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    ) -> std::io::Result<()> {
        writer.write_all_buf(&mut self.0).await?;
        writer.flush().await
    }
}

enum PeerEvent {
    Frame {
        value: Value,
        complete: bool,
        received: Instant,
    },
    Closed {
        clean_eof: bool,
    },
}

impl Peer {
    pub fn spawn(
        reader: tokio::io::ReadHalf<tokio::io::DuplexStream>,
        writer: impl tokio::io::AsyncWrite + Unpin + Send + Sync + 'static,
    ) -> Self {
        let (tx, incoming) = mpsc::unbounded_channel();
        let reader_complete = Arc::new(AtomicBool::new(true));
        let observed_complete = reader_complete.clone();
        let strict_reader_complete = Arc::new(AtomicBool::new(true));
        let strict_complete = strict_reader_complete.clone();
        // Both halves own the duplex stream. An idle read must not keep the
        // agent connected after the test client goes away.
        let task = tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            let mut delimited = true;
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => {
                        let _ = tx.send(PeerEvent::Closed {
                            clean_eof: delimited,
                        });
                        break;
                    }
                    Ok(_) => {
                        let received = Instant::now();
                        let terminated = line.ends_with('\n');
                        delimited &= terminated;
                        if single_line_payload(line.as_bytes()).is_none() {
                            strict_complete.store(false, Ordering::Release);
                        }
                        if !terminated {
                            observed_complete.store(false, Ordering::Release);
                        }
                        let line = line
                            .strip_suffix('\n')
                            .unwrap_or(&line)
                            .trim_end_matches('\r');
                        if line.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<Value>(line) {
                            Ok(value) => {
                                if tx
                                    .send(PeerEvent::Frame {
                                        value,
                                        complete: terminated,
                                        received,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Err(_) => {
                                observed_complete.store(false, Ordering::Release);
                                let _ = tx.send(PeerEvent::Frame {
                                    value: json!({
                                        "error": {"code": -32700, "message": "client failed to parse a frame"}
                                    }),
                                    complete: false,
                                    received,
                                });
                            }
                        }
                    }
                    Err(_) => {
                        observed_complete.store(false, Ordering::Release);
                        let _ = tx.send(PeerEvent::Closed { clean_eof: false });
                        break;
                    }
                }
            }
        });
        Self {
            writer: Box::new(writer),
            _reader: AbortOnDropHandle::new(task),
            write_in_progress: false,
            write_abandoned: false,
            incoming,
            buffer: VecDeque::new(),
            trace: Trace::default(),
            complete_frame_times: Vec::new(),
            next_id: 1,
            sent_count: 0,
            first_sent: None,
            sent_provenance: None,
            sent_at_dispatch: None,
            shutdown_succeeded: false,
            clean_eof: false,
            complete_frames: true,
            reader_complete,
            strict_reader_complete,
            crlf: false,
        }
    }

    pub fn trace(&self) -> &Trace {
        &self.trace
    }

    /// Evidence of one complete, successfully flushed client frame. Large
    /// frames are not copied into this test-only provenance record.
    pub fn sole_sent_frame(&self) -> Option<&[u8]> {
        (self.sent_count == 1)
            .then_some(self.first_sent.as_deref())
            .flatten()
            .filter(|frame| frame.ends_with(b"\n"))
    }

    pub fn sent_frame_count(&self) -> usize {
        self.sent_count
    }

    /// Opt in before the first write. Tests outside the evidence runner do
    /// not retain a second copy of their potentially large input frames.
    pub fn capture_sent_frames(&mut self) {
        assert_eq!(
            self.sent_count, 0,
            "capture must begin before the first write"
        );
        self.sent_provenance = Some(Vec::new());
        self.sent_at_dispatch = self.trace.frames.is_empty().then(Vec::new);
    }

    pub fn captured_sent_frames(&self) -> Option<Vec<Value>> {
        let frames = self.sent_provenance.as_ref()?;
        if frames.len() != self.sent_count {
            return None;
        }
        frames
            .iter()
            .map(|frame| {
                frame.strip_suffix(b"\n")?;
                serde_json::from_slice(frame).ok()
            })
            .collect()
    }

    pub fn strict_sent_frames(&self) -> Option<Vec<Value>> {
        if self.write_in_progress || self.write_abandoned {
            return None;
        }
        let frames = self.sent_provenance.as_ref()?;
        if frames.len() != self.sent_count {
            return None;
        }
        frames
            .iter()
            .map(|frame| serde_json::from_slice(single_line_payload(frame)?).ok())
            .collect()
    }

    pub fn sealed_dispatch_counts(&self) -> Option<&[usize]> {
        if !self.shutdown_succeeded
            || !self.observed_clean_eof()
            || !self.observed_complete_frames()
            || !self.strict_reader_complete.load(Ordering::Acquire)
            || self.write_in_progress
            || self.write_abandoned
            || self.sent_provenance.is_none()
        {
            return None;
        }
        self.sent_at_dispatch
            .as_deref()
            .filter(|counts| counts.len() == self.trace.frames.len())
    }

    pub fn observed_clean_eof(&self) -> bool {
        self.clean_eof
    }

    pub fn observed_complete_frames(&self) -> bool {
        self.complete_frames && self.reader_complete.load(Ordering::Acquire)
    }

    fn begin_write(&mut self) {
        self.write_abandoned |= self.write_in_progress;
        self.write_in_progress = true;
    }

    fn remember_sent(&mut self, bytes: &[u8]) {
        self.write_in_progress = false;
        self.sent_count = self.sent_count.saturating_add(1);
        if let Some(frames) = self.sent_provenance.as_mut() {
            let total = frames.iter().map(Vec::len).sum::<usize>();
            if frames.len() >= 1024 || total.saturating_add(bytes.len()) > 1024 * 1024 {
                // Incomplete capture is never accepted as proof.
                self.sent_provenance = None;
            } else {
                frames.push(bytes.to_vec());
            }
        }
        if self.sent_count == 1 && bytes.len() <= 16 * 1024 {
            self.first_sent = Some(bytes.to_vec());
        } else if self.sent_count > 1 {
            self.first_sent = None;
        }
    }

    pub fn set_crlf(&mut self, crlf: bool) {
        self.crlf = crlf;
    }

    pub async fn begin_call(&mut self, method: &str, params: Value) -> String {
        let id = format!("c-{}", self.next_id);
        self.next_id += 1;
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
        id
    }

    pub async fn begin_call_id(&mut self, id: &str, method: &str, params: Value) {
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
    }

    pub async fn notify(&mut self, method: &str, params: Value) {
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await;
    }

    pub async fn reply(&mut self, id: &str, result: Value) {
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
        .await;
    }

    pub fn begin_resumable_reply(&mut self, id: &str, result: Value) -> PendingReply {
        let mut bytes = serde_json::to_vec(&json!({"jsonrpc":"2.0", "id":id, "result":result}))
            .expect("serialize reply");
        bytes.extend_from_slice(if self.crlf { b"\r\n" } else { b"\n" });
        self.begin_write();
        PendingReply(std::io::Cursor::new(bytes))
    }

    /// Give the reply one write opportunity before dispatching more input.
    /// write_all_buf advances the cursor even when the read branch wins.
    pub async fn drive_reply(&mut self, reply: &mut PendingReply, trace_ready: bool) -> bool {
        tokio::select! {
            biased;
            result = reply.write_to(&mut self.writer) => {
                result.expect("write and flush reply");
                self.remember_sent(reply.0.get_ref());
                true
            }
            () = std::future::ready(()), if trace_ready => false,
            event = self.incoming.recv() => {
                self.dispatch_event(event);
                false
            }
        }
    }

    pub async fn finish_reply(&mut self, mut reply: PendingReply) -> std::io::Result<()> {
        reply.write_to(&mut self.writer).await?;
        self.remember_sent(reply.0.get_ref());
        Ok(())
    }

    pub async fn send_value(&mut self, value: Value) {
        self.write_value(&value).await;
    }

    pub async fn write_raw(&mut self, bytes: &[u8]) {
        self.begin_write();
        self.writer.write_all(bytes).await.expect("write raw frame");
        self.writer.flush().await.expect("flush raw frame");
        self.remember_sent(bytes);
    }

    /// Test-only: report whether the client write half actually shut down.
    pub async fn try_shutdown(&mut self) -> std::io::Result<()> {
        let closed = self.writer.shutdown().await;
        self.shutdown_succeeded = closed.is_ok();
        closed
    }

    /// Close the client write half so the agent observes incoming EOF.
    pub async fn shutdown(&mut self) {
        let _ = self.writer.shutdown().await;
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.begin_call(method, params).await;
        self.wait_id(&id, Duration::from_secs(10)).await
    }

    pub async fn call_allowing_close(&mut self, method: &str, params: Value) -> Value {
        let id = format!("c-{}", self.next_id);
        self.next_id += 1;
        match self
            .try_write_value(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }))
            .await
        {
            Ok(()) => self.wait_id(&id, Duration::from_secs(10)).await,
            Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {
                let _ = self.collect().await;
                json!({
                    "error": {"code": -32603, "message": "connection closed"}
                })
            }
            Err(err) => panic!("write frame failed unexpectedly: {err}"),
        }
    }

    pub async fn wait_id(&mut self, id: &str, budget: Duration) -> Value {
        self.try_wait_id(id, budget)
            .await
            .unwrap_or_else(|| panic!("timed out waiting for id {id}; trace={}", self.trace_text()))
    }

    pub async fn try_wait_id(&mut self, id: &str, budget: Duration) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            if let Some(found) = self.take_id(id) {
                return Some(found);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            match tokio::time::timeout(remaining, self.incoming.recv()).await {
                Ok(Some(PeerEvent::Frame {
                    value,
                    complete,
                    received,
                })) => self.push_frame(value, complete, received),
                Ok(Some(PeerEvent::Closed { clean_eof })) => {
                    self.trace.closed = true;
                    self.clean_eof = clean_eof;
                    self.complete_frames &= clean_eof;
                    return Some(json!({
                        "error": {"code": -32603, "message": "connection closed"}
                    }));
                }
                Ok(None) => {
                    self.trace.closed = true;
                    self.complete_frames = false;
                    return Some(json!({
                        "error": {"code": -32603, "message": "connection closed"}
                    }));
                }
                Err(_) => return None,
            }
        }
    }

    /// Observe a quiet period, e.g. to detect unexpected or duplicate frames.
    pub async fn collect(&mut self) -> Vec<Value> {
        let start = self.trace.frames.len();
        let idle = Duration::from_millis(200);
        while matches!(
            tokio::time::timeout(idle, self.receive_one()).await,
            Ok(true)
        ) {}
        self.trace.frames[start..].to_vec()
    }

    /// Wait for progress, then dispatch only the backlog already available.
    /// The caller owns the overall deadline and must recheck its predicate.
    /// There is no suspension point between dispatch and returning the batch.
    pub async fn receive_batch(&mut self) -> bool {
        if self.trace.closed || !self.receive_one().await {
            return false;
        }
        // An active producer must not starve the caller or its deadline.
        for _ in 0..self.incoming.len() {
            if !self.receive_ready() {
                break;
            }
        }
        true
    }

    /// Dispatch one physical frame through the normal trace and response buffer.
    pub async fn receive_one(&mut self) -> bool {
        let event = self.incoming.recv().await;
        self.dispatch_event(event)
    }

    pub fn receive_ready(&mut self) -> bool {
        match self.incoming.try_recv() {
            Ok(event) => self.dispatch_event(Some(event)),
            Err(mpsc::error::TryRecvError::Empty) => false,
            Err(mpsc::error::TryRecvError::Disconnected) => self.dispatch_event(None),
        }
    }

    fn dispatch_event(&mut self, event: Option<PeerEvent>) -> bool {
        match event {
            Some(PeerEvent::Frame {
                value,
                complete,
                received,
            }) => {
                self.push_frame(value, complete, received);
                true
            }
            Some(PeerEvent::Closed { clean_eof }) => {
                self.trace.closed = true;
                self.clean_eof = clean_eof;
                self.complete_frames &= clean_eof;
                false
            }
            None => {
                self.trace.closed = true;
                self.complete_frames = false;
                false
            }
        }
    }

    pub async fn wait_update(&mut self, kind: &str) -> Value {
        loop {
            match tokio::time::timeout(Duration::from_secs(3), self.incoming.recv()).await {
                Ok(Some(PeerEvent::Frame {
                    value: frame,
                    complete,
                    received,
                })) => {
                    let matched = frame["method"] == "session/update"
                        && frame["params"]["update"]["sessionUpdate"] == kind;
                    self.push_frame(frame.clone(), complete, received);
                    if matched {
                        return frame;
                    }
                }
                _ => panic!("expected idle {kind} update before any prompt"),
            }
        }
    }

    pub fn take_id(&mut self, id: &str) -> Option<Value> {
        let index = self
            .buffer
            .iter()
            .position(|frame| frame_has_id(frame, id))?;
        let frame = self.buffer.remove(index).expect("indexed frame");
        Some(extract_id(&frame, id).unwrap_or(frame))
    }

    pub fn complete_frame_received(&self, index: usize) -> Option<Instant> {
        self.complete_frame_times[index]
    }

    pub fn write_interrupted(&self) -> bool {
        self.write_in_progress || self.write_abandoned
    }

    fn push_frame(&mut self, frame: Value, complete: bool, received: Instant) {
        self.complete_frame_times.push(complete.then_some(received));
        self.complete_frames &= complete;
        if let Some(counts) = &mut self.sent_at_dispatch {
            if counts.len() >= 1024 {
                self.sent_at_dispatch = None;
            } else {
                // Both this dispatch and every client write take exclusive access
                // to Peer. A response sent before dispatch can never be credited.
                counts.push(self.sent_count);
            }
        }
        self.trace.frames.push(frame.clone());
        if let Some(entries) = frame.as_array() {
            for entry in entries {
                self.buffer.push_back(entry.clone());
            }
        } else {
            self.buffer.push_back(frame);
        }
    }

    async fn write_value(&mut self, value: &Value) {
        self.try_write_value(value).await.expect("write frame");
    }

    async fn try_write_value(&mut self, value: &Value) -> std::io::Result<()> {
        let mut bytes = serde_json::to_vec(value).expect("serialize frame");
        if self.crlf {
            bytes.extend_from_slice(b"\r\n");
        } else {
            bytes.push(b'\n');
        }
        let mid = (bytes.len() / 2).max(1).min(bytes.len());
        self.begin_write();
        self.writer.write_all(&bytes[..mid]).await?;
        tokio::task::yield_now().await;
        self.writer.write_all(&bytes[mid..]).await?;
        self.writer.flush().await?;
        self.remember_sent(&bytes);
        Ok(())
    }

    fn trace_text(&self) -> String {
        serde_json::to_string(&self.trace.frames).unwrap_or_default()
    }
}

// Keep malformed JSON available to raw-envelope tests, but never attest a
// write containing multiple physical records as a single frame.
fn single_line_payload(frame: &[u8]) -> Option<&[u8]> {
    let line = frame.strip_suffix(b"\n")?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.iter().any(|byte| matches!(byte, b'\r' | b'\n'))
        || line.iter().all(u8::is_ascii_whitespace)
    {
        return None;
    }
    Some(line)
}

fn is_response(frame: &Value) -> bool {
    frame.get("result").is_some() || frame.get("error").is_some()
}

fn frame_has_id(frame: &Value, id: &str) -> bool {
    if let Some(entries) = frame.as_array() {
        return entries.iter().any(|entry| frame_has_id(entry, id));
    }
    frame["id"].as_str() == Some(id) && is_response(frame)
}

fn extract_id(frame: &Value, id: &str) -> Option<Value> {
    if let Some(entries) = frame.as_array() {
        return entries
            .iter()
            .find(|entry| entry["id"].as_str() == Some(id))
            .cloned();
    }
    if frame["id"].as_str() == Some(id) {
        Some(frame.clone())
    } else {
        None
    }
}
