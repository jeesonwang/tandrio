//! Versioned display journal. Reservations are durable before an id is returned.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

mod append_cache;
mod legacy_budget;
use append_cache::{AppendValidation, ValidatedBytes, ValidationWriter};

const APPEND_IO_BUFFER_BYTES: usize = 32 * 1024;
const MAX_CHAT_BATCH: usize = 32;
// Six structural bytes and up to 112 encoded bytes, including the
// maximum decimal row count, wrap the original header unchanged.
const PACKED_HEADER_OVERHEAD: usize = 6 * 128 + 112 * 4;

#[derive(Clone, Copy)]
pub struct PreparedPublicAppend<'a> {
    pub id: &'a str,
    pub kind: DisplayKind,
    pub source: &'a DisplaySource,
    pub payload: &'a Value,
    pub packed: bool,
}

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
/// Growth is charged before allocating or publishing a larger journal row.
pub struct ProjectionAppendWorkspace {
    state: std::sync::Arc<Mutex<ProjectionAppendState>>,
    _owner: protocol::ContentReservation,
}
struct ProjectionAppendState {
    path: PathBuf,
    budget: std::sync::Arc<protocol::ContentBudget>,
    // Drop the actual line buffer before returning its funding.
    line: Vec<u8>,
    holds: Vec<protocol::ContentReservation>,
    bound: usize,
    validation: Option<Box<AppendValidation>>,
    packed_header_prepaid: bool,
}
type AppendWorkspace = std::sync::Arc<Mutex<ProjectionAppendWorkspace>>;
type AppendState = std::sync::Arc<Mutex<ProjectionAppendState>>;
#[derive(Clone)]
struct AppendRegistryEntry {
    state: std::sync::Weak<Mutex<ProjectionAppendState>>,
    workspace: std::sync::Weak<Mutex<ProjectionAppendWorkspace>>,
}
fn append_workspaces() -> &'static Mutex<std::collections::HashMap<PathBuf, AppendRegistryEntry>> {
    static WORKSPACES: std::sync::OnceLock<
        Mutex<std::collections::HashMap<PathBuf, AppendRegistryEntry>>,
    > = std::sync::OnceLock::new();
    WORKSPACES.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}
#[cfg(test)]
type RegistryTestGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);
#[cfg(test)]
type CachedCopyFault = Box<dyn FnOnce() -> std::io::Result<()>>;
#[cfg(test)]
thread_local! {
    static READER_AFTER_UPGRADE: std::cell::RefCell<Option<RegistryTestGate>> = const { std::cell::RefCell::new(None) };
    static STATE_BEFORE_DROP: std::cell::RefCell<Option<RegistryTestGate>> = const { std::cell::RefCell::new(None) };
    static HISTORICAL_IDENTITY_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ASSOCIATION_PREPARE_LOCKED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static BEFORE_CACHED_COPY: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static AFTER_APPEND_SCAN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static AFTER_REPLAY_LENGTH_CHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static FAIL_APPEND_BEFORE_COPY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static AFTER_CACHED_PREFIX: std::cell::RefCell<Option<CachedCopyFault>> = const { std::cell::RefCell::new(None) };
    #[cfg(unix)]
    static BEFORE_PACKED_RENAME: std::cell::RefCell<Option<CachedCopyFault>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
fn pause_registry_test_gate(
    gate: &'static std::thread::LocalKey<std::cell::RefCell<Option<RegistryTestGate>>>,
) {
    gate.with(|slot| {
        if let Some((ready, resume)) = slot.borrow_mut().take() {
            let _ = ready.send(());
            let _ = resume.recv();
        }
    });
}
fn append_state(workspace: &AppendWorkspace) -> AppendState {
    workspace
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .state
        .clone()
}
fn append_owner_bytes() -> usize {
    std::mem::size_of::<Mutex<ProjectionAppendWorkspace>>()
        .saturating_add(2 * std::mem::size_of::<usize>())
}
fn new_append_owner(
    state: AppendState,
    budget: &std::sync::Arc<protocol::ContentBudget>,
) -> ChatResult<AppendWorkspace> {
    // A reservation may return to a processing workspace; if the outer
    // owner outlives it, that Weak also retains the workspace Arc backing.
    let return_link = std::mem::size_of::<protocol::ContentWorkspace>()
        .saturating_add(2 * std::mem::size_of::<usize>());
    let owner = budget
        .try_reserve(0, append_owner_bytes().saturating_add(return_link))
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
    Ok(std::sync::Arc::new(Mutex::new(ProjectionAppendWorkspace {
        state,
        _owner: owner,
    })))
}
fn register_append_workspace(
    path: &Path,
    workspace: &AppendWorkspace,
    state: &AppendState,
) -> ChatResult<()> {
    let candidate = AppendRegistryEntry {
        state: std::sync::Arc::downgrade(state),
        workspace: std::sync::Arc::downgrade(workspace),
    };
    let mut registry = append_workspaces()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(current) = registry.get_mut(path) {
        if current.state.strong_count() != 0 && !current.state.ptr_eq(&candidate.state) {
            return Err(ChatError::ContentBudgetExceeded);
        }
        *current = candidate;
    } else {
        registry.insert(path.to_path_buf(), candidate);
    }
    Ok(())
}
impl ProjectionAppendWorkspace {
    /// Content allowance retained by this scanner, including parse/write peak.
    /// This is distinct from the actual raw allocation reported by line_capacity.
    pub fn reserved_bytes(&self) -> usize {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .holds
            .iter()
            .map(protocol::ContentReservation::bytes)
            .sum::<usize>()
            .saturating_add(
                state
                    .validation
                    .as_deref()
                    .map_or(0, AppendValidation::reserved_bytes),
            )
            .saturating_add(self._owner.bytes())
    }
    /// Retained encoded-line allocation. It is grown before source acceptance.
    pub fn line_capacity(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .line
            .capacity()
    }
}
impl ProjectionAppendState {
    fn grow(&mut self, bound: usize) -> ChatResult<()> {
        if bound > self.bound {
            // 128 also covers geometric growth of the reservation vector.
            let growth = bound.saturating_sub(self.bound).saturating_add(128);
            let mut hold = self.budget.try_reserve(0, growth);
            if hold.is_err()
                && self
                    .validation
                    .as_deref()
                    .is_some_and(|cache| cache.release_can_fund_current_bytes(growth))
            {
                // The parser's line buffer takes precedence over the cache.
                drop(self.validation.take());
                hold = self.budget.try_reserve(0, growth);
            }
            let hold = hold.map_err(|_| ChatError::ContentBudgetExceeded)?;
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
impl Drop for ProjectionAppendState {
    fn drop(&mut self) {
        #[cfg(test)]
        pause_registry_test_gate(&STATE_BEFORE_DROP);
        let mut registry = append_workspaces()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if registry
            .get(&self.path)
            .is_some_and(|entry| entry.state.strong_count() == 0)
        {
            registry.remove(&self.path);
            if registry.is_empty() {
                *registry = std::collections::HashMap::new();
            }
        }
    }
}
#[derive(Clone, Copy, serde::Serialize)]
struct BorrowedLine<'a> {
    #[serde(rename = "type")]
    ty: &'static str,
    id: &'a str,
    kind: DisplayKind,
    source: &'a DisplaySource,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<&'a Value>,
}

impl<'a> BorrowedLine<'a> {
    fn record(
        id: &'a str,
        kind: DisplayKind,
        source: &'a DisplaySource,
        payload: &'a Value,
    ) -> Self {
        Self {
            ty: "record",
            id,
            kind,
            source,
            payload: Some(payload),
        }
    }
}

fn validate_packed_payload(payload: &Value) -> ChatResult<()> {
    if !is_packed_terminal_projection(payload) {
        return Err(ChatError::PersistenceFailed(
            "invalid packed terminal projection".into(),
        ));
    }
    Ok(())
}

struct AppendWriteFailure {
    error: ChatError,
    prefix_verified: bool,
}

struct PrepaidLineWriter<'a> {
    line: &'a mut Vec<u8>,
}

impl std::io::Write for PrepaidLineWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.line.capacity() - self.line.len() {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        self.line.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_public_line<W: std::io::Write>(
    output: &mut W,
    line: &mut Vec<u8>,
    row: &BorrowedLine<'_>,
) -> std::io::Result<()> {
    line.clear();
    let result = (|| {
        use std::io::Write;
        let mut prepaid = PrepaidLineWriter { line };
        serde_json::to_writer(&mut prepaid, row)?;
        prepaid.write_all(b"\n")?;
        output.write_all(prepaid.line)
    })();
    line.clear();
    result
}

/// Called under JOURNAL_IO by every journal writer. A concurrent producer must
/// fund growth of each live scanner before making that larger row visible.
fn prepare_append_readers<T: serde::Serialize + ?Sized>(path: &Path, value: &T) -> ChatResult<()> {
    let reader = append_workspaces()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .and_then(|entry| entry.state.upgrade());
    if let Some(reader) = reader {
        #[cfg(test)]
        pause_registry_test_gate(&READER_AFTER_UPGRADE);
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

fn read_funded_append_line<R: BufRead>(
    reader: &mut R,
    work: &mut ProjectionAppendState,
    recovered: &mut Option<Box<AppendValidation>>,
    limit: usize,
) -> ChatResult<bool> {
    use std::io::Write;
    work.line.clear();
    let mut counter = AllocationCounter::new(limit);
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Ok(!work.line.is_empty());
        }
        let count = bytes
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |i| i + 1);
        counter
            .write_all(&bytes[..count])
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        let needed = counter.bound();
        if let Err(error) = work.grow(needed) {
            if matches!(error, ChatError::ContentBudgetExceeded)
                && recovered.as_deref().is_some_and(|cache| {
                    cache.release_can_fund_current_bytes(
                        needed.saturating_sub(work.bound).saturating_add(128),
                    )
                })
            {
                drop(recovered.take());
                work.grow(needed)?;
            } else {
                return Err(error);
            }
        }
        work.line.extend_from_slice(&bytes[..count]);
        let ended = bytes[count - 1] == b'\n';
        reader.consume(count);
        if ended {
            return Ok(true);
        }
    }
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
    projection_replay_bound_path(&projection_path(session), limit)
}

fn projection_replay_bound_path(path: &Path, limit: usize) -> ChatResult<(usize, u64)> {
    use std::io::{Read, Write};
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
use serde_json::{value::RawValue, Value};

use crate::{ChatError, ChatResult};

pub fn assistant_projection_digest(item: &protocol::AssistantItem) -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(&item.content, &item.tool_calls)).unwrap_or_default())
    )
}

pub(crate) const LEGACY_SCHEMA_VERSION: u32 = 1;
pub(crate) const PACKED_SCHEMA_VERSION: u32 = 2;

pub const PACKED_TERMINAL_CODEC: &str = "acp-zlib-raw-v1";

pub(crate) fn is_packed_terminal_projection(payload: &Value) -> bool {
    payload["acpPublic"] == 2
        && payload["flavor"] == 2
        && payload["update"]["sessionUpdate"] == "terminal_update"
        && payload["update"]["output"]["data"]["codec"] == PACKED_TERMINAL_CODEC
}

fn damaged() -> ChatError {
    ChatError::PersistenceFailed("projection journal damaged".into())
}
// Every journal instance in this process participates. The chat history lease
// supplies the corresponding cross-process exclusion for one session.
static JOURNAL_IO: Mutex<()> = Mutex::new(());

#[derive(Serialize, Deserialize)]
struct Header {
    #[serde(deserialize_with = "deserialize_header_unsigned")]
    schema_version: u32,
}

impl Header {
    fn validate(&self) -> ChatResult<()> {
        if self.schema_version > PACKED_SCHEMA_VERSION {
            return Err(ChatError::UnsupportedSchema {
                found: self.schema_version,
                supported: PACKED_SCHEMA_VERSION,
            });
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct PackedHeader {
    #[serde(deserialize_with = "deserialize_header_unsigned")]
    acp_packed_legacy_rows: usize,
}

// Header errors can outlive the append workspace. Avoid embedding arbitrary
// historical strings in serde's type-error message before that workspace is
// returned to the budget.
fn deserialize_header_unsigned<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: TryFrom<u64> + TryFrom<i64>,
{
    struct Unsigned<T>(std::marker::PhantomData<T>);
    impl<'de, T: TryFrom<u64> + TryFrom<i64>> serde::de::Visitor<'de> for Unsigned<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("an unsigned projection header value")
        }

        fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<T, E> {
            T::try_from(value).map_err(|_| E::custom("projection header value out of range"))
        }

        fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<T, E> {
            // The arbitrary-precision decoder visits the spelling `-0` as i64 zero.
            // A journal header has always required an unsigned integer spelling.
            if value == 0 {
                return Err(E::custom("invalid projection header value"));
            }
            T::try_from(value).map_err(|_| E::custom("projection header value out of range"))
        }

        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<T, E> {
            Err(E::custom("invalid projection header value"))
        }
    }
    deserializer.deserialize_any(Unsigned(std::marker::PhantomData))
}

// A string can also occur where the entire header object is expected. The
// visitor delegates objects and sequences to the existing derived schemas,
// preserving missing/duplicate field handling and sequence compatibility.
fn parse_header<T: serde::de::DeserializeOwned>(line: &[u8]) -> Result<T, serde_json::Error> {
    struct HeaderValue<T>(T);
    impl<'de, T: serde::de::DeserializeOwned> Deserialize<'de> for HeaderValue<T> {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct HeaderVisitor<T>(std::marker::PhantomData<T>);
            impl<'de, T: serde::de::DeserializeOwned> serde::de::Visitor<'de> for HeaderVisitor<T> {
                type Value = HeaderValue<T>;

                fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                    formatter.write_str("a projection header")
                }

                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    map: A,
                ) -> Result<Self::Value, A::Error> {
                    T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                        .map(HeaderValue)
                }

                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    seq: A,
                ) -> Result<Self::Value, A::Error> {
                    T::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                        .map(HeaderValue)
                }

                fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
                    Err(E::custom("invalid projection header"))
                }
            }
            deserializer.deserialize_any(HeaderVisitor(std::marker::PhantomData))
        }
    }
    serde_json::from_slice::<HeaderValue<T>>(line).map(|header| header.0)
}

pub(crate) struct JournalHeader {
    raw: std::borrow::Cow<'static, str>,
    pub(crate) packed_legacy_rows: Option<usize>,
}

impl JournalHeader {
    fn empty() -> Self {
        Self {
            raw: r#"{"schema_version":1}"#.into(),
            packed_legacy_rows: None,
        }
    }
}

fn packed_boundary(line: &[u8], schema_version: u32) -> ChatResult<Option<usize>> {
    if schema_version != PACKED_SCHEMA_VERSION {
        return Ok(None);
    }
    let header: PackedHeader = parse_header(line).map_err(|_| damaged())?;
    Ok(Some(header.acp_packed_legacy_rows))
}

struct AppendPublication {
    schema_version: u32,
    upgrade: Option<HeaderUpgrade>,
    track: bool,
    expected_name: ExpectedProjectionName,
}

struct HeaderUpgrade {
    header_len: usize,
    header_bound: usize,
    legacy_rows: usize,
}

#[derive(PartialEq, Eq)]
enum ExpectedProjectionName {
    Absent,
    Present {
        #[cfg(unix)]
        identity: (u64, u64),
        len: u64,
        modified: Option<std::time::SystemTime>,
    },
}

impl ExpectedProjectionName {
    fn current_file(opened: Option<&std::fs::File>) -> std::io::Result<Self> {
        match opened {
            Some(file) => Ok(Self::from_metadata(&file.metadata()?)),
            None => Ok(Self::Absent),
        }
    }

    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self::Present {
            #[cfg(unix)]
            identity: (metadata.dev(), metadata.ino()),
            len: metadata.len(),
            modified: metadata.modified().ok(),
        }
    }

    fn matches(&self, path: &Path) -> std::io::Result<bool> {
        match std::fs::symlink_metadata(path) {
            Ok(named) => Ok(named.is_file() && *self == Self::from_metadata(&named)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(matches!(self, Self::Absent))
            }
            Err(error) => Err(error),
        }
    }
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

impl JournalLine {
    /// Older forks remapped both the journal and the display, but missed
    /// the optional v1 chunk ID. Use the same display as native history and
    /// cross-version replay. Only repair in-memory replay and fork copies.
    pub(crate) fn align_v1_fork_chunk(&mut self) {
        fn fork_id(id: &str) -> bool {
            id.strip_prefix("fork-").is_some_and(|suffix| {
                suffix.len() == 36
                    && uuid::Uuid::parse_str(suffix).is_ok_and(|id| id.get_version_num() == 7)
            })
        }
        let Self::Record {
            id, kind, payload, ..
        } = self
        else {
            return;
        };
        if payload["acpPublic"] != 1
            || payload["flavor"] != 1
            || !matches!(
                (&*kind, payload["update"]["sessionUpdate"].as_str()),
                (DisplayKind::Assistant, Some("agent_message_chunk"))
                    | (DisplayKind::Thought, Some("agent_thought_chunk"))
            )
            || !fork_id(id)
        {
            return;
        }
        let Some(display) = payload["displayId"].as_str().filter(|id| fork_id(id)) else {
            return;
        };
        if payload["update"]["messageId"]
            .as_str()
            .is_some_and(|id| id != display)
        {
            payload["update"]["messageId"] = Value::String(display.to_owned());
        }
    }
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

/// Validate an entire historical JSON value without allocating its unrelated
/// object/array tree. Only the last top-level `type` and `id` values matter.
#[derive(Clone, Copy)]
enum HistoricalIdentity {
    Record,
    String,
    Discard,
}

impl<'de> serde::de::DeserializeSeed<'de> for HistoricalIdentity {
    type Value = Option<String>;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for HistoricalIdentity {
    type Value = Option<String>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i128<E>(self, _: i128) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u128<E>(self, _: u128) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(matches!(self, Self::String).then(|| value.to_owned()))
    }
    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(matches!(self, Self::String).then_some(value))
    }
    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        serde::de::DeserializeSeed::deserialize(self, deserializer)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'de>,
    {
        while seq
            .next_element_seed(HistoricalIdentity::Discard)?
            .is_some()
        {}
        Ok(None)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::MapAccess<'de>,
    {
        use legacy_budget::{ValueKey, ValueKeySeed};

        let (mut is_record, mut id) = (false, None);
        let mut first = true;
        while let Some(key) = map.next_key_seed(ValueKeySeed(std::marker::PhantomData::<String>))? {
            let ValueKey::Object(key) = key else {
                legacy_budget::read_number(&mut map)?;
                return Ok(None);
            };
            if first
                && matches!(
                    key.as_str(),
                    "$serde_json::private::RawValue" | legacy_budget::NUMBER_KEY
                )
            {
                return Err(serde::de::Error::custom("legacy JSON value representation"));
            }
            first = false;
            match key.as_str() {
                "type" if matches!(self, Self::Record) => {
                    is_record = map.next_value_seed(Self::String)?.as_deref() == Some("record");
                }
                "id" if matches!(self, Self::Record) => {
                    id = map.next_value_seed(Self::String)?;
                }
                _ => {
                    map.next_value_seed(HistoricalIdentity::Discard)?;
                }
            }
        }
        Ok(if matches!(self, Self::Record) && is_record {
            id
        } else {
            None
        })
    }
}

fn historical_record_id_without_legacy(line: &[u8]) -> Option<ParsedIdentity> {
    #[cfg(test)]
    HISTORICAL_IDENTITY_ROWS.with(|rows| rows.set(rows.get() + 1));
    // The map visitor checks decoded first keys for serde_json's private forms,
    // including in nested values discarded by the identity scan.
    scan_historical_identity(line, HistoricalIdentity::Record)
        .ok()
        .map(ParsedIdentity)
}

fn scan_historical_identity(
    line: &[u8],
    mode: HistoricalIdentity,
) -> Result<Option<String>, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_slice(line);
    let found = serde::de::DeserializeSeed::deserialize(mode, &mut deserializer)?;
    deserializer.end()?;
    Ok(found)
}

struct ParsedIdentity(Option<String>);

fn reserve_legacy_parse(
    line: &[u8],
    budget: &std::sync::Arc<protocol::ContentBudget>,
    prepaid: usize,
) -> ChatResult<protocol::ContentReservation> {
    use legacy_budget::PreflightError;

    let mut hold = budget
        .try_reserve_shared_bytes(0)
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
    let limit = budget.snapshot().max_bytes;
    legacy_budget::preflight(line, limit, |bound| {
        let missing = bound.saturating_sub(prepaid).saturating_sub(hold.bytes());
        let Ok(mut growth) = budget.try_reserve_shared_bytes(missing) else {
            return false;
        };
        hold.merge_owned(&mut growth).is_ok()
    })
    .map_err(|error| match error {
        PreflightError::Budget => ChatError::ContentBudgetExceeded,
        PreflightError::Json(error) => ChatError::Json(error),
    })?;
    Ok(hold)
}

fn historical_record_id_legacy(line: &[u8]) -> Result<Option<String>, serde_json::Error> {
    let mut value: Value = serde_json::from_slice(line)?;
    if value["type"].as_str() == Some("record") {
        if let Some(Value::String(id)) = value.get_mut("id").map(Value::take) {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

#[cfg(test)]
fn historical_record_matches(line: &[u8], id: &str) -> Result<bool, serde_json::Error> {
    let parsed = match historical_record_id_without_legacy(line) {
        Some(ParsedIdentity(parsed)) => parsed,
        None => historical_record_id_legacy(line)?,
    };
    Ok(parsed.as_deref() == Some(id))
}

pub struct ProjectionJournal {
    path: PathBuf,
}

/// Paid projection rows and the exact bytes they were parsed from.
pub struct ProjectionAssociationSnapshot {
    rows: Vec<DisplayRecord>,
    added: std::collections::LinkedList<AssociationRecord>,
    session: PathBuf,
    _hold: protocol::ContentReservation,
    _session_hold: protocol::ContentReservation,
    witness: Option<ValidatedBytes>,
}

struct AssociationRecord {
    parent: String,
    agent: String,
    wire: String,
    _hold: protocol::ContentReservation,
}

/// A found ID is verified; an append candidate is only a snapshot hint.
pub enum ProjectionAssociationLookup<'a> {
    Stale,
    Absent,
    /// Must be validated by `append_public_once_if_snapshot` before writing.
    AppendCandidate,
    Found(&'a str),
}

impl ProjectionAssociationSnapshot {
    fn still_current_locked(&self) -> ChatResult<bool> {
        let Some(witness) = self.witness else {
            return Ok(false);
        };
        let path = projection_path(&self.session);
        let Some(mut file) = append_reader(&path)? else {
            return Ok(false);
        };
        #[cfg(unix)]
        let name = ExpectedProjectionName::current_file(Some(&file))?;
        let matches = witness.matches_file(&mut file)?;
        #[cfg(unix)]
        if !name.matches(&path)? {
            return Ok(false);
        }
        Ok(matches)
    }

    #[cfg(test)]
    fn still_current(&self, session: &Path) -> ChatResult<bool> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        Ok(self.session == session && self.still_current_locked()?)
    }

    fn first_association(&self, parent: &Path, agent: &str) -> Option<&str> {
        self.rows
            .iter()
            .find_map(|row| {
                let p = &row.payload;
                (p["acpChildAssociation"] == 1
                    && p["parentPath"].as_str() == parent.to_str()
                    && p["agentId"].as_str() == Some(agent))
                .then(|| p["wireId"].as_str())
                .flatten()
            })
            .or_else(|| {
                self.added
                    .iter()
                    .find(|entry| {
                        Some(entry.parent.as_str()) == parent.to_str() && entry.agent == agent
                    })
                    .map(|entry| entry.wire.as_str())
            })
    }

    /// Verify the source before borrowing an ID already paid by this snapshot.
    pub fn lookup(
        &self,
        parent: &Path,
        agent: &str,
        budget: &std::sync::Arc<protocol::ContentBudget>,
    ) -> ChatResult<ProjectionAssociationLookup<'_>> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        if !self._hold.belongs_to(budget) || !self.still_current_locked()? {
            return Ok(ProjectionAssociationLookup::Stale);
        }
        Ok(match self.first_association(parent, agent) {
            Some(wire) => ProjectionAssociationLookup::Found(wire),
            None => ProjectionAssociationLookup::Absent,
        })
    }

    /// Avoid a redundant read when this snapshot has no matching association.
    /// `AppendCandidate` is not an authoritative absence: only the subsequent
    /// `append_public_once_if_snapshot` may validate it and publish a row.
    pub fn lookup_for_append(
        &self,
        parent: &Path,
        agent: &str,
        budget: &std::sync::Arc<protocol::ContentBudget>,
    ) -> ChatResult<ProjectionAssociationLookup<'_>> {
        if !self._hold.belongs_to(budget) {
            return Ok(ProjectionAssociationLookup::Stale);
        }
        if self.first_association(parent, agent).is_none() {
            return Ok(ProjectionAssociationLookup::AppendCandidate);
        }
        self.lookup(parent, agent, budget)
    }
}

pub(crate) struct FundedJournal {
    pub(crate) header: JournalHeader,
    pub(crate) lines: Vec<JournalLine>,
    _hold: Option<protocol::ContentReservation>,
}

type FundedReplay = (Vec<(DisplayRecord, bool)>, protocol::ContentReservation);

#[cfg(any(test, feature = "test-support"))]
pub mod fault {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static RESERVE_FAILURES: Mutex<Vec<(PathBuf, usize)>> = Mutex::new(Vec::new());

    pub fn fail_reserve_verified_after(session_path: &Path, skip: usize) {
        RESERVE_FAILURES
            .lock()
            .expect("projection fault lock")
            .push((super::projection_path(session_path), skip));
    }

    pub(crate) fn take_reserve_failure(journal_path: &Path) -> bool {
        let mut guard = RESERVE_FAILURES.lock().expect("projection fault lock");
        let Some(pos) = guard.iter().position(|(p, _)| p == journal_path) else {
            return false;
        };
        if guard[pos].1 > 0 {
            guard[pos].1 -= 1;
            false
        } else {
            guard.remove(pos);
            true
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
fn take_reserve_failure(journal_path: &Path) -> bool {
    fault::take_reserve_failure(journal_path)
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn take_reserve_failure(_journal_path: &Path) -> bool {
    false
}

impl ProjectionJournal {
    pub(crate) fn transaction_snapshot_with_budget(
        &self,
        budget: Option<&std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<FundedJournal> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        self.funded_journal(budget)
    }

    fn funded_journal(
        &self,
        budget: Option<&std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<FundedJournal> {
        if let Some(budget) = budget {
            let remaining = budget.snapshot();
            let (bytes, cap) = projection_replay_bound_path(
                &self.path,
                remaining.max_bytes.saturating_sub(remaining.bytes),
            )?;
            let (header, lines, hold, _) = read_journal_paid(&self.path, cap, bytes, budget)?;
            Ok(FundedJournal {
                header,
                lines,
                _hold: Some(hold),
            })
        } else {
            let (header, lines) = read_journal(&self.path, None)?;
            Ok(FundedJournal {
                header,
                lines,
                _hold: None,
            })
        }
    }

    #[cfg(test)]
    pub(crate) fn transaction_snapshot(&self) -> ChatResult<(JournalHeader, Vec<JournalLine>)> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|e| e.into_inner());
        read_journal(&self.path, None)
    }
    pub(crate) fn write_transaction(
        &self,
        header: &JournalHeader,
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
        self.legacy_id_impl(key, kind, source, None)
    }

    pub fn legacy_id_reserved(
        &self,
        key: &str,
        kind: DisplayKind,
        source: DisplaySource,
        budget: &std::sync::Arc<protocol::ContentBudget>,
    ) -> ChatResult<DisplayId> {
        self.legacy_id_impl(key, kind, source, Some(budget))
    }

    fn legacy_id_impl(
        &self,
        key: &str,
        kind: DisplayKind,
        source: DisplaySource,
        budget: Option<&std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<DisplayId> {
        use sha2::{Digest, Sha256};
        let key = format!("{:x}", Sha256::digest(key.as_bytes()));
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let _write;
        let mut snapshot = self.funded_journal(budget)?;
        for line in &snapshot.lines {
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
        // Pay for both newly appended rows and the bounded writer buffer
        // separately from the owner holding the parsed history.
        _write = budget
            .map(|budget| {
                let source_bound = allocation_bound(&source, budget.snapshot().max_bytes);
                let rows = 8 * size_of::<JournalLine>();
                let bytes = source_bound
                    .saturating_mul(2)
                    .saturating_add(rows + REPLAY_BUFFER_BYTES + 4096);
                budget
                    .try_reserve_shared_bytes(bytes)
                    .map_err(|_| ChatError::ContentBudgetExceeded)
            })
            .transpose()?;
        let id = format!("legacy-display-{}", snapshot.lines.len());
        snapshot.lines.push(JournalLine::Reserve {
            raw: Value::Null,
            id: id.clone(),
            kind,
            source: source.clone(),
        });
        snapshot.lines.push(JournalLine::Record {
            raw: Value::Null,
            id: id.clone(),
            kind,
            source,
            payload: serde_json::json!({"legacyIdentityKey":key}),
        });
        write_lines_with_header(&self.path, &snapshot.header, &snapshot.lines)?;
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
        let (header, mut lines) = read_journal(&self.path, None)?;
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
        write_lines_with_header(&self.path, &header, &lines)
    }

    pub fn reserve_exact_verified(
        &self,
        id: impl Into<String>,
        kind: DisplayKind,
        source: DisplaySource,
    ) -> ChatResult<()> {
        if take_reserve_failure(&self.path) {
            return Err(ChatError::Io(std::io::Error::other(
                "injected projection reserve failure",
            )));
        }
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let id = id.into();
        let (header, mut lines) = read_journal(&self.path, None)?;
        if check_reserve_conflict(&lines, &id, kind, &source)? {
            return Ok(());
        }
        lines.push(JournalLine::Reserve {
            raw: Value::Null,
            id,
            kind,
            source,
        });
        write_lines_with_header(&self.path, &header, &lines)
    }

    pub fn reserve_and_append_native_tool_verified(
        &self,
        id: &str,
        kind: DisplayKind,
        source: DisplaySource,
        payload: Value,
    ) -> ChatResult<()> {
        if take_reserve_failure(&self.path) {
            return Err(ChatError::Io(std::io::Error::other(
                "injected projection reserve failure",
            )));
        }
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let (header, mut lines) = read_journal(&self.path, None)?;
        if header.packed_legacy_rows.is_some() && payload["acpPublic"] == 2 {
            return Err(ChatError::PersistenceFailed(
                "packed projection requires prepared append".into(),
            ));
        }
        let matched = check_reserve_conflict(&lines, id, kind, &source)?;
        if !matched {
            lines.push(JournalLine::Reserve {
                raw: Value::Null,
                id: id.to_string(),
                kind,
                source: source.clone(),
            });
        }
        let public_id = format!("acp-public-{}", lines.len());
        lines.push(JournalLine::Reserve {
            raw: Value::Null,
            id: public_id.clone(),
            kind,
            source: source.clone(),
        });
        lines.push(JournalLine::Record {
            raw: Value::Null,
            id: public_id,
            kind,
            source,
            payload,
        });
        write_lines_with_header(&self.path, &header, &lines)
    }

    pub fn collect_existing_ids_bounded(
        &self,
        budget: Option<&std::sync::Arc<protocol::ContentBudget>>,
    ) -> ChatResult<(
        std::collections::HashSet<String>,
        Vec<protocol::ContentReservation>,
    )> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let funded = self.funded_journal(budget)?;
        let mut count = 0usize;
        let mut str_bytes = 0usize;
        for line in &funded.lines {
            match line {
                JournalLine::Reserve { id, .. } => {
                    count = count
                        .checked_add(1)
                        .ok_or(ChatError::ContentBudgetExceeded)?;
                    str_bytes = str_bytes
                        .checked_add(id.len())
                        .ok_or(ChatError::ContentBudgetExceeded)?;
                }
                JournalLine::Record { id, payload, .. } => {
                    count = count
                        .checked_add(1)
                        .ok_or(ChatError::ContentBudgetExceeded)?;
                    str_bytes = str_bytes
                        .checked_add(id.len())
                        .ok_or(ChatError::ContentBudgetExceeded)?;
                    if let Some(native_id) = payload
                        .get("nativeProjection")
                        .and_then(|np| np.get("displayId"))
                        .and_then(|v| v.as_str())
                    {
                        count = count
                            .checked_add(1)
                            .ok_or(ChatError::ContentBudgetExceeded)?;
                        str_bytes = str_bytes
                            .checked_add(native_id.len())
                            .ok_or(ChatError::ContentBudgetExceeded)?;
                    }
                }
                JournalLine::Unknown(_) => {}
            }
        }
        let mut reservations = Vec::new();
        if let Some(budget) = budget {
            let reserve_bytes = count
                .checked_mul(std::mem::size_of::<String>().saturating_add(32))
                .and_then(|n| n.checked_add(str_bytes))
                .ok_or(ChatError::ContentBudgetExceeded)?;
            if reserve_bytes > 0 {
                reservations.push(
                    budget
                        .try_reserve(0, reserve_bytes)
                        .map_err(|_| ChatError::ContentBudgetExceeded)?,
                );
            }
        }
        let mut ids = std::collections::HashSet::with_capacity(count);
        for line in &funded.lines {
            match line {
                JournalLine::Reserve { id, .. } => {
                    ids.insert(id.clone());
                }
                JournalLine::Record { id, payload, .. } => {
                    ids.insert(id.clone());
                    if let Some(native_id) = payload
                        .get("nativeProjection")
                        .and_then(|np| np.get("displayId"))
                        .and_then(|v| v.as_str())
                    {
                        ids.insert(native_id.to_string());
                    }
                }
                JournalLine::Unknown(_) => {}
            }
        }
        drop(funded);
        Ok((ids, reservations))
    }

    pub async fn reserve(&self, kind: DisplayKind, source: DisplaySource) -> ChatResult<DisplayId> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let (header, mut lines) = read_journal(&self.path, None)?;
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
        write_lines_with_header(&self.path, &header, &lines)?;
        Ok(id)
    }

    pub async fn append(&self, record: DisplayRecord) -> ChatResult<()> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let (header, mut lines) = read_journal(&self.path, None)?;
        if header.packed_legacy_rows.is_some() && record.payload["acpPublic"] == 2 {
            return Err(ChatError::PersistenceFailed(
                "packed projection requires prepared append".into(),
            ));
        }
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
        write_lines_with_header(&self.path, &header, &lines)?;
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
        let (rows, hold, _) = Self::snapshot_reserved_inner(session, budget)?;
        Ok((rows, hold))
    }

    /// Capture the paid snapshot and a witness over the exact bytes consumed.
    pub fn association_snapshot(
        session: &Path,
        budget: &std::sync::Arc<protocol::ContentBudget>,
    ) -> ChatResult<Option<ProjectionAssociationSnapshot>> {
        let (rows, hold, witness) = Self::snapshot_reserved_inner(session, budget)?;
        let Some(witness) = witness else {
            return Ok(None);
        };
        let session_hold = match budget.try_reserve_shared_bytes(
            session
                .as_os_str()
                .len()
                .saturating_add(size_of::<PathBuf>()),
        ) {
            Ok(hold) => hold,
            Err(_) => return Ok(None),
        };
        Ok(Some(ProjectionAssociationSnapshot {
            rows,
            added: std::collections::LinkedList::new(),
            session: session.to_path_buf(),
            _hold: hold,
            _session_hold: session_hold,
            witness: Some(witness),
        }))
    }

    fn snapshot_reserved_inner(
        session: &Path,
        budget: &std::sync::Arc<protocol::ContentBudget>,
    ) -> ChatResult<(
        Vec<DisplayRecord>,
        protocol::ContentReservation,
        Option<ValidatedBytes>,
    )> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|e| e.into_inner());
        let path = projection_path(session);
        let cap = append_reader(&path)?
            .map(|file| file.metadata().map(|meta| meta.len()))
            .transpose()?
            .unwrap_or(0);
        let snapshot = budget.snapshot();
        if cap.saturating_mul(8) > snapshot.max_bytes.saturating_sub(snapshot.bytes) as u64 {
            return Err(ChatError::ContentBudgetExceeded);
        }
        #[cfg(test)]
        AFTER_REPLAY_LENGTH_CHECK.with(|hook| {
            if let Some(mutate) = hook.borrow_mut().take() {
                mutate();
            }
        });
        // The reader funds the actual bytes before each line buffer grows.
        // A second full scan would keep the journal lock without adding
        // evidence about the bytes that the reader will actually consume.
        let (_, lines, hold, witness) = read_journal_paid(&path, cap, 0, budget)?;
        let rows = lines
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
        Ok((rows, hold, witness))
    }

    /// Read the storage provenance with its rows from the same open file.
    /// The flag permits ACP to interpret its packed envelope in this row.
    pub async fn snapshot_bounded_with_packing(
        &self,
        cap: u64,
    ) -> ChatResult<Vec<(DisplayRecord, bool)>> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let (header, lines) = read_journal(&self.path, Some(cap))?;
        Ok(Self::replay_records(header, lines))
    }

    pub async fn snapshot_bounded_with_packing_reserved(
        &self,
        cap: u64,
        budget: &std::sync::Arc<protocol::ContentBudget>,
    ) -> ChatResult<FundedReplay> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let (header, lines, hold, _) = read_journal_paid(&self.path, cap, 0, budget)?;
        Ok((Self::replay_records(header, lines), hold))
    }

    fn replay_records(
        header: JournalHeader,
        lines: Vec<JournalLine>,
    ) -> Vec<(DisplayRecord, bool)> {
        let legacy_rows = header.packed_legacy_rows;
        lines
            .into_iter()
            .enumerate()
            .map(|(index, mut line)| {
                line.align_v1_fork_chunk();
                (index, line)
            })
            .filter_map(|(index, line)| match line {
                JournalLine::Record {
                    id,
                    kind,
                    source,
                    payload,
                    ..
                } => Some((
                    DisplayRecord {
                        id,
                        kind,
                        source,
                        payload,
                    },
                    legacy_rows.is_some_and(|boundary| index >= boundary),
                )),
                _ => None,
            })
            .collect()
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

    /// Append a row only when the same verified history is still the source.
    /// A false result means no row was written and the snapshot must be reread.
    pub fn append_public_once_if_snapshot(
        &self,
        id: &str,
        kind: DisplayKind,
        source: &DisplaySource,
        payload: &Value,
        budget: &std::sync::Arc<protocol::ContentBudget>,
        snapshot: &mut ProjectionAssociationSnapshot,
    ) -> ChatResult<bool> {
        if projection_path(&snapshot.session) != self.path || !snapshot._hold.belongs_to(budget) {
            return Ok(false);
        }
        let (Some(parent), Some(agent), Some(wire)) = (
            payload["parentPath"].as_str(),
            payload["agentId"].as_str(),
            payload["wireId"].as_str(),
        ) else {
            return Ok(false);
        };
        if kind != DisplayKind::ChildSession
            || payload["acpChildAssociation"] != 1
            || payload["acpPublic"] == 2
            || snapshot
                .first_association(Path::new(parent), agent)
                .is_some()
        {
            return Ok(false);
        }
        let bytes = parent
            .len()
            .saturating_add(agent.len())
            .saturating_add(wire.len())
            .saturating_add(4 * size_of::<AssociationRecord>());
        let hold = match budget.try_reserve_shared_bytes(bytes) {
            Ok(hold) => hold,
            Err(_) => return Ok(false),
        };
        let added = AssociationRecord {
            parent: parent.to_owned(),
            agent: agent.to_owned(),
            wire: wire.to_owned(),
            _hold: hold,
        };
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let row = BorrowedLine::record(id, kind, source, payload);
        // Preparation and publication share one lock acquisition. All of these
        // failures precede the physical write and can safely release the
        // optional snapshot before using the ordinary path.
        let workspace = match self.prepare_append_locked(row, budget, None, false) {
            Ok(workspace) => workspace,
            Err(ChatError::ContentBudgetExceeded) => return Ok(false),
            Err(error) => return Err(error),
        };
        #[cfg(test)]
        ASSOCIATION_PREPARE_LOCKED.with(|slot| {
            slot.set(Some(matches!(
                JOURNAL_IO.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            )));
        });
        let state = append_state(&workspace);
        if let Err(error) = register_append_workspace(&self.path, &workspace, &state) {
            return match error {
                ChatError::ContentBudgetExceeded => Ok(false),
                error => Err(error),
            };
        }
        if let Err(error) = prepare_append_readers(&self.path, &row) {
            return match error {
                ChatError::ContentBudgetExceeded => Ok(false),
                error => Err(error),
            };
        }
        let mut work = state.lock().unwrap_or_else(|error| error.into_inner());
        let Some(expected) = snapshot.witness else {
            return Ok(false);
        };
        if work.path != self.path {
            return Ok(false);
        }
        let Some(cache) = work.validation.as_ref() else {
            return Ok(false);
        };
        let Some(old) = cache.file else {
            return Ok(false);
        };
        if !old.matches(expected) || cache.contains_possible(row.id) {
            return Ok(false);
        }
        let Some(mut input) = append_reader(&self.path)? else {
            return Ok(false);
        };
        if input.metadata()?.len() != old.len {
            return Ok(false);
        }
        let expected_name = ExpectedProjectionName::current_file(Some(&input))?;
        // From this point a failed prefix verification exits before rename.
        // Never fall back to a cold write under a stale snapshot.
        work.validation.as_mut().expect("cache present").file = None;
        let result = self.write_public_append(
            &mut work.line,
            &row,
            Some(&mut input),
            true,
            Some(old),
            AppendPublication {
                schema_version: old.schema_version,
                upgrade: None,
                track: true,
                expected_name,
            },
        );
        let next = match result {
            Ok(next) => next,
            Err(failure) => {
                work.validation.as_mut().expect("cache present").reset();
                if matches!(failure.error, ChatError::ConcurrentMutation) {
                    return Ok(false);
                }
                return Err(failure.error);
            }
        };
        let cache = work.validation.as_mut().expect("cache present");
        cache.insert(row.id);
        cache.file = next;
        snapshot.added.push_back(added);
        snapshot.witness = next;
        Ok(true)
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
        // Clone only weak handles under the registry lock; upgrading and
        // dropping strong references can otherwise reenter the registry.
        let registered = append_workspaces()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.path)
            .cloned();
        if let Some(existing) = existing {
            let state = append_state(&existing);
            {
                let work = state.lock().unwrap_or_else(|e| e.into_inner());
                if work.path != self.path || !std::sync::Arc::ptr_eq(&work.budget, budget) {
                    return Err(ChatError::ContentBudgetExceeded);
                }
            }
            register_append_workspace(&self.path, &existing, &state)?;
            return Ok(existing);
        }
        if let Some(entry) = registered {
            if let Some(state) = entry.state.upgrade() {
                {
                    let work = state.lock().unwrap_or_else(|e| e.into_inner());
                    if work.path != self.path || !std::sync::Arc::ptr_eq(&work.budget, budget) {
                        return Err(ChatError::ContentBudgetExceeded);
                    }
                }
                let workspace = match entry.workspace.upgrade() {
                    Some(workspace)
                        if std::sync::Arc::ptr_eq(&append_state(&workspace), &state) =>
                    {
                        workspace
                    }
                    _ => new_append_owner(state.clone(), budget)?,
                };
                register_append_workspace(&self.path, &workspace, &state)?;
                return Ok(workspace);
            }
        }
        // The registry can retain one dead outer Arc through its Weak even
        // after that wrapper's own reservation is returned.
        let metadata = std::mem::size_of::<Mutex<ProjectionAppendState>>()
            .saturating_add(std::mem::size_of::<AppendRegistryEntry>())
            .saturating_add(2 * std::mem::size_of::<usize>())
            .saturating_add(append_owner_bytes());
        let hold = budget
            .try_reserve(1, (APPEND_IO_BUFFER_BYTES + 2048).saturating_add(metadata))
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        let state = std::sync::Arc::new(Mutex::new(ProjectionAppendState {
            path: self.path.clone(),
            budget: budget.clone(),
            holds: vec![hold],
            bound: 0,
            validation: None,
            packed_header_prepaid: false,
            line: Vec::new(),
        }));
        let workspace = new_append_owner(state.clone(), budget)?;
        {
            let mut work = state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut file) = append_reader(&self.path)? {
                let (_, bound, _, _) = append_scan(&mut file, budget.snapshot().max_bytes)?;
                work.grow(bound)?;
            }
            work.validation = AppendValidation::try_new(|bytes| budget.try_reserve(0, bytes));
        }
        register_append_workspace(&self.path, &workspace, &state)?;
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
        self.prepare_append(
            BorrowedLine::record(id, kind, source, payload),
            budget,
            existing,
            false,
        )
    }

    /// Prepare an ACP-owned storage envelope, including the possible header upgrade.
    pub fn prepare_packed_terminal_append(
        &self,
        id: &str,
        kind: DisplayKind,
        source: &DisplaySource,
        payload: &Value,
        budget: &std::sync::Arc<protocol::ContentBudget>,
        existing: Option<AppendWorkspace>,
    ) -> ChatResult<AppendWorkspace> {
        validate_packed_payload(payload)?;
        self.prepare_append(
            BorrowedLine::record(id, kind, source, payload),
            budget,
            existing,
            true,
        )
    }

    fn prepare_append(
        &self,
        row: BorrowedLine<'_>,
        budget: &std::sync::Arc<protocol::ContentBudget>,
        existing: Option<AppendWorkspace>,
        packing: bool,
    ) -> ChatResult<AppendWorkspace> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        self.prepare_append_locked(row, budget, existing, packing)
    }

    /// Caller holds JOURNAL_IO across preparation and any following publication.
    fn prepare_append_locked(
        &self,
        row: BorrowedLine<'_>,
        budget: &std::sync::Arc<protocol::ContentBudget>,
        existing: Option<AppendWorkspace>,
        packing: bool,
    ) -> ChatResult<AppendWorkspace> {
        let workspace = self.prepare_append_workspace_locked(budget, existing)?;
        {
            // A caller can swap public workspace values through their mutexes.
            // Keep this outer value stable while validating and growing its state.
            let owner = workspace.lock().unwrap_or_else(|e| e.into_inner());
            let mut work = owner.state.lock().unwrap_or_else(|e| e.into_inner());
            if work.path != self.path || !std::sync::Arc::ptr_eq(&work.budget, budget) {
                return Err(ChatError::ContentBudgetExceeded);
            }
            let row_bound = allocation_bound(&row, budget.snapshot().max_bytes).saturating_add(4);
            if packing && !work.packed_header_prepaid {
                let bound = work
                    .bound
                    .max(row_bound)
                    .saturating_add(PACKED_HEADER_OVERHEAD);
                work.grow(bound)?;
                work.packed_header_prepaid = true;
            } else {
                work.grow(row_bound)?;
            }
        }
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
        self.append_once_prepared(
            BorrowedLine::record(id, kind, source, payload),
            workspace,
            false,
        )
    }

    /// Publish a prepared ACP envelope, upgrading a legacy header in the same
    /// atomic replacement as this row's reserve and record.
    pub fn append_packed_terminal_once_prepared(
        &self,
        id: &str,
        kind: DisplayKind,
        source: &DisplaySource,
        payload: &Value,
        workspace: &AppendWorkspace,
    ) -> ChatResult<()> {
        validate_packed_payload(payload)?;
        self.append_once_prepared(
            BorrowedLine::record(id, kind, source, payload),
            workspace,
            true,
        )
    }

    /// Fast path for flushing multiple already-prepared rows in one atomic replacement
    /// when the append validation cache is warm. Declines (`Ok(false)`) with zero file
    /// mutation whenever schema upgrade, deduplication uncertainty, or slow-path error
    /// attribution is required.
    pub fn try_append_public_batch_prepared(
        &self,
        rows: &[PreparedPublicAppend<'_>],
        workspace: &AppendWorkspace,
    ) -> ChatResult<bool> {
        use std::io::{Seek, SeekFrom};

        if rows.len() < 2 || rows.len() > MAX_CHAT_BATCH {
            return Ok(false);
        }
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let state = append_state(workspace);
        {
            let work = state.lock().unwrap_or_else(|e| e.into_inner());
            if work.path != self.path {
                return Err(ChatError::ContentBudgetExceeded);
            }
        }
        register_append_workspace(&self.path, workspace, &state)?;
        {
            let work = state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(cache) = work.validation.as_deref() else {
                return Ok(false);
            };
            let Some(old) = cache.file else {
                return Ok(false);
            };
            let Some(file) = append_reader(&self.path)? else {
                return Ok(false);
            };
            if file.metadata()?.len() != old.len {
                return Ok(false);
            }
            for (index, row) in rows.iter().enumerate() {
                if old.schema_version == PACKED_SCHEMA_VERSION {
                    if row.packed {
                        if validate_packed_payload(row.payload).is_err() {
                            return Ok(false);
                        }
                    } else if row.payload["acpPublic"] == 2 {
                        return Ok(false);
                    }
                } else if row.packed {
                    return Ok(false);
                }
                if cache.contains_possible(row.id) {
                    return Ok(false);
                }
                if rows[..index].iter().any(|prev| prev.id == row.id) {
                    return Ok(false);
                }
            }
        }
        for row in rows {
            let borrowed = BorrowedLine::record(row.id, row.kind, row.source, row.payload);
            if prepare_append_readers(&self.path, &borrowed).is_err() {
                return Ok(false);
            }
        }
        let mut work = state.lock().unwrap_or_else(|e| e.into_inner());
        if work.path != self.path {
            return Err(ChatError::ContentBudgetExceeded);
        }
        work.line.clear();
        let mut file = append_reader(&self.path)?;
        let Some(input) = file.as_mut() else {
            return Ok(false);
        };
        let Some(old) = work.validation.as_deref().and_then(|cache| cache.file) else {
            return Ok(false);
        };
        if input.metadata()?.len() != old.len {
            return Ok(false);
        }
        let old = work
            .validation
            .as_deref_mut()
            .and_then(|cache| cache.file.take());
        let Some(old) = old else {
            return Ok(false);
        };
        #[cfg(test)]
        BEFORE_CACHED_COPY.with(|hook| {
            if let Some(mutate) = hook.borrow_mut().take() {
                mutate();
            }
        });
        let first = BorrowedLine::record(rows[0].id, rows[0].kind, rows[0].source, rows[0].payload);
        let mut borrowed = [first; MAX_CHAT_BATCH];
        for (slot, row) in borrowed[1..rows.len()].iter_mut().zip(rows.iter().skip(1)) {
            *slot = BorrowedLine::record(row.id, row.kind, row.source, row.payload);
        }
        let expected_name = ExpectedProjectionName::current_file(Some(input))?;
        match self.write_public_append_batch(
            &mut work.line,
            &borrowed[..rows.len()],
            Some(input),
            true,
            Some(old),
            AppendPublication {
                schema_version: old.schema_version,
                upgrade: None,
                track: true,
                expected_name,
            },
        ) {
            Ok(next) => {
                if let Some(cache) = work.validation.as_deref_mut() {
                    for row in rows {
                        cache.insert(row.id);
                    }
                    cache.file = next;
                }
                Ok(true)
            }
            Err(failure) => {
                if failure.prefix_verified {
                    return Err(failure.error);
                }
                if !matches!(failure.error, ChatError::ConcurrentMutation) {
                    input.seek(SeekFrom::Start(0))?;
                    if old.matches_file(input)? {
                        return Err(failure.error);
                    }
                }
                if let Some(cache) = work.validation.as_deref_mut() {
                    cache.reset();
                }
                Ok(false)
            }
        }
    }

    fn append_once_prepared(
        &self,
        row: BorrowedLine<'_>,
        workspace: &AppendWorkspace,
        packing: bool,
    ) -> ChatResult<()> {
        let _io = JOURNAL_IO.lock().unwrap_or_else(|error| error.into_inner());
        let state = append_state(workspace);
        {
            let work = state.lock().unwrap_or_else(|e| e.into_inner());
            if work.path != self.path {
                return Err(ChatError::ContentBudgetExceeded);
            }
        }
        register_append_workspace(&self.path, workspace, &state)?;
        prepare_append_readers(&self.path, &row)?;
        let mut work = state.lock().unwrap_or_else(|e| e.into_inner());
        if work.path != self.path {
            return Err(ChatError::ContentBudgetExceeded);
        }
        self.append_verified(&row, &mut work, packing)
    }

    fn append_verified(
        &self,
        row: &BorrowedLine<'_>,
        work: &mut ProjectionAppendState,
        packing: bool,
    ) -> ChatResult<()> {
        use std::io::{Seek, SeekFrom};

        work.line.clear();
        let reserved_marker =
            !packing && row.payload.is_some_and(|payload| payload["acpPublic"] == 2);
        let required_schema = if packing {
            PACKED_SCHEMA_VERSION
        } else {
            LEGACY_SCHEMA_VERSION
        };
        let old = work
            .validation
            .as_deref_mut()
            .and_then(|cache| cache.file.take());
        let mut file = append_reader(&self.path)?;
        if let Some(cache) = work.validation.as_deref_mut() {
            // Invalidate before any work. Only a successful atomic write
            // with both durability steps can install the next witness.
            if let (Some(input), Some(old)) = (file.as_mut(), old) {
                if (!packing || old.schema_version == PACKED_SCHEMA_VERSION)
                    && (!reserved_marker || old.schema_version != PACKED_SCHEMA_VERSION)
                    && !cache.contains_possible(row.id)
                    && input.metadata()?.len() == old.len
                {
                    #[cfg(test)]
                    BEFORE_CACHED_COPY.with(|hook| {
                        if let Some(mutate) = hook.borrow_mut().take() {
                            mutate();
                        }
                    });
                    let expected_name = ExpectedProjectionName::current_file(Some(input))?;
                    match self.write_public_append(
                        &mut work.line,
                        row,
                        Some(input),
                        true,
                        Some(old),
                        AppendPublication {
                            schema_version: old.schema_version,
                            upgrade: None,
                            track: true,
                            expected_name,
                        },
                    ) {
                        Ok(next) => {
                            cache.insert(row.id);
                            cache.file = next;
                            return Ok(());
                        }
                        Err(failure) => {
                            if failure.prefix_verified {
                                return Err(failure.error);
                            }
                            if !matches!(failure.error, ChatError::ConcurrentMutation) {
                                // The staging failure may have interrupted
                                // validation. Keep the prior error precedence:
                                // a changed source goes through the parser
                                // before an output failure can be returned.
                                input.seek(SeekFrom::Start(0))?;
                                if old.matches_file(input)? {
                                    return Err(failure.error);
                                }
                            }
                            input.seek(SeekFrom::Start(0))?;
                        }
                    }
                }
            }
            cache.reset();
        }
        let mut verified = None;
        let mut existing = false;
        let mut nonempty = false;
        let mut final_newline = false;
        let mut recovered = None;
        let mut version = LEGACY_SCHEMA_VERSION;
        let mut upgrade = None;
        if let Some(file) = file.as_mut() {
            let limit = work.budget.snapshot().max_bytes;
            let (max_line, max_bound, _, _) = append_scan(file, limit)?;
            #[cfg(test)]
            AFTER_APPEND_SCAN.with(|hook| {
                if let Some(mutate) = hook.borrow_mut().take() {
                    mutate();
                }
            });
            work.grow(max_bound)?;
            // Once the mandatory parser is funded, spare connection bytes may
            // rebuild its cache. Keep the active producer's credit available.
            if work.validation.is_none() {
                recovered =
                    AppendValidation::try_new(|bytes| work.budget.try_reserve_shared_bytes(bytes));
            }
            let consider_upgrade = packing;
            let mut hash = ValidationWriter::new(
                std::io::sink(),
                work.validation.is_some() || recovered.is_some() || consider_upgrade,
            );
            // reserve_exact avoids geometric line-buffer growth beyond its
            // prepaid encoded bound. The DOM is covered by the same bound.
            let additional = max_line.saturating_sub(work.line.len());
            work.line.reserve_exact(additional);
            let mut reader = std::io::BufReader::new(&mut *file);
            let mut first = true;
            let mut boundary = None;
            let mut reserve = None;
            let mut row_index = 0usize;
            while read_funded_append_line(&mut reader, work, &mut recovered, limit)? {
                let line = &work.line;
                let prepaid_parse = work.bound.saturating_sub(work.line.capacity());
                nonempty = true;
                final_newline = line.last() == Some(&b'\n');
                let mut identity = None;
                if first {
                    let header: Header = parse_header(line)?;
                    header.validate()?;
                    version = header.schema_version;
                    if reserved_marker && version == PACKED_SCHEMA_VERSION {
                        return Err(ChatError::PersistenceFailed(
                            "packed projection requires prepared append".into(),
                        ));
                    }
                    boundary = packed_boundary(line, version)?;
                    if version == PACKED_SCHEMA_VERSION
                        && !consider_upgrade
                        && work.validation.is_none()
                        && recovered.is_none()
                    {
                        hash = ValidationWriter::new(std::io::sink(), true);
                    }
                    if consider_upgrade && version != PACKED_SCHEMA_VERSION {
                        let mut bound = AllocationCounter::new(limit);
                        std::io::Write::write_all(&mut bound, line)
                            .map_err(|_| ChatError::ContentBudgetExceeded)?;
                        upgrade = Some(HeaderUpgrade {
                            header_len: line.len(),
                            header_bound: bound.bound(),
                            legacy_rows: 0,
                        });
                    }
                    first = false;
                } else if !line.iter().all(u8::is_ascii_whitespace) {
                    if let Some(start) = boundary {
                        if row_index == start || row_index == start.saturating_add(1) {
                            // Do not retain an owned ID across the typed decode.
                            let ordinary =
                                scan_historical_identity(line, HistoricalIdentity::Discard).is_ok();
                            if row_index == start {
                                reserve = Some(packed_reserve_identity(
                                    line,
                                    ordinary,
                                    &work.budget,
                                    prepaid_parse,
                                )?);
                            } else {
                                let record = packed_record_identity(
                                    line,
                                    ordinary,
                                    &work.budget,
                                    prepaid_parse,
                                )?;
                                if !reserve
                                    .take()
                                    .is_some_and(|expected| record.matches(expected))
                                {
                                    return Err(damaged());
                                }
                                boundary = None;
                            }
                        }
                    }
                    row_index += 1;
                    let (_legacy_parse, id) = match historical_record_id_without_legacy(line) {
                        Some(ParsedIdentity(id)) => (None, id),
                        None => {
                            let hold = reserve_legacy_parse(line, &work.budget, prepaid_parse)?;
                            (Some(hold), historical_record_id_legacy(line)?)
                        }
                    };
                    if let Some(id) = id {
                        existing |= id == row.id;
                        identity = Some(id);
                    }
                }
                hash.observe(line);
                if let Some(id) = identity {
                    if let Some(cache) = work.validation.as_deref_mut().or(recovered.as_deref_mut())
                    {
                        cache.insert(&id);
                    }
                }
                work.line.clear();
            }
            if boundary.is_some() {
                return Err(damaged());
            }
            if let Some(upgrade) = upgrade.as_mut() {
                upgrade.legacy_rows = row_index;
            }
            drop(reader);
            file.seek(SeekFrom::Start(0))?;
            verified = hash.validated(version);
            if let Some(upgrade) = upgrade.as_ref().filter(|_| !existing) {
                work.grow(upgrade.header_bound.saturating_add(PACKED_HEADER_OVERHEAD))?;
                work.packed_header_prepaid = true;
            }
            if existing {
                #[cfg(unix)]
                if packing
                    && !ExpectedProjectionName::current_file(Some(file))?.matches(&self.path)?
                {
                    return Err(ChatError::ConcurrentMutation);
                }
                // The preceding rename may have succeeded before directory
                // sync returned Err. Seeing an ID alone is not durability.
                crate::persist::tighten_file_mode(&self.path)?;
                file.sync_all()?;
                crate::persist::sync_parent_dir(&self.path)?;
                return Ok(());
            }
        }
        let schema_version = if upgrade.is_some() || !nonempty {
            required_schema
        } else {
            version
        };
        let mut expected_name = ExpectedProjectionName::current_file(file.as_ref())?;
        let mut retry = !packing;
        let next = loop {
            let failure = match self.write_public_append(
                &mut work.line,
                row,
                file.as_mut().filter(|_| nonempty),
                final_newline,
                verified,
                AppendPublication {
                    schema_version,
                    upgrade: upgrade.take(),
                    track: work.validation.is_some() || recovered.is_some(),
                    expected_name,
                },
            ) {
                Ok(next) => break next,
                Err(failure) => failure,
            };
            // A metadata-only touch can invalidate the rename check. Retry once
            // against the same open file, after verifying its entire prefix.
            if !retry || !matches!(failure.error, ChatError::ConcurrentMutation) {
                return Err(failure.error);
            }
            let (Some(input), Some(witness)) = (file.as_mut(), verified) else {
                return Err(failure.error);
            };
            expected_name = ExpectedProjectionName::current_file(Some(input))?;
            input.seek(SeekFrom::Start(0))?;
            if !witness.matches_file(input)? || !expected_name.matches(&self.path)? {
                return Err(failure.error);
            }
            retry = false;
        };
        if recovered.is_some() {
            work.validation = recovered;
        }
        if let Some(cache) = work.validation.as_deref_mut() {
            cache.insert(row.id);
            cache.file = next;
        }
        Ok(())
    }

    fn write_public_append(
        &self,
        line: &mut Vec<u8>,
        row: &BorrowedLine<'_>,
        file: Option<&mut std::fs::File>,
        final_newline: bool,
        verified: Option<ValidatedBytes>,
        publication: AppendPublication,
    ) -> Result<Option<ValidatedBytes>, AppendWriteFailure> {
        self.write_public_append_batch(
            line,
            std::slice::from_ref(row),
            file,
            final_newline,
            verified,
            publication,
        )
    }

    fn write_public_append_batch(
        &self,
        line: &mut Vec<u8>,
        rows: &[BorrowedLine<'_>],
        file: Option<&mut std::fs::File>,
        final_newline: bool,
        verified: Option<ValidatedBytes>,
        publication: AppendPublication,
    ) -> Result<Option<ValidatedBytes>, AppendWriteFailure> {
        use std::io::{Read, Write};

        #[cfg(test)]
        if FAIL_APPEND_BEFORE_COPY.with(|fault| fault.replace(false)) {
            return Err(AppendWriteFailure {
                error: std::io::Error::from(std::io::ErrorKind::PermissionDenied).into(),
                prefix_verified: false,
            });
        }
        if let Some(parent) = self.path.parent() {
            crate::persist::ensure_private_session_dir(parent).map_err(|error| {
                AppendWriteFailure {
                    error: error.into(),
                    prefix_verified: false,
                }
            })?;
        }
        let mut changed = false;
        let mut prefix_verified = false;
        let mut source_replaced = false;
        let mut next = None;
        let file = file.as_deref();
        let prefix = file.filter(|_| verified.is_some() && publication.upgrade.is_none());
        let result = crate::persist::write_private_projection_atomic(
            &self.path,
            prefix,
            |staged, cloned| {
                let mut output =
                    ValidationWriter::new(&*staged, publication.track || verified.is_some());
                if let Some(mut file) = file {
                    if let Some(expected) = verified {
                        let source = if cloned { &*staged } else { file };
                        let input = source.take(expected.len.saturating_add(1));
                        // Scanning and parsing have already released their IO
                        // buffers. Reuse that prepaid space for the verified copy.
                        let mut input =
                            std::io::BufReader::with_capacity(APPEND_IO_BUFFER_BYTES, input);
                        let actual = if let Some(upgrade) = publication.upgrade.as_ref() {
                            copy_upgraded_prefix(
                                &mut input,
                                &mut output,
                                line,
                                upgrade,
                                expected.schema_version,
                            )?
                        } else {
                            if cloned {
                                // Reading the clone verifies the exact bytes we
                                // will publish and positions it at the append point.
                                let mut check = output.with_output(std::io::sink());
                                copy_projection_prefix(&mut input, &mut check)?;
                                output = check.with_output(&*staged);
                            } else {
                                copy_projection_prefix(&mut input, &mut output)?;
                            }
                            output.validated(expected.schema_version)
                        };
                        // The read buffer or clone may already contain the old
                        // bytes, even when another writer changed the same inode.
                        let current = file.metadata()?;
                        changed = !actual.is_some_and(|actual| expected.matches(actual))
                            || current.len() != expected.len
                            || publication.expected_name
                                != ExpectedProjectionName::from_metadata(&current);
                        if changed {
                            return Err(std::io::Error::other("projection changed during append"));
                        }
                        prefix_verified = true;
                    } else {
                        std::io::copy(&mut file, output.untracked_output())?;
                    }
                    if !final_newline {
                        output.write_all(b"\n")?;
                    }
                } else if publication.schema_version == PACKED_SCHEMA_VERSION {
                    output.write_all(b"{\"schema_version\":2,\"acp_packed_legacy_rows\":0}\n")?;
                } else {
                    output.write_all(b"{\"schema_version\":1}\n")?;
                }
                for row in rows {
                    write_public_line(
                        &mut output,
                        line,
                        &BorrowedLine {
                            ty: "reserve",
                            payload: None,
                            ..*row
                        },
                    )?;
                    write_public_line(&mut output, line, row)?;
                }
                next = output.validated(publication.schema_version);
                Ok(())
            },
            || {
                #[cfg(all(test, unix))]
                if let Some(replace) = BEFORE_PACKED_RENAME.with(|slot| slot.borrow_mut().take()) {
                    replace()?;
                }
                // An open reader can still name an old inode after another
                // writer atomically replaces the journal at the same path.
                if !publication.expected_name.matches(&self.path)? {
                    source_replaced = true;
                    return Err(std::io::Error::other(
                        "projection source changed before rename",
                    ));
                }
                Ok(())
            },
        );
        if changed || source_replaced {
            return Err(AppendWriteFailure {
                error: ChatError::ConcurrentMutation,
                prefix_verified,
            });
        }
        result.map_err(|error| AppendWriteFailure {
            error: error.into(),
            prefix_verified,
        })?;
        Ok(next)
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
        let (header, mut lines) = read_journal(&self.path, None)?;
        if header.packed_legacy_rows.is_some() && payload["acpPublic"] == 2 {
            return Err(ChatError::PersistenceFailed(
                "packed projection requires prepared append".into(),
            ));
        }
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
        write_lines_with_header(&self.path, &header, &lines)?;
        Ok(id)
    }
}

fn copy_projection_prefix(
    input: &mut impl std::io::Read,
    output: &mut impl std::io::Write,
) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(fault) = AFTER_CACHED_PREFIX.with(|slot| slot.borrow_mut().take()) {
        let mut bytes = [0; 64];
        input.read_exact(&mut bytes)?;
        output.write_all(&bytes)?;
        fault()?;
    }
    std::io::copy(input, output)?;
    Ok(())
}

fn copy_upgraded_prefix(
    input: &mut impl std::io::Read,
    output: &mut impl std::io::Write,
    line: &mut Vec<u8>,
    upgrade: &HeaderUpgrade,
    old_schema: u32,
) -> std::io::Result<Option<ValidatedBytes>> {
    debug_assert!(line.capacity() >= upgrade.header_len);
    line.resize(upgrade.header_len, 0);
    input.read_exact(line)?;
    let mut original = ValidationWriter::new(std::io::sink(), true);
    original.observe(line);
    // Keep legacy metadata in its original JSON representation. Unknown
    // keys, lexical numbers, and a possible legacy boundary lookalike survive.
    write!(
        output,
        r#"{{"schema_version":{PACKED_SCHEMA_VERSION},"acp_packed_legacy_rows":{},"legacy_header":"#,
        upgrade.legacy_rows
    )?;
    let ended_in_newline = line.last() == Some(&b'\n');
    output.write_all(line.strip_suffix(b"\n").unwrap_or(line))?;
    output.write_all(if ended_in_newline { b"}\n" } else { b"}" })?;
    line.clear();
    let mut verified = original.with_output(output);
    copy_projection_prefix(input, &mut verified)?;
    Ok(verified.validated(old_schema))
}

pub fn projection_path(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".projection");
    session.with_file_name(name)
}

fn read_lines(path: &Path) -> ChatResult<Vec<JournalLine>> {
    read_lines_impl(path, None)
}

const REPLAY_BUFFER_BYTES: usize = 8192;

struct PaidReplayReader<'a, R> {
    inner: R,
    budget: &'a std::sync::Arc<protocol::ContentBudget>,
    hold: &'a mut protocol::ContentReservation,
    counter: AllocationCounter,
    raw_bytes: usize,
    parsed_bytes: usize,
    header_seen: bool,
    exhausted: bool,
    witness: ValidationWriter<std::io::Sink>,
}

impl<R> PaidReplayReader<'_, R> {
    fn paid_raw_space(&self) -> usize {
        // read_line grows a single allocation while the previous header and
        // decoded rows survive. Price the old/new raw buffer overlap.
        REPLAY_BUFFER_BYTES.saturating_add(self.raw_bytes.saturating_mul(4))
    }

    fn prepare_row(&mut self, row: &str) -> ChatResult<()> {
        if !self.header_seen {
            // The typed header parser does not materialize its opaque metadata.
            self.header_seen = true;
            return Ok(());
        }
        // Both the temporary JournalLine Vec and exported DisplayRecord Vec
        // can hold allocated storage while conversion moves the row values.
        const ROW_SLOTS: usize =
            4 * (size_of::<JournalLine>() + size_of::<(DisplayRecord, bool)>());
        let retained = self.parsed_bytes.saturating_add(ROW_SLOTS);
        let base = self.paid_raw_space().saturating_add(retained);
        let limit = self.budget.snapshot().max_bytes;
        let proof = legacy_budget::preflight(row.as_bytes(), limit, |bound| {
            self.ensure_paid(base.saturating_add(bound)).is_ok()
        })
        .map_err(|error| match error {
            legacy_budget::PreflightError::Budget => ChatError::ContentBudgetExceeded,
            legacy_budget::PreflightError::Json(_) => damaged(),
        })?;
        self.parsed_bytes = retained.saturating_add(proof);
        Ok(())
    }

    fn ensure_paid(&mut self, bound: usize) -> ChatResult<()> {
        let missing = bound.saturating_sub(self.hold.bytes());
        if missing != 0 {
            let mut extra = self
                .budget
                .try_reserve_shared_bytes(missing)
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
            self.hold
                .merge_owned(&mut extra)
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
        }
        Ok(())
    }
}

impl<R: std::io::Read> std::io::Read for PaidReplayReader<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Write;
        let count = self.inner.read(output)?;
        self.witness.observe(&output[..count]);
        self.raw_bytes = self.raw_bytes.saturating_add(count);
        let raw_and_parsed = self.paid_raw_space().saturating_add(self.parsed_bytes);
        let enough = self.counter.write_all(&output[..count]).is_ok()
            && self
                .counter
                .bound()
                .checked_add(REPLAY_BUFFER_BYTES)
                .is_some_and(|bound| self.ensure_paid(bound.max(raw_and_parsed)).is_ok());
        if !enough {
            self.exhausted = true;
            return Err(std::io::Error::other("projection budget exhausted"));
        }
        Ok(count)
    }
}

fn read_journal_paid(
    path: &Path,
    cap: u64,
    initial_bytes: usize,
    budget: &std::sync::Arc<protocol::ContentBudget>,
) -> ChatResult<(
    JournalHeader,
    Vec<JournalLine>,
    protocol::ContentReservation,
    Option<ValidatedBytes>,
)> {
    use std::io::Read;
    let empty = || {
        let hold = budget
            .try_reserve_shared_bytes(0)
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        Ok((JournalHeader::empty(), Vec::new(), hold, None))
    };
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && cap == 0 => return empty(),
        Err(error) => return Err(error.into()),
    };
    if file.metadata()?.len() != cap {
        return Err(ChatError::ConcurrentMutation);
    }
    if cap == 0 {
        if file.metadata()?.len() != 0 {
            return Err(ChatError::ConcurrentMutation);
        }
        return empty();
    }
    // Shared history is separately funded by the same connection ledger.
    // The current event's workspace only owns allocations for that event.
    let mut hold = budget
        .try_reserve_shared_bytes(initial_bytes.max(REPLAY_BUFFER_BYTES))
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
    let mut counter = AllocationCounter::new(budget.snapshot().max_bytes);
    counter.copies = 8;
    let (header, lines, witness) = {
        let mut reader = PaidReplayReader {
            inner: (&file).take(cap),
            budget,
            hold: &mut hold,
            counter,
            raw_bytes: 0,
            parsed_bytes: 0,
            header_seen: false,
            exhausted: false,
            witness: ValidationWriter::new(std::io::sink(), true),
        };
        let result = parse_lines_before(&mut reader, |paid, line| paid.prepare_row(line));
        if reader.exhausted {
            return Err(ChatError::ContentBudgetExceeded);
        }
        let (header, lines) = result?;
        if reader.inner.limit() != 0 || file.metadata()?.len() != cap {
            return Err(ChatError::ConcurrentMutation);
        }
        (header, lines, reader.witness.validated(0))
    };
    // The successfully parsed storage no longer owns the read buffer.
    drop(
        hold.split(0, REPLAY_BUFFER_BYTES)
            .map_err(|_| ChatError::ContentBudgetExceeded)?,
    );
    Ok((header, lines, hold, witness))
}

fn read_lines_impl(path: &Path, cap: Option<u64>) -> ChatResult<Vec<JournalLine>> {
    read_journal(path, cap).map(|(_, lines)| lines)
}

fn read_journal(path: &Path, cap: Option<u64>) -> ChatResult<(JournalHeader, Vec<JournalLine>)> {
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
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok((JournalHeader::empty(), Vec::new()))
        }
        Err(error) => Err(error.into()),
    }
}

fn parse_lines<R: std::io::Read>(file: R) -> ChatResult<(JournalHeader, Vec<JournalLine>)> {
    parse_lines_before(file, |_, _| Ok(()))
}

fn read_journal_line<R: BufRead>(reader: &mut R) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    Ok(Some(line))
}

fn parse_lines_before<R: std::io::Read>(
    file: R,
    mut before: impl FnMut(&mut R, &str) -> ChatResult<()>,
) -> ChatResult<(JournalHeader, Vec<JournalLine>)> {
    let mut reader = std::io::BufReader::with_capacity(REPLAY_BUFFER_BYTES, file);
    let Some(header) = read_journal_line(&mut reader)? else {
        return Ok((JournalHeader::empty(), Vec::new()));
    };
    before(reader.get_mut(), header.trim())?;
    let schema: Header = parse_header(header.trim().as_bytes()).map_err(|_| damaged())?;
    schema.validate()?;
    let boundary = packed_boundary(header.as_bytes(), schema.schema_version)?;
    let mut records = Vec::new();
    while let Some(line) = read_journal_line(&mut reader)? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        before(reader.get_mut(), trimmed)?;
        let parsed: JournalLine = serde_json::from_str(trimmed)
            .map_err(|_| ChatError::PersistenceFailed("projection journal damaged".into()))?;
        records.push(parsed);
    }
    if let Some(start) = boundary {
        validate_packed_pair(records.get(start), records.get(start.saturating_add(1)))?;
    }
    Ok((
        JournalHeader {
            raw: header.into(),
            packed_legacy_rows: boundary,
        },
        records,
    ))
}

#[derive(Deserialize)]
struct PackedPairRow<'a> {
    #[serde(rename = "type")]
    row_type: String,
    id: String,
    kind: DisplayKind,
    source: DisplaySource,
    #[serde(borrow)]
    payload: Option<&'a RawValue>,
}

impl PackedPairRow<'_> {
    // Only a fixed-size typed identity survives to the next scanned line.
    fn identity(self, expected_type: &str) -> ChatResult<ValidatedBytes> {
        if self.row_type != expected_type {
            return Err(damaged());
        }
        let mut hash = ValidationWriter::new(std::io::sink(), true);
        serde_json::to_writer(&mut hash, &(self.id, self.kind, self.source))?;
        Ok(hash
            .validated(PACKED_SCHEMA_VERSION)
            .expect("pair identity hash"))
    }
}

fn borrowed_object<'a, T: Deserialize<'a>>(json: &'a str) -> Option<T> {
    // Serde struct views also accept arrays, unlike Value's field lookup.
    if !json.trim_start().starts_with('{') {
        return None;
    }
    serde_json::from_str(json).ok()
}

fn borrowed_string(raw: &RawValue) -> Option<&str> {
    let text = raw.get().trim().strip_prefix('"')?.strip_suffix('"')?;
    (!text.contains('\\')).then_some(text)
}

fn ordinary_packed_payload(payload: &RawValue) -> bool {
    #[derive(Deserialize)]
    struct Payload<'a> {
        #[serde(rename = "acpPublic", borrow)]
        version: &'a RawValue,
        #[serde(borrow)]
        flavor: &'a RawValue,
        #[serde(borrow)]
        update: &'a RawValue,
    }
    #[derive(Deserialize)]
    struct Update<'a> {
        #[serde(rename = "sessionUpdate", borrow)]
        kind: &'a RawValue,
        #[serde(borrow)]
        output: &'a RawValue,
    }
    #[derive(Deserialize)]
    struct Output<'a> {
        #[serde(borrow)]
        data: &'a RawValue,
    }
    #[derive(Deserialize)]
    struct Data<'a> {
        #[serde(borrow)]
        codec: &'a RawValue,
    }

    let Some(payload) = borrowed_object::<Payload<'_>>(payload.get()) else {
        return false;
    };
    let Some(update) = borrowed_object::<Update<'_>>(payload.update.get()) else {
        return false;
    };
    let Some(output) = borrowed_object::<Output<'_>>(update.output.get()) else {
        return false;
    };
    payload.version.get().trim() == "2"
        && payload.flavor.get().trim() == "2"
        && borrowed_string(update.kind) == Some("terminal_update")
        && borrowed_object::<Data<'_>>(output.data.get())
            .is_some_and(|data| borrowed_string(data.codec) == Some(PACKED_TERMINAL_CODEC))
}

fn raw_is_string(raw: &RawValue) -> bool {
    // RawValue already denotes a complete JSON value. Identity strings can
    // contain escapes and are decoded only after their type is known.
    raw.get().trim_start().starts_with('"')
}

fn ordinary_packed_pair(line: &[u8], expected_type: &str) -> bool {
    // Borrow scalar values before checking their types. An unexpected string
    // must not be formatted into a typed parser error before it is funded.
    #[derive(Deserialize)]
    struct Row<'a> {
        #[serde(rename = "type", borrow)]
        row_type: &'a RawValue,
        #[serde(borrow)]
        id: &'a RawValue,
        #[serde(borrow)]
        kind: &'a RawValue,
        #[serde(borrow)]
        source: &'a RawValue,
        #[serde(borrow)]
        payload: Option<&'a RawValue>,
    }
    #[derive(Deserialize)]
    struct Source<'a> {
        #[serde(borrow)]
        owner: &'a RawValue,
        #[serde(borrow)]
        history_epoch: &'a RawValue,
    }
    #[derive(Deserialize)]
    struct Owner<'a> {
        #[serde(borrow)]
        session_id: &'a RawValue,
        #[serde(borrow)]
        executor_id: Option<&'a RawValue>,
        #[serde(borrow)]
        turn_id: Option<&'a RawValue>,
    }

    let Some(row) = std::str::from_utf8(line)
        .ok()
        .and_then(borrowed_object::<Row<'_>>)
    else {
        return false;
    };
    let Some(source) = borrowed_object::<Source<'_>>(row.source.get()) else {
        return false;
    };
    let Some(owner) = borrowed_object::<Owner<'_>>(source.owner.get()) else {
        return false;
    };
    borrowed_string(row.row_type) == Some(expected_type)
        && raw_is_string(row.id)
        && matches!(
            borrowed_string(row.kind),
            Some(
                "user"
                    | "assistant"
                    | "thought"
                    | "tool"
                    | "plan"
                    | "compaction"
                    | "child_session"
                    | "terminal"
            )
        )
        && source.history_epoch.get().trim().parse::<u64>().is_ok()
        && raw_is_string(owner.session_id)
        && owner.executor_id.is_none_or(raw_is_string)
        && owner.turn_id.is_none_or(raw_is_string)
        && (expected_type != "record" || row.payload.is_some_and(ordinary_packed_payload))
}

fn packed_reserve_identity(
    line: &[u8],
    ordinary: bool,
    budget: &std::sync::Arc<protocol::ContentBudget>,
    prepaid: usize,
) -> ChatResult<ValidatedBytes> {
    let _hold = if ordinary && ordinary_packed_pair(line, "reserve") {
        None
    } else {
        Some(reserve_legacy_parse(line, budget, prepaid)?)
    };
    serde_json::from_slice::<PackedPairRow<'_>>(line)?.identity("reserve")
}

fn packed_record_identity(
    line: &[u8],
    ordinary: bool,
    budget: &std::sync::Arc<protocol::ContentBudget>,
    prepaid: usize,
) -> ChatResult<ValidatedBytes> {
    if ordinary && ordinary_packed_pair(line, "record") {
        return serde_json::from_slice::<PackedPairRow<'_>>(line)?.identity("record");
    }

    // Keep serde_json's exact behavior for duplicates and special values.
    let _hold = reserve_legacy_parse(line, budget, prepaid)?;
    let row: PackedPairRow<'_> = serde_json::from_slice(line)?;
    if row.row_type != "record" {
        return Err(damaged());
    }
    let payload = row.payload.ok_or_else(damaged)?;
    let value = serde_json::from_str(payload.get())?;
    if !is_packed_terminal_projection(&value) {
        return Err(damaged());
    }
    row.identity("record")
}

fn validate_packed_pair(
    reserve: Option<&JournalLine>,
    record: Option<&JournalLine>,
) -> ChatResult<()> {
    let paired = match (reserve, record) {
        (
            Some(JournalLine::Reserve {
                id: left,
                kind: reserve_kind,
                source: reserve_source,
                ..
            }),
            Some(JournalLine::Record {
                id: right,
                kind: record_kind,
                source: record_source,
                payload,
                ..
            }),
        ) => {
            left == right
                && reserve_kind == record_kind
                && reserve_source == record_source
                && is_packed_terminal_projection(payload)
        }
        _ => false,
    };
    if paired {
        Ok(())
    } else {
        Err(damaged())
    }
}

fn check_reserve_conflict(
    lines: &[JournalLine],
    id: &str,
    kind: DisplayKind,
    source: &DisplaySource,
) -> ChatResult<bool> {
    let mut matched = false;
    for line in lines {
        match line {
            JournalLine::Reserve {
                id: existing,
                kind: existing_kind,
                source: existing_source,
                ..
            } if existing == id => {
                if *existing_kind != kind || existing_source != source {
                    return Err(ChatError::PersistenceFailed(format!(
                        "projection display id `{id}` conflicts with existing reservation"
                    )));
                }
                matched = true;
            }
            JournalLine::Record { id: existing, .. } if existing == id => {
                return Err(ChatError::PersistenceFailed(format!(
                    "projection display id `{id}` already recorded"
                )));
            }
            JournalLine::Record { payload, .. }
                if payload
                    .get("nativeProjection")
                    .and_then(|np| np.get("displayId"))
                    .and_then(|v| v.as_str())
                    == Some(id) =>
            {
                return Err(ChatError::PersistenceFailed(format!(
                    "projection display id `{id}` conflicts with nativeProjection"
                )));
            }
            _ => {}
        }
    }
    Ok(matched)
}

fn write_lines_with_header(
    path: &Path,
    header: &JournalHeader,
    lines: &[JournalLine],
) -> ChatResult<()> {
    use std::io::Write;

    let header: &serde_json::value::RawValue = serde_json::from_str(&header.raw)?;
    prepare_append_readers(path, header)?;
    for line in lines {
        prepare_append_readers(path, line)?;
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            crate::persist::ensure_private_session_dir(parent)?;
        }
    }
    crate::persist::write_private_stream_atomic(path, |file| {
        let mut output = std::io::BufWriter::with_capacity(REPLAY_BUFFER_BYTES, file);
        serde_json::to_writer(&mut output, header)?;
        output.write_all(b"\n")?;
        for line in lines {
            serde_json::to_writer(&mut output, line)?;
            output.write_all(b"\n")?;
        }
        output.flush()
    })?;
    Ok(())
}

#[cfg(test)]
mod once_tests {
    use super::*;

    #[test]
    fn absent_association_hint_skips_lock_but_rechecks_changed_history_before_append() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("history.jsonl");
        let journal = ProjectionJournal::open(&session).unwrap();
        let budget = protocol::ContentBudget::new(128, 4 * 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "fixture".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let workspace = journal.prepare_append_workspace(&budget).unwrap();
        let row = serde_json::json!({
            "acpChildAssociation": 1, "parentPath": "/fixture",
            "agentId": "old-key", "wireId": "old-id",
        });
        let prepared = journal
            .prepare_public_append(
                "first",
                DisplayKind::ChildSession,
                &source,
                &row,
                &budget,
                Some(workspace.clone()),
            )
            .unwrap();
        journal
            .append_public_once_prepared(
                "first",
                DisplayKind::ChildSession,
                &source,
                &row,
                &prepared,
            )
            .unwrap();
        let snapshot = ProjectionJournal::association_snapshot(&session, &budget)
            .unwrap()
            .unwrap();
        let lock = JOURNAL_IO.lock().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let other_budget = budget.clone();
        let thread = std::thread::spawn(move || {
            let absent = matches!(
                snapshot.lookup_for_append(Path::new("/fixture"), "new-key", &other_budget),
                Ok(ProjectionAssociationLookup::AppendCandidate)
            );
            sender.send(absent).unwrap();
            snapshot
        });
        let result = receiver.recv_timeout(std::time::Duration::from_secs(2));
        drop(lock);
        let mut snapshot = thread.join().unwrap();
        assert!(
            result.unwrap(),
            "absent hint should not acquire the journal lock"
        );

        let other = serde_json::json!({
            "acpChildAssociation": 1, "parentPath": "/fixture",
            "agentId": "another", "wireId": "other-id",
        });
        ASSOCIATION_PREPARE_LOCKED.with(|slot| slot.set(None));
        assert!(journal
            .append_public_once_if_snapshot(
                "other",
                DisplayKind::ChildSession,
                &source,
                &other,
                &budget,
                &mut snapshot,
            )
            .unwrap());
        ASSOCIATION_PREPARE_LOCKED.with(|slot| assert_eq!(slot.get(), Some(true)));

        let bytes = std::fs::read(&journal.path).unwrap();
        let old = b"old-key";
        let at = bytes
            .windows(old.len())
            .position(|part| part == old)
            .unwrap();
        let mut changed = bytes.clone();
        changed[at..at + old.len()].copy_from_slice(b"new-key");
        std::fs::write(&journal.path, &changed).unwrap();
        let candidate = serde_json::json!({
            "acpChildAssociation": 1, "parentPath": "/fixture",
            "agentId": "new-key", "wireId": "new-id",
        });
        assert!(!journal
            .append_public_once_if_snapshot(
                "second",
                DisplayKind::ChildSession,
                &source,
                &candidate,
                &budget,
                &mut snapshot,
            )
            .unwrap());
        assert_eq!(std::fs::read(&journal.path).unwrap(), changed);
        let (rows, hold) = ProjectionJournal::snapshot_reserved(&session, &budget).unwrap();
        assert_eq!(
            rows.iter()
                .filter(|row| row.payload["agentId"] == "new-key")
                .count(),
            1
        );
        assert_eq!(rows[0].payload["wireId"], "old-id");
        drop((rows, hold, snapshot, prepared, workspace));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn header_parser_keeps_existing_shapes_and_error_precedence() {
        #[derive(Deserialize)]
        struct OriginalHeader {
            schema_version: u32,
        }
        #[derive(Deserialize)]
        struct OriginalPackedHeader {
            acp_packed_legacy_rows: usize,
        }

        for row in [
            r#"{"schema_version":1}"#,
            r#"{"unknown":{"nested":[1,true]},"schema_version":2}"#,
            r#"[1]"#,
            r#"[1,2]"#,
            r#"{"schema_version":-1}"#,
            r#"{"schema_version":1.0}"#,
            r#"{"schema_version":"small","schema_version":1}"#,
            r#"{"schema_version":1,"schema_version":"small"}"#,
            r#"{"schema_version":1,"schema_version":2}"#,
            r#"{"unknown":true}"#,
            r#"{"schema_version":1,"unknown": [1,]}"#,
            r#"null"#,
            r#""small""#,
        ] {
            let original = serde_json::from_str::<OriginalHeader>(row);
            let actual = parse_header::<Header>(row.as_bytes());
            match (original, actual) {
                (Ok(left), Ok(right)) => assert_eq!(left.schema_version, right.schema_version),
                (Err(left), Err(right)) => assert_eq!(left.classify(), right.classify(), "{row}"),
                _ => panic!("header acceptance changed: {row}"),
            }
        }

        for row in [r#"{"schema_version":-0}"#, "[-0]"] {
            assert!(parse_header::<Header>(row.as_bytes()).is_err(), "{row}");
        }
        assert!(parse_header::<PackedHeader>(br#"{"acp_packed_legacy_rows":-0}"#).is_err());

        for row in [
            r#"{"acp_packed_legacy_rows":0}"#,
            r#"[3]"#,
            r#"{"acp_packed_legacy_rows":-1}"#,
            r#"{"acp_packed_legacy_rows":"small"}"#,
            r#"{"acp_packed_legacy_rows":0,"acp_packed_legacy_rows":1}"#,
            r#"{"other":true}"#,
        ] {
            let original = serde_json::from_str::<OriginalPackedHeader>(row);
            let actual = parse_header::<PackedHeader>(row.as_bytes());
            match (original, actual) {
                (Ok(left), Ok(right)) => {
                    assert_eq!(left.acp_packed_legacy_rows, right.acp_packed_legacy_rows)
                }
                (Err(left), Err(right)) => assert_eq!(left.classify(), right.classify(), "{row}"),
                _ => panic!("packed header acceptance changed: {row}"),
            }
        }
    }

    #[test]
    fn header_errors_are_bounded_and_keep_their_classification() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("header.jsonl");
        let journal = ProjectionJournal::open(&session).unwrap();
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "fixture".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        for invalid in [
            r#"{"schema_version":"ordinary sample"}"#,
            r#""ordinary sample""#,
        ] {
            std::fs::write(&journal.path, format!("{invalid}\n")).unwrap();
            let budget = protocol::ContentBudget::new(32, 1024 * 1024);
            let result = journal.append_public_once(
                "header-test",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({"body":"new"}),
                &budget,
            );
            let error = result.unwrap_err();
            assert!(matches!(&error, ChatError::Json(error) if !error.is_io()));
            assert!(!error.to_string().contains("ordinary sample"));
            assert_eq!(budget.snapshot().bytes, 0);
            assert!(matches!(
                ProjectionJournal::snapshot_reserved(&session, &budget),
                Err(ChatError::PersistenceFailed(_))
            ));
            assert_eq!(budget.snapshot().bytes, 0);
        }

        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        std::fs::write(&journal.path, b"{\"schema_version\":3}\n").unwrap();
        assert!(matches!(
            journal.append_public_once(
                "header-test",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({}),
                &budget,
            ),
            Err(ChatError::UnsupportedSchema {
                found: 3,
                supported: 2
            })
        ));

        for invalid in [
            r#"{"schema_version":1,"schema_version":2}"#,
            r#"{"unknown":true}"#,
            r#"{"schema_version":1,"trailing": }"#,
        ] {
            let original = serde_json::from_str::<Header>(invalid)
                .err()
                .expect("invalid header");
            std::fs::write(&journal.path, format!("{invalid}\n")).unwrap();
            let actual = journal
                .append_public_once(
                    "header-test",
                    DisplayKind::Assistant,
                    &source,
                    &serde_json::json!({}),
                    &budget,
                )
                .unwrap_err();
            assert!(matches!(actual, ChatError::Json(ref error)
                if error.classify() == original.classify()
                    && error.to_string() == original.to_string()));
            assert_eq!(budget.snapshot().bytes, 0);
        }

        std::fs::write(
            &journal.path,
            b"{\"schema_version\":2,\"acp_packed_legacy_rows\":\"ordinary sample\"}\n",
        )
        .unwrap();
        assert!(matches!(
            journal.append_public_once(
                "header-test",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({}),
                &budget,
            ),
            Err(ChatError::PersistenceFailed(_))
        ));
        assert!(matches!(
            ProjectionJournal::snapshot_reserved(&session, &budget),
            Err(ChatError::PersistenceFailed(_))
        ));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_cached_copy_validates_changed_lengths_and_failed_partial_write() {
        use std::io::{Error, ErrorKind, Write};

        enum Fault {
            Shorten,
            Extend,
            ReplaceTail,
            ReplaceFile,
            PartialWrite,
            ExtendAndFail,
        }

        for fault in [
            Fault::Shorten,
            Fault::Extend,
            Fault::ReplaceTail,
            Fault::ReplaceFile,
            Fault::PartialWrite,
            Fault::ExtendAndFail,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let journal = ProjectionJournal::open(&dir.path().join("copy.jsonl")).unwrap();
            let budget = protocol::ContentBudget::new(16, 1024 * 1024);
            let source = DisplaySource {
                owner: protocol::ExecutionOwner {
                    session_id: "copy-fixture".into(),
                    executor_id: None,
                    turn_id: None,
                },
                history_epoch: 0,
            };
            let payload = serde_json::json!({"text":"original bytes ".repeat(24)});
            let workspace = journal.prepare_append_workspace(&budget).unwrap();
            let append = |id| {
                let row = journal.prepare_public_append(
                    id,
                    DisplayKind::Assistant,
                    &source,
                    &payload,
                    &budget,
                    Some(workspace.clone()),
                )?;
                journal.append_public_once_prepared(
                    id,
                    DisplayKind::Assistant,
                    &source,
                    &payload,
                    &row,
                )
            };
            append("fixture-before-copy").unwrap();
            let old = std::fs::read(&journal.path).unwrap();
            let short_len = old.len() - 6;
            assert!(short_len >= 64);
            let mut expected = old;
            match fault {
                Fault::Shorten => expected.truncate(short_len),
                Fault::Extend | Fault::ExtendAndFail => expected.push(b'{'),
                Fault::ReplaceTail | Fault::ReplaceFile => expected[short_len] = 0,
                Fault::PartialWrite => {}
            }
            let write_only = matches!(fault, Fault::PartialWrite);
            let replaced = matches!(fault, Fault::ReplaceFile);
            let path = journal.path.clone();
            AFTER_CACHED_PREFIX.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    match fault {
                        Fault::Shorten => {
                            std::fs::OpenOptions::new()
                                .write(true)
                                .open(path)?
                                .set_len(short_len as u64)?;
                        }
                        Fault::Extend | Fault::ExtendAndFail => {
                            std::fs::OpenOptions::new()
                                .append(true)
                                .open(path)?
                                .write_all(b"{")?;
                        }
                        Fault::ReplaceTail => {
                            use std::io::{Seek, SeekFrom};
                            // The old tail may already be in the read buffer.
                            let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
                            file.seek(SeekFrom::Start(short_len as u64))?;
                            file.write_all(&[0])?;
                            file.set_modified(std::time::UNIX_EPOCH)?;
                        }
                        Fault::ReplaceFile => {
                            let mut other = std::fs::read(&path)?;
                            other[short_len] = 0;
                            let replacement = path.with_extension("incoming");
                            std::fs::write(&replacement, other)?;
                            std::fs::rename(replacement, path)?;
                        }
                        Fault::PartialWrite => {}
                    }
                    if matches!(fault, Fault::PartialWrite | Fault::ExtendAndFail) {
                        return Err(Error::from(ErrorKind::BrokenPipe));
                    }
                    Ok(())
                }));
            });
            let result = append("fixture-after-copy");
            assert!(
                AFTER_CACHED_PREFIX.with(|slot| slot.borrow().is_none()),
                "copy fault did not run"
            );
            if replaced {
                assert!(matches!(result, Err(ChatError::ConcurrentMutation)));
            } else if write_only {
                assert!(
                    matches!(result, Err(ChatError::Io(error)) if error.kind() == ErrorKind::BrokenPipe)
                );
            } else {
                assert!(
                    matches!(result, Err(ChatError::Json(_))),
                    "changed historical rows must be validated"
                );
            }
            assert_eq!(std::fs::read(&journal.path).unwrap(), expected);
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                1,
                "failed staging file must retire"
            );
        }
    }

    #[test]
    fn once_reclaims_only_cache_credit_returning_to_its_active_workspace() {
        use protocol::{with_content_workspace_sync, ContentBudget, ContentWorkspace};

        for (same_workspace, same_ledger) in [(true, true), (false, true), (false, false)] {
            let dir = tempfile::tempdir().unwrap();
            let journal = ProjectionJournal::open(&dir.path().join("scope.jsonl")).unwrap();
            let budget = ContentBudget::new(32, 1024 * 1024);
            let source = DisplaySource {
                owner: protocol::ExecutionOwner {
                    session_id: "workspace-fixture".into(),
                    executor_id: None,
                    turn_id: None,
                },
                history_epoch: 0,
            };
            let payload = serde_json::json!({"text":"x".repeat(16000)});
            let row = BorrowedLine {
                ty: "record",
                id: "fixture-paid",
                kind: DisplayKind::Assistant,
                source: &source,
                payload: Some(&payload),
            };
            let sample = journal.prepare_append_workspace(&budget).unwrap();
            let state = append_state(&sample);
            let required = allocation_bound(&row, budget.snapshot().max_bytes) + 4 + 128;
            let space = {
                let state = state.lock().unwrap();
                assert_eq!(state.bound, 0);
                let cache = state.validation.as_deref().expect("optional cache setup");
                required - cache.reserved_bytes() / 2
            };
            let setup_bytes = budget.snapshot().bytes;
            drop((state, sample));
            assert_eq!(budget.snapshot().bytes, 0);

            let original = ContentWorkspace::reserve(&budget, setup_bytes + space).unwrap();
            let workspace = with_content_workspace_sync(Some(&original), || {
                journal.prepare_append_workspace(&budget).unwrap()
            });
            let state = append_state(&workspace);
            let foreign_budget = ContentBudget::new(32, 1024 * 1024);
            let active = if same_workspace {
                original.clone()
            } else {
                let ledger = if same_ledger {
                    &budget
                } else {
                    &foreign_budget
                };
                ContentWorkspace::reserve(ledger, space).unwrap()
            };
            let available = budget.snapshot();
            let root_slack = if same_workspace { 0 } else { space };
            let pressure = budget
                .try_reserve(0, available.max_bytes - available.bytes - root_slack)
                .unwrap();

            let result = with_content_workspace_sync(Some(&active), || {
                journal.prepare_public_append(
                    row.id,
                    row.kind,
                    row.source,
                    &payload,
                    &budget,
                    Some(workspace.clone()),
                )
            });
            assert_eq!(
                result.is_ok(),
                same_workspace,
                "only the actual paying scope can reclaim credit"
            );
            assert_eq!(
                state.lock().unwrap().validation.is_none(),
                same_workspace,
                "foreign credit must stay owned"
            );
            if same_workspace {
                with_content_workspace_sync(Some(&active), || {
                    journal.append_public_once_prepared(
                        row.id, row.kind, row.source, &payload, &workspace,
                    )
                })
                .unwrap();
            }
            drop((result, pressure, state, workspace, active, original));
            assert_eq!(budget.snapshot().bytes, 0);
            assert_eq!(foreign_budget.snapshot().bytes, 0);
        }
    }

    #[test]
    fn once_preparation_reclaims_optional_cache_for_required_line_space() {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("budget.jsonl")).unwrap();
        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        let workspace = journal.prepare_append_workspace(&budget).unwrap();
        let state = append_state(&workspace);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "budget-fixture".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let short = serde_json::json!({"text":"ordinary"});
        let append =
            |id| journal.append_public_once(id, DisplayKind::Assistant, &source, &short, &budget);
        append("initial").unwrap();
        let initial_bound = {
            let work = state.lock().unwrap();
            assert!(work.validation.as_ref().unwrap().file.is_some());
            work.bound
        };
        let payload = serde_json::json!({"text":"x".repeat(16000)});
        let row = BorrowedLine {
            ty: "record",
            id: "fixture-paid",
            kind: DisplayKind::Assistant,
            source: &source,
            payload: Some(&payload),
        };
        let snapshot = budget.snapshot();
        let required = allocation_bound(&row, snapshot.max_bytes) + 4 - initial_bound + 128;
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes - required + 4096)
            .unwrap();
        assert!(
            journal
                .prepare_public_append(
                    row.id,
                    row.kind,
                    row.source,
                    &payload,
                    &budget,
                    Some(workspace.clone()),
                )
                .is_ok(),
            "mandatory line allocation must reclaim optional cache credit"
        );
        assert!(state.lock().unwrap().validation.is_none());
        journal
            .append_public_once_prepared(row.id, row.kind, row.source, &payload, &workspace)
            .unwrap();
        assert!(state.lock().unwrap().validation.is_none());
        drop(pressure);

        let prepaid = protocol::ContentWorkspace::reserve(&budget, 32 * 1024).unwrap();
        let available = budget.snapshot();
        let pressure = budget
            .try_reserve(0, available.max_bytes - available.bytes)
            .unwrap();
        protocol::with_content_workspace_sync(Some(&prepaid), || append("scoped")).unwrap();
        assert!(state.lock().unwrap().validation.is_none());
        drop(pressure);

        HISTORICAL_IDENTITY_ROWS.with(|rows| rows.set(0));
        protocol::with_content_workspace_sync(Some(&prepaid), || append("rebuild")).unwrap();
        assert!(HISTORICAL_IDENTITY_ROWS.with(|rows| rows.replace(0)) > 0);
        drop(prepaid.take(0, 32 * 1024).expect("source credit is intact"));
        append("cached").unwrap();
        assert_eq!(
            HISTORICAL_IDENTITY_ROWS.with(|rows| rows.replace(0)),
            0,
            "the retained scanner should reuse the rebuilt validation"
        );
        drop((prepaid, state, workspace));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_packed_pair_validates_the_ordinary_borrowed_payload() {
        let ordinary = r#"{"type":"record","id":"row","kind":"tool","source":{"owner":{"session_id":"fixture"},"history_epoch":0},"payload":{"acpPublic":2,"flavor":2,"update":{"sessionUpdate":"terminal_update","title":"amount $5","output":{"data":{"codec":"acp-zlib-raw-v1"}}}}}"#;
        let row: PackedPairRow<'_> = serde_json::from_str(ordinary).unwrap();
        assert!(historical_record_id_without_legacy(ordinary.as_bytes()).is_some());
        assert!(row.payload.is_some_and(ordinary_packed_payload));
        let budget = protocol::ContentBudget::new(0, 4096);
        let _prepaid = budget.try_reserve(0, 4096).unwrap();
        assert!(packed_record_identity(ordinary.as_bytes(), true, &budget, 0).is_ok());

        let duplicate = r#"{"acpPublic":1,"acpPublic":2,"flavor":2,"update":{"sessionUpdate":"terminal_update","output":{"data":{"codec":"acp-zlib-raw-v1"}}}}"#;
        let raw: &serde_json::value::RawValue = serde_json::from_str(duplicate).unwrap();
        assert!(!ordinary_packed_payload(raw));
        assert!(is_packed_terminal_projection(
            &serde_json::from_str(duplicate).unwrap()
        ));
    }

    #[test]
    fn once_packed_terminal_upgrades_header_atomically_and_preserves_previous_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("history.jsonl")).unwrap();
        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "history-fixture".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let workspace = journal.prepare_append_workspace(&budget).unwrap();
        let append = |id: &str, payload: &Value| {
            let owner = journal.prepare_public_append(
                id,
                DisplayKind::Tool,
                &source,
                payload,
                &budget,
                Some(workspace.clone()),
            )?;
            journal.append_public_once_prepared(id, DisplayKind::Tool, &source, payload, &owner)
        };
        let append_packed = |id: &str, payload: &Value| {
            let owner = journal.prepare_packed_terminal_append(
                id,
                DisplayKind::Tool,
                &source,
                payload,
                &budget,
                Some(workspace.clone()),
            )?;
            journal.append_packed_terminal_once_prepared(
                id,
                DisplayKind::Tool,
                &source,
                payload,
                &owner,
            )
        };
        let header = format!(
            r#"{{ "unknown": {{"schema_version": 1, "large":"{}"}}, "schema_version" : 1  }}"#,
            "a".repeat(8192),
        )
        .into_bytes();
        let header = [header.as_slice(), b"\n"].concat();
        let prior = b"{ \"type\": \"future\", \"x\": 1e5 } \n\n";
        let original = [header.as_slice(), prior.as_slice()].concat();
        std::fs::write(&journal.path, &original).unwrap();
        append("plain-id", &serde_json::json!({"text":"ordinary"})).unwrap();
        let before = std::fs::read(&journal.path).unwrap();
        assert!(before.starts_with(&original));
        let packed = serde_json::json!({
            "acpPublic": 2,
            "flavor": 2,
            "update": {"sessionUpdate": "terminal_update", "terminalId": "fixture",
                "output": {"type": "bytes", "data": {
                    "codec": "acp-zlib-raw-v1", "size": 4, "data": "eJxLTEpOAQAD2AGL"
                }}
            }
        });
        append("opaque-lookalike", &packed).unwrap();
        let before = std::fs::read(&journal.path).unwrap();
        assert!(before.starts_with(&original));
        FAIL_APPEND_BEFORE_COPY.with(|fault| fault.set(true));
        assert!(append_packed("packed-id", &packed).is_err());
        assert_eq!(std::fs::read(&journal.path).unwrap(), before);

        // A plain row admitted after packed preparation can become the scan's
        // largest line. Only the legacy header needs prepaid expansion.
        append(
            "larger-ordinary",
            &serde_json::json!({"text":"b".repeat(16384)}),
        )
        .unwrap();
        let before = std::fs::read(&journal.path).unwrap();
        let mut old_reader = std::fs::File::open(&journal.path).unwrap();
        drop(append_state(&workspace).lock().unwrap().validation.take());
        let available = budget.snapshot();
        let pressure = budget
            .try_reserve(0, available.max_bytes - available.bytes)
            .unwrap();
        crate::persist::fault::fail_parent_sync_for(journal.path.clone());
        assert!(append_packed("packed-id", &packed).is_err());
        drop(pressure);
        let landed = std::fs::read(&journal.path).unwrap();
        let after_header = landed.iter().position(|byte| *byte == b'\n').unwrap();
        let new_header: Value = serde_json::from_slice(&landed[..after_header]).unwrap();
        assert_eq!(new_header["schema_version"], 2);
        assert_eq!(new_header["legacy_header"]["unknown"]["schema_version"], 1);
        assert_eq!(new_header["acp_packed_legacy_rows"], 7);
        assert!(landed[after_header + 1..].starts_with(&before[header.len()..]));
        let mut retained = Vec::new();
        std::io::Read::read_to_end(&mut old_reader, &mut retained).unwrap();
        assert_eq!(retained, before);
        // With the cache absent there is no spare credit to mask unprepaid
        // header growth in the directory-sync retry.
        drop(append_state(&workspace).lock().unwrap().validation.take());
        let available = budget.snapshot();
        let pressure = budget
            .try_reserve(0, available.max_bytes - available.bytes)
            .unwrap();
        append_packed("packed-id", &packed).unwrap();
        drop(pressure);
        assert_eq!(std::fs::read(&journal.path).unwrap(), landed);
        assert!(append("late-lookalike", &packed).is_err());
        assert_eq!(std::fs::read(&journal.path).unwrap(), landed);
        let (_, records) = journal.transaction_snapshot().unwrap();
        assert_eq!(
            records
                .iter()
                .filter(|row| matches!(row, JournalLine::Record { id, .. } if id == "packed-id"))
                .count(),
            1
        );

        append("valid-next", &serde_json::json!({"text":"next"})).unwrap();
        let valid = std::fs::read_to_string(&journal.path).unwrap();
        let damaged = valid.replacen(
            r#""acp_packed_legacy_rows":7"#,
            r#""acp_packed_legacy_rows":8"#,
            1,
        );
        assert_ne!(damaged, valid);
        std::fs::write(&journal.path, &damaged).unwrap();
        assert!(journal.transaction_snapshot().is_err());
        assert!(append("must-not-append", &serde_json::json!({"text":"ignored"})).is_err());
        assert_eq!(std::fs::read(&journal.path).unwrap(), damaged.as_bytes());
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_append_rechecks_a_touch_but_preserves_concurrent_edits() {
        let dir = tempfile::tempdir().unwrap();
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "history-fixture".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        for edit in [false, true] {
            let journal =
                ProjectionJournal::open(&dir.path().join(format!("test-{edit}.jsonl"))).unwrap();
            let budget = protocol::ContentBudget::new(32, 1024 * 1024);
            let kind = DisplayKind::Tool;
            journal
                .append_public(kind, source.clone(), serde_json::json!({"previous":1}))
                .unwrap();
            let path = journal.path.clone();
            let original = std::fs::read_to_string(&path).unwrap();
            let edited = original.replace(r#""previous":1"#, r#""previous":2"#);
            assert_ne!(original, edited);
            let incoming = edited.clone();
            BEFORE_PACKED_RENAME.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    if edit {
                        std::fs::write(&path, incoming)?;
                    }
                    let file = std::fs::OpenOptions::new().write(true).open(path)?;
                    file.set_modified(
                        file.metadata()?.modified()? + std::time::Duration::from_secs(10),
                    )
                }));
            });
            let append = || {
                journal.append_public_once(
                    "added",
                    kind,
                    &source,
                    &serde_json::json!({"new":1}),
                    &budget,
                )
            };
            if edit {
                assert!(matches!(append(), Err(ChatError::ConcurrentMutation)));
                assert_eq!(std::fs::read_to_string(&journal.path).unwrap(), edited);
            } else {
                append().unwrap();
                append().unwrap();
                let output = std::fs::read_to_string(&journal.path).unwrap();
                assert!(output.starts_with(&original));
                assert_eq!(output.matches(r#""new":1"#).count(), 1);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn once_packed_publication_preserves_a_concurrent_canonical_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let packed = serde_json::json!({
            "acpPublic": 2, "flavor": 2,
            "update": {"sessionUpdate": "terminal_update", "terminalId": "fixture",
                "output": {"data": {"codec": PACKED_TERMINAL_CODEC, "size": 96, "data": "eJxLTKQtAADk6iRh"}}
            }
        });
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "history-fixture".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        for exists in [false, true] {
            let path = dir.path().join(if exists {
                "existing.jsonl"
            } else {
                "new.jsonl"
            });
            let journal = ProjectionJournal::open(&path).unwrap();
            let budget = protocol::ContentBudget::new(32, 1024 * 1024);
            let kind = DisplayKind::Tool;
            if exists {
                journal
                    .append_public(kind, source.clone(), serde_json::json!({"previous":true}))
                    .unwrap();
            }
            let prepared = journal
                .prepare_packed_terminal_append("packed", kind, &source, &packed, &budget, None)
                .unwrap();
            let incoming = b"{\"schema_version\":1}\n{\"type\":\"future\",\"kept\":true}\n";
            let replacement = dir.path().join("separate.tmp");
            std::fs::write(&replacement, incoming).unwrap();
            let canonical = journal.path.clone();
            BEFORE_PACKED_RENAME.with(|slot| {
                *slot.borrow_mut() =
                    Some(Box::new(move || std::fs::rename(replacement, canonical)));
            });
            let retry = || {
                journal.append_packed_terminal_once_prepared(
                    "packed", kind, &source, &packed, &prepared,
                )
            };
            assert!(matches!(retry(), Err(ChatError::ConcurrentMutation)));
            assert_eq!(std::fs::read(&journal.path).unwrap(), incoming);
            retry().unwrap();
            let landed = std::fs::read(&journal.path).unwrap();
            let prior = incoming.splitn(2, |byte| *byte == b'\n').nth(1).unwrap();
            let published = landed.splitn(2, |byte| *byte == b'\n').nth(1).unwrap();
            assert!(published.starts_with(prior));
            drop(prepared);
            assert_eq!(budget.snapshot().bytes, 0);
        }
    }

    #[test]
    fn once_association_snapshot_rechecks_changed_bytes_and_refunds() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("history.jsonl");
        let journal = ProjectionJournal::open(&session).unwrap();
        let budget = protocol::ContentBudget::new(128, 4 * 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "fixture".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let row = |wire: &str| {
            serde_json::json!({
                "acpChildAssociation": 1,
                "parentPath": "/fixture/parent",
                "agentId": "agent",
                "wireId": wire,
            })
        };
        let workspace = journal.prepare_append_workspace(&budget).unwrap();
        let first = journal
            .prepare_public_append(
                "first",
                DisplayKind::ChildSession,
                &source,
                &row("first"),
                &budget,
                Some(workspace.clone()),
            )
            .unwrap();
        journal
            .append_public_once_prepared(
                "first",
                DisplayKind::ChildSession,
                &source,
                &row("first"),
                &first,
            )
            .unwrap();
        let mut snapshot = ProjectionJournal::association_snapshot(&session, &budget)
            .unwrap()
            .unwrap();
        assert_eq!(
            snapshot.first_association(Path::new("/fixture/parent"), "agent"),
            Some("first")
        );
        assert!(snapshot.still_current(&session).unwrap());
        let other_session = dir.path().join("other.jsonl");
        std::fs::write(
            projection_path(&other_session),
            std::fs::read(&journal.path).unwrap(),
        )
        .unwrap();
        assert!(!snapshot.still_current(&other_session).unwrap());
        let foreign = protocol::ContentBudget::new(128, 4 * 1024 * 1024);
        assert!(!journal
            .append_public_once_if_snapshot(
                "foreign",
                DisplayKind::ChildSession,
                &source,
                &row("foreign"),
                &foreign,
                &mut snapshot,
            )
            .unwrap());
        assert_eq!(foreign.snapshot().bytes, 0);
        let other = serde_json::json!({
            "acpChildAssociation": 1,
            "parentPath": "/fixture/parent",
            "agentId": "other",
            "wireId": "second",
        });
        assert!(journal
            .append_public_once_if_snapshot(
                "second",
                DisplayKind::ChildSession,
                &source,
                &other,
                &budget,
                &mut snapshot,
            )
            .unwrap());
        assert_eq!(
            snapshot.first_association(Path::new("/fixture/parent"), "other"),
            Some("second")
        );
        assert!(snapshot.still_current(&session).unwrap());

        let path = projection_path(&session);
        let bytes = std::fs::read(&path).unwrap();
        let old = b"second";
        let position = bytes
            .windows(old.len())
            .position(|part| part == old)
            .unwrap();
        let mut changed = bytes.clone();
        changed[position..position + old.len()].copy_from_slice(b"SECOND");
        std::fs::write(&path, &changed).unwrap();
        assert!(!snapshot.still_current(&session).unwrap());
        assert!(!journal
            .append_public_once_if_snapshot(
                "third",
                DisplayKind::ChildSession,
                &source,
                &other,
                &budget,
                &mut snapshot,
            )
            .unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), changed);
        drop((snapshot, first, workspace));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[cfg(unix)]
    #[test]
    fn once_association_snapshot_refuses_replaced_path_and_failed_write() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("history.jsonl");
        let journal = ProjectionJournal::open(&session).unwrap();
        let budget = protocol::ContentBudget::new(128, 4 * 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "fixture".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let payload = serde_json::json!({
            "acpChildAssociation": 1,
            "parentPath": "/fixture/parent",
            "agentId": "agent",
            "wireId": "first",
        });
        let other_payload = serde_json::json!({
            "acpChildAssociation": 1,
            "parentPath": "/fixture/parent",
            "agentId": "other",
            "wireId": "other",
        });
        let workspace = journal.prepare_append_workspace(&budget).unwrap();
        let first = journal
            .prepare_public_append(
                "first",
                DisplayKind::ChildSession,
                &source,
                &payload,
                &budget,
                Some(workspace.clone()),
            )
            .unwrap();
        journal
            .append_public_once_prepared(
                "first",
                DisplayKind::ChildSession,
                &source,
                &payload,
                &first,
            )
            .unwrap();
        let mut snapshot = ProjectionJournal::association_snapshot(&session, &budget)
            .unwrap()
            .unwrap();
        let original = std::fs::read(&journal.path).unwrap();
        let incoming = b"{\"schema_version\":1}\n{\"type\":\"future\",\"kept\":true}\n";
        let replacement = dir.path().join("replacement.tmp");
        std::fs::write(&replacement, incoming).unwrap();
        let path = journal.path.clone();
        BEFORE_PACKED_RENAME.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || std::fs::rename(replacement, path)));
        });
        assert!(!journal
            .append_public_once_if_snapshot(
                "next",
                DisplayKind::ChildSession,
                &source,
                &other_payload,
                &budget,
                &mut snapshot,
            )
            .unwrap());
        assert_eq!(std::fs::read(&journal.path).unwrap(), incoming);
        assert!(!snapshot.still_current(&session).unwrap());

        std::fs::write(&journal.path, &original).unwrap();
        // Rebuild the ordinary append witness after the injected replacement.
        journal
            .append_public_once(
                "newer",
                DisplayKind::ChildSession,
                &source,
                &payload,
                &budget,
            )
            .unwrap();
        let mut restored = ProjectionJournal::association_snapshot(&session, &budget)
            .unwrap()
            .unwrap();
        crate::persist::fault::fail_atomic_replace_for(journal.path.clone());
        assert!(journal
            .append_public_once_if_snapshot(
                "failure",
                DisplayKind::ChildSession,
                &source,
                &other_payload,
                &budget,
                &mut restored,
            )
            .is_err());
        assert!(restored.still_current(&session).unwrap());
        journal
            .append_public_once(
                "failure",
                DisplayKind::ChildSession,
                &source,
                &payload,
                &budget,
            )
            .unwrap();
        let (rows, hold) = ProjectionJournal::snapshot_reserved(&session, &budget).unwrap();
        assert_eq!(rows.iter().filter(|row| row.id == "failure").count(), 1);
        drop((rows, hold, restored, snapshot, first, workspace));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_association_snapshot_releases_before_prewrite_budget_retry() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("history.jsonl");
        let journal = ProjectionJournal::open(&session).unwrap();
        let budget = protocol::ContentBudget::new(128, 4 * 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "fixture".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let workspace = journal.prepare_append_workspace(&budget).unwrap();
        let original = serde_json::json!({
            "acpChildAssociation":1, "parentPath":"/fixture",
            "agentId":"first", "wireId":"one",
        });
        let first = journal
            .prepare_public_append(
                "first",
                DisplayKind::ChildSession,
                &source,
                &original,
                &budget,
                Some(workspace.clone()),
            )
            .unwrap();
        journal
            .append_public_once_prepared(
                "first",
                DisplayKind::ChildSession,
                &source,
                &original,
                &first,
            )
            .unwrap();
        let mut snapshot = ProjectionJournal::association_snapshot(&session, &budget)
            .unwrap()
            .unwrap();
        let large = serde_json::json!({
            "acpChildAssociation":1, "parentPath":"/fixture",
            "agentId":"second", "wireId":"w".repeat(16000),
        });
        let cache_charge =
            "/fixture".len() + "second".len() + 16000 + 4 * size_of::<AssociationRecord>();
        let state = budget.snapshot();
        let pressure = budget
            .try_reserve_shared_bytes(state.max_bytes - state.bytes - cache_charge - 128)
            .unwrap();
        let before = std::fs::read(&journal.path).unwrap();
        assert!(!journal
            .append_public_once_if_snapshot(
                "second",
                DisplayKind::ChildSession,
                &source,
                &large,
                &budget,
                &mut snapshot,
            )
            .unwrap());
        assert_eq!(std::fs::read(&journal.path).unwrap(), before);
        drop((snapshot, pressure));
        journal
            .append_public_once(
                "second",
                DisplayKind::ChildSession,
                &source,
                &large,
                &budget,
            )
            .unwrap();
        let (rows, hold) = ProjectionJournal::snapshot_reserved(&session, &budget).unwrap();
        assert_eq!(rows.iter().filter(|row| row.id == "second").count(), 1);
        drop((rows, hold, first, workspace));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_unchanged_history_avoids_reparsing_and_mutation_revalidates() {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("history.jsonl")).unwrap();
        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "history-fixture".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let payload = serde_json::json!({"text":"fixture"});
        let workspace = journal.prepare_append_workspace(&budget).unwrap();
        let append = |id: &str| {
            let owner = journal.prepare_public_append(
                id,
                DisplayKind::Assistant,
                &source,
                &payload,
                &budget,
                Some(workspace.clone()),
            )?;
            journal.append_public_once_prepared(
                id,
                DisplayKind::Assistant,
                &source,
                &payload,
                &owner,
            )
        };
        let row_bytes = |id| {
            let mut out = Vec::new();
            for (ty, payload) in [("reserve", None), ("record", Some(&payload))] {
                use std::io::Write;
                serde_json::to_writer(
                    &mut out,
                    &BorrowedLine {
                        ty,
                        id,
                        kind: DisplayKind::Assistant,
                        source: &source,
                        payload,
                    },
                )
                .unwrap();
                out.write_all(b"\n").unwrap();
            }
            out
        };
        append("fixture-a").unwrap();
        HISTORICAL_IDENTITY_ROWS.with(|rows| rows.set(0));
        append_cache::SOURCE_RECHECKS.with(|checks| checks.set(0));
        append("fixture-b").unwrap();
        let inspected = HISTORICAL_IDENTITY_ROWS.with(|rows| rows.replace(0));
        assert_eq!(
            append_cache::SOURCE_RECHECKS.with(|checks| checks.get()),
            0,
            "successful stage checked the source separately from the copy"
        );
        let mut expected = format!("{{\"schema_version\":{LEGACY_SCHEMA_VERSION}}}\n").into_bytes();
        expected.extend(row_bytes("fixture-a"));
        expected.extend(row_bytes("fixture-b"));
        assert_eq!(std::fs::read(&journal.path).unwrap(), expected);
        assert_eq!(
            inspected, 0,
            "matching full history bytes should skip historical parsing"
        );

        let changed = String::from_utf8(expected)
            .unwrap()
            .replace("fixture-a", "fixture-c");
        std::fs::write(&journal.path, &changed).unwrap();
        append("fixture-c").unwrap();
        assert!(
            HISTORICAL_IDENTITY_ROWS.with(|rows| rows.get()) > 0,
            "equal-size edited history must be parsed"
        );
        assert!(
            std::fs::read(&journal.path).unwrap() == changed.as_bytes(),
            "edited identity must deduplicate"
        );

        crate::persist::fault::fail_parent_sync_for(journal.path.clone());
        assert!(
            append("fixture-d").is_err(),
            "failed directory sync must be reported"
        );
        let committed = std::fs::read(&journal.path).unwrap();
        HISTORICAL_IDENTITY_ROWS.with(|rows| rows.set(0));
        append("fixture-d").unwrap();
        assert!(
            HISTORICAL_IDENTITY_ROWS.with(|rows| rows.get()) > 0,
            "the post-rename retry must validate disk"
        );
        assert_eq!(std::fs::read(&journal.path).unwrap(), committed);

        append("fixture-e").unwrap();
        let healthy = std::fs::read_to_string(&journal.path).unwrap();
        let damaged = healthy.replace("\"text\":", "\"text\"!");
        assert_eq!(healthy.len(), damaged.len());
        let path = journal.path.clone();
        let mutation = damaged.clone();
        BEFORE_CACHED_COPY.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || std::fs::write(path, mutation).unwrap()));
        });
        assert!(
            matches!(append("fixture-f"), Err(ChatError::Json(_))),
            "mutation between cache validation and copy must use the parser"
        );
        assert!(BEFORE_CACHED_COPY.with(|hook| hook.borrow().is_none()));
        assert!(std::fs::read_to_string(&journal.path).unwrap() == damaged);

        std::fs::write(&journal.path, &healthy).unwrap();
        append("fixture-rewarm").unwrap();
        let healthy = std::fs::read_to_string(&journal.path).unwrap();
        FAIL_APPEND_BEFORE_COPY.with(|fault| fault.set(true));
        append_cache::SOURCE_RECHECKS.with(|checks| checks.set(0));
        assert!(matches!(append("fixture-denied"), Err(ChatError::Io(error))
            if error.kind() == std::io::ErrorKind::PermissionDenied));
        assert_eq!(append_cache::SOURCE_RECHECKS.with(|checks| checks.get()), 1);
        assert!(std::fs::read_to_string(&journal.path).unwrap() == healthy);

        append("fixture-denied").unwrap();
        let healthy = std::fs::read_to_string(&journal.path).unwrap();
        let damaged = healthy.replace("\"text\":", "\"text\"!");
        assert_eq!(damaged.len(), healthy.len());
        std::fs::write(&journal.path, &damaged).unwrap();
        FAIL_APPEND_BEFORE_COPY.with(|fault| fault.set(true));
        assert!(matches!(
            append("fixture-bad-head"),
            Err(ChatError::Json(_))
        ));
        assert!(
            !FAIL_APPEND_BEFORE_COPY.with(|fault| fault.replace(false)),
            "the early staging failure must enter recovery"
        );
        assert!(std::fs::read_to_string(&journal.path).unwrap() == damaged);
    }

    #[derive(Default)]
    struct LineWriter {
        bytes: Vec<u8>,
        calls: usize,
        max_write: Option<usize>,
        fail_after: Option<usize>,
    }

    impl std::io::Write for LineWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.calls += 1;
            if self
                .fail_after
                .is_some_and(|limit| self.bytes.len() >= limit)
            {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            let mut count = bytes.len().min(self.max_write.unwrap_or(usize::MAX));
            if let Some(limit) = self.fail_after {
                count = count.min(limit.saturating_sub(self.bytes.len()));
            }
            self.bytes.extend_from_slice(&bytes[..count]);
            Ok(count)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn once_prepaid_line_preserves_bytes_with_one_output_write() {
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "session-\\\"-汉".repeat(16),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let id = "line-\\\"-😀".repeat(128);
        for value in [
            serde_json::Value::Null,
            serde_json::json!({"text": "\\\"\n汉😀", "nested": [{"x": true}, 42]}),
            serde_json::json!({"text": "a".repeat(8192)}),
        ] {
            let record = BorrowedLine {
                ty: "record",
                id: &id,
                kind: DisplayKind::Assistant,
                source: &source,
                payload: Some(&value),
            };
            let reserve = BorrowedLine {
                ty: "reserve",
                id: &id,
                kind: DisplayKind::Assistant,
                source: &source,
                payload: None,
            };
            let bound = allocation_bound(&record, usize::MAX).saturating_add(4);
            let mut line = Vec::with_capacity(bound.div_ceil(4));
            let capacity = line.capacity();
            let address = line.as_ptr();
            for row in [&reserve, &record] {
                let mut expected = serde_json::to_vec(row).unwrap();
                expected.push(b'\n');
                assert!(expected.len() <= capacity);
                let mut output = LineWriter::default();
                write_public_line(&mut output, &mut line, row).unwrap();
                assert_eq!(output.bytes, expected);
                assert!(line.is_empty());
                assert_eq!(line.capacity(), capacity);
                assert_eq!(line.as_ptr(), address);
                assert_eq!(
                    output.calls, 1,
                    "each complete line needs one full writer call"
                );
            }
        }
    }

    #[test]
    fn once_prepaid_line_handles_short_writes_and_clears_on_error() {
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "short-write".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let value = serde_json::json!({"text": "escaped \\\" text"});
        let row = BorrowedLine {
            ty: "record",
            id: "id",
            kind: DisplayKind::Assistant,
            source: &source,
            payload: Some(&value),
        };
        let bound = allocation_bound(&row, usize::MAX).saturating_add(4);
        let mut line = Vec::with_capacity(bound.div_ceil(4));
        let address = line.as_ptr();
        let capacity = line.capacity();
        let mut expected = serde_json::to_vec(&row).unwrap();
        expected.push(b'\n');
        let mut short = LineWriter {
            max_write: Some(3),
            ..LineWriter::default()
        };
        write_public_line(&mut short, &mut line, &row).unwrap();
        assert_eq!(short.bytes, expected);
        assert!(short.calls > 1);
        assert!(line.is_empty());
        let mut failing = LineWriter {
            max_write: Some(3),
            fail_after: Some(10),
            ..LineWriter::default()
        };
        let error = write_public_line(&mut failing, &mut line, &row).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(failing.bytes, expected[..10]);
        assert!(line.is_empty());
        assert_eq!(line.capacity(), capacity);
        assert_eq!(line.as_ptr(), address);
        let mut retry = LineWriter::default();
        write_public_line(&mut retry, &mut line, &row).unwrap();
        assert_eq!(retry.bytes, expected);
        assert!(line.is_empty());
    }

    #[test]
    fn once_prepaid_line_rejects_unfunded_growth_before_output() {
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "insufficient".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let row = BorrowedLine {
            ty: "reserve",
            id: "id",
            kind: DisplayKind::Assistant,
            source: &source,
            payload: None,
        };
        let mut line = Vec::new();
        let mut output = LineWriter::default();
        let error = write_public_line(&mut output, &mut line, &row).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WriteZero);
        assert_eq!(output.calls, 0);
        assert!(line.is_empty());
        assert_eq!(line.capacity(), 0);
    }

    #[test]
    fn once_prepaid_write_failure_preserves_original_atomic_file() {
        use std::io::Write;

        struct FailingFile<'a> {
            file: &'a mut std::fs::File,
            remaining: usize,
        }

        impl Write for FailingFile<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.remaining == 0 {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                let count = self.file.write(&bytes[..bytes.len().min(self.remaining)])?;
                self.remaining -= count;
                Ok(count)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.file.flush()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("original.jsonl");
        let original = b"synthetic original\n";
        std::fs::write(&path, original).unwrap();
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "atomic-write-failure".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let value = serde_json::json!({"text": "new synthetic value"});
        let row = BorrowedLine {
            ty: "record",
            id: "write-failure",
            kind: DisplayKind::Assistant,
            source: &source,
            payload: Some(&value),
        };
        let bound = allocation_bound(&row, usize::MAX).saturating_add(4);
        let mut line = Vec::with_capacity(bound.div_ceil(4));
        let error = crate::persist::write_private_stream_atomic(&path, |file| {
            let mut failing = FailingFile {
                file,
                remaining: 10,
            };
            write_public_line(&mut failing, &mut line, &row)
        })
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(line.is_empty());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn once_prepaid_line_uses_existing_funded_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("prepaid.jsonl")).unwrap();
        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "long-\\\"-汉".repeat(96),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let value = serde_json::json!({"text":"synthetic".repeat(1024)});
        let workspace = journal
            .prepare_public_append(
                "prepaid",
                DisplayKind::Assistant,
                &source,
                &value,
                &budget,
                None,
            )
            .unwrap();
        let state = append_state(&workspace);
        let (address, capacity) = {
            let work = state.lock().unwrap();
            (work.line.as_ptr(), work.line.capacity())
        };
        let before = budget.snapshot();
        let pressure = budget
            .try_reserve(0, before.max_bytes - before.bytes)
            .unwrap();
        let full = budget.snapshot();
        assert_eq!(full.bytes, full.max_bytes);
        journal
            .append_public_once_prepared(
                "prepaid",
                DisplayKind::Assistant,
                &source,
                &value,
                &workspace,
            )
            .unwrap();
        let after = budget.snapshot();
        assert_eq!(after.bytes, full.bytes);
        assert_eq!(after.items, full.items);
        {
            let work = state.lock().unwrap();
            assert!(work.line.is_empty());
            assert_eq!(work.line.as_ptr(), address);
            assert_eq!(work.line.capacity(), capacity);
        }
        drop(pressure);
        drop(state);
        drop(workspace);
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }

    fn rewrapped_workspace_fixture() -> (
        tempfile::TempDir,
        ProjectionJournal,
        std::sync::Arc<protocol::ContentBudget>,
        DisplaySource,
        AppendWorkspace,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("rewrapped.jsonl")).unwrap();
        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "rewrapped".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let work = journal
            .prepare_public_append(
                "pending",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({"text":"small"}),
                &budget,
                None,
            )
            .unwrap();
        let inner = std::sync::Arc::try_unwrap(work)
            .ok()
            .expect("one strong workspace owner");
        let rewrapped = std::sync::Arc::new(inner);
        (dir, journal, budget, source, rewrapped)
    }

    #[test]
    fn once_swapped_public_workspaces_never_reuse_foreign_state() {
        let dir = tempfile::tempdir().unwrap();
        let journal_a = ProjectionJournal::open(&dir.path().join("swap-a.jsonl")).unwrap();
        let journal_b = ProjectionJournal::open(&dir.path().join("swap-b.jsonl")).unwrap();
        let budget_a = protocol::ContentBudget::new(32, 1024 * 1024);
        let budget_b = protocol::ContentBudget::new(32, 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "swap".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let payload = serde_json::json!({"text":"small"});
        let a = journal_a
            .prepare_public_append(
                "a",
                DisplayKind::Assistant,
                &source,
                &payload,
                &budget_a,
                None,
            )
            .unwrap();
        let b = journal_b
            .prepare_public_append(
                "b",
                DisplayKind::Assistant,
                &source,
                &payload,
                &budget_b,
                None,
            )
            .unwrap();
        let original_a = append_state(&a);
        {
            let mut a_guard = a.lock().unwrap();
            let mut b_guard = b.lock().unwrap();
            std::mem::swap(&mut *a_guard, &mut *b_guard);
        }
        let before_b = budget_b.snapshot().bytes;
        let recovered = journal_a
            .prepare_public_append(
                "larger-a",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({"text":"x".repeat(16384)}),
                &budget_a,
                None,
            )
            .unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&append_state(&recovered), &original_a),
            "registry must not reuse a wrapper that now owns a different state"
        );
        assert_eq!(
            budget_b.snapshot().bytes,
            before_b,
            "journal A must never grow journal B's budget"
        );
        drop((recovered, original_a, a, b));
        assert_eq!(budget_a.snapshot().bytes, 0);
        assert_eq!(budget_b.snapshot().bytes, 0);
    }

    #[test]
    fn once_writer_keeps_upgraded_owner_funded_after_last_outer_drops() {
        let (_dir, journal, budget, source, rewrapped) = rewrapped_workspace_fixture();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                READER_AFTER_UPGRADE.with(|slot| *slot.borrow_mut() = Some((ready_tx, resume_rx)));
                journal.reserve_exact("after-upgrade", DisplayKind::Assistant, source.clone())
            });
            ready_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            drop(rewrapped);
            assert!(
                budget.snapshot().bytes > 0,
                "the writer's actual state owner keeps the buffer funded"
            );
            assert!(append_workspaces()
                .lock()
                .unwrap()
                .contains_key(&journal.path));
            resume_tx.send(()).unwrap();
            writer.join().unwrap().unwrap();
        });
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(!append_workspaces()
            .lock()
            .unwrap()
            .contains_key(&journal.path));
    }

    #[test]
    fn once_old_owner_drop_cannot_remove_a_new_owner_for_the_path() {
        let (_dir, journal, budget, source, rewrapped) = rewrapped_workspace_fixture();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let old = scope.spawn(|| {
                STATE_BEFORE_DROP.with(|slot| *slot.borrow_mut() = Some((ready_tx, resume_rx)));
                drop(rewrapped);
            });
            ready_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let new = journal
                .prepare_public_append(
                    "new",
                    DisplayKind::Assistant,
                    &source,
                    &serde_json::json!({"text":"small"}),
                    &budget,
                    None,
                )
                .unwrap();
            resume_tx.send(()).unwrap();
            old.join().unwrap();
            assert!(
                append_workspaces()
                    .lock()
                    .unwrap()
                    .contains_key(&journal.path),
                "the old Drop must not erase the replacement"
            );
            let snapshot = budget.snapshot();
            let pressure = budget
                .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
                .unwrap();
            assert!(journal
                .reserve_exact("large".repeat(4096), DisplayKind::Assistant, source.clone())
                .is_err());
            drop(pressure);
            drop(new);
        });
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(!append_workspaces()
            .lock()
            .unwrap()
            .contains_key(&journal.path));
    }

    #[test]
    fn once_registry_stale_outer_backing_remains_prepaid() {
        let (_dir, journal, budget, _source, rewrapped) = rewrapped_workspace_fixture();
        let replacement = journal.prepare_append_workspace(&budget).unwrap();
        let before = budget.snapshot().bytes;
        let replacement_cost = replacement.lock().unwrap()._owner.bytes();
        drop(replacement);
        assert_eq!(budget.snapshot().bytes, before - replacement_cost);
        let entry = append_workspaces()
            .lock()
            .unwrap()
            .get(&journal.path)
            .cloned()
            .unwrap();
        assert!(entry.workspace.upgrade().is_none());
        assert!(
            !entry.workspace.ptr_eq(&std::sync::Weak::new()),
            "registry retains a dead outer backing allocation"
        );
        let state = entry.state.upgrade().unwrap();
        let work = state.lock().unwrap();
        let base = work
            .holds
            .iter()
            .map(protocol::ContentReservation::bytes)
            .sum::<usize>();
        let minimum = APPEND_IO_BUFFER_BYTES
            + 2048
            + std::mem::size_of::<Mutex<ProjectionAppendState>>()
            + std::mem::size_of::<AppendRegistryEntry>()
            + 2 * std::mem::size_of::<usize>()
            + append_owner_bytes();
        assert!(
            base >= minimum,
            "the state funds the stale outer backing retained by the registry"
        );
        drop(work);
        drop(state);
        drop(rewrapped);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_outer_owner_recycles_source_credit_and_pays_its_return_link() {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("source-credit.jsonl")).unwrap();
        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "source-credit".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let parent = protocol::ContentWorkspace::reserve(&budget, 128 * 1024).unwrap();
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        let prepare = || {
            journal
                .prepare_public_append(
                    "row",
                    DisplayKind::Assistant,
                    &source,
                    &serde_json::json!({"text":"small"}),
                    &budget,
                    None,
                )
                .unwrap()
        };
        protocol::with_content_workspace_sync(Some(&parent), || {
            drop(prepare());
            drop(prepare());
        });
        let held = protocol::with_content_workspace_sync(Some(&parent), prepare);
        let required = append_owner_bytes()
            + std::mem::size_of::<protocol::ContentWorkspace>()
            + 2 * std::mem::size_of::<usize>();
        assert!(held.lock().unwrap()._owner.bytes() >= required);
        let parent_weak = std::sync::Arc::downgrade(&parent);
        drop(parent);
        assert!(parent_weak.upgrade().is_none());
        drop(held);
        drop(parent_weak);
        drop(pressure);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_rewrapped_owner_is_tracked_before_it_returns_to_any_api() {
        let (_dir, journal, budget, source, rewrapped) = rewrapped_workspace_fixture();
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        assert!(
            journal
                .reserve_exact("c".repeat(16384), DisplayKind::Assistant, source.clone())
                .is_err(),
            "the already accepted owner must protect the journal even before re-registration"
        );
        assert!(!journal.path.exists());
        drop(pressure);
        drop(rewrapped);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_rewrapped_owner_blocks_foreign_budget_without_reregistration() {
        let (_dir, journal, budget, source, rewrapped) = rewrapped_workspace_fixture();
        let foreign = protocol::ContentBudget::new(32, 1024 * 1024);
        assert!(
            journal
                .prepare_public_append(
                    "foreign",
                    DisplayKind::Assistant,
                    &source,
                    &serde_json::json!({"text":"small"}),
                    &foreign,
                    None
                )
                .is_err(),
            "a second budget must not replace an already accepted rewrapped owner"
        );
        assert_eq!(foreign.snapshot().bytes, 0);
        drop(rewrapped);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_rewrapped_owner_prevents_concurrent_unfunded_writers() {
        let (_dir, journal, budget, source, rewrapped) = rewrapped_workspace_fixture();
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        let gate = std::sync::Barrier::new(2);
        let mut outer = rewrapped;
        let (outcomes, outer) = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut outcomes = Vec::new();
                for _ in 0..32 {
                    gate.wait();
                    outcomes.push(
                        journal
                            .reserve_exact(
                                "concurrent".repeat(2048),
                                DisplayKind::Assistant,
                                source.clone(),
                            )
                            .is_err(),
                    );
                    gate.wait();
                }
                outcomes
            });
            for _ in 0..32 {
                let owned = std::sync::Arc::try_unwrap(outer).ok().unwrap();
                gate.wait();
                gate.wait();
                outer = std::sync::Arc::new(owned);
            }
            (worker.join().unwrap(), outer)
        });
        assert!(
            outcomes.into_iter().all(|rejected| rejected),
            "every writer must see the owner even while its outer Arc is gone"
        );
        assert!(!journal.path.exists());
        drop(pressure);
        drop(outer);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_rewrapped_owners_are_individually_paid_and_reclaimed() {
        let (_dir, journal, budget, source, rewrapped) = rewrapped_workspace_fixture();
        let mut owners = vec![std::sync::Arc::try_unwrap(rewrapped).ok().unwrap()];
        for _ in 0..16 {
            let before = budget.snapshot().bytes;
            let new = journal
                .prepare_public_append(
                    "pending",
                    DisplayKind::Assistant,
                    &source,
                    &serde_json::json!({"text":"small"}),
                    &budget,
                    None,
                )
                .unwrap();
            assert!(
                budget.snapshot().bytes > before,
                "a new library wrapper must prepay its own allocation"
            );
            owners.push(std::sync::Arc::try_unwrap(new).ok().unwrap());
        }
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        assert!(
            journal
                .prepare_public_append(
                    "pending",
                    DisplayKind::Assistant,
                    &source,
                    &serde_json::json!({"text":"small"}),
                    &budget,
                    None
                )
                .is_err(),
            "an unfunded wrapper must not be allocated"
        );
        drop(pressure);
        let before = budget.snapshot().bytes;
        drop(owners.pop());
        assert!(
            budget.snapshot().bytes < before,
            "dropping one wrapper returns its own funding"
        );
        assert!(!owners.is_empty());
        drop(owners);
        assert_eq!(budget.snapshot().bytes, 0);
        assert!(!append_workspaces()
            .lock()
            .unwrap()
            .contains_key(&journal.path));
    }

    #[test]
    fn once_rewrapped_prepared_workspace_remains_registered_for_other_writers() {
        let (_dir, journal, budget, source, rewrapped) = rewrapped_workspace_fixture();
        let same = journal
            .prepare_public_append(
                "pending",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({"text":"small"}),
                &budget,
                Some(rewrapped.clone()),
            )
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(&same, &rewrapped));
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        let large_id = "a".repeat(16384);
        assert!(
            journal
                .reserve_exact(&large_id, DisplayKind::Assistant, source.clone())
                .is_err(),
            "a writer must fund the rewrapped reader before publishing a larger row"
        );
        assert!(
            !journal.path.exists(),
            "an unfunded row must not be published"
        );
        drop(pressure);
        journal
            .reserve_exact(&large_id, DisplayKind::Assistant, source.clone())
            .unwrap();
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        journal
            .append_public_once_prepared(
                "pending",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({"text":"small"}),
                &rewrapped,
            )
            .unwrap();
        drop(pressure);
        drop(same);
        drop(rewrapped);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_direct_rewrapped_workspace_registers_before_append() {
        let (_dir, journal, budget, source, rewrapped) = rewrapped_workspace_fixture();
        journal
            .append_public_once_prepared(
                "pending",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({"text":"small"}),
                &rewrapped,
            )
            .unwrap();
        let original = std::fs::read(&journal.path).unwrap();
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        assert!(
            journal
                .reserve_exact("b".repeat(16384), DisplayKind::Assistant, source.clone())
                .is_err(),
            "direct append must register the passed reader before future writers"
        );
        assert_eq!(std::fs::read(&journal.path).unwrap(), original);
        drop(pressure);
        drop(rewrapped);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_rewrapped_and_new_wrapper_share_the_same_funded_owner() {
        let (_dir, journal, budget, source, rewrapped) = rewrapped_workspace_fixture();
        let replacement = journal
            .prepare_public_append(
                "other",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({"text":"small"}),
                &budget,
                None,
            )
            .unwrap();
        let before = rewrapped.lock().unwrap().reserved_bytes();
        journal
            .prepare_public_append(
                "larger",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({"text":"x".repeat(16384)}),
                &budget,
                Some(replacement.clone()),
            )
            .unwrap();
        assert!(rewrapped.lock().unwrap().reserved_bytes() > before);
        assert_eq!(
            rewrapped.lock().unwrap().reserved_bytes(),
            replacement.lock().unwrap().reserved_bytes()
        );
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        assert!(journal
            .reserve_exact("b".repeat(65536), DisplayKind::Assistant, source.clone())
            .is_err());
        assert!(!journal.path.exists());
        drop(pressure);
        drop(replacement);
        assert!(budget.snapshot().bytes > 0);
        drop(rewrapped);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_append_preserves_serde_special_object_and_error_semantics() {
        let rows = [
            r#"{"$serde_json::private::RawValue":"{\"type\":\"record\",\"id\":\"target\"}"}"#,
            r#"{"type":"record","id":"target","payload":{"$serde_json::private::RawValue":1}}"#,
            r#"{"\u0024serde_json::private::RawValue":"{\"type\":\"record\",\"id\":\"target\"}"}"#,
            r#"{"first":1,"$serde_json::private::RawValue":1,"id":"target","type":"record"}"#,
            r#"{"payload":[{"$serde_json::private::RawValue":"null"}]}"#,
            r#"{"type":"record","id":"target","payload":[1,]}"#,
        ];
        for row in rows {
            let dir = tempfile::tempdir().unwrap();
            let journal = ProjectionJournal::open(&dir.path().join("special.jsonl")).unwrap();
            let original = format!("{{\"schema_version\":1}}\n{row}\n");
            std::fs::write(&journal.path, &original).unwrap();
            let source = DisplaySource {
                owner: protocol::ExecutionOwner {
                    session_id: "special".into(),
                    executor_id: None,
                    turn_id: None,
                },
                history_epoch: 0,
            };
            let parsed = serde_json::from_str::<Value>(row);
            let budget = protocol::ContentBudget::new(32, 1024 * 1024);
            let result = journal.append_public_once(
                "target",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({"body":"new"}),
                &budget,
            );
            let actual = std::fs::read_to_string(&journal.path).unwrap();
            match parsed {
                Err(_) => {
                    assert!(result.is_err(), "invalid old row must stop the append");
                    assert_eq!(actual, original);
                }
                Ok(value) => {
                    result.unwrap();
                    let exists = value["type"].as_str() == Some("record")
                        && value["id"].as_str() == Some("target");
                    if exists {
                        assert_eq!(actual, original, "a matching record is not duplicated");
                    } else {
                        assert!(actual.starts_with(&original));
                        assert_eq!(
                            actual.lines().count(),
                            4,
                            "append writes one reserve and one record"
                        );
                    }
                }
            }
            assert_eq!(budget.snapshot().bytes, 0);
        }

        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("late-error.jsonl")).unwrap();
        let original = concat!(
            "{\"schema_version\":1}\n",
            "{\"type\":\"record\",\"id\":\"target\"}\n",
            "{\"payload\":{\"$serde_json::private::RawValue\":1}}\n",
        );
        std::fs::write(&journal.path, original).unwrap();
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "late-error".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        assert!(
            journal
                .append_public_once(
                    "target",
                    DisplayKind::Assistant,
                    &source,
                    &serde_json::json!({"body":"new"}),
                    &budget,
                )
                .is_err(),
            "later malformed rows must still be checked after an ID match"
        );
        assert_eq!(std::fs::read_to_string(&journal.path).unwrap(), original);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_identity_parser_agrees_with_value_on_truncation_and_mutation() {
        fn compare(row: &[u8]) {
            let original = serde_json::from_slice::<Value>(row).map(|value| {
                value["type"].as_str() == Some("record") && value["id"].as_str() == Some("target")
            });
            let candidate = historical_record_matches(row, "target");
            match (original, candidate) {
                (Ok(left), Ok(right)) => assert_eq!(left, right, "row {row:?}"),
                (Err(left), Err(right)) => {
                    assert_eq!(left.classify(), right.classify(), "row {row:?}");
                    assert_eq!(left.line(), right.line(), "row {row:?}");
                    assert_eq!(left.column(), right.column(), "row {row:?}");
                    assert_eq!(left.to_string(), right.to_string(), "row {row:?}");
                }
                (left, right) => {
                    panic!("different parser outcomes for {row:?}: {left:?} vs {right:?}")
                }
            }
        }
        let seeds: &[&[u8]] = &[
            br#"{"type":"record","id":"target","payload":{"items":[1,2,true,null,"a\nb"]}}"#,
            br#"{"type":"reserve","type":"record","id":"x","id":"target"}"#,
            br#"[{"other":{"deep":[1.9e20,-1e300]}}]"#,
            br#"{"\u0024serde_json::private::RawValue":"null"}"#,
        ];
        for &seed in seeds {
            compare(seed);
            for index in 0..seed.len() {
                compare(&seed[..index]);
                for replacement in [b'\0', b'\\', b'"', b']', b'9', b',', 0xff] {
                    let mut mutated = seed.to_vec();
                    mutated[index] = replacement;
                    compare(&mutated);
                }
            }
        }
    }

    #[test]
    fn once_identity_matches_value_for_unusual_historical_rows() {
        let mut rows: Vec<Vec<u8>> = vec![
            br#"{"type":"record","id":"target","payload":[1,{"x":true}]}"#.to_vec(),
            br#"{"type":"record","type":"reserve","id":"target"}"#.to_vec(),
            br#"{"type":"reserve","type":"record","id":"target"}"#.to_vec(),
            br#"{"type":"record","id":"target","id":null}"#.to_vec(),
            br#"{"id":null,"id":"target","type":"record"}"#.to_vec(),
            br#"{"id":"tar\u0067et","type":"rec\u006frd"}"#.to_vec(),
            br#"{"type":{},"id":"target"}"#.to_vec(),
            br#"{"type":"record","id":["target"]}"#.to_vec(),
            br#"{"type":"record","id":"target","payload":"line\nquote\""}"#.to_vec(),
            br#"{"type":"record","id":"target","payload":18446744073709551616}"#.to_vec(),
            br#"{"type":"record","id":"target","payload":-18446744073709551616}"#.to_vec(),
            br#"{"type":"record","id":"target","payload":{"a":[1,]}}"#.to_vec(),
            br#"{"type":"record","id":"target","payload":"\ud800"}"#.to_vec(),
            br#"{"\u0024serde_json::private::RawValue":"{\"type\":\"record\",\"id\":\"target\"}"}"#
                .to_vec(),
            br#"{"payload":{"$serde_json::private::RawValue":1}}"#.to_vec(),
            br#"{"payload":{"\u0024serde_json::private::RawValue":"null"}}"#.to_vec(),
            br#"{"type":"record","id":"target","payload":"ordinary dollar $"}"#.to_vec(),
            br#"{"type":"record","id":"target","payload":"\u0024"}"#.to_vec(),
            br#"["record", "target"]"#.to_vec(),
            b"null".to_vec(),
            b"true".to_vec(),
            b"123".to_vec(),
            br#""string""#.to_vec(),
            b"{".to_vec(),
            vec![b'"', 0xff, b'"'],
        ];
        for depth in [120, 128, 129, 150] {
            rows.push(format!("{}0{}", "[".repeat(depth), "]".repeat(depth)).into_bytes());
        }
        for (case, row) in rows.iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let journal = ProjectionJournal::open(&dir.path().join("identity.jsonl")).unwrap();
            let mut original = b"{\"schema_version\":1}\n".to_vec();
            original.extend_from_slice(row);
            original.push(b'\n');
            std::fs::write(&journal.path, &original).unwrap();
            let parsed = serde_json::from_slice::<Value>(row);
            let source = DisplaySource {
                owner: protocol::ExecutionOwner {
                    session_id: "identity".into(),
                    executor_id: None,
                    turn_id: None,
                },
                history_epoch: 0,
            };
            let budget = protocol::ContentBudget::new(32, 4 * 1024 * 1024);
            let result = journal.append_public_once(
                "target",
                DisplayKind::Assistant,
                &source,
                &serde_json::json!({"body":"new"}),
                &budget,
            );
            let actual = std::fs::read(&journal.path).unwrap();
            match parsed {
                Err(_) => {
                    assert!(
                        result.is_err(),
                        "case {case}: invalid history must be rejected"
                    );
                    assert_eq!(actual, original, "case {case}: rejected history unchanged");
                }
                Ok(value) => {
                    result.unwrap_or_else(|error| panic!("case {case}: {error}"));
                    let exists = value["type"].as_str() == Some("record")
                        && value["id"].as_str() == Some("target");
                    if exists {
                        assert_eq!(
                            actual, original,
                            "case {case}: duplicate must be suppressed"
                        );
                    } else {
                        assert!(
                            actual.starts_with(&original),
                            "case {case}: preserve history"
                        );
                        assert_eq!(actual.iter().filter(|&&b| b == b'\n').count(), 4);
                    }
                }
            }
            assert_eq!(budget.snapshot().bytes, 0, "case {case}: release budget");
        }

        // Projection rows retain their historical numeric range even when
        // serde_json::Value can represent larger numbers elsewhere.
        for rows in [
            "{\"type\":\"record\",\"id\":\"target\",\"payload\":1e400}\n",
            "{\"type\":\"record\",\"id\":\"target\"}\n{\"payload\":1e400}\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let journal = ProjectionJournal::open(&dir.path().join("tail.jsonl")).unwrap();
            let original = format!("{{\"schema_version\":1}}\n{rows}");
            std::fs::write(&journal.path, &original).unwrap();
            let source = DisplaySource {
                owner: protocol::ExecutionOwner {
                    session_id: "tail".into(),
                    executor_id: None,
                    turn_id: None,
                },
                history_epoch: 0,
            };
            let budget = protocol::ContentBudget::new(32, 4 * 1024 * 1024);
            assert!(journal
                .append_public_once(
                    "target",
                    DisplayKind::Assistant,
                    &source,
                    &serde_json::json!({"body":"new"}),
                    &budget
                )
                .is_err());
            assert_eq!(std::fs::read_to_string(&journal.path).unwrap(), original);
            assert_eq!(budget.snapshot().bytes, 0);
        }
    }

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
            work.lock().unwrap().line_capacity() >= 16384,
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
        let before_bound = append_state(&work).lock().unwrap().bound;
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
        assert_eq!(append_state(&work).lock().unwrap().bound, before_bound);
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
    fn replay_line_hook_receives_the_actual_trimmed_header_and_rows() {
        let mut seen = Vec::new();
        let bytes =
            b"{\"schema_version\":1}\r\n \r\n  {\"type\":\"future\"} \r\n{\"type\":\"future2\"}";
        let (_, rows) = parse_lines_before(&bytes[..], |_, line| {
            seen.push(line.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            seen,
            [
                "{\"schema_version\":1}",
                "{\"type\":\"future\"}",
                "{\"type\":\"future2\"}"
            ]
        );
    }

    #[test]
    fn replay_empty_file_needs_no_reader_storage() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("empty-replay.jsonl");
        std::fs::write(projection_path(&session), b"").unwrap();
        let budget = protocol::ContentBudget::new(0, 0);
        let (rows, hold) = ProjectionJournal::snapshot_reserved(&session, &budget).unwrap();
        assert!(rows.is_empty());
        drop((rows, hold));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn replay_preserves_multichunk_records_and_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("long-replay.jsonl");
        let path = projection_path(&session);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "ordinary".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let payload = serde_json::json!({"text": format!("{}\n中文", "x".repeat(20000))});
        let row = JournalLine::Record {
            raw: Value::Null,
            id: "long".into(),
            kind: DisplayKind::Assistant,
            source,
            payload: payload.clone(),
        };
        let body = format!(
            "{{\"schema_version\":1}}\r\n{}\r\n",
            serde_json::to_string(&row).unwrap()
        );
        std::fs::write(path, body).unwrap();
        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        let (rows, hold) = ProjectionJournal::snapshot_reserved(&session, &budget).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "long");
        assert_eq!(rows[0].payload, payload);
        drop((rows, hold));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn replay_funds_shared_storage_without_drawing_from_current_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("workspace-replay.jsonl");
        std::fs::write(
            projection_path(&session),
            "{\"schema_version\":1}\n{\"type\":\"future\",\"payload\":1}\n",
        )
        .unwrap();
        let budget = protocol::ContentBudget::new(32, 128 * 1024);
        let workspace = protocol::ContentWorkspace::reserve(&budget, 32 * 1024).unwrap();
        let baseline = budget.snapshot().bytes;
        let (rows, hold) = protocol::with_content_workspace_sync(Some(&workspace), || {
            ProjectionJournal::snapshot_reserved(&session, &budget)
        })
        .unwrap();
        assert!(rows.is_empty());
        assert!(hold.bytes() > 0);
        assert_eq!(budget.snapshot().bytes, baseline + hold.bytes());
        let original = workspace.take(0, 32 * 1024).unwrap();
        drop((rows, hold));
        assert_eq!(budget.snapshot().bytes, baseline);
        drop((original, workspace));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn replay_admits_scalar_slots_before_retaining_them() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("opaque-scalars.jsonl");
        let file = projection_path(&session);
        let data = format!("{{\"schema_version\":1}}\n{}", "null\n".repeat(64));
        std::fs::write(&file, &data).unwrap();
        let low = protocol::ContentBudget::new(32, 16 * 1024);
        assert!(matches!(
            ProjectionJournal::snapshot_reserved(&session, &low),
            Err(ChatError::ContentBudgetExceeded)
        ));
        assert_eq!(low.snapshot().bytes, 0);
        let room = protocol::ContentBudget::new(32, 256 * 1024);
        let (rows, hold) = ProjectionJournal::snapshot_reserved(&session, &room).unwrap();
        assert!(rows.is_empty());
        drop((rows, hold));
        assert_eq!(room.snapshot().bytes, 0);
        assert_eq!(std::fs::read_to_string(file).unwrap(), data);
    }

    #[test]
    fn replay_changed_row_refuses_before_parse_when_credit_is_insufficient() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("replay.jsonl");
        let path = projection_path(&session);
        let original = format!(
            "{{\"schema_version\":1}}\n{{\"type\":\"future\",\"payload\":\"{}\"}}\n",
            "x".repeat(599)
        );
        let replacement = format!(
            "{{\"schema_version\":1}}\n{{\"type\":\"future\",\"payload\":[{}]}}\n",
            vec!["0"; 300].join(",")
        );
        assert_eq!(original.len(), replacement.len());
        std::fs::write(&path, original).unwrap();
        let changed = replacement.clone();
        let changed_path = path.clone();
        AFTER_REPLAY_LENGTH_CHECK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                std::fs::write(changed_path, changed).unwrap()
            }))
        });
        let budget = protocol::ContentBudget::new(32, 30 * 1024);
        assert!(matches!(
            ProjectionJournal::snapshot_reserved(&session, &budget),
            Err(ChatError::ContentBudgetExceeded)
        ));
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(std::fs::read_to_string(path).unwrap(), replacement);
    }

    #[test]
    fn once_changed_row_is_funded_before_identity_parse() {
        use std::io::Write;

        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("ordinary.jsonl")).unwrap();
        let original = format!(
            "{{\"schema_version\":1}}\n{{\"type\":\"future\",\"payload\":\"{}\"}}\n",
            "x".repeat(599)
        );
        let replacement = format!(
            "{{\"schema_version\":1}}\n{{\"type\":\"future\",\"payload\":[{}]}}\n",
            vec!["0"; 300].join(",")
        );
        assert_eq!(original.len(), replacement.len());
        std::fs::write(&journal.path, original).unwrap();
        let budget = protocol::ContentBudget::new(32, 2 * 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "ordinary".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let payload = serde_json::json!({"text":"new"});
        let work = journal
            .prepare_public_append(
                "new",
                DisplayKind::Assistant,
                &source,
                &payload,
                &budget,
                None,
            )
            .unwrap();
        let mut needed = AllocationCounter::new(usize::MAX);
        needed
            .write_all(replacement.lines().nth(1).unwrap().as_bytes())
            .unwrap();
        let path = journal.path.clone();
        AFTER_APPEND_SCAN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || std::fs::write(path, replacement).unwrap()))
        });
        journal
            .append_public_once_prepared("new", DisplayKind::Assistant, &source, &payload, &work)
            .unwrap();
        assert!(
            append_state(&work).lock().unwrap().bound >= needed.bound(),
            "actual row structure must be prepaid"
        );
    }

    #[test]
    fn once_changed_row_refuses_before_commit_when_credit_is_insufficient() {
        let dir = tempfile::tempdir().unwrap();
        let journal =
            ProjectionJournal::open(&dir.path().join("ordinary-low-budget.jsonl")).unwrap();
        let original = format!(
            "{{\"schema_version\":1}}\n{{\"type\":\"future\",\"payload\":\"{}\"}}\n",
            "x".repeat(599)
        );
        let replacement = format!(
            "{{\"schema_version\":1}}\n{{\"type\":\"future\",\"payload\":[{}]}}\n",
            vec!["0"; 300].join(",")
        );
        assert_eq!(original.len(), replacement.len());
        std::fs::write(&journal.path, original).unwrap();
        let budget = protocol::ContentBudget::new(32, 64 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "ordinary".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let payload = serde_json::json!({"text":"new"});
        let work = journal
            .prepare_public_append(
                "new",
                DisplayKind::Assistant,
                &source,
                &payload,
                &budget,
                None,
            )
            .unwrap();
        let path = journal.path.clone();
        let changed = replacement.clone();
        AFTER_APPEND_SCAN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || std::fs::write(path, changed).unwrap()))
        });
        assert!(matches!(
            journal.append_public_once_prepared(
                "new",
                DisplayKind::Assistant,
                &source,
                &payload,
                &work
            ),
            Err(ChatError::ContentBudgetExceeded)
        ));
        assert_eq!(std::fs::read_to_string(&journal.path).unwrap(), replacement);
        drop(work);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_changed_tail_uses_actual_line_separator() {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("changed-tail.jsonl")).unwrap();
        let original = "{\"schema_version\":1}\n{\"type\":\"future\"}\n";
        let replacement = "{\"schema_version\":1}\n{\"type\":\"future\"} ";
        assert_eq!(original.len(), replacement.len());
        std::fs::write(&journal.path, original).unwrap();
        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "ordinary".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let payload = serde_json::json!({"text":"new"});
        let work = journal
            .prepare_public_append(
                "new",
                DisplayKind::Assistant,
                &source,
                &payload,
                &budget,
                None,
            )
            .unwrap();
        let path = journal.path.clone();
        AFTER_APPEND_SCAN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || std::fs::write(path, replacement).unwrap()))
        });
        journal
            .append_public_once_prepared("new", DisplayKind::Assistant, &source, &payload, &work)
            .unwrap();
        assert!(std::fs::read_to_string(&journal.path)
            .unwrap()
            .starts_with(&format!("{replacement}\n")));
        assert_eq!(read_lines(&journal.path).unwrap().len(), 3);
    }

    #[test]
    fn once_prepared_append_rechecks_mutation_and_rename_retry() {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("mutation.jsonl")).unwrap();
        let budget = protocol::ContentBudget::new(32, 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "mutation".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let payload = serde_json::json!({"text":"row"});
        let work = journal
            .prepare_public_append(
                "first-aaaaaa",
                DisplayKind::Assistant,
                &source,
                &payload,
                &budget,
                None,
            )
            .unwrap();
        let append = |id: &str| {
            let prepared = journal.prepare_public_append(
                id,
                DisplayKind::Assistant,
                &source,
                &payload,
                &budget,
                Some(work.clone()),
            )?;
            journal.append_public_once_prepared(
                id,
                DisplayKind::Assistant,
                &source,
                &payload,
                &prepared,
            )
        };
        append("first-aaaaaa").unwrap();

        let original = std::fs::read_to_string(&journal.path).unwrap();
        let changed = original.replace("first-aaaaaa", "prior-bbbbbb");
        assert_eq!(original.len(), changed.len());
        assert_ne!(original, changed);
        std::fs::write(&journal.path, &changed).unwrap();
        append("prior-bbbbbb").unwrap();
        assert_eq!(std::fs::read_to_string(&journal.path).unwrap(), changed);

        let damaged = changed.replacen("schema_version", "schema_versio!", 1);
        assert_eq!(changed.len(), damaged.len());
        std::fs::write(&journal.path, &damaged).unwrap();
        assert!(append("later-cccccc").is_err());
        assert_eq!(std::fs::read_to_string(&journal.path).unwrap(), damaged);
        std::fs::write(&journal.path, &changed).unwrap();

        crate::persist::fault::fail_parent_sync_for(journal.path.clone());
        assert!(append("later-cccccc").is_err());
        let committed = std::fs::read(&journal.path).unwrap();
        append("later-cccccc").unwrap();
        assert_eq!(std::fs::read(&journal.path).unwrap(), committed);
        assert_eq!(
            read_lines(&journal.path)
                .unwrap()
                .iter()
                .filter(
                    |line| matches!(line, JournalLine::Record { id, .. } if id == "later-cccccc")
                )
                .count(),
            1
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

    #[test]
    fn once_batch_prepared_publishes_multiple_rows_in_one_atomic_sync() {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("batch.jsonl")).unwrap();
        let budget = protocol::ContentBudget::new(128, 4 * 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "batch-sync".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let seed_payload = serde_json::json!({"text": "seed"});
        let workspace = journal
            .prepare_public_append(
                "seed",
                DisplayKind::Assistant,
                &source,
                &seed_payload,
                &budget,
                None,
            )
            .unwrap();
        journal
            .append_public_once_prepared(
                "seed",
                DisplayKind::Assistant,
                &source,
                &seed_payload,
                &workspace,
            )
            .unwrap();

        let payloads = [
            serde_json::json!({"text": "batch-1"}),
            serde_json::json!({"text": "batch-2"}),
            serde_json::json!({"text": "batch-3"}),
        ];
        let ids = ["b1", "b2", "b3"];
        for (id, payload) in ids.iter().zip(&payloads) {
            journal
                .prepare_public_append(
                    id,
                    DisplayKind::Assistant,
                    &source,
                    payload,
                    &budget,
                    Some(workspace.clone()),
                )
                .unwrap();
        }
        let batch = [
            PreparedPublicAppend {
                id: ids[0],
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &payloads[0],
                packed: false,
            },
            PreparedPublicAppend {
                id: ids[1],
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &payloads[1],
                packed: false,
            },
            PreparedPublicAppend {
                id: ids[2],
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &payloads[2],
                packed: false,
            },
        ];

        HISTORICAL_IDENTITY_ROWS.with(|rows| rows.set(0));
        append_cache::SOURCE_RECHECKS.with(|checks| checks.set(0));
        assert!(journal
            .try_append_public_batch_prepared(&batch, &workspace)
            .unwrap());
        assert_eq!(HISTORICAL_IDENTITY_ROWS.with(|rows| rows.get()), 0);
        assert_eq!(append_cache::SOURCE_RECHECKS.with(|checks| checks.get()), 0);

        let lines = read_lines(&journal.path).unwrap();
        let record_ids: Vec<&str> = lines
            .iter()
            .filter_map(|line| match line {
                JournalLine::Record { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(record_ids, vec!["seed", "b1", "b2", "b3"]);

        // Subsequent single append still hits warm cache populated by the batch.
        let follow_payload = serde_json::json!({"text": "follow"});
        journal
            .prepare_public_append(
                "follow",
                DisplayKind::Assistant,
                &source,
                &follow_payload,
                &budget,
                Some(workspace.clone()),
            )
            .unwrap();
        journal
            .append_public_once_prepared(
                "follow",
                DisplayKind::Assistant,
                &source,
                &follow_payload,
                &workspace,
            )
            .unwrap();
        assert_eq!(HISTORICAL_IDENTITY_ROWS.with(|rows| rows.get()), 0);

        // One parent-sync fault fails a 3-row batch after one atomic rename containing all 3 rows.
        let retry_payloads = [
            serde_json::json!({"text": "r1"}),
            serde_json::json!({"text": "r2"}),
            serde_json::json!({"text": "r3"}),
        ];
        let retry_ids = ["r1", "r2", "r3"];
        for (id, payload) in retry_ids.iter().zip(&retry_payloads) {
            journal
                .prepare_public_append(
                    id,
                    DisplayKind::Assistant,
                    &source,
                    payload,
                    &budget,
                    Some(workspace.clone()),
                )
                .unwrap();
        }
        let retry_batch = [
            PreparedPublicAppend {
                id: retry_ids[0],
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &retry_payloads[0],
                packed: false,
            },
            PreparedPublicAppend {
                id: retry_ids[1],
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &retry_payloads[1],
                packed: false,
            },
            PreparedPublicAppend {
                id: retry_ids[2],
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &retry_payloads[2],
                packed: false,
            },
        ];
        crate::persist::fault::fail_parent_sync_for(journal.path.clone());
        assert!(journal
            .try_append_public_batch_prepared(&retry_batch, &workspace)
            .is_err());
        let after_fault_ids: Vec<String> = read_lines(&journal.path)
            .unwrap()
            .into_iter()
            .filter_map(|line| match line {
                JournalLine::Record { id, .. } => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(
            after_fault_ids,
            vec!["seed", "b1", "b2", "b3", "follow", "r1", "r2", "r3"]
        );

        drop(workspace);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn once_batch_prepared_declines_upgrade_or_duplicate_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let journal = ProjectionJournal::open(&dir.path().join("decline.jsonl")).unwrap();
        let budget = protocol::ContentBudget::new(128, 4 * 1024 * 1024);
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "batch-decline".into(),
                executor_id: None,
                turn_id: None,
            },
            history_epoch: 0,
        };
        let plain = serde_json::json!({"text": "seed"});
        let workspace = journal
            .prepare_public_append(
                "seed",
                DisplayKind::Assistant,
                &source,
                &plain,
                &budget,
                None,
            )
            .unwrap();

        // Cold cache (nothing flushed yet) declines batching without creating the file.
        let two_plain = [
            PreparedPublicAppend {
                id: "p1",
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &plain,
                packed: false,
            },
            PreparedPublicAppend {
                id: "p2",
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &plain,
                packed: false,
            },
        ];
        assert!(!journal
            .try_append_public_batch_prepared(&two_plain, &workspace)
            .unwrap());
        assert!(!journal.path.exists());

        // Seed schema_version=1 file and warm cache.
        journal
            .append_public_once_prepared(
                "seed",
                DisplayKind::Assistant,
                &source,
                &plain,
                &workspace,
            )
            .unwrap();
        let baseline_bytes = std::fs::read(&journal.path).unwrap();

        // Fewer than 2 rows declines.
        assert!(!journal
            .try_append_public_batch_prepared(&two_plain[..1], &workspace)
            .unwrap());
        assert_eq!(std::fs::read(&journal.path).unwrap(), baseline_bytes);

        // Duplicate ID within batch declines without mutation.
        let dup_in_batch = [
            PreparedPublicAppend {
                id: "dup",
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &plain,
                packed: false,
            },
            PreparedPublicAppend {
                id: "dup",
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &plain,
                packed: false,
            },
        ];
        assert!(!journal
            .try_append_public_batch_prepared(&dup_in_batch, &workspace)
            .unwrap());
        assert_eq!(std::fs::read(&journal.path).unwrap(), baseline_bytes);

        // Already-seen ID in cache declines without mutation.
        let cached_dup = [
            PreparedPublicAppend {
                id: "seed",
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &plain,
                packed: false,
            },
            PreparedPublicAppend {
                id: "fresh",
                kind: DisplayKind::Assistant,
                source: &source,
                payload: &plain,
                packed: false,
            },
        ];
        assert!(!journal
            .try_append_public_batch_prepared(&cached_dup, &workspace)
            .unwrap());
        assert_eq!(std::fs::read(&journal.path).unwrap(), baseline_bytes);

        // Packed row on schema_version=1 file declines so slow path can perform 1->2 upgrade.
        let packed_payload = serde_json::json!({
            "acpPublic": 2,
            "flavor": "v2",
            "update": {
                "sessionUpdate": "terminal_output",
                "output": {
                    "data": {
                        "codec": PACKED_TERMINAL_CODEC,
                        "size": 10,
                        "data": "eJxLTKQtAA=="
                    }
                }
            }
        });
        let upgrade_needed = [
            PreparedPublicAppend {
                id: "u1",
                kind: DisplayKind::Tool,
                source: &source,
                payload: &plain,
                packed: false,
            },
            PreparedPublicAppend {
                id: "u2",
                kind: DisplayKind::Tool,
                source: &source,
                payload: &packed_payload,
                packed: true,
            },
        ];
        assert!(!journal
            .try_append_public_batch_prepared(&upgrade_needed, &workspace)
            .unwrap());
        assert_eq!(std::fs::read(&journal.path).unwrap(), baseline_bytes);

        // Exceeding batch cap (33 rows) declines cleanly without mutation.
        let over_cap = [PreparedPublicAppend {
            id: "x",
            kind: DisplayKind::Assistant,
            source: &source,
            payload: &plain,
            packed: false,
        }; 33];
        assert!(!journal
            .try_append_public_batch_prepared(&over_cap, &workspace)
            .unwrap());
        assert_eq!(std::fs::read(&journal.path).unwrap(), baseline_bytes);

        drop(workspace);
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[test]
    fn v4_reserve_exact_verified_conflicts_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let journal = ProjectionJournal::open(&session).unwrap();
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "s".into(),
                executor_id: Some("e".into()),
                turn_id: Some("t1".into()),
            },
            history_epoch: 0,
        };
        journal
            .reserve_exact_verified("tool:v4:ns:1:e:0:1", DisplayKind::Tool, source.clone())
            .unwrap();
        // Idempotent repeat with identical kind + source succeeds.
        journal
            .reserve_exact_verified("tool:v4:ns:1:e:0:1", DisplayKind::Tool, source.clone())
            .unwrap();
        // Conflict on kind or source fails closed.
        let other_source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "s".into(),
                executor_id: Some("e".into()),
                turn_id: Some("t2".into()),
            },
            history_epoch: 0,
        };
        let err = journal
            .reserve_exact_verified("tool:v4:ns:1:e:0:1", DisplayKind::Tool, other_source)
            .unwrap_err();
        assert!(err.to_string().contains("conflicts"), "{err}");

        // Conflict with existing recorded/nativeProjection entry fails closed.
        journal
            .append_public(
                DisplayKind::Tool,
                source.clone(),
                serde_json::json!({"nativeProjection":{"kind":"tool","ordinal":0,"displayId":"tool:v4:ns:1:e:0:2"}}),
            )
            .unwrap();
        let err = journal
            .reserve_exact_verified("tool:v4:ns:1:e:0:2", DisplayKind::Tool, source)
            .unwrap_err();
        assert!(err.to_string().contains("conflicts"), "{err}");
    }

    #[test]
    fn v4_reserve_and_append_native_tool_verified_combines_reserve_and_native_projection() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("combined.jsonl");
        let journal = ProjectionJournal::open(&session).unwrap();
        let source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "combined".into(),
                executor_id: Some("e".into()),
                turn_id: Some("t1".into()),
            },
            history_epoch: 0,
        };
        let other_source = DisplaySource {
            owner: protocol::ExecutionOwner {
                session_id: "combined".into(),
                executor_id: Some("e".into()),
                turn_id: Some("t2".into()),
            },
            history_epoch: 0,
        };

        let id = "tool:v4:0123456789abcdef0123456789abcdef:1:e:0:1";
        let payload = serde_json::json!({
            "nativeProjection": {
                "kind": "tool",
                "ordinal": 0,
                "displayId": id,
            }
        });
        journal
            .reserve_and_append_native_tool_verified(
                id,
                DisplayKind::Tool,
                source.clone(),
                payload.clone(),
            )
            .unwrap();

        let contents = std::fs::read(&journal.path).unwrap();
        // Subsequent call with the same id conflicts because it is already in nativeProjection.
        let err = journal
            .reserve_and_append_native_tool_verified(id, DisplayKind::Tool, source.clone(), payload)
            .unwrap_err();
        assert!(err.to_string().contains("conflicts"), "{err}");
        assert_eq!(std::fs::read(&journal.path).unwrap(), contents);

        // Pre-reserved id with conflicting source fails closed without modifying .projection.
        let id2 = "tool:v4:0123456789abcdef0123456789abcdef:1:e:0:2";
        journal
            .reserve_exact_verified(id2, DisplayKind::Tool, source)
            .unwrap();
        let before_conflict = std::fs::read(&journal.path).unwrap();
        let err2 = journal
            .reserve_and_append_native_tool_verified(
                id2,
                DisplayKind::Tool,
                other_source,
                serde_json::json!({"nativeProjection": {"kind": "tool", "ordinal": 1, "displayId": id2}}),
            )
            .unwrap_err();
        assert!(err2.to_string().contains("conflicts"), "{err2}");
        assert_eq!(std::fs::read(&journal.path).unwrap(), before_conflict);
    }
}
