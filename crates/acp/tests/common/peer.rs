//! Raw JSON-RPC peer. The agent side is the real SDK; this side only writes frames.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use super::trace::Trace;

pub struct Peer {
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    incoming: mpsc::UnboundedReceiver<PeerEvent>,
    buffer: VecDeque<Value>,
    trace: Trace,
    next_id: u64,
    sent_count: usize,
    first_sent: Option<Vec<u8>>,
    sent_provenance: Option<Vec<Vec<u8>>>,
    clean_eof: bool,
    complete_frames: bool,
    reader_complete: Arc<AtomicBool>,
    pub crlf: bool,
}

enum PeerEvent {
    Frame { value: Value, complete: bool },
    Closed { clean_eof: bool },
}

impl Peer {
    pub fn spawn(
        reader: tokio::io::ReadHalf<tokio::io::DuplexStream>,
        writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ) -> Self {
        let (tx, incoming) = mpsc::unbounded_channel();
        let reader_complete = Arc::new(AtomicBool::new(true));
        let observed_complete = reader_complete.clone();
        tokio::spawn(async move {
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
                        let terminated = line.ends_with('\n');
                        delimited &= terminated;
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
            writer,
            incoming,
            buffer: VecDeque::new(),
            trace: Trace::default(),
            next_id: 1,
            sent_count: 0,
            first_sent: None,
            sent_provenance: None,
            clean_eof: false,
            complete_frames: true,
            reader_complete,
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
    }

    pub fn captured_sent_frames(&self) -> Option<Vec<Value>> {
        let frames = self.sent_provenance.as_ref()?;
        if frames.len() != self.sent_count {
            return None;
        }
        frames
            .iter()
            .map(|frame| {
                if !frame.ends_with(b"\n") {
                    return None;
                }
                serde_json::from_slice(frame).ok()
            })
            .collect()
    }

    pub fn observed_clean_eof(&self) -> bool {
        self.clean_eof
    }

    pub fn observed_complete_frames(&self) -> bool {
        self.complete_frames && self.reader_complete.load(Ordering::Acquire)
    }

    fn remember_sent(&mut self, bytes: &[u8]) {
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

    pub async fn send_value(&mut self, value: Value) {
        self.write_value(&value).await;
    }

    pub async fn write_raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).await.expect("write raw frame");
        self.writer.flush().await.expect("flush raw frame");
        self.remember_sent(bytes);
    }

    /// Test-only: report whether the client write half actually shut down.
    pub async fn try_shutdown(&mut self) -> std::io::Result<()> {
        self.writer.shutdown().await
    }

    /// Close the client write half so the agent observes incoming EOF.
    pub async fn shutdown(&mut self) {
        let _ = self.writer.shutdown().await;
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.begin_call(method, params).await;
        self.wait_id(&id, Duration::from_secs(10)).await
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
                Ok(Some(PeerEvent::Frame { value, complete })) => self.push_frame(value, complete),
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

    pub async fn collect(&mut self) -> Vec<Value> {
        let start = self.trace.frames.len();
        let idle = Duration::from_millis(200);
        loop {
            match tokio::time::timeout(idle, self.incoming.recv()).await {
                Ok(Some(PeerEvent::Frame { value, complete })) => self.push_frame(value, complete),
                Ok(Some(PeerEvent::Closed { clean_eof })) => {
                    self.trace.closed = true;
                    self.clean_eof = clean_eof;
                    self.complete_frames &= clean_eof;
                    break;
                }
                Ok(None) => {
                    self.trace.closed = true;
                    self.complete_frames = false;
                    break;
                }
                Err(_) => break,
            }
        }
        self.trace.frames[start..].to_vec()
    }

    pub async fn wait_update(&mut self, kind: &str) -> Value {
        loop {
            match tokio::time::timeout(Duration::from_secs(3), self.incoming.recv()).await {
                Ok(Some(PeerEvent::Frame {
                    value: frame,
                    complete,
                })) => {
                    let matched = frame["method"] == "session/update"
                        && frame["params"]["update"]["sessionUpdate"] == kind;
                    self.push_frame(frame.clone(), complete);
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

    fn push_frame(&mut self, frame: Value, complete: bool) {
        self.complete_frames &= complete;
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
        let mut bytes = serde_json::to_vec(value).expect("serialize frame");
        if self.crlf {
            bytes.extend_from_slice(b"\r\n");
        } else {
            bytes.push(b'\n');
        }
        let mid = (bytes.len() / 2).max(1).min(bytes.len());
        self.writer
            .write_all(&bytes[..mid])
            .await
            .expect("write frame prefix");
        tokio::task::yield_now().await;
        self.writer
            .write_all(&bytes[mid..])
            .await
            .expect("write frame suffix");
        self.writer.flush().await.expect("flush frame");
        self.remember_sent(&bytes);
    }

    fn trace_text(&self) -> String {
        serde_json::to_string(&self.trace.frames).unwrap_or_default()
    }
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
