//! Raw JSON-RPC peer. The agent side is the real SDK; this side only writes frames.

#![allow(dead_code)]

use std::collections::VecDeque;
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
    pub crlf: bool,
}

enum PeerEvent {
    Frame(Value),
    Closed,
}

impl Peer {
    pub fn spawn(
        reader: tokio::io::ReadHalf<tokio::io::DuplexStream>,
        writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ) -> Self {
        let (tx, incoming) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => {
                        let line = line.trim_end_matches('\r');
                        if line.is_empty() {
                            continue;
                        }
                        match serde_json::from_str::<Value>(line) {
                            Ok(value) => {
                                if tx.send(PeerEvent::Frame(value)).is_err() {
                                    break;
                                }
                            }
                            Err(_) => {
                                let _ = tx.send(PeerEvent::Frame(json!({
                                    "error": {"code": -32700, "message": "client failed to parse a frame"}
                                })));
                            }
                        }
                    }
                    _ => {
                        let _ = tx.send(PeerEvent::Closed);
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
            crlf: false,
        }
    }

    pub fn trace(&self) -> &Trace {
        &self.trace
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
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            if let Some(found) = self.take_id(id) {
                return found;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!("timed out waiting for id {id}; trace={}", self.trace_text());
            }
            match tokio::time::timeout(remaining, self.incoming.recv()).await {
                Ok(Some(PeerEvent::Frame(frame))) => self.push_frame(frame),
                Ok(Some(PeerEvent::Closed)) | Ok(None) => {
                    self.trace.closed = true;
                    return json!({
                        "error": {"code": -32603, "message": "connection closed"}
                    });
                }
                Err(_) => panic!("timed out waiting for id {id}; trace={}", self.trace_text()),
            }
        }
    }

    pub async fn collect(&mut self) -> Vec<Value> {
        let start = self.trace.frames.len();
        let idle = Duration::from_millis(200);
        loop {
            match tokio::time::timeout(idle, self.incoming.recv()).await {
                Ok(Some(PeerEvent::Frame(frame))) => self.push_frame(frame),
                Ok(Some(PeerEvent::Closed)) | Ok(None) => {
                    self.trace.closed = true;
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
                Ok(Some(PeerEvent::Frame(frame))) => {
                    let matched = frame["method"] == "session/update"
                        && frame["params"]["update"]["sessionUpdate"] == kind;
                    self.push_frame(frame.clone());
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

    fn push_frame(&mut self, frame: Value) {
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
