//! Bounded reads of the existing child metadata format for live projection.
//! Fork/replay continue to use the complete persisted record.
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use protocol::{ContentBudget, ContentReservation};
use serde::Deserialize;
use tools::{AgentSnapshot, AgentStatus};

#[derive(Deserialize)]
pub(super) struct LiveRecord {
    pub version: u32,
    pub root_session_id: String,
    pub parent_session_id: String,
    #[serde(default)]
    pub history_only: bool,
    pub snapshot: AgentSnapshot,
}
#[derive(Deserialize)]
struct MinimalRecord {
    version: u32,
    root_session_id: String,
    parent_session_id: String,
    #[serde(default)]
    history_only: bool,
    snapshot: MinimalSnapshot,
}
#[derive(Deserialize)]
struct MinimalSnapshot {
    root_session_id: String,
    session_id: String,
    parent_session_id: String,
    canonical_path: String,
    task_name: String,
    role_name: String,
    status: AgentStatus,
    resident: bool,
    resumable: bool,
    last_turn_id: Option<String>,
    message: Option<String>,
    result_truncated: bool,
    session_path: Option<String>,
    reload_failure: Option<String>,
}
impl From<MinimalRecord> for LiveRecord {
    fn from(record: MinimalRecord) -> Self {
        let s = record.snapshot;
        Self {
            version: record.version,
            root_session_id: record.root_session_id,
            parent_session_id: record.parent_session_id,
            history_only: record.history_only,
            snapshot: AgentSnapshot {
                root_session_id: s.root_session_id,
                session_id: s.session_id,
                parent_session_id: s.parent_session_id,
                canonical_path: s.canonical_path,
                task_name: s.task_name,
                role_name: s.role_name,
                status: s.status,
                resident: s.resident,
                resumable: s.resumable,
                last_turn_id: s.last_turn_id,
                active_turn_id: None,
                message: s.message,
                result_truncated: s.result_truncated,
                session_path: s.session_path,
                reload_failure: s.reload_failure,
                task_line: None,
                activity_name: None,
                activity_summary: None,
                segment_started_at: None,
                segment_elapsed_ms: None,
                waiting_for_approval: false,
                can_background_bash: true,
            },
        }
    }
}

const BUFFER: usize = 8192;
const DEPTH: usize = 128;
const KEY: usize = 128;
#[derive(Clone, Copy, Default)]
struct Frame {
    object: bool,
    key: bool,
    selected: bool,
    root: bool,
    snapshot: bool,
    value_selected: bool,
    value_snapshot: bool,
}

fn invalid() -> String {
    "invalid child metadata".into()
}

/// The format has only two selected object boundaries: the record and snapshot.
/// Unknown values are subsequently consumed by serde's IgnoredAny (including
/// its non-allocating ignore_str path). This fixed scanner pays selected strings,
/// JSON containers and the parser's scratch before constructing either DTO.
fn selected_bound(
    reader: &mut impl Read,
    minimal: bool,
    limit: usize,
) -> Result<(usize, u64), String> {
    let mut stack = [Frame::default(); DEPTH];
    let mut depth = 0usize;
    let mut quote = false;
    let mut escaped = false;
    let mut capture = false;
    let mut key = [0u8; KEY];
    let mut key_len = 0;
    let mut bound = 0usize;
    let mut length = 0u64;
    let mut buffer = [0u8; BUFFER];
    loop {
        let n = reader.read(&mut buffer).map_err(|_| invalid())?;
        if n == 0 {
            break;
        }
        length = length.checked_add(n as u64).ok_or_else(invalid)?;
        for &byte in &buffer[..n] {
            let frame = depth.checked_sub(1).map(|i| stack[i]).unwrap_or_default();
            let selected = frame.selected || frame.value_selected;
            if selected {
                bound = bound.saturating_add(4);
                if !quote && matches!(byte, b'{' | b'[' | b',' | b':') {
                    bound = bound.saturating_add(128);
                }
                if bound > limit {
                    return Err("child projection content budget exceeded".into());
                }
            }
            if quote {
                if capture {
                    if key_len == KEY {
                        return Err(invalid());
                    }
                    key[key_len] = byte;
                    key_len += 1;
                }
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quote = false;
                    if capture {
                        let name: String =
                            serde_json::from_slice(&key[..key_len]).map_err(|_| invalid())?;
                        let current = &mut stack[depth - 1];
                        current.value_snapshot = current.root && name == "snapshot";
                        current.value_selected = if current.root {
                            matches!(
                                name.as_str(),
                                "version"
                                    | "root_session_id"
                                    | "parent_session_id"
                                    | "history_only"
                            )
                        } else {
                            matches!(
                                name.as_str(),
                                "root_session_id"
                                    | "session_id"
                                    | "parent_session_id"
                                    | "canonical_path"
                                    | "task_name"
                                    | "role_name"
                                    | "status"
                                    | "resident"
                                    | "resumable"
                                    | "last_turn_id"
                                    | "message"
                                    | "result_truncated"
                                    | "session_path"
                                    | "reload_failure"
                            )
                        };
                    }
                    if depth > 0 {
                        stack[depth - 1].key = false;
                    }
                }
                continue;
            }
            match byte {
                b'"' => {
                    quote = true;
                    capture =
                        frame.object && frame.key && (frame.root || (minimal && frame.snapshot));
                    key_len = 0;
                    if capture {
                        key[0] = b'"';
                        key_len = 1;
                    }
                }
                b'{' | b'[' => {
                    if depth == DEPTH {
                        return Err(invalid());
                    }
                    let snapshot = frame.value_snapshot;
                    stack[depth] = Frame {
                        object: byte == b'{',
                        key: byte == b'{',
                        root: depth == 0,
                        snapshot,
                        selected: selected || (snapshot && !minimal),
                        ..Frame::default()
                    };
                    depth += 1;
                }
                b'}' | b']' => {
                    depth = depth.checked_sub(1).ok_or_else(invalid)?;
                }
                b',' if depth > 0 => {
                    let current = &mut stack[depth - 1];
                    current.key = current.object;
                    current.value_selected = false;
                    current.value_snapshot = false;
                }
                _ => {}
            }
        }
    }
    if quote || depth != 0 {
        return Err(invalid());
    }
    Ok((bound, length))
}

pub(super) fn read(
    path: &Path,
    minimal: bool,
    budget: &Arc<ContentBudget>,
) -> Result<(LiveRecord, ContentReservation), String> {
    // All fixed buffers, key scratch, fixed nesting storage and DTO layout are
    // admitted before open/read. The single fd prevents path substitution.
    let fixed = budget
        .try_reserve(
            0,
            BUFFER * 2
                + std::mem::size_of::<[Frame; DEPTH]>()
                + KEY * 4
                + std::mem::size_of::<LiveRecord>(),
        )
        .map_err(|_| "child projection content budget exceeded".to_owned())?;
    let mut file: File =
        chat::SessionTransactions::open_owned_regular(path).map_err(|_| invalid())?;
    let before = file.metadata().map_err(|_| invalid())?;
    if !before.is_file() {
        return Err("unsafe child metadata".into());
    }
    let (bound, length) = selected_bound(&mut file, minimal, budget.snapshot().max_bytes)?;
    if before.len() != length {
        return Err("child metadata changed".into());
    }
    let hold = budget
        .try_reserve(0, bound)
        .map_err(|_| "child projection content budget exceeded".to_owned())?;
    file.seek(SeekFrom::Start(0)).map_err(|_| invalid())?;
    let mut limited = (&mut file).take(length.saturating_add(1));
    let record = {
        let reader = BufReader::with_capacity(BUFFER, &mut limited);
        let mut parser = serde_json::Deserializer::from_reader(reader);
        let record = if minimal {
            LiveRecord::from(MinimalRecord::deserialize(&mut parser).map_err(|_| invalid())?)
        } else {
            LiveRecord::deserialize(&mut parser).map_err(|_| invalid())?
        };
        parser.end().map_err(|_| invalid())?;
        record
    };
    if limited.limit() != 1 {
        return Err("child metadata changed".into());
    }
    let after = file.metadata().map_err(|_| invalid())?;
    if after.len() != length || before.modified().ok() != after.modified().ok() {
        return Err("child metadata changed".into());
    }
    drop(fixed);
    Ok((record, hold))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn value() -> serde_json::Value {
        serde_json::json!({"version":1,"root_session_id":"root","parent_session_id":"parent","history_only":false,
            "creation_config":{"endpoint":"private".repeat(200_000)},
            "snapshot":{"root_session_id":"root","session_id":"aa","parent_session_id":"parent",
                "canonical_path":"/root/aa","task_name":"aa","role_name":"worker",
                "last_turn_id":"turn","status":"completed",
                "resident":true,"resumable":true,"message":"done","result_truncated":false,
                "session_path":null,"reload_failure":null,"task_line":"title"}})
    }
    #[test]
    fn targeted_metadata_skips_private_configuration_but_pays_live_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aa.meta.json");
        let budget = ContentBudget::new(32, 64 * 1024);
        let mut input = value();
        std::fs::write(&path, serde_json::to_vec(&input).unwrap()).unwrap();
        let (record, hold) = read(&path, false, &budget).unwrap();
        assert_eq!(record.snapshot.task_line.as_deref(), Some("title"));
        drop((record, hold));
        assert_eq!(budget.snapshot().bytes, 0);
        input["snapshot"]["task_line"] = serde_json::json!("large title".repeat(20_000));
        input["snapshot"]["activity_summary"] = serde_json::json!("large activity".repeat(20_000));
        std::fs::write(&path, serde_json::to_vec(&input).unwrap()).unwrap();
        assert!(read(&path, false, &budget).is_err());
        assert_eq!(budget.snapshot().bytes, 0);
        let (record, hold) = read(&path, true, &budget).unwrap();
        assert!(record.snapshot.task_line.is_none());
        assert!(record.snapshot.activity_summary.is_none());
        assert_eq!(record.snapshot.message.as_deref(), Some("done"));
        drop((record, hold));
        assert_eq!(budget.snapshot().bytes, 0);
    }
    #[test]
    fn targeted_metadata_bounds_keys_depth_and_requires_complete_unique_dto() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aa.meta.json");
        let budget = ContentBudget::new(32, 64 * 1024);
        let valid = serde_json::to_string(&value()).unwrap();
        for malformed in [
            format!("{valid} true"),
            valid.replacen("\"version\":1", "\"version\":1,\"version\":1", 1),
            format!("{{\"{}\":null}}", "k".repeat(KEY)),
            format!(
                "{{\"unknown\":{}0{}}}",
                "[".repeat(DEPTH),
                "]".repeat(DEPTH)
            ),
        ] {
            std::fs::write(&path, malformed).unwrap();
            assert!(read(&path, true, &budget).is_err());
            assert_eq!(budget.snapshot().bytes, 0);
        }
        let escaped = valid.replacen("\"snapshot\"", "\"snap\\u0073hot\"", 1);
        std::fs::write(&path, escaped).unwrap();
        let (record, hold) = read(&path, true, &budget).unwrap();
        assert_eq!(record.snapshot.session_id, "aa");
        drop((record, hold));
        assert_eq!(budget.snapshot().bytes, 0);
        #[cfg(unix)]
        {
            let link = dir.path().join("link.meta.json");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(read(&link, false, &budget).is_err());
            assert!(read(dir.path(), false, &budget).is_err());
            assert_eq!(budget.snapshot().bytes, 0);
        }
    }
}
