use std::fmt;
use std::io::{self, BufRead, Read};
use std::path::{Path, PathBuf};

use protocol::{ConversationItem, RouteItem};
use serde::Serialize;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::{ChatError, ChatResult};

/// Highest JSONL header this binary accepts. Route rows require this version.
pub(crate) const JSONL_SCHEMA_VERSION: u32 = 3;
/// Header emitted by route-free spawn and rewrite. Older route-free files stay here.
pub(crate) const ROUTE_FREE_SCHEMA_VERSION: u32 = 2;
/// Usage sidecar. Independent of the transcript header.
pub(crate) const META_SCHEMA_VERSION: u32 = 2;
pub(crate) const MAX_JSONL_LINE_BYTES: usize = 16 * 1024 * 1024;
const UNIX_FILE_MODE: u32 = 0o600;
const UNIX_DIR_MODE: u32 = 0o700;

/// On-disk JSONL layout. Append never writes a schema header. Route-free
/// spawn and atomic rewrite emit `{"schema_version":2}`. A write whose items
/// contain a route emits `{"schema_version":3}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersistenceFormat {
    LegacyV1,
    SchemaV2,
    SchemaV3,
}

impl PersistenceFormat {
    pub(crate) fn from_schema_version(version: u32) -> Self {
        if version <= 1 {
            Self::LegacyV1
        } else if version == ROUTE_FREE_SCHEMA_VERSION {
            Self::SchemaV2
        } else {
            Self::SchemaV3
        }
    }
}

pub(crate) fn jsonl_header_for_items(items: &[ConversationItem]) -> u32 {
    if items
        .iter()
        .any(|item| matches!(item, ConversationItem::Route(_)))
    {
        JSONL_SCHEMA_VERSION
    } else {
        ROUTE_FREE_SCHEMA_VERSION
    }
}

pub(crate) fn unsupported_schema(found: u32, supported: u32) -> ChatResult<()> {
    if found > supported {
        Err(ChatError::UnsupportedSchema { found, supported })
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
struct SchemaHeader {
    schema_version: u32,
}

/// Create a session directory.
///
/// Unix mode is `0700`. Windows keeps the platform ACL default (this crate is
/// not a first-class Windows target).
pub fn ensure_private_session_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    tighten_dir_mode(path)
}

/// Sidecar holding the pre-compaction conversation used by `/rewind`.
pub fn rewind_history_path(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".rewind_history");
    session.with_file_name(name)
}

pub(crate) fn load_rewind_history(session: &Path) -> Vec<ConversationItem> {
    match read_jsonl(&rewind_history_path(session)) {
        Ok((_, items)) => items,
        Err(ChatError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            tracing::warn!(error = %error, "failed to load rewind history sidecar");
            Vec::new()
        }
    }
}

/// JSONL plus usage / rewind / changes sidecars that belong to one session file.
///
/// The history writer anchor (`*.writer.lock`) is not included. Deleting a live
/// anchor and creating another file would let a second process lock a new inode.
pub fn session_artifact_paths(session_path: &Path) -> [PathBuf; 11] {
    [
        crate::session_transactions::identity_path(session_path),
        crate::session_transactions::fork_identity_path(session_path),
        crate::usage::meta_path_for(session_path),
        crate::rewind::rewind_points_path(session_path),
        crate::rewind_txn::rewind_txn_path(session_path),
        rewind_history_path(session_path),
        crate::changes::changes_path_for(session_path),
        crate::changes::changes_lock_path(session_path),
        crate::catalog::session_manifest_path(session_path),
        session_path.with_extension("config.json"),
        session_path.to_path_buf(),
    ]
}

/// Unlink a session JSONL and its sidecars. Missing files are ignored.
///
/// Other sidecars are removed first. The image path is then unlinked if it is
/// a symlink (without following it), removed if it is a directory, or ignored
/// if it is already absent.
pub async fn remove_session_artifacts(session_path: &Path) -> io::Result<()> {
    if let Some(child_dir) = subagent_dir_for(session_path) {
        remove_subagent_tree(&child_dir).await?;
    }
    for path in session_artifact_paths(session_path) {
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    remove_changes_temps(session_path).await?;
    remove_image_dir(&crate::images::image_dir_for(session_path)).await?;
    remove_client_dir(&crate::client_content::client_dir_for(session_path)).await?;
    match tokio::fs::remove_file(crate::projection::projection_path(session_path)).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

async fn remove_client_dir(path: &Path) -> io::Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.file_type().is_symlink() => tokio::fs::remove_file(path).await,
        Ok(meta) if meta.is_dir() => remove_dir_nofollow(path).await,
        Ok(_) => tokio::fs::remove_file(path).await,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

async fn remove_changes_temps(session_path: &Path) -> io::Result<()> {
    let Some(dir) = session_path.parent() else {
        return Ok(());
    };
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let prefix = crate::changes::changes_temp_prefix(session_path);
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && name.ends_with(".tmp") {
            match tokio::fs::remove_file(entry.path()).await {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

fn subagent_dir_for(session_path: &Path) -> Option<PathBuf> {
    let parent = session_path.parent()?;
    let stem = session_path.file_stem()?;
    if stem.is_empty() {
        return None;
    }
    Some(parent.join("subagents").join(stem))
}

async fn remove_subagent_tree(path: &Path) -> io::Result<()> {
    if fault::take_fail_remove(path) {
        return Err(io::Error::other("injected remove failure"));
    }
    // `symlink_metadata` on the leaf still follows an intermediate `subagents`
    // link. Do not walk through that link into another directory.
    if let Some(parent) = path.parent() {
        match tokio::fs::symlink_metadata(parent).await {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    let meta = match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if meta.file_type().is_symlink() {
        return tokio::fs::remove_file(path).await;
    }
    if meta.is_dir() {
        return remove_dir_nofollow(path).await;
    }
    tokio::fs::remove_file(path).await
}

async fn remove_dir_nofollow(path: &Path) -> io::Result<()> {
    let mut entries = tokio::fs::read_dir(path).await?;
    while let Some(entry) = entries.next_entry().await? {
        let child = entry.path();
        // Stable history lock anchors survive deletion, including child trees.
        // Unlinking an anchor while its lease is held permits a second writer.
        if child
            .file_name()
            .is_some_and(|name| name.to_string_lossy().ends_with(".jsonl.writer.lock"))
        {
            continue;
        }
        if fault::take_fail_remove(&child) {
            return Err(io::Error::other("injected remove failure"));
        }
        let meta = tokio::fs::symlink_metadata(&child).await?;
        if meta.file_type().is_symlink() {
            tokio::fs::remove_file(&child).await?;
        } else if meta.is_dir() {
            Box::pin(remove_dir_nofollow(&child)).await?;
        } else {
            tokio::fs::remove_file(&child).await?;
        }
    }
    match tokio::fs::remove_dir(path).await {
        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
        result => result,
    }
}

async fn remove_image_dir(path: &Path) -> io::Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.file_type().is_symlink() => tokio::fs::remove_file(path).await,
        Ok(meta) if meta.is_dir() => tokio::fs::remove_dir_all(path).await,
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "image storage is not a directory",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

// Direct writes are used only on the owned history IO lane. Standalone async
// persistence callers retain their existing Tokio implementation.
const HISTORY_SCRATCH_BYTES: usize = 8192;
pub fn history_writer_scratch_bytes() -> usize {
    HISTORY_SCRATCH_BYTES
}
pub(crate) type HistoryIoBudget =
    std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<protocol::ContentBudget>>>>;

pub(crate) struct HistoryScratch {
    // Field drop order is the actual buffer before its independent claim.
    buffer: std::sync::Mutex<Box<[u8; HISTORY_SCRATCH_BYTES]>>,
    content: std::sync::Mutex<Option<protocol::ContentReservation>>,
}

pub(crate) struct HistoryIoFunding {
    pub(crate) budget: HistoryIoBudget,
    scratches: std::sync::Mutex<Vec<std::sync::Weak<HistoryScratch>>>,
}
impl HistoryIoFunding {
    pub(crate) fn new(
        budget: Option<std::sync::Arc<protocol::ContentBudget>>,
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            budget: std::sync::Arc::new(std::sync::Mutex::new(budget)),
            scratches: std::sync::Mutex::new(Vec::new()),
        })
    }
    pub(crate) fn bind(&self, budget: &std::sync::Arc<protocol::ContentBudget>) -> ChatResult<()> {
        self.bind_from(budget, None)
    }
    pub(crate) fn bind_from(
        &self,
        budget: &std::sync::Arc<protocol::ContentBudget>,
        workspace: Option<&std::sync::Arc<protocol::ContentWorkspace>>,
    ) -> ChatResult<()> {
        if workspace.is_some_and(|workspace| !workspace.belongs_to(budget)) {
            return Err(ChatError::ContentBudgetExceeded);
        }
        // New/closing writers and concurrent binders coordinate at this same
        // slot. Every live real buffer is funded before publishing Some.
        let mut current = self
            .budget
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = &*current {
            return if std::sync::Arc::ptr_eq(existing, budget) {
                Ok(())
            } else {
                Err(ChatError::ContentBudgetExceeded)
            };
        }
        let scratches = self
            .scratches
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let count = scratches
            .iter()
            .filter(|scratch| scratch.strong_count() != 0)
            .count();
        let bytes = count
            .checked_mul(HISTORY_SCRATCH_BYTES)
            .ok_or(ChatError::ContentBudgetExceeded)?;
        let mut credit = match workspace {
            Some(workspace) if workspace.belongs_to(budget) => workspace.take(0, bytes),
            Some(_) => return Err(ChatError::ContentBudgetExceeded),
            None => budget.try_reserve(0, bytes),
        }
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
        for scratch in scratches.iter().filter_map(std::sync::Weak::upgrade) {
            let paid = credit
                .split(0, HISTORY_SCRATCH_BYTES)
                .map_err(|_| ChatError::ContentBudgetExceeded)?;
            *scratch
                .content
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(paid);
        }
        *current = Some(std::sync::Arc::clone(budget));
        Ok(())
    }
    fn scratch(&self) -> ChatResult<std::sync::Arc<HistoryScratch>> {
        let current = self
            .budget
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut scratches = self
            .scratches
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // All descriptors on this serial IO lane borrow the one actual block.
        // An old fd, a temp fd and the reopened fd never allocate independent
        // copies. Its last real File reference keeps the exact same claim.
        if let Some(scratch) = scratches.iter().find_map(std::sync::Weak::upgrade) {
            return Ok(scratch);
        }
        let content = current
            .as_ref()
            .map(|budget| {
                budget
                    .try_reserve(0, HISTORY_SCRATCH_BYTES)
                    .map_err(|_| ChatError::ContentBudgetExceeded)
            })
            .transpose()?;
        let scratch = std::sync::Arc::new(HistoryScratch {
            buffer: std::sync::Mutex::new(Box::new([0; HISTORY_SCRATCH_BYTES])),
            content: std::sync::Mutex::new(content),
        });
        scratches.clear();
        scratches.push(std::sync::Arc::downgrade(&scratch));
        Ok(scratch)
    }
}

thread_local! {
    static HISTORY_IO_LANE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static HISTORY_IO_BUDGET: std::cell::RefCell<Option<std::sync::Arc<HistoryIoFunding>>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn on_history_io_lane<T>(
    budget: std::sync::Arc<HistoryIoFunding>,
    work: impl FnOnce() -> T,
) -> T {
    struct Reset(bool, Option<std::sync::Arc<HistoryIoFunding>>);
    impl Drop for Reset {
        fn drop(&mut self) {
            HISTORY_IO_LANE.set(self.0);
            HISTORY_IO_BUDGET.with(|slot| *slot.borrow_mut() = self.1.take());
        }
    }
    let _reset = Reset(
        HISTORY_IO_LANE.replace(true),
        HISTORY_IO_BUDGET.with(|slot| slot.replace(Some(budget))),
    );
    work()
}

pub(crate) enum PrivateFile {
    Direct {
        file: std::fs::File,
        scratch: std::sync::Arc<HistoryScratch>,
        budget: std::sync::Arc<HistoryIoFunding>,
    },
    Async(tokio::fs::File),
}

impl PrivateFile {
    pub(crate) fn history_budget(&self) -> Option<std::sync::Arc<HistoryIoFunding>> {
        match self {
            Self::Direct { budget, .. } => Some(std::sync::Arc::clone(budget)),
            Self::Async(_) => None,
        }
    }
    pub(crate) fn prepare_history_append(&mut self, path: &Path) -> io::Result<()> {
        let Self::Direct { file, .. } = self else {
            return Err(io::Error::other(
                "history handoff requires its direct IO lane",
            ));
        };
        #[cfg(unix)]
        {
            use std::os::unix::{
                fs::{MetadataExt, OpenOptionsExt},
                io::AsRawFd,
            };
            // Validate by a read-only NOFOLLOW descriptor. Never reopen an
            // attacker-replaced path for writing during ownership handoff.
            let check = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            let expected = file.metadata()?;
            let observed = check.metadata()?;
            if !observed.is_file()
                || (expected.dev(), expected.ino()) != (observed.dev(), observed.ino())
            {
                return Err(io::Error::other(
                    "history path replaced during writer handoff",
                ));
            }
            let descriptor = file.as_raw_fd();
            let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
            if flags == -1
                || unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_APPEND) } == -1
            {
                return Err(io::Error::last_os_error());
            }
        }
        #[cfg(not(unix))]
        {
            // Preserve the existing platform behavior; Unix is the supported
            // persistence target and keeps the original descriptor above.
            *file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
        }
        Ok(())
    }
    pub(crate) async fn sync_data(&self) -> io::Result<()> {
        match self {
            Self::Direct { file, .. } => file.sync_data(),
            Self::Async(file) => file.sync_data().await,
        }
    }
    pub(crate) async fn metadata(&self) -> io::Result<std::fs::Metadata> {
        match self {
            Self::Direct { file, .. } => file.metadata(),
            Self::Async(file) => file.metadata().await,
        }
    }
}

impl AsyncWrite for PrivateFile {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        match &mut *self {
            Self::Direct { file, .. } => {
                assert!(
                    HISTORY_IO_LANE.get(),
                    "direct history IO requires its owned lane"
                );
                std::task::Poll::Ready(std::io::Write::write(file, bytes))
            }
            Self::Async(file) => std::pin::Pin::new(file).poll_write(cx, bytes),
        }
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        match &mut *self {
            Self::Direct { file, .. } => std::task::Poll::Ready(std::io::Write::flush(file)),
            Self::Async(file) => std::pin::Pin::new(file).poll_flush(cx),
        }
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

/// Create/truncate a session artifact at `0600` (Unix). Windows: platform ACL.
pub(crate) async fn open_private_create(path: &Path) -> ChatResult<PrivateFile> {
    if HISTORY_IO_LANE.get() {
        let budget = HISTORY_IO_BUDGET
            .with(|slot| slot.borrow().clone().expect("owned history IO budget slot"));
        let scratch = budget.scratch()?;
        let file = open_private_create_sync(path)?;
        return Ok(PrivateFile::Direct {
            file,
            scratch,
            budget,
        });
    }
    let mut opts = tokio::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    opts.mode(UNIX_FILE_MODE);
    let file = opts.open(path).await?;
    tighten_file_mode(path)?;
    Ok(PrivateFile::Async(file))
}

/// Append a session artifact, creating it at `0600` if needed (Unix).
pub(crate) async fn open_private_append(path: &Path) -> ChatResult<PrivateFile> {
    if HISTORY_IO_LANE.get() {
        let budget = HISTORY_IO_BUDGET
            .with(|slot| slot.borrow().clone().expect("owned history IO budget slot"));
        let scratch = budget.scratch()?;
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(UNIX_FILE_MODE);
        }
        let file = opts.open(path)?;
        tighten_file_mode(path)?;
        return Ok(PrivateFile::Direct {
            file,
            scratch,
            budget,
        });
    }
    let mut opts = tokio::fs::OpenOptions::new();
    opts.create(true).write(true).append(true);
    #[cfg(unix)]
    opts.mode(UNIX_FILE_MODE);
    let file = opts.open(path).await?;
    tighten_file_mode(path)?;
    Ok(PrivateFile::Async(file))
}

pub(crate) fn open_private_create_sync(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(UNIX_FILE_MODE);
    }
    let file = opts.open(path)?;
    tighten_file_mode(path)?;
    Ok(file)
}

pub(crate) fn open_private_create_new_sync(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(UNIX_FILE_MODE);
    }
    let file = opts.open(path)?;
    tighten_file_mode(path)?;
    Ok(file)
}

pub(crate) fn tighten_file_mode(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(UNIX_FILE_MODE);
        std::fs::set_permissions(path, perms)?;
    }
    let _ = path;
    Ok(())
}

fn tighten_dir_mode(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(path)?.permissions();
        perms.set_mode(UNIX_DIR_MODE);
        std::fs::set_permissions(path, perms)?;
    }
    let _ = path;
    Ok(())
}

pub(crate) async fn write_header<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    schema_version: u32,
) -> ChatResult<()> {
    let mut line = serde_json::to_vec(&SchemaHeader { schema_version })?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonlErrorKind {
    Json,
    Utf8,
}

impl JsonlErrorKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Utf8 => "utf8",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MalformedJsonlSkip {
    line: u64,
    bytes: usize,
    kind: JsonlErrorKind,
}

impl MalformedJsonlSkip {
    fn new(line: u64, bytes: usize, kind: JsonlErrorKind) -> Self {
        Self { line, bytes, kind }
    }

    fn warn(self) {
        tracing::warn!(
            line = self.line,
            bytes = self.bytes,
            kind = self.kind.as_str(),
            "skipping malformed JSONL line"
        );
    }
}

impl fmt::Display for MalformedJsonlSkip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "line={} bytes={} kind={}",
            self.line,
            self.bytes,
            self.kind.as_str()
        )
    }
}

fn line_content(buf: &[u8]) -> &[u8] {
    let mut content = buf;
    if let Some(stripped) = content.strip_suffix(b"\n") {
        content = stripped;
    }
    if let Some(stripped) = content.strip_suffix(b"\r") {
        content = stripped;
    }
    content
}

fn parse_schema_header(trimmed: &str) -> Option<u32> {
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let obj = value.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    let n = obj.get("schema_version")?.as_u64()?;
    u32::try_from(n).ok()
}

pub(crate) struct JsonlTranscript {
    pub version: u32,
    pub items: Vec<ConversationItem>,
    pub skipped_terminated_line: bool,
    /// Newline-terminated lines that failed to parse, including their delimiter.
    pub skipped_raw_lines: Vec<Vec<u8>>,
}

pub(crate) fn read_jsonl(path: &Path) -> ChatResult<(u32, Vec<ConversationItem>)> {
    let transcript = read_jsonl_transcript(path)?;
    Ok((transcript.version, transcript.items))
}

pub(crate) fn read_jsonl_transcript(path: &Path) -> ChatResult<JsonlTranscript> {
    let file = std::fs::File::open(path)?;
    let mut reader = std::io::BufReader::new(file);
    let mut items = Vec::new();
    let mut buf = Vec::new();
    let mut line = 0u64;
    let mut version = 1u32;
    let mut seen_nonempty = false;
    let mut skipped_terminated_line = false;
    let mut skipped_raw_lines = Vec::new();
    loop {
        buf.clear();
        // Bound the allocation before looking for a delimiter. The extra two
        // bytes allow a maximum-size record followed by CRLF.
        let mut limited = reader.by_ref().take((MAX_JSONL_LINE_BYTES + 2) as u64);
        let n = limited.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        line += 1;
        let has_newline = buf.ends_with(b"\n");
        let content = line_content(&buf);
        if content.len() > MAX_JSONL_LINE_BYTES {
            tracing::warn!(
                line,
                bytes = content.len(),
                kind = "oversized",
                "rejecting oversized JSONL line"
            );
            return Err(ChatError::OversizedJsonlLine {
                line,
                bytes: content.len(),
                max: MAX_JSONL_LINE_BYTES,
            });
        }
        let text = match std::str::from_utf8(content) {
            Ok(text) => text,
            Err(_) => {
                if has_newline {
                    skipped_terminated_line = true;
                    skipped_raw_lines.push(buf.clone());
                    MalformedJsonlSkip::new(line, n, JsonlErrorKind::Utf8).warn();
                }
                continue;
            }
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !seen_nonempty {
            seen_nonempty = true;
            if let Some(found) = parse_schema_header(trimmed) {
                unsupported_schema(found, JSONL_SCHEMA_VERSION)?;
                version = found;
                continue;
            }
        }
        match serde_json::from_str(trimmed) {
            Ok(item) => items.push(item),
            Err(_) => {
                if has_newline {
                    skipped_terminated_line = true;
                    skipped_raw_lines.push(buf.clone());
                    MalformedJsonlSkip::new(line, n, JsonlErrorKind::Json).warn();
                }
            }
        }
    }
    Ok(JsonlTranscript {
        version,
        items,
        skipped_terminated_line,
        skipped_raw_lines,
    })
}

pub(crate) fn apply_current_system(
    items: &mut Vec<ConversationItem>,
    current_system: String,
) -> bool {
    match items
        .iter_mut()
        .find(|item| matches!(item, ConversationItem::System(_)))
    {
        Some(slot) => {
            if let ConversationItem::System(existing) = slot {
                if existing.content == current_system {
                    return false;
                }
            }
            *slot = ConversationItem::system(current_system);
            true
        }
        None => {
            items.insert(0, ConversationItem::system(current_system));
            true
        }
    }
}

pub(crate) fn fill_missing_tool_results(items: &mut Vec<ConversationItem>) -> usize {
    let mut repairs = Vec::new();
    let mut index = 0;

    while index < items.len() {
        let ConversationItem::Assistant(assistant) = &items[index] else {
            index += 1;
            continue;
        };
        if assistant.tool_calls.is_empty() {
            index += 1;
            continue;
        }

        let call_ids: Vec<String> = assistant
            .tool_calls
            .iter()
            .map(|call| call.id.clone())
            .collect();
        let mut answered = std::collections::HashSet::new();
        let mut insert_at = index + 1;
        loop {
            match items.get(insert_at) {
                Some(
                    ConversationItem::Reasoning(_)
                    | ConversationItem::BackendToolCall(_)
                    | ConversationItem::SessionMeta(_)
                    | ConversationItem::Route(_)
                    | ConversationItem::SubagentNotice(_),
                ) => {
                    insert_at += 1;
                }
                Some(ConversationItem::ToolResult(result)) => {
                    answered.insert(result.tool_call_id.clone());
                    insert_at += 1;
                }
                _ => break,
            }
        }
        let synthesized: Vec<ConversationItem> = call_ids
            .into_iter()
            .filter(|id| !answered.contains(id))
            .map(|id| ConversationItem::tool_result(id, "interrupted"))
            .collect();
        if !synthesized.is_empty() {
            repairs.push((insert_at, synthesized));
        }
        index = insert_at;
    }

    let repaired = repairs.iter().map(|(_, items)| items.len()).sum();
    for (insert_at, synthesized) in repairs.into_iter().rev() {
        items.splice(insert_at..insert_at, synthesized);
    }
    repaired
}

// Count first so the original 16 MiB encoded-line error occurs before any
// file write. On the owned IO lane, serde then borrows the actual std fd:
// no independent heap JSON line or Tokio content buffer is constructed.
fn jsonl_item_bytes(item: &ConversationItem) -> ChatResult<usize> {
    struct Count(usize);
    impl io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .ok_or_else(|| io::Error::other("JSONL length overflow"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, item)?;
    if count.0 > MAX_JSONL_LINE_BYTES {
        return Err(ChatError::OversizedJsonlItem {
            bytes: count.0,
            max: MAX_JSONL_LINE_BYTES,
        });
    }
    Ok(count.0)
}

pub(crate) async fn write_file_header(writer: &mut PrivateFile, version: u32) -> ChatResult<()> {
    if let PrivateFile::Direct { file, .. } = writer {
        use io::Write;
        serde_json::to_writer(
            &mut *file,
            &SchemaHeader {
                schema_version: version,
            },
        )
        .map_err(stream_json_error)?;
        file.write_all(b"\n")?;
        file.flush()?;
        Ok(())
    } else {
        write_header(writer, version).await
    }
}

fn stream_json_error(error: serde_json::Error) -> ChatError {
    if error.is_io() {
        ChatError::Io(error.into())
    } else {
        ChatError::Json(error)
    }
}

pub(crate) async fn write_file_item(
    path: &Path,
    writer: &mut PrivateFile,
    item: &ConversationItem,
) -> ChatResult<()> {
    if let PrivateFile::Direct { file, scratch, .. } = writer {
        use io::Write;
        jsonl_item_bytes(item)?;
        // The actual fixed-layout heap block belongs to this File, including
        // after flush. No capacity/growth assumption or Drop write is needed.
        struct Stream<'a> {
            file: &'a mut std::fs::File,
            buffer: &'a mut [u8; HISTORY_SCRATCH_BYTES],
            len: usize,
            path: &'a Path,
        }
        impl Write for Stream<'_> {
            fn write(&mut self, mut bytes: &[u8]) -> io::Result<usize> {
                let original = bytes.len();
                while !bytes.is_empty() {
                    let n = bytes.len().min(self.buffer.len() - self.len);
                    self.buffer[self.len..self.len + n].copy_from_slice(&bytes[..n]);
                    self.len += n;
                    bytes = &bytes[n..];
                    if self.len == self.buffer.len() {
                        self.flush()?;
                    }
                }
                Ok(original)
            }
            fn flush(&mut self) -> io::Result<()> {
                if self.len != 0 {
                    fault::HISTORY_STREAM_WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if let Some(failure) = fault::take_stream_failure(self.path) {
                        match failure {
                            fault::StreamFailure::Partial | fault::StreamFailure::Panic => {
                                self.file.write_all(&self.buffer[..(self.len / 2).max(1)])?;
                                crate::lease::pause_if_armed_blocking(
                                    self.path,
                                    crate::lease::WriterPause::HistoryStreamWrite,
                                );
                                if matches!(failure, fault::StreamFailure::Panic) {
                                    panic!("injected history IO panic");
                                }
                                return Err(io::Error::other("injected stream partial write"));
                            }
                            fault::StreamFailure::Flush => {
                                self.file.write_all(&self.buffer[..self.len])?;
                                self.file.flush()?;
                                return Err(io::Error::other("injected stream flush failure"));
                            }
                        }
                    }
                    self.file.write_all(&self.buffer[..self.len])?;
                    crate::lease::pause_if_armed_blocking(
                        self.path,
                        crate::lease::WriterPause::HistoryStreamWrite,
                    );
                    self.len = 0;
                }
                self.file.flush()
            }
        }
        let mut buffer = scratch
            .buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut stream = Stream {
            file,
            buffer: &mut buffer,
            len: 0,
            path,
        };
        serde_json::to_writer(&mut stream, item).map_err(stream_json_error)?;
        stream.write_all(b"\n")?;
        stream.flush()?;
        // No Drop retry. The scratch allocation and claim remain on the real
        // File owner until its actual close, including errors/caller Drop.
        Ok(())
    } else {
        write_item(writer, item).await
    }
}

pub(crate) async fn write_file_short_item(
    writer: &mut PrivateFile,
    item: &ConversationItem,
) -> ChatResult<()> {
    if let PrivateFile::Direct { file, .. } = writer {
        use io::Write;
        struct Prefix<'a> {
            file: &'a mut std::fs::File,
            remaining: usize,
        }
        impl Write for Prefix<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let n = self.remaining.min(bytes.len());
                self.file.write_all(&bytes[..n])?;
                self.remaining -= n;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.file.flush()
            }
        }
        let bytes = jsonl_item_bytes(item)?;
        let mut prefix = Prefix {
            file,
            remaining: bytes.div_ceil(2).max(1),
        };
        serde_json::to_writer(&mut prefix, item).map_err(stream_json_error)?;
        prefix.flush()?;
    } else {
        let mut bytes = serialize_jsonl_item(item)?;
        bytes.push(b'\n');
        writer.write_all(&bytes[..(bytes.len() / 2).max(1)]).await?;
        writer.flush().await?;
    }
    Err(io::Error::other("injected short write").into())
}

pub(crate) async fn write_item<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    item: &ConversationItem,
) -> ChatResult<()> {
    let mut line = serialize_jsonl_item(item)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}

pub(crate) struct OwnedJsonlLine {
    pub(crate) line: Box<[u8]>,
    _content: protocol::ContentReservation,
}

pub(crate) fn serialize_jsonl_item_owned(
    item: &ConversationItem,
    workspace: &std::sync::Arc<protocol::ContentWorkspace>,
) -> ChatResult<OwnedJsonlLine> {
    let bytes = jsonl_item_bytes(item)?;
    // The original line limit excludes its newline; the actual allocation pays
    // that additional byte, before creating the Vec and before either await.
    let capacity = bytes
        .checked_add(1)
        .ok_or(ChatError::ContentBudgetExceeded)?;
    let content = workspace
        .take(0, capacity)
        .map_err(|_| ChatError::ContentBudgetExceeded)?;
    // A fixed-layout slice allocation has no Vec growth/capacity assumption.
    let mut allocation = Box::<[u8]>::new_uninit_slice(capacity);
    for byte in allocation.iter_mut() {
        byte.write(0);
    }
    // Every byte was initialized above; Cursor borrows the actual allocation.
    let mut line = unsafe { allocation.assume_init() };
    let mut cursor = io::Cursor::new(&mut *line);
    serde_json::to_writer(&mut cursor, item)?;
    io::Write::write_all(&mut cursor, b"\n")?;
    Ok(OwnedJsonlLine {
        line,
        _content: content,
    })
}

fn serialize_jsonl_item(item: &ConversationItem) -> ChatResult<Vec<u8>> {
    let line = serde_json::to_vec(item)?;
    if line.len() > MAX_JSONL_LINE_BYTES {
        return Err(ChatError::OversizedJsonlItem {
            bytes: line.len(),
            max: MAX_JSONL_LINE_BYTES,
        });
    }
    Ok(line)
}

pub fn validate_jsonl_items(items: &[ConversationItem]) -> ChatResult<()> {
    for item in items {
        jsonl_item_bytes(item)?;
    }
    Ok(())
}

pub(crate) async fn rewrite_jsonl(
    path: &Path,
    items: &[ConversationItem],
) -> ChatResult<PrivateFile> {
    rewrite_jsonl_keeping_raw(path, items, &[]).await
}

/// Atomic rewrite that appends unparsed newline-terminated lines after the items.
pub(crate) async fn rewrite_jsonl_keeping_raw(
    path: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
) -> ChatResult<PrivateFile> {
    write_jsonl_file_atomic_keeping_raw(path, items, raw_lines).await?;
    open_private_append(path).await
}

/// Upgrade a v1/v2 transcript by rewriting it with the new route under header 3.
/// An existing v3 file appends one JSON line. A failed upgrade leaves the old bytes.
pub async fn append_route_item(path: &Path, item: RouteItem) -> ChatResult<()> {
    let (version, mut items) = read_jsonl(path)?;
    let route = ConversationItem::Route(item);
    if version >= JSONL_SCHEMA_VERSION {
        let mut file = open_private_append(path).await?;
        write_item(&mut file, &route).await?;
        file.sync_data().await?;
        return Ok(());
    }
    items.push(route);
    write_jsonl_file_atomic(path, &items).await
}

/// Write JSONL via a sibling `.tmp` file then `rename`, so a crash cannot leave
/// a truncated destination. `write_jsonl_file` still truncates in place and is
/// only for brand-new tmp paths.
pub(crate) async fn write_jsonl_file_atomic(
    path: &Path,
    items: &[ConversationItem],
) -> ChatResult<()> {
    write_jsonl_file_atomic_keeping_raw(path, items, &[]).await
}

pub(crate) async fn write_jsonl_file_atomic_keeping_raw(
    path: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
) -> ChatResult<()> {
    write_jsonl_file_atomic_keeping_raw_if(path, items, raw_lines, None, None, None)
        .await
        .map(|_| ())
}

pub(crate) async fn write_jsonl_file_atomic_keeping_raw_if(
    path: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
    precondition: Option<&(dyn Fn() -> bool + Send + Sync)>,
    admit: Option<&(dyn Fn() -> bool + Send + Sync)>,
    commit: Option<crate::commands::WaitingCommit>,
) -> ChatResult<Option<PrivateFile>> {
    let tmp = {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".tmp");
        path.with_file_name(name)
    };
    let result = async {
        write_jsonl_file_keeping_raw(&tmp, items, raw_lines).await?;
        // A waiting-answer commit must not leave the question consumed if a
        // subsequent reopen fails. Open and fund the exact replacement inode
        // before admission and rename; the handle follows the atomic rename.
        let replacement = if admit.is_some() {
            if fault::take_fail_waiting_preopen(path) {
                return Err(ChatError::PersistenceFailed(
                    "injected waiting writer preparation failure".into(),
                ));
            }
            Some(open_private_append(&tmp).await?)
        } else {
            None
        };
        crate::lease::pause_if_armed(path, crate::lease::WriterPause::Rewrite).await;
        if precondition.is_some_and(|check| {
            !std::panic::catch_unwind(std::panic::AssertUnwindSafe(check)).unwrap_or(false)
        }) {
            return Err(ChatError::PreconditionRejected);
        }
        if precondition.is_some() {
            crate::lease::pause_if_armed(path, crate::lease::WriterPause::RewriteAfterPrecondition)
                .await;
        }
        if fault::take_fail_atomic_replace(path) {
            return Err(ChatError::PersistenceFailed(
                "injected atomic replace failure".into(),
            ));
        }
        if admit.is_some_and(|claim| {
            !std::panic::catch_unwind(std::panic::AssertUnwindSafe(claim)).unwrap_or(false)
        }) {
            return Err(ChatError::PreconditionRejected);
        }
        if admit.is_some() {
            crate::lease::pause_if_armed(path, crate::lease::WriterPause::RewriteAfterAdmission)
                .await;
        }
        if let Some(commit) = commit {
            let from = tmp.clone();
            let to = path.to_path_buf();
            tokio::task::spawn_blocking(move || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| commit(&from, &to)))
                    .unwrap_or_else(|_| {
                        Err(ChatError::PersistenceFailed("waiting commit failed".into()))
                    })
            })
            .await
            .map_err(|_| ChatError::PersistenceFailed("waiting commit task failed".into()))??;
        } else {
            tokio::fs::rename(&tmp, path).await?;
        }
        // Rename is the commit point. Mode/dir-sync failures must not look
        // like an uncommitted write: the destination already has the new bytes.
        let _ = tighten_file_mode(path);
        let _ = sync_parent_dir(path);
        Ok(replacement)
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

pub(crate) async fn write_jsonl_file(path: &Path, items: &[ConversationItem]) -> ChatResult<()> {
    write_jsonl_file_keeping_raw(path, items, &[]).await
}

pub(crate) async fn write_jsonl_file_keeping_raw(
    path: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
) -> ChatResult<()> {
    let mut file = open_private_create(path).await?;
    write_file_header(&mut file, jsonl_header_for_items(items)).await?;
    for item in items {
        write_file_item(path, &mut file, item).await?;
    }
    for line in raw_lines {
        file.write_all(line).await?;
        if !line.ends_with(b"\n") {
            file.write_all(b"\n").await?;
        }
    }
    file.flush().await?;
    crate::lease::pause_if_armed_blocking(path, crate::lease::WriterPause::HistoryTempFlush);
    file.sync_data().await?;
    tighten_file_mode(path)?;
    Ok(())
}

pub(crate) fn write_private_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut file = open_private_create_sync(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()?;
    tighten_file_mode(path)?;
    Ok(())
}

pub(crate) fn write_private_bytes_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    write_private_stream_atomic(path, |file| file.write_all(bytes))
}

pub(crate) fn write_private_stream_atomic(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<()> {
    use std::io::Write;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".atomic-{}.tmp", uuid::Uuid::now_v7()));
    let tmp = path.with_file_name(name);
    let result = (|| {
        let mut file = open_private_create_new_sync(&tmp)?;
        write(&mut file)?;
        file.flush()?;
        file.sync_all()?;
        tighten_file_mode(&tmp)?;
        if fault::take_fail_atomic_replace(path) {
            return Err(io::Error::other("injected atomic replace failure"));
        }
        std::fs::rename(&tmp, path)?;
        tighten_file_mode(path)?;
        sync_parent_dir(path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

pub(crate) fn copy_private_file(from: &Path, to: &Path) -> io::Result<()> {
    let bytes = std::fs::read(from)?;
    write_private_bytes(to, &bytes)
}

pub(crate) fn sync_parent_dir(path: &Path) -> io::Result<()> {
    if fault::take_fail_parent_sync(path) {
        return Err(io::Error::other("injected parent directory sync failure"));
    }
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let dir = std::fs::File::open(parent)?;
    dir.sync_all()
}

pub mod fault {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    static FAIL_REAPER_START: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    pub fn fail_next_history_reaper_start_for_test() {
        FAIL_REAPER_START.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub(crate) fn take_fail_history_reaper_start() -> bool {
        FAIL_REAPER_START.swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    #[derive(Clone, Copy)]
    pub(crate) enum StreamFailure {
        Partial,
        Flush,
        Panic,
    }
    static STREAM_FAILURE: Mutex<Vec<(PathBuf, StreamFailure)>> = Mutex::new(Vec::new());
    pub fn fail_stream_partial_write_for(path: PathBuf) {
        STREAM_FAILURE
            .lock()
            .expect("persist fault")
            .push((path, StreamFailure::Partial));
    }
    pub fn fail_stream_flush_for(path: PathBuf) {
        STREAM_FAILURE
            .lock()
            .expect("persist fault")
            .push((path, StreamFailure::Flush));
    }
    pub fn panic_stream_write_for(path: PathBuf) {
        STREAM_FAILURE
            .lock()
            .expect("persist fault")
            .push((path, StreamFailure::Panic));
    }
    pub(crate) fn take_stream_failure(path: &Path) -> Option<StreamFailure> {
        let mut failures = STREAM_FAILURE.lock().expect("persist fault");
        let index = failures
            .iter()
            .position(|(candidate, _)| candidate == path)?;
        Some(failures.remove(index).1)
    }

    pub(crate) static HISTORY_STREAM_WRITES: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    pub fn history_stream_write_calls_for_test() -> usize {
        HISTORY_STREAM_WRITES.load(std::sync::atomic::Ordering::Relaxed)
    }
    static FAIL_HISTORY_CLOSE: Mutex<Vec<(PathBuf, &'static str)>> = Mutex::new(Vec::new());
    pub fn fail_history_close_for(path: PathBuf) {
        fail_history_close_with_message_for(path, "injected history close sync failure");
    }
    pub fn fail_history_close_with_message_for(path: PathBuf, message: &'static str) {
        FAIL_HISTORY_CLOSE
            .lock()
            .expect("persist fault")
            .push((path, message));
    }
    pub(crate) fn take_fail_history_close(path: &Path) -> Option<&'static str> {
        let mut pending = FAIL_HISTORY_CLOSE.lock().expect("persist fault");
        let index = pending
            .iter()
            .position(|(candidate, _)| candidate == path)?;
        Some(pending.remove(index).1)
    }
    static FAIL_HISTORY_SYNC: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    static FAIL_ATOMIC_REPLACE: Mutex<Vec<(PathBuf, usize)>> = Mutex::new(Vec::new());
    static FAIL_ROUTE_SAVE: Mutex<Vec<(PathBuf, usize)>> = Mutex::new(Vec::new());
    static FAIL_REOPEN_AFTER_REWRITE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    static FAIL_WAITING_PREOPEN: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    static SHORT_APPEND: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    static FAIL_REMOVE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    static FAIL_PARENT_SYNC: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub fn fail_history_sync_for(path: PathBuf) {
        FAIL_HISTORY_SYNC.lock().expect("persist fault").push(path);
    }
    pub(crate) fn take_fail_history_sync(path: &Path) -> bool {
        let mut pending = FAIL_HISTORY_SYNC.lock().expect("persist fault");
        if let Some(index) = pending.iter().position(|candidate| candidate == path) {
            pending.remove(index);
            true
        } else {
            false
        }
    }
    pub fn fail_parent_sync_for(path: PathBuf) {
        FAIL_PARENT_SYNC.lock().expect("persist fault").push(path);
    }

    pub(crate) fn take_fail_parent_sync(path: &Path) -> bool {
        let mut pending = FAIL_PARENT_SYNC.lock().expect("persist fault");
        if let Some(index) = pending.iter().position(|candidate| candidate == path) {
            pending.remove(index);
            true
        } else {
            false
        }
    }

    pub fn fail_remove_for(path: PathBuf) {
        FAIL_REMOVE.lock().expect("persist fault").push(path);
    }

    pub fn take_fail_remove(path: &Path) -> bool {
        let mut pending = FAIL_REMOVE.lock().expect("persist fault");
        if let Some(index) = pending.iter().position(|candidate| candidate == path) {
            pending.remove(index);
            true
        } else {
            false
        }
    }

    pub fn fail_atomic_replace_for(path: PathBuf) {
        fail_atomic_replace_after(path, 0);
    }

    pub fn fail_waiting_preopen_for(path: PathBuf) {
        FAIL_WAITING_PREOPEN
            .lock()
            .expect("persist fault")
            .push(path);
    }

    pub(crate) fn take_fail_waiting_preopen(path: &Path) -> bool {
        let mut pending = FAIL_WAITING_PREOPEN.lock().expect("persist fault");
        if let Some(index) = pending.iter().position(|candidate| candidate == path) {
            pending.remove(index);
            true
        } else {
            false
        }
    }

    pub fn fail_reopen_after_rewrite_for(path: PathBuf) {
        FAIL_REOPEN_AFTER_REWRITE
            .lock()
            .expect("persist fault")
            .push(path);
    }

    pub fn take_fail_reopen_after_rewrite(path: &Path) -> bool {
        let mut pending = FAIL_REOPEN_AFTER_REWRITE.lock().expect("persist fault");
        if let Some(index) = pending.iter().position(|candidate| candidate == path) {
            pending.remove(index);
            true
        } else {
            false
        }
    }

    pub fn fail_atomic_replace_after(path: PathBuf, skip: usize) {
        FAIL_ATOMIC_REPLACE
            .lock()
            .expect("persist fault")
            .push((path, skip));
    }

    /// Fail a route save before any bytes are written, after `skip` successful attempts.
    pub fn fail_route_save_after(path: PathBuf, skip: usize) {
        FAIL_ROUTE_SAVE
            .lock()
            .expect("persist fault")
            .push((path, skip));
    }

    pub fn take_fail_route_save(path: &Path) -> bool {
        let mut pending = FAIL_ROUTE_SAVE.lock().expect("persist fault");
        if let Some(index) = pending.iter().position(|(candidate, _)| candidate == path) {
            if pending[index].1 == 0 {
                pending.remove(index);
                true
            } else {
                pending[index].1 -= 1;
                false
            }
        } else {
            false
        }
    }

    pub fn fail_short_append_for(path: PathBuf) {
        SHORT_APPEND.lock().expect("persist fault").push(path);
    }

    pub fn take_short_append(path: &Path) -> bool {
        let mut pending = SHORT_APPEND.lock().expect("persist fault");
        if let Some(index) = pending.iter().position(|candidate| candidate == path) {
            pending.remove(index);
            true
        } else {
            false
        }
    }

    pub fn take_fail_atomic_replace(path: &Path) -> bool {
        let mut pending = FAIL_ATOMIC_REPLACE.lock().expect("persist fault");
        if let Some(index) = pending.iter().position(|(candidate, _)| candidate == path) {
            if pending[index].1 == 0 {
                pending.remove(index);
                true
            } else {
                pending[index].1 -= 1;
                false
            }
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handle::ChatStateHandle;

    const SENTINEL: &str = "SECRET_PAYLOAD_SHOULD_NOT_APPEAR";

    fn parse_jsonl_line(raw: &[u8]) -> Result<Option<ConversationItem>, JsonlErrorKind> {
        let text = std::str::from_utf8(raw).map_err(|_| JsonlErrorKind::Utf8)?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        serde_json::from_str(trimmed)
            .map(Some)
            .map_err(|_| JsonlErrorKind::Json)
    }

    #[test]
    fn malformed_jsonl_log_fields_omit_payload() {
        let raw = format!(r#"{{"type":"{SENTINEL}"}}"#);
        let serde_err = serde_json::from_str::<ConversationItem>(&raw).unwrap_err();
        assert!(
            serde_err.to_string().contains(SENTINEL),
            "serde_json Display includes the variant; must not log %err"
        );

        let kind = parse_jsonl_line(raw.as_bytes()).unwrap_err();
        assert_eq!(kind, JsonlErrorKind::Json);
        let skip = MalformedJsonlSkip::new(2, raw.len(), kind);
        let rendered = skip.to_string();
        assert_eq!(rendered, format!("line=2 bytes={} kind=json", raw.len()));
        assert!(!rendered.contains(SENTINEL));

        let mut utf8_raw = SENTINEL.as_bytes().to_vec();
        utf8_raw.push(0xff);
        let kind = parse_jsonl_line(&utf8_raw).unwrap_err();
        assert_eq!(kind, JsonlErrorKind::Utf8);
        let skip = MalformedJsonlSkip::new(3, utf8_raw.len(), kind);
        assert_eq!(
            skip.to_string(),
            format!("line=3 bytes={} kind=utf8", utf8_raw.len())
        );
        assert!(!skip.to_string().contains(SENTINEL));
    }

    #[tokio::test]
    async fn new_session_starts_with_schema_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);
        let first = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_string();
        assert_eq!(first, r#"{"schema_version":2}"#);
    }

    #[tokio::test]
    async fn legacy_file_without_header_loads_as_version_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
        let assistant =
            serde_json::to_string(&ConversationItem::assistant("ok", Vec::new())).unwrap();
        std::fs::write(&path, format!("{user}\n{assistant}\n")).unwrap();

        let (version, items) = read_jsonl(&path).unwrap();
        assert_eq!(version, 1);
        assert_eq!(
            items,
            vec![
                ConversationItem::user("hi"),
                ConversationItem::assistant("ok", Vec::new()),
            ]
        );

        let path = dir.path().join("legacy.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let original = format!("{system}\n{user}\n{{\"type\":\"skip-me\"}}\n");
        std::fs::write(&path, &original).unwrap();
        let chat = crate::handle::ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn fill_missing_tool_results_skips_session_meta_between_assistant_and_result() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let assistant = serde_json::to_string(&ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ))
        .unwrap();
        let meta =
            serde_json::to_string(&ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some("Busy rename".into()),
                manual: true,
            }))
            .unwrap();
        let result = serde_json::to_string(&ConversationItem::tool_result("c1", "ok")).unwrap();
        let original = format!("{system}\n{assistant}\n{meta}\n{result}\n");
        std::fs::write(&path, &original).unwrap();

        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        let items = chat.items().await.unwrap();
        let interrupted = items
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    ConversationItem::ToolResult(tr) if tr.content == "interrupted"
                )
            })
            .count();
        assert_eq!(interrupted, 0);
        assert_eq!(items.len(), 4);
        match items.get(3) {
            Some(ConversationItem::ToolResult(tr)) => {
                assert_eq!(tr.tool_call_id, "c1");
                assert_eq!(tr.content, "ok");
            }
            other => panic!("{other:?}"),
        }
        chat.shutdown_history().await.unwrap();
        drop(chat);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn legacy_append_stays_headerless_until_first_atomic_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
        std::fs::write(&path, format!("{system}\n{user}\n")).unwrap();

        let chat = crate::handle::ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_assistant(protocol::AssistantItem {
            content: "ok".into(),
            tool_calls: vec![],
            created_at: None,
            display: None,
        })
        .await
        .unwrap();

        let after_append = std::fs::read_to_string(&path).unwrap();
        assert_eq!(after_append.lines().next().unwrap(), system.as_str());
        assert!(!after_append.starts_with(r#"{"schema_version""#));

        chat.replace_items(vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hi"),
            ConversationItem::assistant("ok", Vec::new()),
        ])
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let first = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_string();
        assert_eq!(first, r#"{"schema_version":2}"#);
    }

    #[tokio::test]
    async fn rewrite_preserves_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.replace_items(vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hi"),
        ])
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let first = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_string();
        assert_eq!(first, r#"{"schema_version":2}"#);

        let loaded = crate::handle::ChatStateHandle::load(path, "sys".into())
            .await
            .unwrap();
        let items = loaded.items().await.unwrap();
        assert_eq!(
            items,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hi"),
            ]
        );
    }

    #[tokio::test]
    async fn future_schema_is_rejected_without_rewriting_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let original = format!(
            "{{\"schema_version\":{}}}\n{{\"type\":\"user\",\"content\":\"hi\"}}\n",
            JSONL_SCHEMA_VERSION + 1
        );
        std::fs::write(&path, &original).unwrap();
        let error = crate::handle::ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(
            error.to_string().contains("UnsupportedSchema")
                || error.to_string().contains("unsupported")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn oversized_jsonl_line_is_rejected_before_decode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut line = "x".repeat(MAX_JSONL_LINE_BYTES + 1);
        line.push('\n');
        std::fs::write(&path, &line).unwrap();
        let error = crate::handle::ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(!error.to_string().contains("xxx"));
        assert_eq!(std::fs::read_to_string(&path).unwrap().len(), line.len());
    }

    #[test]
    fn oversized_final_jsonl_line_without_newline_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let line = "x".repeat(MAX_JSONL_LINE_BYTES + 1);
        std::fs::write(&path, &line).unwrap();

        let error = read_jsonl(&path).unwrap_err();
        assert!(matches!(
            error,
            ChatError::OversizedJsonlLine { line: 1, .. }
        ));
    }

    #[tokio::test]
    async fn oversized_item_is_rejected_without_writing_bytes() {
        let mut writer = Vec::new();
        let item = ConversationItem::user("x".repeat(MAX_JSONL_LINE_BYTES + 1));

        let error = write_item(&mut writer, &item).await.unwrap_err();
        assert!(matches!(error, ChatError::OversizedJsonlItem { .. }));
        assert!(writer.is_empty());
    }

    #[tokio::test]
    async fn rejecting_oversized_item_does_not_poison_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();

        let error = chat
            .push_user_message("x".repeat(MAX_JSONL_LINE_BYTES + 1))
            .await
            .unwrap_err();
        assert!(matches!(error, ChatError::OversizedJsonlItem { .. }));
        chat.push_user_message("still-usable".into()).await.unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let loaded = crate::handle::ChatStateHandle::load(path, "sys".into())
            .await
            .unwrap();
        let items = loaded.items().await.unwrap();
        assert!(
            items.iter().any(|item| matches!(
                item,
                ConversationItem::User(user) if user.content == "still-usable"
            )),
            "{items:?}"
        );
    }

    #[tokio::test]
    async fn schema_header_is_not_counted_as_item() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.record_usage(Some(protocol::TokenUsage {
            total_tokens: Some(1),
            completeness: protocol::UsageCompleteness::Complete,
            ..Default::default()
        }))
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let meta = crate::usage::read_meta(&crate::usage::meta_path_for(&path))
            .unwrap()
            .unwrap();
        assert_eq!(meta.jsonl_item_count, 1);
        let lines = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter(|line| !line.is_empty())
            .count();
        assert_eq!(lines, 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_artifacts_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        ensure_private_session_dir(&session_dir).unwrap();
        let dir_mode = std::fs::metadata(&session_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        let path = session_dir.join("s.jsonl");
        let chat = crate::handle::ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.record_usage(Some(protocol::TokenUsage {
            total_tokens: Some(1),
            completeness: protocol::UsageCompleteness::Complete,
            ..Default::default()
        }))
        .await
        .unwrap();
        chat.replace_items(vec![ConversationItem::system("sys")])
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let jsonl_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(jsonl_mode, 0o600);
        let meta_mode = std::fs::metadata(crate::usage::meta_path_for(&path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(meta_mode, 0o600);
    }

    #[tokio::test]
    async fn write_jsonl_file_atomic_keeps_original_on_replace_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl.rewind_history");
        write_jsonl_file(&path, &[ConversationItem::system("keep")])
            .await
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        fault::fail_atomic_replace_for(path.clone());
        let err = write_jsonl_file_atomic(&path, &[ConversationItem::system("new")])
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("injected atomic replace failure"),
            "{err}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(!dir.path().join("s.jsonl.rewind_history.tmp").exists());
    }

    #[tokio::test]
    async fn remove_session_artifacts_deletes_jsonl_and_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        std::fs::write(&path, "{\"schema_version\":2}\n").unwrap();
        std::fs::write(crate::usage::meta_path_for(&path), "{}").unwrap();
        std::fs::write(crate::rewind::rewind_points_path(&path), "[]").unwrap();
        std::fs::write(crate::rewind_txn::rewind_txn_path(&path), "{}").unwrap();
        std::fs::write(rewind_history_path(&path), "{\"schema_version\":2}\n").unwrap();
        let images = crate::images::image_dir_for(&path);
        std::fs::create_dir(&images).unwrap();
        std::fs::write(images.join("a.png"), b"png").unwrap();
        remove_session_artifacts(&path).await.unwrap();
        for leftover in session_artifact_paths(&path) {
            assert!(!leftover.exists(), "{}", leftover.display());
        }
        assert!(!images.exists());
        remove_session_artifacts(&path).await.unwrap();
    }

    #[test]
    fn read_jsonl_skips_malformed_line_and_keeps_good_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let user = serde_json::to_string(&ConversationItem::user("hi")).unwrap();
        std::fs::write(
            &path,
            format!("{system}\n{{\"type\":\"{SENTINEL}\"}}\n{user}\n"),
        )
        .unwrap();

        let (version, items) = read_jsonl(&path).unwrap();
        assert_eq!(version, 1);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], ConversationItem::system("sys"));
        assert_eq!(items[1], ConversationItem::user("hi"));
    }

    #[tokio::test]
    async fn push_user_message_writes_created_at() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_user_message("hi".into()).await.unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains(r#""created_at":"#), "{raw}");
        assert!(raw.contains('Z'), "{raw}");
    }

    #[test]
    fn old_user_json_without_created_at_still_loads() {
        let json = r#"{"type":"user","content":"hi"}"#;
        let item: ConversationItem = serde_json::from_str(json).unwrap();
        let ConversationItem::User(user) = item else {
            panic!()
        };
        assert_eq!(user.content, "hi");
        assert_eq!(user.created_at, None);
    }

    fn sample_route(thinking: Option<protocol::ThinkingLevel>) -> protocol::RouteItem {
        protocol::RouteItem {
            provider: "openai".into(),
            model: "gpt-5".into(),
            thinking,
        }
    }

    fn user_line(content: &str) -> String {
        serde_json::to_string(&ConversationItem::user(content)).unwrap()
    }

    #[test]
    fn route_schema_v1_bytes_without_route_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let user = user_line("hi");
        std::fs::write(
            &path,
            format!("{{\"schema_version\":1}}\n{system}\n{user}\n"),
        )
        .unwrap();

        let (version, items) = read_jsonl(&path).unwrap();
        assert_eq!(version, 1);
        assert_eq!(
            items,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hi"),
            ]
        );
    }

    #[test]
    fn route_schema_header_check_is_found_greater_than_supported() {
        assert!(matches!(
            unsupported_schema(3, 2),
            Err(ChatError::UnsupportedSchema {
                found: 3,
                supported: 2
            })
        ));
        assert!(matches!(
            unsupported_schema(4, 3),
            Err(ChatError::UnsupportedSchema {
                found: 4,
                supported: 3
            })
        ));
        assert!(unsupported_schema(3, 3).is_ok());
        assert!(unsupported_schema(2, 3).is_ok());
        assert!(unsupported_schema(2, 2).is_ok());
    }

    #[test]
    fn route_schema_v3_route_deserializes_and_is_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let route = serde_json::to_string(&ConversationItem::Route(sample_route(Some(
            protocol::ThinkingLevel::Xhigh,
        ))))
        .unwrap();
        let user = user_line("keep");
        std::fs::write(
            &path,
            format!("{{\"schema_version\":3}}\n{route}\n{user}\n"),
        )
        .unwrap();

        let (version, items) = read_jsonl(&path).unwrap();
        assert_eq!(version, 3);
        assert_eq!(
            items,
            vec![
                ConversationItem::Route(sample_route(Some(protocol::ThinkingLevel::Xhigh))),
                ConversationItem::user("keep"),
            ]
        );
    }

    #[test]
    fn route_schema_route_omits_thinking_when_none() {
        let item = ConversationItem::Route(sample_route(None));
        let line = serde_json::to_string(&item).unwrap();
        assert_eq!(
            line,
            r#"{"type":"route","provider":"openai","model":"gpt-5"}"#
        );
        let back: ConversationItem = serde_json::from_str(&line).unwrap();
        assert_eq!(back, item);

        let high = ConversationItem::Route(sample_route(Some(protocol::ThinkingLevel::High)));
        let encoded = serde_json::to_string(&high).unwrap();
        assert!(encoded.contains(r#""thinking":"high""#), "{encoded}");
        let xhigh = ConversationItem::Route(sample_route(Some(protocol::ThinkingLevel::Xhigh)));
        let encoded = serde_json::to_string(&xhigh).unwrap();
        assert!(encoded.contains(r#""thinking":"xhigh""#), "{encoded}");
    }

    #[test]
    fn route_schema_corrupt_route_line_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let user = user_line("keep");
        std::fs::write(
            &path,
            format!("{{\"schema_version\":3}}\n{{\"type\":\"route\"}}\n{user}\n"),
        )
        .unwrap();

        let (version, items) = read_jsonl(&path).unwrap();
        assert_eq!(version, 3);
        assert_eq!(items, vec![ConversationItem::user("keep")]);
    }

    #[tokio::test]
    async fn route_schema_v2_unchanged_until_append_route_item() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let user = user_line("keep-me");
        let original = format!("{{\"schema_version\":2}}\n{user}\n");
        std::fs::write(&path, &original).unwrap();

        let (version, items) = read_jsonl(&path).unwrap();
        assert_eq!(version, 2);
        assert_eq!(items, vec![ConversationItem::user("keep-me")]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        append_route_item(&path, sample_route(Some(protocol::ThinkingLevel::Low)))
            .await
            .unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines = text.lines().filter(|line| !line.is_empty());
        assert_eq!(lines.next().unwrap(), r#"{"schema_version":3}"#);
        let body: Vec<ConversationItem> = lines
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(body.iter().any(|item| matches!(
            item,
            ConversationItem::User(user) if user.content == "keep-me"
        )));
        assert!(body.iter().any(|item| matches!(
            item,
            ConversationItem::Route(route)
                if route.provider == "openai"
                    && route.model == "gpt-5"
                    && route.thinking == Some(protocol::ThinkingLevel::Low)
        )));
    }

    #[tokio::test]
    async fn route_schema_v3_appends_one_json_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let user = r#"{"type":"user","content":"keep","extra_ignored":1}"#;
        let original = format!("{{\"schema_version\":3}}\n{user}\n");
        std::fs::write(&path, &original).unwrap();

        append_route_item(&path, sample_route(None)).await.unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with(&original),
            "v3 append must not rewrite existing bytes: {text}"
        );
        let extra: Vec<&str> = text[original.len()..]
            .lines()
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(extra.len(), 1, "{text}");
        let item: ConversationItem = serde_json::from_str(extra[0]).unwrap();
        assert_eq!(item, ConversationItem::Route(sample_route(None)));
        assert!(text.contains("extra_ignored"), "{text}");
    }

    #[tokio::test]
    async fn route_schema_v3_short_write_latches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let user = user_line("keep");
        let original = format!("{{\"schema_version\":3}}\n{system}\n{user}\n");
        std::fs::write(&path, &original).unwrap();
        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        fault::fail_short_append_for(path.clone());

        let err = chat.append_route(sample_route(None)).await.unwrap_err();
        assert!(err.to_string().contains("injected short write"), "{err}");
        let after_short = std::fs::read(&path).unwrap();
        assert!(
            after_short.starts_with(original.as_bytes()),
            "short write must keep the existing bytes"
        );
        assert!(
            after_short.len() > original.len(),
            "short write must leave a partial line"
        );
        assert_ne!(
            after_short.last().copied(),
            Some(b'\n'),
            "partial line must not be a complete record"
        );

        let err = chat
            .append_route(sample_route(Some(protocol::ThinkingLevel::High)))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("chat state persistence failed"),
            "later appends must stay latched: {err}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            after_short,
            "a latched append must not glue onto the partial line"
        );
    }

    #[tokio::test]
    async fn route_schema_failed_upgrade_leaves_original_v2_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let user = user_line("keep");
        let original = format!("{{\"schema_version\":2}}\n{user}\n");
        std::fs::write(&path, &original).unwrap();
        fault::fail_atomic_replace_for(path.clone());

        let err = append_route_item(&path, sample_route(None))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("injected atomic replace failure"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!dir.path().join("s.jsonl.tmp").exists());
    }

    #[tokio::test]
    async fn route_schema_opening_route_free_file_does_not_bump_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let user = user_line("hi");
        let original = format!("{{\"schema_version\":2}}\n{system}\n{user}\n");
        std::fs::write(&path, &original).unwrap();

        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn route_schema_system_prompt_refresh_stays_header_two() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("old")).unwrap();
        let user = user_line("hi");
        std::fs::write(&path, format!("{system}\n{user}\n")).unwrap();

        let chat = ChatStateHandle::load(path.clone(), "new-sys".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().next().unwrap(), r#"{"schema_version":2}"#);
        assert!(text.contains("new-sys"), "{text}");
        assert!(!text.contains("\"type\":\"route\""), "{text}");
    }

    #[tokio::test]
    async fn route_schema_tool_result_repair_stays_header_two() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let assistant = serde_json::to_string(&ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ))
        .unwrap();
        std::fs::write(
            &path,
            format!("{{\"schema_version\":2}}\n{system}\n{assistant}\n"),
        )
        .unwrap();

        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().next().unwrap(), r#"{"schema_version":2}"#);
        assert!(text.contains("interrupted"), "{text}");
        assert!(!text.contains("\"type\":\"route\""), "{text}");
    }

    #[tokio::test]
    async fn route_schema_spawn_with_environment_stays_header_two() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let env = format!(
            "{}<os>macos</os>{}",
            protocol::ENVIRONMENT_CONTEXT_OPEN_TAG,
            protocol::ENVIRONMENT_CONTEXT_CLOSE_TAG
        );
        let chat = ChatStateHandle::spawn_with_environment(path.clone(), "sys".into(), Some(env))
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().next().unwrap(), r#"{"schema_version":2}"#);
        assert!(text.contains("\"type\":\"system\""), "{text}");
        assert!(text.contains("environment_context"), "{text}");
        assert!(!text.contains("\"type\":\"route\""), "{text}");
    }

    #[tokio::test]
    async fn route_schema_rewrite_with_route_writes_header_three() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
            .await
            .unwrap();
        chat.replace_items(vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hi"),
            ConversationItem::Route(sample_route(Some(protocol::ThinkingLevel::Medium))),
        ])
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().next().unwrap(), r#"{"schema_version":3}"#);
        let (version, items) = read_jsonl(&path).unwrap();
        assert_eq!(version, 3);
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::Route(route)
                if route.thinking == Some(protocol::ThinkingLevel::Medium)
        )));
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::User(user) if user.content == "hi"
        )));
    }

    #[tokio::test]
    async fn route_schema_v2_sidecar_restores_ledger_for_v3_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::Route(sample_route(None)),
            ConversationItem::user("hi"),
        ];
        let mut body = String::from("{\"schema_version\":3}\n");
        for item in &items {
            body.push_str(&serde_json::to_string(item).unwrap());
            body.push('\n');
        }
        std::fs::write(&path, &body).unwrap();

        let usage = crate::usage::TokenLedger {
            authoritative_total: Some(4_200),
            last_usage_completeness: protocol::UsageCompleteness::Complete,
            usage_anchor_item_count: items.len() as u64,
            ..Default::default()
        };
        crate::usage::write_meta_atomic(
            &crate::usage::meta_path_for(&path),
            &crate::usage::SessionMeta::new(1, items.len() as u64, usage),
        )
        .unwrap();

        let loaded = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        let ledger = loaded.usage_snapshot().await.unwrap();
        assert_eq!(ledger.authoritative_total, Some(4_200));
        loaded.shutdown_history().await.unwrap();
        drop(loaded);
        assert_eq!(
            std::fs::read_to_string(&path)
                .unwrap()
                .lines()
                .next()
                .unwrap(),
            r#"{"schema_version":3}"#
        );
    }

    #[tokio::test]
    async fn route_schema_route_between_tool_call_and_result_is_not_a_repair() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let assistant = serde_json::to_string(&ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ))
        .unwrap();
        let route = serde_json::to_string(&ConversationItem::Route(sample_route(None))).unwrap();
        let result = serde_json::to_string(&ConversationItem::tool_result("c1", "ok")).unwrap();
        let original =
            format!("{{\"schema_version\":3}}\n{system}\n{assistant}\n{route}\n{result}\n");
        std::fs::write(&path, &original).unwrap();

        let chat = ChatStateHandle::load(path.clone(), "sys".into())
            .await
            .unwrap();
        let items = chat.items().await.unwrap();
        assert!(
            !items.iter().any(|item| matches!(
                item,
                ConversationItem::ToolResult(result) if result.content == "interrupted"
            )),
            "{items:?}"
        );
        chat.shutdown_history().await.unwrap();
        drop(chat);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[tokio::test]
    async fn route_schema_refresh_with_route_keeps_header_three() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let system = serde_json::to_string(&ConversationItem::system("old")).unwrap();
        let route = serde_json::to_string(&ConversationItem::Route(sample_route(None))).unwrap();
        let user = user_line("hi");
        std::fs::write(
            &path,
            format!("{{\"schema_version\":3}}\n{system}\n{route}\n{user}\n"),
        )
        .unwrap();

        let chat = ChatStateHandle::load(path.clone(), "new-sys".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().next().unwrap(), r#"{"schema_version":3}"#);
        assert!(text.contains("new-sys"), "{text}");
        assert!(text.contains("\"type\":\"route\""), "{text}");
        let (version, items) = read_jsonl(&path).unwrap();
        assert_eq!(version, 3);
        assert!(items.iter().any(|item| matches!(
            item,
            ConversationItem::System(system) if system.content == "new-sys"
        )));
        assert!(items
            .iter()
            .any(|item| matches!(item, ConversationItem::Route(_))));
    }
}
