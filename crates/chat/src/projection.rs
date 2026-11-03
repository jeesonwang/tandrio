//! Versioned display journal. Reservations are durable before an id is returned.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) struct AllocationCounter {
    bytes: usize,
    quoted: bool,
    escaped: bool,
    limit: usize,
    copies: usize,
}
impl AllocationCounter {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            bytes: 0,
            quoted: false,
            escaped: false,
            limit,
            copies: 4,
        }
    }
    pub(crate) fn bound(&self) -> usize {
        self.bytes
    }
}
impl std::io::Write for AllocationCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.bytes = self
            .bytes
            .saturating_add(bytes.len().saturating_mul(self.copies));
        for byte in bytes {
            if self.quoted {
                if self.escaped {
                    self.escaped = false;
                } else if *byte == b'\\' {
                    self.escaped = true;
                } else if *byte == b'"' {
                    self.quoted = false;
                }
            } else if *byte == b'"' {
                self.quoted = true;
            } else if matches!(*byte, b'{' | b'[' | b',' | b':') {
                self.bytes = self.bytes.saturating_add(128);
            }
        }
        if self.bytes > self.limit {
            return Err(std::io::Error::other("allocation bound exceeded"));
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn allocation_bound<T: serde::Serialize + ?Sized>(value: &T, limit: usize) -> usize {
    let mut counter = AllocationCounter::new(limit);
    if serde_json::to_writer(&mut counter, value).is_err() {
        usize::MAX
    } else {
        counter.bound()
    }
}
pub fn projection_allocation_bound<T: serde::Serialize + ?Sized>(value: &T, limit: usize) -> usize {
    allocation_bound(value, limit)
}

/// One newly allocated JSON value (including geometric container storage),
/// without also charging the append scanner's raw and parser scratch buffers.
/// Escaped serialization is at least as large as every owned string payload.
pub fn projection_value_bound<T: serde::Serialize + ?Sized>(value: &T, limit: usize) -> usize {
    let mut counter = ValueCounter {
        bytes: std::mem::size_of::<serde_json::Value>(),
        limit,
        ..Default::default()
    };
    if serde_json::to_writer(&mut counter, value).is_err() {
        usize::MAX
    } else {
        counter.bytes
    }
}

/// Encoded bytes plus node storage, for a raw JSON/encoding owner.
pub fn projection_wire_bound<T: serde::Serialize + ?Sized>(value: &T, limit: usize) -> usize {
    let mut counter = AllocationCounter::new(limit);
    counter.copies = 1;
    if serde_json::to_writer(&mut counter, value).is_err() {
        usize::MAX
    } else {
        counter.bound()
    }
}

/// Count a trusted, fixed JSON schema shape without constructing a DOM.
/// Dynamic fields must be counted separately before allocation.
pub fn projection_shape_bounds(json: &str, limit: usize) -> (usize, usize) {
    use std::io::Write;
    let mut value = ValueCounter {
        bytes: std::mem::size_of::<serde_json::Value>(),
        limit,
        ..Default::default()
    };
    let mut wire = AllocationCounter::new(limit);
    wire.copies = 1;
    let owned = if value.write_all(json.as_bytes()).is_ok() {
        value.bytes
    } else {
        usize::MAX
    };
    let encoded = if wire.write_all(json.as_bytes()).is_ok() {
        wire.bound()
    } else {
        usize::MAX
    };
    (owned, encoded)
}

#[derive(Default)]
struct ValueCounter {
    bytes: usize,
    limit: usize,
    quoted: bool,
    escaped: bool,
    unicode_left: u8,
    unicode: u16,
}
impl std::io::Write for ValueCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        for &byte in bytes {
            if self.unicode_left > 0 {
                let nibble = match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    b'A'..=b'F' => byte - b'A' + 10,
                    _ => return Err(std::io::Error::other("invalid JSON escape")),
                };
                self.unicode = self.unicode * 16 + u16::from(nibble);
                self.unicode_left -= 1;
                if self.unicode_left == 0 {
                    // A surrogate pair costs six here, conservatively covering
                    // the four UTF-8 bytes in the owned string.
                    self.bytes = self.bytes.saturating_add(if self.unicode < 0x80 {
                        1
                    } else if self.unicode < 0x800 {
                        2
                    } else {
                        3
                    });
                }
            } else if self.quoted {
                if self.escaped {
                    self.escaped = false;
                    if byte == b'u' {
                        self.unicode_left = 4;
                        self.unicode = 0;
                    } else {
                        self.bytes = self.bytes.saturating_add(1);
                    }
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.quoted = false;
                } else {
                    self.bytes = self.bytes.saturating_add(1);
                }
            } else if byte == b'"' {
                self.quoted = true;
            } else {
                self.bytes =
                    self.bytes
                        .saturating_add(if matches!(byte, b'{' | b'[' | b',' | b':') {
                            128
                        } else {
                            1
                        });
            }
            if self.bytes > self.limit {
                return Err(std::io::Error::other("allocation bound exceeded"));
            }
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One path's scanner and parse space. Accepted sources, rows and a prepared
/// session root share this owner; its last actual owner releases it.
/// Growth is charged before allocating or publishing a
/// larger journal row; it never borrows the control reserve.
pub struct ProjectionAppendWorkspace {
    path: PathBuf,
    budget: std::sync::Arc<protocol::ContentBudget>,
    // Drop the actual line buffer before returning its funding.
    line: Vec<u8>,
    holds: Vec<protocol::ContentReservation>,
    bound: usize,
}
type AppendWorkspace = std::sync::Arc<Mutex<ProjectionAppendWorkspace>>;
type WeakAppendWorkspace = std::sync::Weak<Mutex<ProjectionAppendWorkspace>>;
fn append_workspaces() -> &'static Mutex<std::collections::HashMap<PathBuf, WeakAppendWorkspace>> {
    static WORKSPACES: std::sync::OnceLock<
        Mutex<std::collections::HashMap<PathBuf, WeakAppendWorkspace>>,
    > = std::sync::OnceLock::new();
    WORKSPACES.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}
impl ProjectionAppendWorkspace {
    /// Content allowance retained by this scanner, including parse/write peak.
    /// This is distinct from the actual raw allocation reported by line_capacity.
    pub fn reserved_bytes(&self) -> usize {
        self.holds
            .iter()
            .map(protocol::ContentReservation::bytes)
            .sum()
    }

    /// Retained encoded-line allocation. It is grown before source acceptance.
    pub fn line_capacity(&self) -> usize {
        self.line.capacity()
    }

    fn grow(&mut self, bound: usize) -> ChatResult<()> {
        if bound > self.bound {
            // 128 also covers geometric growth of the reservation vector.
            let hold = self
                .budget
                .try_reserve(0, bound.saturating_sub(self.bound).saturating_add(128))
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
            // Four encoded copies plus JSON nodes were prepaid. Keep the raw
            // line capacity now, including when the candidate row is rejected;
            // later readers must not allocate it after source acceptance. The
            // other three copies cover parser/serialization and realloc peak.
            let capacity = bound.div_ceil(4);
            self.line
                .try_reserve_exact(capacity.saturating_sub(self.line.len()))
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
            self.holds.push(hold);
            self.bound = bound;
        }
        Ok(())
    }
}
impl Drop for ProjectionAppendWorkspace {
    fn drop(&mut self) {
        let mut registry = append_workspaces()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if registry
            .get(&self.path)
            .is_some_and(|reader| reader.strong_count() == 0)
        {
            registry.remove(&self.path);
            if registry.is_empty() {
                *registry = std::collections::HashMap::new();
            }
        }
    }
}
#[derive(serde::Serialize)]
struct BorrowedLine<'a> {
    #[serde(rename = "type")]
    ty: &'static str,
    id: &'a str,
    kind: DisplayKind,
    source: &'a DisplaySource,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<&'a Value>,
}

/// Called under JOURNAL_IO by every journal writer. A concurrent producer must
/// fund growth of each live scanner before making that larger row visible.
fn prepare_append_readers<T: serde::Serialize + ?Sized>(path: &Path, value: &T) -> ChatResult<()> {
    let reader = append_workspaces()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .and_then(std::sync::Weak::upgrade);
    if let Some(reader) = reader {
        let mut reader = reader.lock().unwrap_or_else(|e| e.into_inner());
        let bound = allocation_bound(value, reader.budget.snapshot().max_bytes);
        reader.grow(bound.saturating_add(4))?;
    }
    Ok(())
}

/// Fixed-buffer scan; no line or DOM allocation precedes admission.
fn append_scan(file: &mut std::fs::File, limit: usize) -> ChatResult<(usize, usize, bool, bool)> {
    use std::io::{Seek, SeekFrom, Write};
    let mut reader = std::io::BufReader::new(&mut *file);
    let (mut max_line, mut max_bound, mut current) = (0usize, 0usize, 0usize);
    let mut nonempty = false;
    let mut final_newline = false;
    let mut counter = AllocationCounter::new(limit);
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            break;
        }
        nonempty = true;
        final_newline = bytes.last() == Some(&b'\n');
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            current = current
                .checked_add(part.len())
                .ok_or(ChatError::ContentBudgetExceeded)?;
            counter
                .write_all(part)
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
            if part.last() == Some(&b'\n') {
                max_line = max_line.max(current);
                max_bound = max_bound.max(counter.bound());
                current = 0;
                counter = AllocationCounter::new(limit);
            }
        }
        let count = bytes.len();
        reader.consume(count);
    }
    max_line = max_line.max(current);
    max_bound = max_bound.max(counter.bound());
    drop(reader);
    file.seek(SeekFrom::Start(0))?;
    Ok((max_line, max_bound, nonempty, final_newline))
}
fn append_reader(path: &Path) -> ChatResult<Option<std::fs::File>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    match options.open(path) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Fixed-buffer preflight. No JSON values or content strings are allocated.
pub fn projection_replay_bound(session: &Path, limit: usize) -> ChatResult<(usize, u64)> {
    use std::io::{Read, Write};
    let path = projection_path(session);
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(error) => return Err(error.into()),
    };
    let length = file.metadata()?.len();
    if length.saturating_mul(8) > limit as u64 {
        return Err(ChatError::ContentBudgetExceeded);
    }
    let mut counter = AllocationCounter::new(limit);
    counter.copies = 8;
    let mut buffer = [0u8; 8192];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        counter
            .write_all(&buffer[..n])
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
    }
    if file.metadata()?.len() != length {
        return Err(ChatError::ConcurrentMutation);
    }
    Ok((counter.bound(), length))
}

use protocol::{DisplayId, DisplayKind, DisplayRecord, DisplaySource};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ChatError, ChatResult};

pub fn assistant_projection_digest(item: &protocol::AssistantItem) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(&item.content, &item.tool_calls)).unwrap_or_default())
    )
}

const SCHEMA_VERSION: u32 = 1;
// Every journal instance in this process participates. The chat history lease
// supplies the corresponding cross-process exclusion for one session.
static JOURNAL_IO: Mutex<()> = Mutex::new(());

#[derive(Serialize, Deserialize)]
struct Header {
    schema_version: u32,
}

pub(crate) enum JournalLine {
    Unknown(Value),
    Reserve {
        raw: Value,
        id: String,
        kind: DisplayKind,
        source: DisplaySource,
    },
    Record {
        raw: Value,
        id: String,
        kind: DisplayKind,
        source: DisplaySource,
        payload: Value,
    },
}

impl Serialize for JournalLine {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (raw, id, kind, source, payload) = match self {
            Self::Unknown(value) => return value.serialize(serializer),
            Self::Reserve {
                raw,
                id,
                kind,
                source,
            } => (raw, id, kind, source, None),
            Self::Record {
                raw,
                id,
                kind,
                source,
                payload,
            } => (raw, id, kind, source, Some(payload)),
        };
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        if let Some(raw) = raw.as_object() {
            for (key, value) in raw {
                if !(matches!(key.as_str(), "type" | "id" | "kind" | "source")
                    || key == "payload" && payload.is_some())
                {
                    map.serialize_entry(key, value)?;
                }
            }
        }
        map.serialize_entry(
            "type",
            if payload.is_some() {
                "record"
            } else {
                "reserve"
            },
        )?;
        map.serialize_entry("id", id)?;
        map.serialize_entry("kind", kind)?;
        map.serialize_entry(
            "source",
            &BorrowedSource {
                raw: &raw["source"],
                source,
            },
        )?;
        if let Some(payload) = payload {
            map.serialize_entry("payload", payload)?;
        }
        map.end()
    }
}
// Preserve unknown source/owner fields without constructing a merged DOM.
// This same serializer is used by the allocation-free writer preflight.
struct BorrowedSource<'a> {
    raw: &'a Value,
    source: &'a DisplaySource,
}
impl Serialize for BorrowedSource<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        if let Some(raw) = self.raw.as_object() {
            for (key, value) in raw {
                if !matches!(key.as_str(), "owner" | "history_epoch") {
                    map.serialize_entry(key, value)?;
                }
            }
        }
        map.serialize_entry("history_epoch", &self.source.history_epoch)?;
        map.serialize_entry(
            "owner",
            &BorrowedOwner {
                raw: &self.raw["owner"],
                owner: &self.source.owner,
            },
        )?;
        map.end()
    }
}
struct BorrowedOwner<'a> {
    raw: &'a Value,
    owner: &'a protocol::ExecutionOwner,
}
impl Serialize for BorrowedOwner<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        if let Some(raw) = self.raw.as_object() {
            for (key, value) in raw {
                if !matches!(key.as_str(), "session_id" | "executor_id" | "turn_id") {
                    map.serialize_entry(key, value)?;
                }
            }
        }
        map.serialize_entry("session_id", &self.owner.session_id)?;
        map.serialize_entry("executor_id", &self.owner.executor_id)?;
        map.serialize_entry("turn_id", &self.owner.turn_id)?;
        map.end()
    }
}
impl<'de> Deserialize<'de> for JournalLine {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if !matches!(value["type"].as_str(), Some("reserve" | "record")) {
            return Ok(Self::Unknown(value));
        }
        let id = serde_json::from_value(value["id"].clone()).map_err(serde::de::Error::custom)?;
        let kind =
            serde_json::from_value(value["kind"].clone()).map_err(serde::de::Error::custom)?;
        let source =
            serde_json::from_value(value["source"].clone()).map_err(serde::de::Error::custom)?;
        if value["type"] == "reserve" {
            Ok(Self::Reserve {
                raw: value,
                id,
                kind,
                source,
            })
        } else {
            Ok(Self::Record {
                payload: value["payload"].clone(),
                raw: value,
                id,
                kind,
                source,
            })
        }
    }
}

pub struct ProjectionJournal {
    path: PathBuf,
}

impl ProjectionJournal {
    pub(crate) fn transaction_snapshot(&self) -> ChatResult<(Value, Vec<JournalLine>)> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|e| e.into_inner());
        Ok((read_header(&self.path)?, read_lines(&self.path)?))
    }
    pub(crate) fn write_transaction(
        &self,
        header: &Value,
        lines: &[JournalLine],
    ) -> ChatResult<()> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|e| e.into_inner());
        write_lines_with_header(&self.path, header, lines)
    }

    /// First ACP access assigns legacy display identities durably. The lookup
    /// stores only a digest, so model/provider records are never copied here.
    pub fn legacy_id(
        &self,
        key: &str,
        kind: DisplayKind,
        source: DisplaySource,
    ) -> ChatResult<DisplayId> {
        use sha2::{Digest, Sha256};
        let key = format!("{:x}", Sha256::digest(key.as_bytes()));
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let mut lines = read_lines(&self.path)?;
        for line in &lines {
            if let JournalLine::Record {
                id,
                source: old,
                payload,
                ..
            } = line
            {
                if old.history_epoch == source.history_epoch
                    && old.owner.session_id == source.owner.session_id
                    && payload["legacyIdentityKey"] == key
                {
                    return Ok(id.clone());
                }
            }
        }
        let id = format!("legacy-display-{}", lines.len());
        lines.push(JournalLine::Reserve {
            raw: Value::Null,
            id: id.clone(),
            kind,
            source: source.clone(),
        });
        lines.push(JournalLine::Record {
            raw: Value::Null,
            id: id.clone(),
            kind,
            source,
            payload: serde_json::json!({"legacyIdentityKey":key}),
        });
        write_lines(&self.path, &lines)?;
        Ok(id)
    }
    pub fn open(session: &Path) -> ChatResult<Self> {
        Ok(Self {
            path: projection_path(session),
        })
    }

    pub fn reserve_exact(
        &self,
        id: impl Into<String>,
        kind: DisplayKind,
        source: DisplaySource,
    ) -> ChatResult<()> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let id = id.into();
        let mut lines = read_lines(&self.path)?;
        if lines.iter().any(
            |line| matches!(line, JournalLine::Reserve { id: existing, .. } if existing == &id),
        ) {
            return Ok(());
        }
        lines.push(JournalLine::Reserve {
            raw: Value::Null,
            id,
            kind,
            source,
        });
        write_lines(&self.path, &lines)
    }

    pub async fn reserve(&self, kind: DisplayKind, source: DisplaySource) -> ChatResult<DisplayId> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let mut lines = read_lines(&self.path)?;
        let next = lines
            .iter()
            .filter(|line| matches!(line, JournalLine::Reserve { .. }))
            .count()
            + 1;
        let id = format!("d-{next}");
        lines.push(JournalLine::Reserve {
            raw: Value::Null,
            id: id.clone(),
            kind,
            source,
        });
        write_lines(&self.path, &lines)?;
        Ok(id)
    }

    pub async fn append(&self, record: DisplayRecord) -> ChatResult<()> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let mut lines = read_lines(&self.path)?;
        let reserved = lines.iter().any(|line| {
            matches!(line, JournalLine::Reserve { id, kind, .. } if id == &record.id && *kind == record.kind)
        });
        if !reserved {
            return Err(ChatError::PersistenceFailed(
                "display id was not reserved".into(),
            ));
        }
        lines.push(JournalLine::Record {
            raw: Value::Null,
            id: record.id,
            kind: record.kind,
            source: record.source,
            payload: record.payload,
        });
        write_lines(&self.path, &lines)?;
        Ok(())
    }

    pub async fn snapshot(&self) -> ChatResult<Vec<DisplayRecord>> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let lines = read_lines(&self.path)?;
        Ok(lines
            .into_iter()
            .filter_map(|line| match line {
                JournalLine::Record {
                    id,
                    kind,
                    source,
                    payload,
                    ..
                } => Some(DisplayRecord {
                    id,
                    kind,
                    source,
                    payload,
                }),
                JournalLine::Reserve { .. } | JournalLine::Unknown(_) => None,
            })
            .collect())
    }

    /// Reserve and read a live journal under the same writer mutex. Preflight
    /// and snapshot cannot observe two different lengths while an actor emits.
    /// Freeze the first matching public association identity before source
    /// acceptance without loading unrelated journal payloads.
    pub fn association_identity(
        session: &Path,
        parent: &Path,
        agent: &str,
        budget: &std::sync::Arc<protocol::ContentBudget>,
    ) -> ChatResult<(Option<String>, protocol::ContentReservation)> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|e| e.into_inner());
        crate::projection_identity::read(&projection_path(session), parent, agent, budget)
    }

    pub fn snapshot_reserved(
        session: &Path,
        budget: &std::sync::Arc<protocol::ContentBudget>,
    ) -> ChatResult<(Vec<DisplayRecord>, protocol::ContentReservation)> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|e| e.into_inner());
        let snapshot = budget.snapshot();
        let (bytes, cap) =
            projection_replay_bound(session, snapshot.max_bytes.saturating_sub(snapshot.bytes))?;
        let hold = budget
            .try_reserve(0, bytes)
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        let rows = read_lines_impl(&projection_path(session), Some(cap))?
            .into_iter()
            .filter_map(|line| match line {
                JournalLine::Record {
                    id,
                    kind,
                    source,
                    payload,
                    ..
                } => Some(DisplayRecord {
                    id,
                    kind,
                    source,
                    payload,
                }),
                _ => None,
            })
            .collect();
        Ok((rows, hold))
    }

    pub async fn snapshot_bounded(&self, cap: u64) -> ChatResult<Vec<DisplayRecord>> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        Ok(read_lines_impl(&self.path, Some(cap))?
            .into_iter()
            .filter_map(|line| match line {
                JournalLine::Record {
                    id,
                    kind,
                    source,
                    payload,
                    ..
                } => Some(DisplayRecord {
                    id,
                    kind,
                    source,
                    payload,
                }),
                _ => None,
            })
            .collect())
    }

    /// Allocate a durable retry identity before any externally visible side effect.
    pub fn public_append_id() -> String {
        format!("acp-once-{}", uuid::Uuid::now_v7())
    }

    /// Stable identity for an association that may be recreated after a failed append.
    pub fn public_association_id(key: &str) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(key.as_bytes()))
    }

    /// Retry the same append even when the previous atomic replacement committed
    /// but its caller observed an error. Independent rows always use distinct IDs.
    pub fn append_public_once(
        &self,
        id: &str,
        kind: DisplayKind,
        source: &DisplaySource,
        payload: &Value,
        budget: &std::sync::Arc<protocol::ContentBudget>,
    ) -> ChatResult<()> {
        let workspace = self.prepare_public_append(id, kind, source, payload, budget, None)?;
        self.append_public_once_prepared(id, kind, source, payload, &workspace)
    }

    /// Prepare the shared append working set before notifying the client.
    /// Hold the existing journal's scan dependency before accepting a source.
    /// This uses the same path/budget owner as rows and all journal producers.
    pub fn prepare_append_workspace(
        &self,
        budget: &std::sync::Arc<protocol::ContentBudget>,
    ) -> ChatResult<AppendWorkspace> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|e| e.into_inner());
        self.prepare_append_workspace_locked(budget, None)
    }

    fn prepare_append_workspace_locked(
        &self,
        budget: &std::sync::Arc<protocol::ContentBudget>,
        existing: Option<AppendWorkspace>,
    ) -> ChatResult<AppendWorkspace> {
        let registered = append_workspaces()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.path)
            .and_then(std::sync::Weak::upgrade);
        if let Some(existing) = existing.or(registered) {
            let work = existing.lock().unwrap_or_else(|e| e.into_inner());
            if work.path != self.path || !std::sync::Arc::ptr_eq(&work.budget, budget) {
                return Err(ChatError::ContentBudgetExceeded);
            }
            drop(work);
            return Ok(existing);
        }
        let hold = budget
            .try_reserve(1, 32768 + 2048)
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        let workspace = std::sync::Arc::new(Mutex::new(ProjectionAppendWorkspace {
            path: self.path.clone(),
            budget: budget.clone(),
            holds: vec![hold],
            bound: 0,
            line: Vec::new(),
        }));
        {
            let mut work = workspace.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut file) = append_reader(&self.path)? {
                let (_, bound, _, _) = append_scan(&mut file, budget.snapshot().max_bytes)?;
                work.grow(bound)?;
            }
        }
        append_workspaces()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(self.path.clone(), std::sync::Arc::downgrade(&workspace));
        Ok(workspace)
    }

    pub fn prepare_public_append(
        &self,
        id: &str,
        kind: DisplayKind,
        source: &DisplaySource,
        payload: &Value,
        budget: &std::sync::Arc<protocol::ContentBudget>,
        existing: Option<AppendWorkspace>,
    ) -> ChatResult<AppendWorkspace> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|e| e.into_inner());
        let workspace = self.prepare_append_workspace_locked(budget, existing)?;
        let row = BorrowedLine {
            ty: "record",
            id,
            kind,
            source,
            payload: Some(payload),
        };
        workspace
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .grow(allocation_bound(&row, budget.snapshot().max_bytes).saturating_add(4))?;
        Ok(workspace)
    }

    /// Reuse the already admitted scanner even when later source events have
    /// filled the content budget. All same-path writers preflight its growth.
    pub fn append_public_once_prepared(
        &self,
        id: &str,
        kind: DisplayKind,
        source: &DisplaySource,
        payload: &Value,
        workspace: &AppendWorkspace,
    ) -> ChatResult<()> {
        use std::io::{Seek, SeekFrom, Write};
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        prepare_append_readers(
            &self.path,
            &BorrowedLine {
                ty: "record",
                id,
                kind,
                source,
                payload: Some(payload),
            },
        )?;
        let mut work = workspace.lock().unwrap_or_else(|e| e.into_inner());
        if work.path != self.path {
            return Err(ChatError::ContentBudgetExceeded);
        }
        work.line.clear();
        let mut file = append_reader(&self.path)?;
        let mut existing = false;
        let mut nonempty = false;
        let mut final_newline = false;
        if let Some(file) = file.as_mut() {
            let (max_line, max_bound, has_bytes, has_final_newline) =
                append_scan(file, work.budget.snapshot().max_bytes)?;
            nonempty = has_bytes;
            final_newline = has_final_newline;
            work.grow(max_bound)?;
            // reserve_exact avoids geometric line-buffer growth beyond its
            // prepaid encoded bound. The DOM is covered by the same bound.
            let additional = max_line.saturating_sub(work.line.len());
            work.line.reserve_exact(additional);
            let line = &mut work.line;
            let mut reader = std::io::BufReader::new(&mut *file);
            let mut first = true;
            while reader.read_until(b'\n', line)? != 0 {
                if first {
                    let header: Header = serde_json::from_slice(line)?;
                    if header.schema_version > SCHEMA_VERSION {
                        return Err(ChatError::UnsupportedSchema {
                            found: header.schema_version,
                            supported: SCHEMA_VERSION,
                        });
                    }
                    first = false;
                } else if !line.iter().all(u8::is_ascii_whitespace) {
                    let identity: Value = serde_json::from_slice(line)?;
                    existing |= identity["type"].as_str() == Some("record")
                        && identity["id"].as_str() == Some(id);
                }
                line.clear();
            }
            drop(reader);
            file.seek(SeekFrom::Start(0))?;
            if existing {
                // The preceding rename may have succeeded before directory
                // sync returned Err. Seeing an ID alone is not durability.
                crate::persist::tighten_file_mode(&self.path)?;
                file.sync_all()?;
                crate::persist::sync_parent_dir(&self.path)?;
                return Ok(());
            }
        }
        if let Some(parent) = self.path.parent() {
            crate::persist::ensure_private_session_dir(parent)?;
        }
        crate::persist::write_private_stream_atomic(&self.path, |output| {
            if nonempty {
                if let Some(file) = file.as_mut() {
                    std::io::copy(file, output)?;
                }
                if !final_newline {
                    output.write_all(b"\n")?;
                }
            } else {
                serde_json::to_writer(
                    &mut *output,
                    &serde_json::json!({"schema_version":SCHEMA_VERSION}),
                )?;
                output.write_all(b"\n")?;
            }
            for payload in [None, Some(payload)] {
                serde_json::to_writer(
                    &mut *output,
                    &BorrowedLine {
                        ty: if payload.is_some() {
                            "record"
                        } else {
                            "reserve"
                        },
                        id,
                        kind,
                        source,
                        payload,
                    },
                )?;
                output.write_all(b"\n")?;
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Reserve and persist one public display update in one critical section.
    /// Its payload is display data, never model input or provider continuation.
    pub fn append_public(
        &self,
        kind: DisplayKind,
        source: DisplaySource,
        payload: Value,
    ) -> ChatResult<DisplayId> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let mut lines = read_lines(&self.path)?;
        let id = format!("acp-public-{}", lines.len());
        lines.push(JournalLine::Reserve {
            raw: Value::Null,
            id: id.clone(),
            kind,
            source: source.clone(),
        });
        lines.push(JournalLine::Record {
            raw: Value::Null,
            id: id.clone(),
            kind,
            source,
            payload,
        });
        write_lines(&self.path, &lines)?;
        Ok(id)
    }
}

pub fn projection_path(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".projection");
    session.with_file_name(name)
}

fn read_lines(path: &Path) -> ChatResult<Vec<JournalLine>> {
    read_lines_impl(path, None)
}

fn read_lines_impl(path: &Path, cap: Option<u64>) -> ChatResult<Vec<JournalLine>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    match options.open(path) {
        Ok(file) => {
            if let Some(cap) = cap {
                use std::io::Read;
                if file.metadata()?.len() != cap {
                    return Err(ChatError::ConcurrentMutation);
                }
                let lines = parse_lines((&file).take(cap))?;
                if file.metadata()?.len() != cap {
                    return Err(ChatError::ConcurrentMutation);
                }
                Ok(lines)
            } else {
                parse_lines(file)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn parse_lines<R: std::io::Read>(file: R) -> ChatResult<Vec<JournalLine>> {
    let reader = std::io::BufReader::new(file);
    let mut lines = reader.lines();
    let Some(header) = lines.next() else {
        return Ok(Vec::new());
    };
    let header = header?;
    if header.trim().is_empty() {
        return Err(ChatError::PersistenceFailed(
            "projection journal damaged".into(),
        ));
    }
    let header: Header = serde_json::from_str(header.trim())
        .map_err(|_| ChatError::PersistenceFailed("projection journal damaged".into()))?;
    if header.schema_version > SCHEMA_VERSION {
        return Err(ChatError::UnsupportedSchema {
            found: header.schema_version,
            supported: SCHEMA_VERSION,
        });
    }
    let mut records = Vec::new();
    for line in lines {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: JournalLine = serde_json::from_str(trimmed)
            .map_err(|_| ChatError::PersistenceFailed("projection journal damaged".into()))?;
        records.push(parsed);
    }
    Ok(records)
}

fn read_header(path: &Path) -> ChatResult<Value> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(serde_json::json!({"schema_version":SCHEMA_VERSION}))
        }
        Err(e) => return Err(e.into()),
    };
    let mut line = String::new();
    std::io::BufReader::new(file).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}
fn write_lines(path: &Path, lines: &[JournalLine]) -> ChatResult<()> {
    write_lines_with_header(path, &read_header(path)?, lines)
}
fn write_lines_with_header(path: &Path, header: &Value, lines: &[JournalLine]) -> ChatResult<()> {
    prepare_append_readers(path, header)?;
    for line in lines {
        prepare_append_readers(path, line)?;
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            crate::persist::ensure_private_session_dir(parent)?;
        }
    }
    let mut bytes = serde_json::to_vec(header)?;
    bytes.push(b'\n');
    for line in lines {
        bytes.extend(serde_json::to_vec(line)?);
        bytes.push(b'\n');
    }
    crate::persist::write_private_bytes_atomic(path, &bytes)?;
    Ok(())
}

#[cfg(test)]
mod once_tests {
    use super::*;
    #[test]
    fn value_counter_distinguishes_owned_utf8_from_wire_escapes_across_writes() {
        use std::io::Write;
        for text in ["\0".repeat(8192), "\"\\\n\t中文🙂".repeat(128)] {
            let encoded = serde_json::to_vec(&text).unwrap();
            let mut value = ValueCounter {
                bytes: std::mem::size_of::<Value>(),
                limit: usize::MAX,
                ..Default::default()
            };
            for byte in &encoded {
                value.write_all(std::slice::from_ref(byte)).unwrap();
            }
            assert_eq!(value.bytes, std::mem::size_of::<Value>() + text.len());
            assert_eq!(projection_value_bound(&text, usize::MAX), value.bytes);
            assert_eq!(projection_wire_bound(&text, usize::MAX), encoded.len());
            assert_eq!(
                projection_shape_bounds(std::str::from_utf8(&encoded).unwrap(), usize::MAX),
                (value.bytes, encoded.len())
            );
            assert_eq!(projection_value_bound(&text, text.len() - 1), usize::MAX);
        }
        let mut surrogate = ValueCounter {
            limit: usize::MAX,
            ..Default::default()
        };
        for byte in br#""\ud83d\ude00""# {
            surrogate.write_all(std::slice::from_ref(byte)).unwrap();
        }
        assert!(surrogate.bytes >= "🙂".len());
    }

    #[test]
    fn once_owner_allocates_line_storage_before_source_acceptance() {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("owned.jsonl")).unwrap();
        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "owned".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let payload = serde_json::json!({"text": "x".repeat(16384)});
        let work = journal
            .prepare_public_append(
                "row",
                DisplayKind::Assistant,
                &source,
                &payload,
                &budget,
                None,
            )
            .unwrap();
        assert!(
            work.lock().unwrap().line.capacity() >= 16384,
            "a retained scan bound must own its actual line buffer before the source is accepted"
        );
        let bytes = budget.snapshot().bytes;
        for _ in 0..100 {
            let same = journal
                .prepare_public_append(
                    "row",
                    DisplayKind::Assistant,
                    &source,
                    &payload,
                    &budget,
                    None,
                )
                .unwrap();
            assert!(std::sync::Arc::ptr_eq(&work, &same));
            drop(same);
            assert_eq!(
                budget.snapshot().bytes,
                bytes,
                "abandoned same-sized candidates cannot accumulate scanner reservations"
            );
        }
        let before_capacity = work.lock().unwrap().line_capacity();
        let before_bound = work.lock().unwrap().bound;
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve(0, state.max_bytes - state.bytes)
            .unwrap();
        assert!(journal
            .prepare_public_append(
                "larger",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({"text": "x".repeat(32768)}),
                &budget,
                None
            )
            .is_err());
        assert_eq!(work.lock().unwrap().line_capacity(), before_capacity);
        assert_eq!(work.lock().unwrap().bound, before_bound);
        drop(pressure);
        assert_eq!(
            budget.snapshot().bytes,
            bytes,
            "failed growth publishes no partial owner"
        );
        assert!(
            !journal.path.exists(),
            "preparing abandoned candidates writes no history"
        );
        drop(work);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_owner_append_keeps_single_separator_and_unknown_bytes() {
        for final_newline in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let journal = ProjectionJournal::open(&dir.path().join("separators.jsonl")).unwrap();
            let mut original =
                b"{\"schema_version\":1}\n{\"type\":\"future\",\"payload\":[1,2]}".to_vec();
            if final_newline {
                original.push(b'\n');
            }
            std::fs::write(&journal.path, &original).unwrap();
            let budget = protocol::ContentBudget::new(32, 1024 * 1024);
            let source = DisplaySource {
                owner: protocol::ExecutionOwner {
                    session_id: "separators".into(),
                    executor_id: None,
                    turn_id: None,
                },
                history_epoch: 0,
            };
            for id in ["first", "second"] {
                journal
                    .append_public_once(
                        id,
                        DisplayKind::Assistant,
                        &source,
                        &serde_json::json!({"text":id}),
                        &budget,
                    )
                    .unwrap();
            }
            let written = std::fs::read(&journal.path).unwrap();
            assert!(
                written.starts_with(&original),
                "all unknown existing bytes are retained"
            );
            let text = std::str::from_utf8(&written).unwrap();
            let lines: Vec<_> = text.lines().collect();
            assert_eq!(
                lines.len(),
                6,
                "two original lines and exactly reserve/record per append"
            );
            for line in lines {
                serde_json::from_str::<Value>(line)
                    .expect("every physical JSONL row is JSON, never an inserted empty line");
            }
            journal
                .append_public_once(
                    "second",
                    DisplayKind::Assistant,
                    &source,
                    &serde_json::json!({"text":"second"}),
                    &budget,
                )
                .unwrap();
            assert_eq!(
                std::fs::read(&journal.path).unwrap(),
                written,
                "same ID retry remains byte-identical"
            );
            assert_eq!(budget.snapshot().bytes, 0);
        }
    }

    #[test]
    fn once_prepaid_workspace_grows_before_other_producers_and_reclaims_last_owner() {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("workspace.jsonl")).unwrap();
        let budget = protocol::ContentBudget::new(100, 1024 * 1024);
        let other_budget = protocol::ContentBudget::new(100, 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "workspace".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let payload = serde_json::json!({"text":"prepared"});
        let work = journal
            .prepare_public_append(
                "pending",
                DisplayKind::Assistant,
                &source,
                &payload,
                &budget,
                None,
            )
            .unwrap();
        let same = journal
            .prepare_public_append(
                "other",
                DisplayKind::Assistant,
                &source,
                &payload,
                &budget,
                None,
            )
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(&work, &same));
        assert!(journal
            .prepare_public_append(
                "foreign",
                DisplayKind::Assistant,
                &source,
                &payload,
                &other_budget,
                None
            )
            .is_err());
        assert_eq!(other_budget.snapshot().bytes, 0);
        let fill = || {
            let state = budget.snapshot();
            budget
                .try_reserve(0, state.max_bytes - state.bytes)
                .unwrap()
        };
        let pressure = fill();
        let large_id = "id".repeat(8192);
        assert!(journal
            .reserve_exact(&large_id, DisplayKind::Assistant, source.clone())
            .is_err());
        assert!(
            !journal.path.exists(),
            "producer was rejected before modifying the file"
        );
        drop(pressure);
        let before = budget.snapshot().bytes;
        journal
            .reserve_exact(&large_id, DisplayKind::Assistant, source.clone())
            .unwrap();
        assert!(
            budget.snapshot().bytes > before,
            "producer prepaid its larger scanner line"
        );
        let pressure = fill();
        journal
            .append_public_once_prepared(
                "pending",
                DisplayKind::Assistant,
                &source,
                &payload,
                &work,
            )
            .unwrap();
        let previous = std::fs::read(&journal.path).unwrap();
        let large_payload = serde_json::json!({"text":"x".repeat(65536)});
        assert!(journal
            .append_public(DisplayKind::Tool, source.clone(), large_payload.clone())
            .is_err());
        assert_eq!(std::fs::read(&journal.path).unwrap(), previous);
        drop(pressure);
        let before = budget.snapshot().bytes;
        journal
            .append_public(DisplayKind::Tool, source.clone(), large_payload)
            .unwrap();
        assert!(budget.snapshot().bytes > before);
        let pressure = fill();
        journal
            .append_public_once_prepared(
                "pending",
                DisplayKind::Assistant,
                &source,
                &payload,
                &work,
            )
            .unwrap();
        let lines = read_lines(&journal.path).unwrap();
        assert_eq!(
            lines
                .iter()
                .filter(|line| matches!(line, JournalLine::Record { id, .. } if id == "pending"))
                .count(),
            1
        );
        drop(pressure);
        drop(work);
        assert!(budget.snapshot().bytes > 0);
        drop(same);
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(!append_workspaces()
            .lock()
            .unwrap()
            .contains_key(&journal.path));
    }

    #[test]
    fn once_append_reserves_existing_row_before_read_and_retains_retry_identity() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("once.jsonl");
        let journal = ProjectionJournal::open(&session).unwrap();
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "once".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        journal
            .append_public(
                DisplayKind::Assistant,
                source.clone(),
                serde_json::json!({"text":"x".repeat(65536)}),
            )
            .unwrap();
        let id = ProjectionJournal::public_append_id();
        let payload = serde_json::json!({"text":"new"});
        let tiny = protocol::ContentBudget::new(10, 65536);
        assert!(
            journal
                .append_public_once(&id, DisplayKind::Assistant, &source, &payload, &tiny)
                .is_err(),
            "existing journal rows must be reserved before parsing"
        );
        assert_eq!(tiny.snapshot().bytes, 0);
        let budget = protocol::ContentBudget::new(100, 1024 * 1024);
        journal
            .append_public_once(&id, DisplayKind::Assistant, &source, &payload, &budget)
            .unwrap();
        journal
            .append_public_once(&id, DisplayKind::Assistant, &source, &payload, &budget)
            .unwrap();
        let lines = read_lines(&journal.path).unwrap();
        assert_eq!(
            lines
                .iter()
                .filter(|l| matches!(l, JournalLine::Record { id: found, .. } if found == &id))
                .count(),
            1
        );
        assert_eq!(budget.snapshot().bytes, 0);
    }
    #[test]
    fn once_retry_after_rename_requires_durability_and_preserves_unknown_lines() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("durability.jsonl")).unwrap();
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "durability".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let budget = protocol::ContentBudget::new(100, 1024 * 1024);
        let payload = serde_json::json!({"text":"same independent content"});
        journal
            .append_public_once("first", DisplayKind::Assistant, &source, &payload, &budget)
            .unwrap();
        let unknown = b"{ \"type\": \"future-record\", \"unknown\": [1, {\"keep\":true}] }\n";
        std::fs::OpenOptions::new()
            .append(true)
            .open(&journal.path)
            .unwrap()
            .write_all(unknown)
            .unwrap();
        let original = std::fs::read(&journal.path).unwrap();
        crate::persist::fault::fail_parent_sync_for(journal.path.clone());
        assert!(journal
            .append_public_once("second", DisplayKind::Assistant, &source, &payload, &budget)
            .is_err());
        let replaced = std::fs::read(&journal.path).unwrap();
        assert!(
            replaced.starts_with(&original),
            "unknown original bytes survive atomic append"
        );
        assert!(
            String::from_utf8_lossy(&replaced).contains("second"),
            "rename actually committed before error"
        );
        crate::persist::fault::fail_parent_sync_for(journal.path.clone());
        assert!(
            journal
                .append_public_once("second", DisplayKind::Assistant, &source, &payload, &budget)
                .is_err(),
            "existing ID must still confirm parent durability"
        );
        assert_eq!(std::fs::read(&journal.path).unwrap(), replaced);
        journal
            .append_public_once("second", DisplayKind::Assistant, &source, &payload, &budget)
            .unwrap();
        let rows = read_lines(&journal.path).unwrap();
        assert_eq!(
            rows.iter()
                .filter(|r| matches!(r, JournalLine::Record { id, .. } if id == "second"))
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|r| matches!(r, JournalLine::Record { .. }))
                .count(),
            2,
            "different IDs retain identical payloads as independent events"
        );
        assert_eq!(budget.snapshot().bytes, 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            assert_eq!(
                std::fs::metadata(&journal.path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            let linked = ProjectionJournal::open(&dir.path().join("link.jsonl")).unwrap();
            symlink(&journal.path, &linked.path).unwrap();
            assert!(linked
                .append_public_once("third", DisplayKind::Assistant, &source, &payload, &budget)
                .is_err());
            assert_eq!(std::fs::read(&journal.path).unwrap(), replaced);
        }
    }
}
