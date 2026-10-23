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
        let mut value = if raw.is_object() {
            raw.clone()
        } else {
            serde_json::json!({})
        };
        value["type"] = if payload.is_some() {
            "record"
        } else {
            "reserve"
        }
        .into();
        value["id"] = id.clone().into();
        value["kind"] = serde_json::to_value(kind).map_err(serde::ser::Error::custom)?;
        let known = serde_json::to_value(source).map_err(serde::ser::Error::custom)?;
        value["source"]["history_epoch"] = known["history_epoch"].clone();
        for field in ["session_id", "executor_id", "turn_id"] {
            value["source"]["owner"][field] = known["owner"][field].clone();
        }
        if let Some(payload) = payload {
            value["payload"] = payload.clone();
        }
        value.serialize(serializer)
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
        use std::io::{Seek, SeekFrom, Write};
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        // Both scanner passes and the atomic copy use fixed buffers; charge
        // those before opening readers. A line is parsed only after its exact
        // maximum encoded length has been measured without allocating it.
        let _buffers = budget
            .try_reserve(1, 32768)
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = match options.open(&self.path) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let mut existing = false;
        let mut nonempty = false;
        if let Some(file) = file.as_mut() {
            let mut reader = std::io::BufReader::new(&mut *file);
            let mut max_line = 0usize;
            let mut max_bound = 0usize;
            let mut current = 0usize;
            let mut counter = AllocationCounter::new(budget.snapshot().max_bytes);
            loop {
                let bytes = reader.fill_buf()?;
                if bytes.is_empty() {
                    break;
                }
                nonempty = true;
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
                        counter = AllocationCounter::new(budget.snapshot().max_bytes);
                    }
                }
                let count = bytes.len();
                reader.consume(count);
            }
            max_line = max_line.max(current);
            max_bound = max_bound.max(counter.bound());
            drop(reader);
            file.seek(SeekFrom::Start(0))?;
            let _line_hold = budget
                .try_reserve(1, max_bound.saturating_add(2048))
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
            let mut reader = std::io::BufReader::new(&mut *file);
            let mut line = Vec::with_capacity(max_line);
            let mut first = true;
            while reader.read_until(b'\n', &mut line)? != 0 {
                if first {
                    let header: Header = serde_json::from_slice(&line)?;
                    if header.schema_version > SCHEMA_VERSION {
                        return Err(ChatError::UnsupportedSchema {
                            found: header.schema_version,
                            supported: SCHEMA_VERSION,
                        });
                    }
                    first = false;
                } else if !line.iter().all(u8::is_ascii_whitespace) {
                    let identity: Value = serde_json::from_slice(&line)?;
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
        crate::persist::write_private_stream_atomic(&self.path, |output| {
            if nonempty {
                if let Some(file) = file.as_mut() {
                    std::io::copy(file, output)?;
                }
                output.write_all(b"\n")?;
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
