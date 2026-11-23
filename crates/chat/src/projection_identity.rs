//! Targeted public association identity reads. The caller holds JOURNAL_IO.
use crate::{ChatError, ChatResult, SessionTransactions};
use protocol::{ContentBudget, ContentReservation};
use serde::Deserialize;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

#[derive(Deserialize)]
struct IdentityLine {
    schema_version: Option<u32>,
    #[serde(rename = "type")]
    kind: Option<String>,
    payload: Option<IdentityPayload>,
}
#[derive(Deserialize)]
struct IdentityPayload {
    #[serde(rename = "acpChildAssociation")]
    association: Option<u32>,
    #[serde(rename = "parentPath")]
    parent: Option<String>,
    #[serde(rename = "agentId")]
    agent: Option<String>,
    #[serde(rename = "wireId")]
    wire: Option<String>,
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

fn invalid() -> ChatError {
    ChatError::PersistenceFailed("invalid projection identity journal".into())
}

/// Only journal header/record tags and the identity payload are decoded.
/// Unknown values are subsequently consumed by serde's IgnoredAny (including
/// its non-allocating ignore_str path). This fixed scanner pays selected strings,
/// JSON containers and the parser's scratch before constructing either DTO.
fn selected_bound(reader: &mut impl Read, limit: usize) -> ChatResult<(usize, u64)> {
    let mut stack = [Frame::default(); DEPTH];
    let mut depth = 0usize;
    let mut quote = false;
    let mut escaped = false;
    let mut capture = false;
    let mut key = [0u8; KEY];
    let mut key_len = 0;
    let mut bound = 0usize;
    let mut max_bound = 0usize;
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
                    return Err(ChatError::ContentBudgetExceeded);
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
                        current.value_snapshot = current.root && name == "payload";
                        current.value_selected = if current.root {
                            matches!(name.as_str(), "type" | "schema_version")
                        } else {
                            matches!(
                                name.as_str(),
                                "acpChildAssociation" | "parentPath" | "agentId" | "wireId"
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
                    capture = frame.object && frame.key && (frame.root || frame.snapshot);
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
                        selected,
                        ..Frame::default()
                    };
                    depth += 1;
                }
                b'}' | b']' => {
                    depth = depth.checked_sub(1).ok_or_else(invalid)?;
                    if depth == 0 {
                        max_bound = max_bound.max(bound);
                        bound = 0;
                    }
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
    Ok((max_bound, length))
}

pub(crate) fn read(
    path: &Path,
    parent: &Path,
    agent: &str,
    budget: &Arc<ContentBudget>,
) -> ChatResult<(Option<String>, ContentReservation)> {
    let fixed = budget
        .try_reserve(
            0,
            BUFFER * 2
                + std::mem::size_of::<[Frame; DEPTH]>()
                + KEY * 4
                + std::mem::size_of::<IdentityLine>(),
        )
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
    let mut file = match SessionTransactions::open_owned_regular(path) {
        Ok(file) => file,
        Err(ChatError::Io(ref e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                None,
                budget
                    .try_reserve(0, 0)
                    .map_err(|_| ChatError::ContentBudgetExceeded)?,
            ))
        }
        Err(e) => return Err(e),
    };
    let before = file.metadata()?;
    let (bound, length) = selected_bound(&mut file, budget.snapshot().max_bytes)?;
    if before.len() != length {
        return Err(ChatError::ConcurrentMutation);
    }
    let mut hold = budget
        .try_reserve(0, bound)
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
    file.seek(SeekFrom::Start(0))?;
    let mut limited = (&mut file).take(length.saturating_add(1));
    let mut selected = None;
    {
        let reader = BufReader::with_capacity(BUFFER, &mut limited);
        let mut records = serde_json::Deserializer::from_reader(reader).into_iter::<IdentityLine>();
        let header = records.next().transpose()?.ok_or_else(invalid)?;
        if !matches!(
            header.schema_version,
            Some(
                crate::projection::LEGACY_SCHEMA_VERSION | crate::projection::PACKED_SCHEMA_VERSION
            )
        ) {
            return Err(invalid());
        }
        for row in records {
            let row = row?;
            if selected.is_none() && row.kind.as_deref() == Some("record") {
                if let Some(payload) = row.payload {
                    if payload.association == Some(1)
                        && payload.parent.as_deref() == parent.to_str()
                        && payload.agent.as_deref() == Some(agent)
                    {
                        selected = payload.wire;
                    }
                }
            }
        }
    }
    if limited.limit() != 1 {
        return Err(ChatError::ConcurrentMutation);
    }
    let after = file.metadata()?;
    if after.len() != length || before.modified().ok() != after.modified().ok() {
        return Err(ChatError::ConcurrentMutation);
    }
    // At most one prior selected identity coexists with the current row. The
    // selected-space scan includes four copies (DTO, scratch and this survivor).
    let retained = hold
        .split(0, selected.as_ref().map_or(0, String::capacity))
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
    drop((fixed, hold));
    Ok((selected, retained))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identity_lookup_skips_large_body_and_freezes_first_match() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let parent = dir.path().join("parent.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        writeln!(file, "{{\"schema_version\":1}}").unwrap();
        for wire in ["first", "second"] {
            let row = serde_json::json!({"type":"record", "payload":{
                "acpChildAssociation":1, "parentPath":parent, "agentId":"aa", "wireId":wire}});
            writeln!(file, "{row}").unwrap();
            let unrelated = serde_json::json!({"type":"record", "payload":{"update":{"text":"body".repeat(250_000)}}});
            writeln!(file, "{unrelated}").unwrap();
        }
        drop(file);
        let budget = ContentBudget::new(16, 64 * 1024);
        let (identity, hold) = read(&path, &parent, "aa", &budget).unwrap();
        assert_eq!(identity.as_deref(), Some("first"));
        assert_eq!(budget.snapshot().bytes, 5);
        drop((identity, hold));
        assert_eq!(budget.snapshot().bytes, 0);
        std::fs::write(&path, "{\"schema_version\":1}\n{\"type\":\"record\",\"payload\":{\"agentId\":\"aa\",\"agentId\":\"bb\"}}\n").unwrap();
        assert!(read(&path, &parent, "aa", &budget).is_err());
        assert_eq!(budget.snapshot().bytes, 0);
    }
}
