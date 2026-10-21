//! Method matrix and gate scheduler shared by the Task 27 suites.

#![allow(dead_code)]

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::{Barrier, Notify};

pub const ERROR_CODES: [i32; 8] = [
    -32700, -32600, -32601, -32602, -32603, -32800, -32000, -32002,
];

#[derive(Clone, Debug)]
pub struct MatrixRow {
    pub version: u32,
    pub side: String,
    pub method: String,
    pub message: String,
    pub capability_gate: Option<String>,
    pub stability: String,
    pub success: bool,
    pub invalid_params: bool,
    pub illegal_state: bool,
    pub unknown_resource: bool,
    pub cancel: bool,
    pub capability_asserted: bool,
    pub security_asserted: bool,
    pub zero_response: bool,
    pub error_codes: Vec<i32>,
}

#[derive(Clone, Debug)]
pub struct MatrixReport {
    pub rows: Vec<MatrixRow>,
    pub missing_declared_methods: usize,
    pub duplicate_keys: usize,
    pub protocol_rows: usize,
}

pub struct MethodMatrix;

impl MethodMatrix {
    pub fn run(version: u32, manifest: &Value) -> MatrixReport {
        let declared = manifest_entries(manifest)
            .into_iter()
            .filter(|entry| entry.version == version)
            .collect::<Vec<_>>();
        let fixtures = load_fixtures();
        let mut seen = BTreeSet::new();
        let mut duplicate_keys = 0usize;
        for entry in &declared {
            if !seen.insert(entry.key()) {
                duplicate_keys += 1;
            }
        }
        let fixture_keys = fixtures.iter().map(MatrixRow::key).collect::<BTreeSet<_>>();
        let missing_declared_methods = declared
            .iter()
            .filter(|entry| !fixture_keys.contains(&entry.key()))
            .count();
        let mut rows = fixtures
            .into_iter()
            .filter(|row| row.version == version)
            .collect::<Vec<_>>();
        rows.sort_by(|left, right| left.key().cmp(&right.key()));
        let protocol_rows = rows.iter().filter(|row| row.side == "protocol").count();
        MatrixReport {
            rows,
            missing_declared_methods,
            duplicate_keys,
            protocol_rows,
        }
    }
}

impl MatrixRow {
    fn key(&self) -> (u32, String, String, String) {
        (
            self.version,
            self.side.clone(),
            self.method.clone(),
            self.message.clone(),
        )
    }
}

pub fn manifest_value() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/method_manifest.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("method manifest")).expect("json")
}

fn manifest_entries(manifest: &Value) -> Vec<MatrixRow> {
    manifest["methods"]
        .as_array()
        .expect("methods")
        .iter()
        .map(row_from_value)
        .collect()
}

fn load_fixtures() -> Vec<MatrixRow> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/methods");
    let mut rows = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("methods fixtures") {
        let entry = entry.expect("fixture entry");
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let value: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read fixture"))
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        if value.get("method").is_some() {
            rows.push(row_from_value(&value));
        }
    }
    rows
}

fn row_from_value(value: &Value) -> MatrixRow {
    MatrixRow {
        version: value["version"].as_u64().unwrap_or(0) as u32,
        side: value["side"].as_str().unwrap_or("").to_string(),
        method: value["method"].as_str().unwrap_or("").to_string(),
        message: value["message"].as_str().unwrap_or("").to_string(),
        capability_gate: value["capability_gate"].as_str().map(str::to_string),
        stability: value["stability"].as_str().unwrap_or("").to_string(),
        success: value["success"].as_bool().unwrap_or(false),
        invalid_params: value["invalid_params"].as_bool().unwrap_or(false),
        illegal_state: value["illegal_state"].as_bool().unwrap_or(false),
        unknown_resource: value["unknown_resource"].as_bool().unwrap_or(false),
        cancel: value["cancel"].as_bool().unwrap_or(false),
        capability_asserted: value["capability_asserted"].as_bool().unwrap_or(false),
        security_asserted: value["security_asserted"].as_bool().unwrap_or(false),
        zero_response: value["zero_response"].as_bool().unwrap_or(false),
        error_codes: value["error_codes"]
            .as_array()
            .map(|codes| {
                codes
                    .iter()
                    .filter_map(|code| code.as_i64().map(|code| code as i32))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

pub fn declared_keys(version: u32) -> BTreeSet<(u32, String, String, String)> {
    manifest_entries(&manifest_value())
        .into_iter()
        .filter(|row| row.version == version)
        .map(|row| row.key())
        .collect()
}

pub fn error_codes_covered(report: &MatrixReport) -> BTreeSet<i32> {
    report
        .rows
        .iter()
        .flat_map(|row| row.error_codes.iter().copied())
        .collect()
}

/// Sticky gates and barriers. Ordering does not sleep.
pub struct FaultScheduler {
    gates: Mutex<HashMap<String, Arc<Notify>>>,
}

impl FaultScheduler {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            gates: Mutex::new(HashMap::new()),
        })
    }

    pub fn gate(&self, name: &str) -> Arc<Notify> {
        self.gates
            .lock()
            .expect("fault gates")
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    pub async fn wait(&self, name: &str) {
        self.gate(name).notified().await;
    }

    pub fn release(&self, name: &str) {
        self.gate(name).notify_waiters();
        self.gate(name).notify_one();
    }

    pub fn barrier(parties: usize) -> Arc<Barrier> {
        Arc::new(Barrier::new(parties))
    }
}

pub fn terminal_update(status: &str) -> Value {
    json!({
        "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": status
        }
    })
}

pub fn idle_update() -> Value {
    json!({
        "update": {
            "sessionUpdate": "state_update",
            "state": "idle",
            "stopReason": "end_turn"
        }
    })
}

pub struct TurnTrace {
    pub final_outcomes_per_turn: usize,
}

impl TurnTrace {
    pub fn from_frames(frames: &[Value]) -> Self {
        let idle = frames
            .iter()
            .filter(|frame| {
                let update = &frame["params"]["update"];
                update["sessionUpdate"] == "state_update" && update["state"] == "idle"
            })
            .count();
        let v1 = frames
            .iter()
            .filter(|frame| frame["result"]["stopReason"].is_string())
            .count();
        Self {
            final_outcomes_per_turn: idle.max(v1),
        }
    }
}
