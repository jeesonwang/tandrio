//! One original file-backed assistant append, resumed by its existing writer.
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};

use protocol::{ContentBudget, ContentReservation, ConversationItem};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::{commands::ChatCommand, persist, ChatError, ChatResult};

const SCAN_BYTES: usize = 8192;
pub const NATIVE_FALLBACK_DISPLAY_ID_BYTES: usize = "fallback-".len() + 36;
pub fn native_fallback_display_id() -> String {
    use std::fmt::Write;
    let mut id = String::with_capacity(NATIVE_FALLBACK_DISPLAY_ID_BYTES);
    write!(&mut id, "fallback-{}", uuid::Uuid::now_v7()).expect("String write");
    id
}
/// Original native metadata/encoding plus the ACP temporary display/source
/// copy. Pending entry ID storage is separately included in its root slot.
pub fn native_fallback_identity_bound(source_bytes: usize) -> usize {
    source_bytes
        .saturating_add(NATIVE_FALLBACK_DISPLAY_ID_BYTES)
        .saturating_mul(8)
        .saturating_add(1024)
        .saturating_add(source_bytes)
        .saturating_add(NATIVE_FALLBACK_DISPLAY_ID_BYTES)
        .saturating_add(std::mem::size_of::<protocol::NativeAssistantDisplay>())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NativeAppendPhase {
    Prepared,
    Unwritten,
    Partial,
    CompleteUnconfirmed,
    Committed,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeAppendError {
    Unavailable,
    Blocked,
    Io {
        phase: NativeAppendPhase,
        kind: std::io::ErrorKind,
    },
    ForeignMutation,
}

/// Actor-selected native occurrence. Ordinals count actual committed native
/// assistants since the last native user, including ordinary provider output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeAppendReceipt {
    pub history_epoch: u64,
    pub item_index: usize,
    pub turn_item_index: Option<usize>,
    pub assistant_ordinal: usize,
    pub byte_offset: u64,
    pub row_sha256: [u8; 32],
    pub row_bytes: usize,
    pub assistant_sha256: [u8; 32],
}

pub type NativeAppendResult = Result<NativeAppendReceipt, NativeAppendError>;

/// Owns the original receiver even when a caller drops a `resume` future.
/// No actor lookup table or reconstructed Push is used on retry.
pub struct NativeAppendRequest {
    pub(crate) state: Arc<Mutex<NativeAppendState>>,
    phase: Arc<AtomicU8>,
    sender: mpsc::UnboundedSender<ChatCommand>,
    receipt: Option<oneshot::Receiver<NativeAppendResult>>,
}

pub(crate) struct NativeAppendState {
    item: Option<ConversationItem>,
    row: Vec<u8>,
    boundary: Option<Boundary>,
    receipt: Option<NativeAppendReceipt>,
    phase: Arc<AtomicU8>,
    // Explicit ownership crosses the dedicated native thread. No TLS funding
    // is consulted during scan, encoding, write, or recovery.
    _content: ContentReservation,
}

/// Conservative storage owner until the existing writer actually closes.
/// Precise ownership through arbitrary snapshot/rewind/replace remains a
/// separate history-container migration; no fingerprint or retry map is used.
pub(crate) struct NativeHistoryOwner {
    _content: ContentReservation,
    occurrence: Option<(NativeAppendReceipt, [u8; 32])>,
}
impl NativeHistoryOwner {
    pub(crate) fn display(content: ContentReservation) -> Self {
        Self {
            _content: content,
            occurrence: None,
        }
    }
    pub(crate) fn display_storage_bytes(items: &[ConversationItem]) -> usize {
        items
            .iter()
            .filter_map(|item| {
                if let ConversationItem::Assistant(a) = item {
                    a.display.as_ref()
                } else {
                    None
                }
            })
            .fold(0usize, |sum, d| {
                sum.saturating_add(native_display_bytes(d))
                    .saturating_add(std::mem::size_of::<protocol::NativeAssistantDisplay>())
            })
            .saturating_add(4 * std::mem::size_of::<Self>())
    }
    pub(crate) fn proves(&self, epoch: u64, index: usize, item: &ConversationItem) -> bool {
        self.occurrence.is_some_and(|(r, digest)| {
            r.history_epoch == epoch && r.item_index == index && native_item_digest(item) == digest
        })
    }
}

pub fn native_display_bytes(display: &protocol::NativeAssistantDisplay) -> usize {
    display
        .id
        .len()
        .saturating_add(display.source.owner.session_id.len())
        .saturating_add(
            display
                .source
                .owner
                .executor_id
                .as_ref()
                .map_or(0, String::len),
        )
        .saturating_add(display.source.owner.turn_id.as_ref().map_or(0, String::len))
}
pub fn native_assistant_display_bound(display: &protocol::NativeAssistantDisplay) -> usize {
    native_display_bytes(display)
        .saturating_mul(8)
        .saturating_add(1024)
}

pub(crate) fn assistant_digest(item: &protocol::AssistantItem) -> [u8; 32] {
    struct HashWriter(Sha256);
    impl Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, &(&item.content, &item.tool_calls))
        .expect("assistant projection is serializable");
    writer.0.finalize().into()
}

fn native_item_digest(item: &ConversationItem) -> [u8; 32] {
    struct HashWriter(Sha256);
    impl Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, item).expect("assistant projection is serializable");
    writer.0.finalize().into()
}

struct Boundary {
    offset: u64,
    prefix: [u8; 32],
    identity: FileIdentity,
    occurrence: NativeAppendReceipt,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}
impl FileIdentity {
    fn of(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                dev: metadata.dev(),
                ino: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Self {}
        }
    }
}

/// Content may expand to six JSON bytes per UTF-8 byte. The remaining costs
/// are concrete request/command/receiver slots, timestamp/schema, and scanner.
pub fn native_assistant_append_bound(text_bytes: usize) -> usize {
    text_bytes
        .saturating_mul(7)
        .saturating_add(SCAN_BYTES)
        .saturating_add(std::mem::size_of::<Mutex<NativeAppendState>>())
        .saturating_add(std::mem::size_of::<NativeAppendRequest>())
        .saturating_add(std::mem::size_of::<ChatCommand>())
        .saturating_add(std::mem::size_of::<NativeAppendResult>())
        .saturating_add(4 * std::mem::size_of::<usize>())
        .saturating_add(assistant_row_base())
        // chrono 0.4.45 to_rfc3339_opts allocates capacity 38.
        .saturating_add(38)
        .saturating_add(std::mem::size_of::<ConversationItem>())
        // Vec starts with four slots and later grows geometrically.
        .saturating_add(4 * std::mem::size_of::<NativeHistoryOwner>())
}

fn assistant_row_base() -> usize {
    // Serialized empty assistant, timestamp's twenty ASCII characters, and
    // both optional leading separator and trailing newline.
    br#"{"type":"assistant","content":"","created_at":"2000-01-01T00:00:00Z"}"#.len() + 2
}

impl NativeAppendRequest {
    pub(crate) fn prepare(
        sender: mpsc::UnboundedSender<ChatCommand>,
        text: &str,
        budget: &Arc<ContentBudget>,
        display: Option<&protocol::NativeAssistantDisplay>,
    ) -> ChatResult<Self> {
        let content = budget
            .try_reserve(
                1,
                native_assistant_append_bound(text.len())
                    .saturating_add(display.map_or(0, native_assistant_display_bound)),
            )
            .map_err(|_| ChatError::ContentBudgetExceeded)?;
        let phase = Arc::new(AtomicU8::new(NativeAppendPhase::Prepared as u8));
        let mut item = ConversationItem::assistant(text.to_owned(), vec![]);
        if let ConversationItem::Assistant(a) = &mut item {
            a.display = display.cloned();
        }
        Ok(Self {
            state: Arc::new(Mutex::new(NativeAppendState {
                item: Some(item),
                row: Vec::new(),
                boundary: None,
                receipt: None,
                phase: phase.clone(),
                _content: content,
            })),
            phase,
            sender,
            receipt: None,
        })
    }

    pub fn phase(&self) -> NativeAppendPhase {
        match self.phase.load(Ordering::Acquire) {
            0 => NativeAppendPhase::Prepared,
            1 => NativeAppendPhase::Unwritten,
            2 => NativeAppendPhase::Partial,
            3 => NativeAppendPhase::CompleteUnconfirmed,
            4 => NativeAppendPhase::Committed,
            _ => NativeAppendPhase::Unknown,
        }
    }

    pub async fn resume(&mut self) -> NativeAppendResult {
        std::future::poll_fn(|cx| self.poll_resume(cx)).await
    }

    pub fn poll_resume(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<NativeAppendResult> {
        use std::future::Future;
        if self.receipt.is_none() {
            let (reply, receipt) = oneshot::channel();
            if self
                .sender
                .send(ChatCommand::ResumeNativeAppend {
                    request: self.state.clone(),
                    reply,
                })
                .is_err()
            {
                return std::task::Poll::Ready(Err(NativeAppendError::Unavailable));
            }
            self.receipt = Some(receipt);
        }
        match std::pin::Pin::new(self.receipt.as_mut().expect("original receiver")).poll(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(result) => {
                self.receipt = None;
                std::task::Poll::Ready(result.unwrap_or(Err(NativeAppendError::Unavailable)))
            }
        }
    }
}

impl NativeAppendState {
    fn phase(&self, phase: NativeAppendPhase) {
        self.phase.store(phase as u8, Ordering::Release);
    }

    pub(crate) fn committed(&self) -> Option<NativeAppendReceipt> {
        self.receipt
    }

    /// All async operations on the existing Tokio writer must be quiescent
    /// before this method. The append descriptor below is synchronous, so an
    /// error has no outstanding worker IO when classification starts.
    pub(crate) fn attempt(
        &mut self,
        path: &Path,
        writer_metadata: &std::fs::Metadata,
        history_epoch: u64,
        items: &[ConversationItem],
    ) -> NativeAppendResult {
        if let Some(receipt) = self.receipt {
            return Ok(receipt);
        }
        self.attempt_io(path, writer_metadata, history_epoch, items)
            .map_err(|error| match error {
                AttemptError::Foreign => {
                    self.phase(NativeAppendPhase::Unknown);
                    NativeAppendError::ForeignMutation
                }
                AttemptError::Io(error) => NativeAppendError::Io {
                    phase: match self.phase.load(Ordering::Acquire) {
                        0 | 1 => NativeAppendPhase::Unwritten,
                        2 => NativeAppendPhase::Partial,
                        3 => NativeAppendPhase::CompleteUnconfirmed,
                        _ => NativeAppendPhase::Unknown,
                    },
                    kind: error.kind(),
                },
            })
    }

    fn attempt_io(
        &mut self,
        path: &Path,
        writer_metadata: &std::fs::Metadata,
        history_epoch: u64,
        items: &[ConversationItem],
    ) -> Result<NativeAppendReceipt, AttemptError> {
        if self.boundary.is_none() {
            self.phase(NativeAppendPhase::Unwritten);
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let mut file = options.open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || FileIdentity::of(&metadata) != FileIdentity::of(writer_metadata) {
            return Err(AttemptError::Foreign);
        }
        if self.boundary.is_none() {
            if !super::actor::valid_native_display(
                self.item.as_ref().expect("uncommitted item"),
                path,
                history_epoch,
                items,
            ) {
                return Err(AttemptError::Foreign);
            }
            let item = self.item.as_mut().expect("uncommitted item");
            super::actor::stamp_created_at(item);
            let mut count = CountBytes(0);
            serde_json::to_writer(&mut count, item).map_err(std::io::Error::other)?;
            if count.0 > persist::MAX_JSONL_LINE_BYTES {
                return Err(std::io::Error::other("native item too large").into());
            }
            // Preparation can fail while reading the original prefix. Reuse
            // its paid allocation on retry instead of briefly owning two rows.
            self.row.clear();
            self.row.reserve_exact(count.0 + 2);
            let offset = metadata.len();
            let (prefix, last) = hash_prefix(&mut file, offset)?;
            if offset != 0 && last != Some(b'\n') {
                self.row.push(b'\n');
            }
            serde_json::to_writer(&mut self.row, item).map_err(std::io::Error::other)?;
            self.row.push(b'\n');
            let turn_item_index = items
                .iter()
                .rposition(|item| matches!(item, ConversationItem::User(_)));
            let assistant_ordinal = items[turn_item_index.map_or(0, |index| index + 1)..]
                .iter()
                .filter(|item| matches!(item, ConversationItem::Assistant(_)))
                .count();
            self.boundary = Some(Boundary {
                offset,
                prefix,
                identity: FileIdentity::of(&metadata),
                occurrence: NativeAppendReceipt {
                    history_epoch,
                    item_index: items.len(),
                    turn_item_index,
                    assistant_ordinal,
                    byte_offset: offset,
                    row_sha256: Sha256::digest(&self.row).into(),
                    row_bytes: self.row.len(),
                    assistant_sha256: match item {
                        ConversationItem::Assistant(item) => assistant_digest(item),
                        _ => unreachable!(),
                    },
                },
            });
            self.phase(NativeAppendPhase::Unwritten);
        }
        let boundary = self.boundary.as_ref().expect("original boundary");
        if boundary.identity != FileIdentity::of(&metadata)
            || boundary.occurrence.history_epoch != history_epoch
            || boundary.occurrence.item_index != items.len()
            || metadata.len() < boundary.offset
            || metadata.len() > boundary.offset.saturating_add(self.row.len() as u64)
        {
            return Err(AttemptError::Foreign);
        }
        let (prefix, _) = hash_prefix(&mut file, boundary.offset)?;
        if prefix != boundary.prefix {
            return Err(AttemptError::Foreign);
        }
        let present = (metadata.len() - boundary.offset) as usize;
        let mut buffer = [0u8; SCAN_BYTES];
        let mut checked = 0;
        while checked < present {
            let n = (present - checked).min(buffer.len());
            file.read_exact(&mut buffer[..n])?;
            if buffer[..n] != self.row[checked..checked + n] {
                return Err(AttemptError::Foreign);
            }
            checked += n;
        }
        // Check EOF as well as the initial length; never consume an unexplained
        // suffix or repair a changed prefix on behalf of another operation.
        if file.read(&mut buffer[..1])? != 0 || file.metadata()?.len() != metadata.len() {
            return Err(AttemptError::Foreign);
        }
        let phase = if present == 0 {
            NativeAppendPhase::Unwritten
        } else if present == self.row.len() {
            NativeAppendPhase::CompleteUnconfirmed
        } else {
            NativeAppendPhase::Partial
        };
        self.phase(phase);
        if present < self.row.len() {
            self.phase(NativeAppendPhase::Unknown);
            if persist::fault::take_short_append(path) {
                let end = (present + 4).min(self.row.len());
                file.write_all(&self.row[present..end])?;
                file.flush()?;
                self.phase(if end == self.row.len() {
                    NativeAppendPhase::CompleteUnconfirmed
                } else {
                    NativeAppendPhase::Partial
                });
                return Err(std::io::Error::other("injected short native append").into());
            }
            file.write_all(&self.row[present..])?;
            file.flush()?;
            self.phase(NativeAppendPhase::CompleteUnconfirmed);
        }
        // Even an already complete original row requires real durability
        // confirmation. Presence alone is never a committed receipt.
        file.sync_all()?;
        persist::sync_parent_dir(path)?;
        if FileIdentity::of(&std::fs::symlink_metadata(path)?) != boundary.identity
            || file.metadata()?.len() != boundary.offset + self.row.len() as u64
        {
            return Err(AttemptError::Foreign);
        }
        Ok(boundary.occurrence)
    }

    pub(crate) fn publish(
        &mut self,
        receipt: NativeAppendReceipt,
    ) -> (ConversationItem, NativeHistoryOwner) {
        self.receipt = Some(receipt);
        self.phase(NativeAppendPhase::Committed);
        let item = self.item.take().expect("native item published once");
        let ConversationItem::Assistant(assistant) = &item else {
            unreachable!()
        };
        let bytes = assistant
            .content
            .capacity()
            .saturating_add(assistant.created_at.as_ref().map_or(0, String::capacity))
            .saturating_add(std::mem::size_of::<ConversationItem>())
            .saturating_add(4 * std::mem::size_of::<NativeHistoryOwner>());
        let bytes = bytes.saturating_add(assistant.display.as_ref().map_or(0, |d| {
            native_display_bytes(d)
                .saturating_add(std::mem::size_of::<protocol::NativeAssistantDisplay>())
        }));
        let owner = NativeHistoryOwner {
            occurrence: Some((receipt, native_item_digest(&item))),
            _content: self
                ._content
                .split(1, bytes)
                .expect("native item was prepaid"),
        };
        (item, owner)
    }
}

struct CountBytes(usize);
impl Write for CountBytes {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn hash_prefix(
    file: &mut std::fs::File,
    length: u64,
) -> Result<([u8; 32], Option<u8>), AttemptError> {
    file.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; SCAN_BYTES];
    let mut remaining = length;
    let mut last = None;
    while remaining != 0 {
        let n = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..n])?;
        hash.update(&buffer[..n]);
        last = Some(buffer[n - 1]);
        remaining -= n as u64;
    }
    Ok((hash.finalize().into(), last))
}
enum AttemptError {
    Foreign,
    Io(std::io::Error),
}
impl From<std::io::Error> for AttemptError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
