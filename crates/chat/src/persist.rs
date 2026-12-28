mod history_stage;
use std::fmt;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

use protocol::{ConversationItem, RouteItem};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::{ChatError, ChatResult};

/// Highest JSONL header this binary accepts. Agent messages, aborted turns, and V4 identity batches require this version.
pub const JSONL_SCHEMA_VERSION: u32 = 4;
/// Route rows require at least schema version 3.
pub(crate) const ROUTE_SCHEMA_VERSION: u32 = 3;
/// Header emitted by route-free spawn and rewrite. Older route-free files stay here.
pub(crate) const ROUTE_FREE_SCHEMA_VERSION: u32 = 2;
/// Usage sidecar. Independent of the transcript header.
pub(crate) const META_SCHEMA_VERSION: u32 = 2;
pub const MAX_JSONL_LINE_BYTES: usize = 16 * 1024 * 1024;
const UNIX_FILE_MODE: u32 = 0o600;
const UNIX_DIR_MODE: u32 = 0o700;

/// On-disk JSONL layout. Append never writes a schema header. Route-free
/// spawn and atomic rewrite emit `{"schema_version":2}`. A write whose items
/// contain a route emits `{"schema_version":3}`. V4 histories (V4 identity
/// batches with a leading `identity_watermark` row, `AgentMessage`, or
/// `TurnAborted`) emit `{"schema_version":4}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PersistenceFormat {
    LegacyV1,
    SchemaV2,
    SchemaV3,
    SchemaV4,
}

impl PersistenceFormat {
    pub(crate) fn from_schema_version(version: u32) -> Self {
        if version <= 1 {
            Self::LegacyV1
        } else if version == ROUTE_FREE_SCHEMA_VERSION {
            Self::SchemaV2
        } else if version == ROUTE_SCHEMA_VERSION {
            Self::SchemaV3
        } else {
            Self::SchemaV4
        }
    }
}

pub(crate) fn requires_v4(item: &ConversationItem) -> bool {
    matches!(
        item,
        ConversationItem::AgentMessage(_) | ConversationItem::TurnAborted(_)
    )
}

pub(crate) fn effective_header_version(
    items: &[ConversationItem],
    version_floor: u32,
    has_v4_metadata: bool,
) -> u32 {
    let has_v4_items = items.iter().any(requires_v4);
    if has_v4_metadata || has_v4_items {
        JSONL_SCHEMA_VERSION
    } else if version_floor >= ROUTE_SCHEMA_VERSION
        || items
            .iter()
            .any(|item| matches!(item, ConversationItem::Route(_)))
    {
        ROUTE_SCHEMA_VERSION
    } else {
        ROUTE_FREE_SCHEMA_VERSION
    }
}

pub(crate) fn jsonl_header_for_items(items: &[ConversationItem]) -> u32 {
    effective_header_version(items, 0, false)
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

pub(crate) fn recover_history_stage(path: &Path) -> io::Result<()> {
    history_stage::Stage::recover(path)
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

pub(crate) fn load_rewind_history_transcript(
    session: &Path,
) -> ChatResult<Option<JsonlTranscript>> {
    match read_jsonl_transcript(&rewind_history_path(session)) {
        Ok(transcript) => Ok(Some(transcript)),
        Err(ChatError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            tracing::warn!(error = %error, "failed to load rewind history sidecar");
            Err(error)
        }
    }
}

/// JSONL plus usage / rewind / changes sidecars that belong to one session file.
///
/// The history writer anchor (`*.writer.lock`) and changes lock anchor
/// (`*.changes.json.lock`) are not included. Deleting a live anchor and creating
/// another file would let a second process lock a new inode.
pub fn session_artifact_paths(session_path: &Path) -> [PathBuf; 10] {
    [
        crate::session_transactions::identity_path(session_path),
        crate::session_transactions::fork_identity_path(session_path),
        crate::usage::meta_path_for(session_path),
        crate::rewind::rewind_points_path(session_path),
        crate::rewind_txn::rewind_txn_path(session_path),
        rewind_history_path(session_path),
        crate::changes::changes_path_for(session_path),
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
    recover_history_stage(session_path)?;
    let child_dir = subagent_dir_for(session_path);
    let image_dir = crate::images::image_dir_for(session_path);
    #[cfg(unix)]
    let mut observation = DeleteImageObservation {
        image_dir: &image_dir,
        child_tree: child_dir.as_deref(),
        completed: false,
    };
    let result = remove_artifacts(session_path, &image_dir, child_dir.as_deref()).await;
    #[cfg(unix)]
    {
        observation.completed = true;
    }
    result
}

#[cfg(unix)]
static CANCELLED_DELETES: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
struct DeleteImageObservation<'a> {
    image_dir: &'a Path,
    child_tree: Option<&'a Path>,
    completed: bool,
}

#[cfg(unix)]
impl Drop for DeleteImageObservation<'_> {
    fn drop(&mut self) {
        if !self.completed {
            CANCELLED_DELETES.fetch_add(1, Ordering::SeqCst);
        }
        // A failed or cancelled delete may have already unlinked an image.
        crate::images::settle_deleted_images(Some(self.image_dir), self.child_tree);
    }
}

async fn remove_artifacts(
    session_path: &Path,
    image_dir: &Path,
    child_dir: Option<&Path>,
) -> io::Result<()> {
    if let Some(child_dir) = child_dir {
        remove_subagent_tree(child_dir).await?;
    }
    tools::remove_task_sidecar_dir(session_path)?;
    remove_changes_temps(session_path).await?;
    if let (Some(dir), Some(file)) = (
        session_path.parent(),
        session_path.file_name().and_then(|n| n.to_str()),
    ) {
        let prefix = format!("{file}.torn-");
        remove_matching_files_in_dir(dir, |name| {
            name.strip_prefix(&prefix)
                .is_some_and(|id| uuid::Uuid::try_parse(id).is_ok())
        })
        .await?;
    }
    for path in session_artifact_paths(session_path) {
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    remove_image_dir(image_dir).await?;
    let pending_path = crate::images::pending_images_path(session_path);
    match tokio::fs::remove_file(&pending_path).await {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    remove_pending_image_temps(&pending_path).await?;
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
        Ok(meta) if meta.is_dir() => remove_dir_nofollow(path, None).await,
        Ok(_) => tokio::fs::remove_file(path).await,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

async fn remove_matching_files_in_dir(
    dir: &Path,
    matches: impl Fn(&str) -> bool,
) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if matches(&name) {
            match tokio::fs::remove_file(entry.path()).await {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

async fn remove_changes_temps(session_path: &Path) -> io::Result<()> {
    let Some(dir) = session_path.parent() else {
        return Ok(());
    };
    let prefix = crate::changes::changes_temp_prefix(session_path);
    remove_matching_files_in_dir(dir, |name| {
        name.starts_with(&prefix) && name.ends_with(".tmp")
    })
    .await
}

async fn remove_pending_image_temps(pending_path: &Path) -> io::Result<()> {
    let Some(dir) = pending_path.parent() else {
        return Ok(());
    };
    let Some(file_name) = pending_path.file_name() else {
        return Ok(());
    };
    if file_name.is_empty() {
        return Ok(());
    }
    let prefix = format!("{}.tmp.", file_name.to_string_lossy());
    remove_matching_files_in_dir(dir, |name| name.starts_with(&prefix)).await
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
    if take_fail_remove(path) {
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
        return DeleteMutation::File
            .remove(path, Some(ImageUnlinkScope::DescendantTree(0)))
            .await;
    }
    if meta.is_dir() {
        return remove_dir_nofollow(path, Some(0)).await;
    }
    DeleteMutation::File
        .remove(path, Some(ImageUnlinkScope::DescendantTree(0)))
        .await
}

async fn remove_dir_nofollow(path: &Path, descendant_depth: Option<usize>) -> io::Result<()> {
    let mut entries = tokio::fs::read_dir(path).await?;
    while let Some(entry) = entries.next_entry().await? {
        let child = entry.path();
        // Stable lock anchors survive deletion, including child trees.
        // Unlinking an anchor while its lease/flock is held permits a second writer.
        if child.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name.ends_with(".jsonl.writer.lock") || name.ends_with(".jsonl.changes.json.lock")
        }) {
            continue;
        }
        if take_fail_remove(&child) {
            return Err(io::Error::other("injected remove failure"));
        }
        let meta = tokio::fs::symlink_metadata(&child).await?;
        let child_depth = descendant_depth.map(|depth| depth + 1);
        if meta.is_dir() {
            Box::pin(remove_dir_nofollow(&child, child_depth)).await?;
        } else {
            DeleteMutation::File
                .remove(&child, child_depth.map(ImageUnlinkScope::DescendantTree))
                .await?;
        }
    }
    match DeleteMutation::Directory
        .remove(path, descendant_depth.map(ImageUnlinkScope::DescendantTree))
        .await
    {
        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
        result => result,
    }
}

async fn remove_image_dir(path: &Path) -> io::Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) if meta.file_type().is_symlink() => {
            DeleteMutation::File
                .remove(path, Some(ImageUnlinkScope::ImageDir))
                .await
        }
        Ok(meta) if meta.is_dir() => {
            DeleteMutation::DirectoryTree
                .remove(path, Some(ImageUnlinkScope::ImageDir))
                .await
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "image storage is not a directory",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy)]
enum ImageUnlinkScope {
    ImageDir,
    // The number of ancestors between the mutation and the already authorized
    // descendant tree. Carry the offset, not a second allocated pathname.
    DescendantTree(usize),
}

enum DeleteMutation {
    File,
    Directory,
    DirectoryTree,
}

impl DeleteMutation {
    async fn remove(self, path: &Path, scope: Option<ImageUnlinkScope>) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(scope) = scope {
            return observe_image_unlink(path, scope, move |path| match self {
                Self::File => std::fs::remove_file(path),
                Self::Directory => std::fs::remove_dir(path),
                Self::DirectoryTree => std::fs::remove_dir_all(path),
            })
            .await;
        }
        #[cfg(not(unix))]
        if let Some(ImageUnlinkScope::DescendantTree(depth)) = scope {
            let _ = depth;
        }
        match self {
            Self::File => tokio::fs::remove_file(path).await,
            Self::Directory => tokio::fs::remove_dir(path).await,
            Self::DirectoryTree => tokio::fs::remove_dir_all(path).await,
        }
    }
}

#[cfg(unix)]
async fn observe_image_unlink(
    path: &Path,
    scope: ImageUnlinkScope,
    remove: impl FnOnce(&Path) -> io::Result<()> + Send + 'static,
) -> io::Result<()> {
    let path = path.to_owned();
    let generation = CANCELLED_DELETES.load(Ordering::SeqCst);
    // Just as with tokio::fs, only a filesystem operation that was already
    // submitted can outlive its waiter. When cancellation overlaps this
    // operation, the worker observes links after the filesystem action.
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        crate::lease::pause_if_armed_blocking(&path, crate::lease::WriterPause::ImageUnlink);
        let result = {
            let _completion = ImageUnlinkCompletion {
                path: &path,
                scope,
                generation,
            };
            remove(&path)
        };
        #[cfg(test)]
        crate::lease::pause_if_armed_blocking(
            &path,
            crate::lease::WriterPause::ImageUnlinkComplete,
        );
        result
    })
    .await
    .map_err(|_| io::Error::other("background task failed"))?
}

#[cfg(unix)]
struct ImageUnlinkCompletion<'a> {
    path: &'a Path,
    scope: ImageUnlinkScope,
    generation: u64,
}

#[cfg(unix)]
impl Drop for ImageUnlinkCompletion<'_> {
    fn drop(&mut self) {
        // If no cancellation was seen yet, a later cancellation's waiter can
        // already observe this completed syscall. Ordinary deletion scans once.
        if CANCELLED_DELETES.load(Ordering::SeqCst) == self.generation {
            return;
        }
        match self.scope {
            ImageUnlinkScope::ImageDir => {
                crate::images::settle_deleted_images(Some(self.path), None)
            }
            ImageUnlinkScope::DescendantTree(depth) => {
                crate::images::settle_deleted_images(None, self.path.ancestors().nth(depth));
            }
        }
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
        raw_tail: Option<RawTailSpan>,
        tail_reader: Option<std::fs::File>,
    },
    Async(tokio::fs::File),
}

impl PrivateFile {
    pub(crate) fn raw_tail(&self) -> Option<RawTailSpan> {
        match self {
            Self::Direct { raw_tail, .. } => *raw_tail,
            Self::Async(_) => None,
        }
    }

    #[cfg(any(unix, windows))]
    fn verify_history_link(file: &std::fs::File, path: &Path) -> io::Result<()> {
        crate::client_content::verify_file_link(file, path).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("session history path missing or replaced: {err}"),
            )
        })
    }

    /// Check the name against the live writer, even when there is no torn tail.
    pub(crate) fn verify_history_path(&self, path: &Path) -> io::Result<()> {
        #[cfg(any(unix, windows))]
        if let Self::Direct { file, .. } = self {
            Self::verify_history_link(file, path)?;
        }
        Ok(())
    }

    /// Keep a descriptor to the original inode until the actual publish
    /// callback. A clean JSONL tail has no HistoryPublishGuard of its own.
    pub(crate) fn guard_history_commit(
        &self,
        commit: Option<crate::commands::HistoryCommit>,
    ) -> io::Result<Option<crate::commands::HistoryCommit>> {
        #[cfg(any(unix, windows))]
        if let Self::Direct { file, .. } = self {
            let source = file.try_clone()?;
            return Ok(Some(Box::new(move |from, to| {
                Self::verify_history_link(&source, to)?;
                drop(source);
                match commit {
                    Some(commit) => commit(from, to),
                    None => Ok(std::fs::rename(from, to)?),
                }
            })));
        }
        Ok(commit)
    }

    fn refresh_tail_boundary(&mut self, path: &Path, separator: &mut bool) -> io::Result<()> {
        #[cfg(unix)]
        if let Self::Direct {
            tail_reader: Some(file),
            raw_tail: Some(span),
            ..
        } = self
        {
            use std::os::unix::fs::FileExt;
            if span.sealed {
                return Ok(());
            }
            let meta = file.metadata()?;
            span.verify(&meta)?;
            span.verify(&std::fs::symlink_metadata(path)?)?;
            let end = span.end()?;
            if meta.len() > end {
                let mut first = [0u8];
                file.read_exact_at(&mut first, end)?;
                let mut last = [0u8];
                file.read_exact_at(&mut last, meta.len() - 1)?;
                *separator = last != *b"\n";
                let crlf = first == *b"\r" && end + 1 < meta.len() && {
                    file.read_exact_at(&mut first, end + 1)?;
                    first == *b"\n"
                };
                if crlf || first == *b"\n" {
                    span.sealed = true;
                    span.crlf = crlf;
                } else if let Self::Direct {
                    raw_tail,
                    tail_reader,
                    ..
                } = self
                {
                    // The old incomplete row was continued in place.
                    *raw_tail = None;
                    *tail_reader = None;
                }
            }
        }
        #[cfg(not(unix))]
        let _ = (path, separator);
        Ok(())
    }
    pub(crate) fn mark_raw_tail_sealed(&mut self) {
        if let Self::Direct {
            raw_tail: Some(span),
            ..
        } = self
        {
            span.sealed = true;
        }
    }

    fn direct_file(&self) -> io::Result<&std::fs::File> {
        match self {
            Self::Direct { file, .. } => Ok(file),
            Self::Async(_) => Err(io::Error::other("raw history requires its direct IO lane")),
        }
    }

    pub(crate) fn verify_raw_tail(&self, path: &Path, tail: Option<RawTailSpan>) -> io::Result<()> {
        let Some(tail) = tail else { return Ok(()) };
        let file = self.direct_file()?;
        let described = file.metadata()?;
        let named = std::fs::symlink_metadata(path)?;
        tail.verify(&described)?;
        tail.verify(&named)?;
        let Self::Direct {
            tail_reader: Some(reader),
            ..
        } = self
        else {
            return Err(io::Error::other("missing raw history read descriptor"));
        };
        tail.verify(&reader.metadata()?)?;
        tail.verify_delimiter(reader, &described)?;
        Ok(())
    }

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
            raw_tail: None,
            tail_reader: None,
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
    open_private_append_with_tail(path, None).await
}

pub(crate) async fn open_private_append_with_tail(
    path: &Path,
    tail: Option<RawTailSpan>,
) -> ChatResult<PrivateFile> {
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
            if tail.is_some() {
                opts.create(false)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
        }
        let file = opts.open(path)?;
        let tail_reader = if tail.is_some() {
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            Some(options.open(path)?)
        } else {
            None
        };
        let writer = PrivateFile::Direct {
            file,
            tail_reader,
            scratch,
            budget,
            raw_tail: tail,
        };
        writer.verify_raw_tail(path, tail)?;
        tighten_file_mode(path)?;
        return Ok(writer);
    }
    if tail.is_some() {
        return Err(io::Error::other("raw history requires its direct IO lane").into());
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

#[derive(Clone, Copy)]
pub(crate) struct RawTailSpan {
    start: u64,
    len: u64,
    sealed: bool,
    crlf: bool,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    digest: [u8; 32],
}

impl RawTailSpan {
    fn from_parse(file: &std::fs::File, start: u64, bytes: &[u8]) -> io::Result<Option<Self>> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = file.metadata()?;
            let span = Self {
                start,
                len: bytes.len() as u64,
                sealed: false,
                crlf: false,
                device: meta.dev(),
                inode: meta.ino(),
                digest: Sha256::digest(bytes).into(),
            };
            span.verify(&meta)?;
            Ok(Some(span))
        }
        #[cfg(not(unix))]
        {
            let _ = (file, start, bytes);
            Ok(None)
        }
    }

    fn end(self) -> io::Result<u64> {
        self.start
            .checked_add(self.len)
            .ok_or_else(|| io::Error::other("invalid raw history range"))
    }

    fn verify(self, meta: &std::fs::Metadata) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.is_file()
                && (meta.dev(), meta.ino()) == (self.device, self.inode)
                && meta.len() >= self.end()?
            {
                return Ok(());
            }
        }
        #[cfg(not(unix))]
        let _ = meta;
        Err(io::Error::other(
            "raw history range or file identity changed",
        ))
    }

    fn verify_delimiter(self, file: &std::fs::File, meta: &std::fs::Metadata) -> io::Result<()> {
        if !self.sealed && meta.len() == self.end()? {
            return Ok(());
        }
        #[cfg(unix)]
        if self.sealed {
            use std::os::unix::fs::FileExt;
            let mut delimiter = [0];
            file.read_exact_at(&mut delimiter, self.end()?)?;
            if self.crlf {
                if delimiter != *b"\r" {
                    return Err(io::Error::other("raw history line delimiter changed"));
                }
                file.read_exact_at(&mut delimiter, self.end()? + 1)?;
            }
            if delimiter == *b"\n" {
                return Ok(());
            }
        }
        #[cfg(not(unix))]
        let _ = file;
        Err(io::Error::other("raw history line delimiter changed"))
    }

    fn stream(
        self,
        source: &PrivateFile,
        write: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        #[cfg(unix)]
        {
            let PrivateFile::Direct {
                tail_reader: Some(file),
                scratch,
                ..
            } = source
            else {
                return Err(io::Error::other("raw history requires its direct IO lane"));
            };
            self.stream_reader(file, scratch, write)
        }
        #[cfg(not(unix))]
        {
            let _ = (source, write);
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    #[cfg(unix)]
    fn stream_reader(
        self,
        file: &std::fs::File,
        scratch: &HistoryScratch,
        write: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut buffer = scratch
            .buffer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.stream_verified(file, &mut **buffer, write)
    }

    #[cfg(unix)]
    fn stream_verified(
        self,
        file: &std::fs::File,
        buffer: &mut [u8],
        mut write: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        use std::os::unix::fs::FileExt;
        let meta = file.metadata()?;
        self.verify(&meta)?;
        self.verify_delimiter(file, &meta)?;
        let mut digest = Sha256::new();
        let end = self.end()?;
        let mut offset = self.start;
        while offset < end {
            let count = (end - offset).min(buffer.len() as u64) as usize;
            let part = &mut buffer[..count];
            file.read_exact_at(part, offset)?;
            if part.contains(&b'\n') {
                return Err(io::Error::other("raw history line boundary changed"));
            }
            digest.update(&*part);
            write(part)?;
            offset += count as u64;
        }
        let observed: [u8; 32] = digest.finalize().into();
        if observed != self.digest {
            return Err(io::Error::other("raw history content changed"));
        }
        Ok(())
    }

    fn copy(self, source: &PrivateFile, output: &mut PrivateFile) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::io::{Seek, Write};
            use std::os::unix::fs::MetadataExt;
            let PrivateFile::Direct { file, .. } = output else {
                return Err(io::Error::other("raw history requires its direct IO lane"));
            };
            let meta = file.metadata()?;
            let source_meta = source.direct_file()?.metadata()?;
            if (meta.dev(), meta.ino()) == (source_meta.dev(), source_meta.ino()) {
                return Err(io::Error::other("raw history destination aliases source"));
            }
            let start = file.stream_position()?;
            self.stream(source, |bytes| file.write_all(bytes))?;
            file.write_all(if self.crlf { b"\r\n" } else { b"\n" })?;
            Ok(Self {
                start,
                device: meta.dev(),
                inode: meta.ino(),
                sealed: true,
                ..self
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (source, output);
            Err(io::Error::other(
                "raw history is unavailable on this platform",
            ))
        }
    }
}

struct HistoryPublishGuard {
    stage: history_stage::Stage,
    reader: std::fs::File,
    scratch: std::sync::Arc<HistoryScratch>,
    span: RawTailSpan,
    source_len: u64,
}

impl HistoryPublishGuard {
    fn new(
        stage: &history_stage::Stage,
        source: &PrivateFile,
        span: RawTailSpan,
        source_len: u64,
    ) -> io::Result<Self> {
        let PrivateFile::Direct {
            tail_reader: Some(reader),
            scratch,
            ..
        } = source
        else {
            return Err(io::Error::other("missing history source for publication"));
        };
        Ok(Self {
            stage: stage.publication_guard()?,
            reader: reader.try_clone()?,
            scratch: scratch.clone(),
            span,
            source_len,
        })
    }
    fn verify(&self, path: &Path) -> ChatResult<()> {
        #[cfg(unix)]
        {
            let meta = self.reader.metadata()?;
            self.span.verify(&std::fs::symlink_metadata(path)?)?;
            if meta.len() != self.source_len {
                return Err(ChatError::ConcurrentMutation);
            }
            self.span
                .stream_reader(&self.reader, &self.scratch, |_| Ok(()))?;
            self.stage.verify()?;
            Ok(())
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Err(io::Error::from(io::ErrorKind::Unsupported).into())
        }
    }
}

pub(crate) fn verify_first_raw_append(
    path: &Path,
    writer: &mut PrivateFile,
    separator: &mut bool,
) -> io::Result<()> {
    writer.verify_history_path(path)?;
    writer.refresh_tail_boundary(path, separator)?;
    if let Some(raw) = writer.raw_tail().filter(|raw| !raw.sealed) {
        writer.verify_raw_tail(path, Some(raw))?;
        raw.stream(writer, |_| Ok(()))?;
    }
    Ok(())
}

pub(crate) struct JsonlTranscript {
    pub malformed_tail: Option<RawTailSpan>,
    pub version: u32,
    pub items: Vec<ConversationItem>,
    pub watermark: Option<crate::IdentityWatermark>,
    pub tool_batches: Vec<Option<crate::ToolBatchRecord>>,
    pub tool_result_bindings: Vec<Option<crate::ToolResultBinding>>,
    ends_without_newline: bool,
    pub separate_next_record: bool,
    pub skipped_terminated_line: bool,
    pub(crate) has_malformed_rows: bool,
    /// Newline-terminated lines that failed to parse, including their delimiter.
    pub skipped_raw_lines: Vec<Vec<u8>>,
}

#[derive(Serialize)]
struct WatermarkLine<'a> {
    #[serde(rename = "type")]
    ty: &'static str,
    version: u32,
    namespace: &'a str,
    history_epoch: u64,
    next_sequence: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WatermarkLineOwned {
    #[serde(rename = "type")]
    ty: String,
    version: u32,
    namespace: String,
    history_epoch: u64,
    next_sequence: u64,
}

#[derive(Serialize)]
struct ToolBatchLine<'a> {
    #[serde(rename = "type")]
    ty: &'static str,
    version: u32,
    batch_id: &'a str,
    turn_id: &'a str,
    executor_id: &'a str,
    history_epoch: u64,
    mode: crate::ToolBatchMode,
    assistant_count: usize,
    entries: &'a [crate::ToolBatchCallEntry],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolBatchLineOwned {
    #[serde(rename = "type")]
    ty: String,
    version: u32,
    batch_id: String,
    turn_id: String,
    executor_id: String,
    history_epoch: u64,
    mode: crate::ToolBatchMode,
    assistant_count: usize,
    entries: Vec<crate::ToolBatchCallEntry>,
}

pub(crate) struct V4WriteView<'a> {
    pub(crate) version_floor: u32,
    pub(crate) watermark: Option<&'a crate::IdentityWatermark>,
    pub(crate) tool_batches: &'a [Option<crate::ToolBatchRecord>],
    pub(crate) tool_result_bindings: &'a [Option<crate::ToolResultBinding>],
}

impl<'a> V4WriteView<'a> {
    pub(crate) fn effective_version(&self, items: &[ConversationItem]) -> u32 {
        let has_v4_metadata = self.watermark.is_some()
            || self.tool_batches.iter().any(Option::is_some)
            || self.tool_result_bindings.iter().any(Option::is_some);
        effective_header_version(items, self.version_floor, has_v4_metadata)
    }
}

pub(crate) fn read_jsonl(path: &Path) -> ChatResult<(u32, Vec<ConversationItem>)> {
    let transcript = read_jsonl_transcript(path)?;
    Ok((transcript.version, transcript.items))
}

/// Read the session's archived and live user rows without acquiring a writer lease.
/// Legacy client rows without recoverable text blocks are omitted.
pub fn read_session_user_items(path: &Path) -> ChatResult<Vec<protocol::UserItem>> {
    let (_, live) = read_jsonl(path)?;
    let archive_path = rewind_history_path(path);
    let archive = if std::fs::symlink_metadata(&archive_path).is_ok_and(|m| m.is_file()) {
        // Legacy readers salvage valid rows from damaged JSONL. A partial archive
        // could mask a live turn with the same prompt index during the merge.
        read_jsonl_transcript(&archive_path)
            .ok()
            .filter(|archive| !archive.has_malformed_rows)
            .map(|archive| archive.items)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let store = crate::ClientContentStore::open(path)?;
    Ok(crate::compact::rewind_positions(&archive, &live, false)
        .into_iter()
        .filter_map(|pos| {
            let item = if pos.live {
                &live[pos.index]
            } else {
                &archive[pos.index]
            };
            let ConversationItem::User(user) = item else {
                return None;
            };
            if item.is_environment_context() {
                return None;
            }
            let mut user = user.clone();
            if let (Some(meta), None) = (&user.client_message, &user.user_authored_text) {
                let text = store
                    .load_user_text_sync(&meta.content_ref)
                    .ok()
                    .flatten()?;
                user.user_authored_text = Some(text);
            }
            Some(user)
        })
        .collect())
}

pub(crate) fn read_jsonl_transcript(path: &Path) -> ChatResult<JsonlTranscript> {
    read_history_transcript(path, false)
}

pub(crate) fn read_history_transcript(
    path: &Path,
    track_tail: bool,
) -> ChatResult<JsonlTranscript> {
    read_history_transcript_with_max(path, track_tail, JSONL_SCHEMA_VERSION)
}

// The backup must be durable before truncating or atomically replacing the
// original transcript. Use its canonical name even for a staged rewind.
fn archive_fragments(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".torn-{}", uuid::Uuid::now_v7()));
    let archive = path.with_file_name(name);
    let mut backup = open_private_create_new_sync(&archive)?;
    if let Err(error) = write(&mut backup).and_then(|()| backup.sync_all()) {
        let _ = std::fs::remove_file(archive);
        return Err(error);
    }
    sync_parent_dir(path)
}

/// Only call under the session write lease. A v4 fragment cannot be sealed
/// in place with a newline, since the next reader must reject corrupt middle rows.
pub(crate) fn read_history_for_append(path: &Path) -> ChatResult<JsonlTranscript> {
    let mut transcript = read_history_transcript(path, true)?;
    if transcript.version == JSONL_SCHEMA_VERSION && transcript.has_malformed_rows {
        let tail = transcript.malformed_tail.take().ok_or_else(|| {
            ChatError::PersistenceFailed("cannot verify torn v4 history tail".into())
        })?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let source = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            archive_fragments(path, |backup| {
                tail.stream_verified(&source, &mut [0; 8192], |bytes| backup.write_all(bytes))
            })?;
            tail.verify(&std::fs::symlink_metadata(path)?)?;
            tail.verify_delimiter(&source, &source.metadata()?)?;
            source.set_len(tail.start)?;
            source.sync_data()?;
            tracing::warn!(bytes = tail.len, "archived torn v4 history tail");
        }
        transcript.ends_without_newline = false;
        transcript.separate_next_record = false;
    }
    Ok(transcript)
}

/// Outcome of a cancellable directory or history scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanOutcome<T> {
    Completed(T),
    Cancelled,
}

/// One physical JSONL line read within a bounded byte limit.
pub(crate) struct BoundedJsonlLine<'a> {
    pub raw: &'a [u8],
    pub content: &'a [u8],
    pub has_newline: bool,
}

/// Outcome of reading one physical JSONL line up to `max_content_bytes`.
pub(crate) enum BoundedLineRead<'a> {
    Eof,
    Line(BoundedJsonlLine<'a>),
    Oversized {
        content_len: usize,
        has_newline: bool,
    },
}

/// Consumes bytes through the next `\n` (or EOF) when skipping an oversized or tail fragment line.
pub(crate) fn skip_rest_of_line<R: BufRead>(reader: &mut R) -> io::Result<()> {
    loop {
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if buf.is_empty() {
            return Ok(());
        }
        if let Some(i) = buf.iter().position(|&b| b == b'\n') {
            reader.consume(i + 1);
            return Ok(());
        }
        let n = buf.len();
        reader.consume(n);
    }
}

/// Reads the next physical line into `buf`, enforcing `max_content_bytes` on [`line_content`].
pub(crate) fn read_bounded_jsonl_line_with_limit<'a, R: BufRead>(
    reader: &mut R,
    buf: &'a mut Vec<u8>,
    max_content_bytes: usize,
) -> io::Result<BoundedLineRead<'a>> {
    match read_bounded_jsonl_line_with_limit_cancellable(
        reader,
        buf,
        max_content_bytes,
        &mut || false,
    )? {
        ScanOutcome::Completed(read) => Ok(read),
        ScanOutcome::Cancelled => unreachable!("non-cancellable bounded read cannot cancel"),
    }
}

/// Reads the next physical line into `buf` up to `max_content_bytes`, checking `should_cancel` around each read chunk.
pub(crate) fn read_bounded_jsonl_line_with_limit_cancellable<'a, R: BufRead>(
    reader: &mut R,
    buf: &'a mut Vec<u8>,
    max_content_bytes: usize,
    should_cancel: &mut impl FnMut() -> bool,
) -> io::Result<ScanOutcome<BoundedLineRead<'a>>> {
    buf.clear();
    // Bound the allocation before looking for a delimiter. The extra two
    // bytes allow a maximum-size record followed by CRLF.
    let limit = max_content_bytes.saturating_add(2);
    while buf.len() < limit {
        if should_cancel() {
            return Ok(ScanOutcome::Cancelled);
        }
        let chunk = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                if should_cancel() {
                    return Ok(ScanOutcome::Cancelled);
                }
                continue;
            }
            Err(err) => {
                if should_cancel() {
                    return Ok(ScanOutcome::Cancelled);
                }
                return Err(err);
            }
        };
        if should_cancel() {
            return Ok(ScanOutcome::Cancelled);
        }
        if chunk.is_empty() {
            break;
        }
        let remaining = limit - buf.len();
        let slice = &chunk[..chunk.len().min(remaining)];
        if let Some(nl) = slice.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            buf.extend_from_slice(&slice[..take]);
            reader.consume(take);
            break;
        }
        let take = slice.len();
        buf.extend_from_slice(slice);
        reader.consume(take);
    }
    if should_cancel() {
        return Ok(ScanOutcome::Cancelled);
    }
    if buf.is_empty() {
        return Ok(ScanOutcome::Completed(BoundedLineRead::Eof));
    }
    let has_newline = buf.ends_with(b"\n");
    let content_len = line_content(buf).len();
    if content_len > max_content_bytes {
        return Ok(ScanOutcome::Completed(BoundedLineRead::Oversized {
            content_len,
            has_newline,
        }));
    }
    let raw = buf.as_slice();
    let content = line_content(raw);
    Ok(ScanOutcome::Completed(BoundedLineRead::Line(
        BoundedJsonlLine {
            raw,
            content,
            has_newline,
        },
    )))
}

/// Reads the next physical line using [`MAX_JSONL_LINE_BYTES`], checking `should_cancel` across read chunks.
pub(crate) fn read_bounded_jsonl_line_cancellable<'a, R: BufRead>(
    reader: &mut R,
    buf: &'a mut Vec<u8>,
    line: u64,
    should_cancel: &mut impl FnMut() -> bool,
) -> ChatResult<ScanOutcome<Option<BoundedJsonlLine<'a>>>> {
    let outcome = match read_bounded_jsonl_line_with_limit_cancellable(
        reader,
        buf,
        MAX_JSONL_LINE_BYTES,
        should_cancel,
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            if should_cancel() {
                return Ok(ScanOutcome::Cancelled);
            }
            return Err(err.into());
        }
    };
    if should_cancel() {
        return Ok(ScanOutcome::Cancelled);
    }
    match outcome {
        ScanOutcome::Cancelled => Ok(ScanOutcome::Cancelled),
        ScanOutcome::Completed(BoundedLineRead::Eof) => Ok(ScanOutcome::Completed(None)),
        ScanOutcome::Completed(BoundedLineRead::Line(record)) => {
            Ok(ScanOutcome::Completed(Some(record)))
        }
        ScanOutcome::Completed(BoundedLineRead::Oversized { content_len, .. }) => {
            tracing::warn!(
                line,
                bytes = content_len,
                kind = "oversized",
                "rejecting oversized JSONL line"
            );
            Err(ChatError::OversizedJsonlLine {
                line,
                bytes: content_len,
                max: MAX_JSONL_LINE_BYTES,
            })
        }
    }
}

/// One decoded record or physical line state emitted by [`visit_history_records`].
pub(crate) enum DecodedHistoryRecord {
    Blank {
        has_newline: bool,
    },
    SchemaHeader {
        version: u32,
        has_newline: bool,
    },
    Watermark {
        watermark: crate::IdentityWatermark,
        has_newline: bool,
    },
    ToolBatch {
        record: crate::ToolBatchRecord,
        has_newline: bool,
    },
    Item {
        item: Box<ConversationItem>,
        tool_result_binding: Option<crate::ToolResultBinding>,
        has_newline: bool,
    },
    MalformedLine {
        has_newline: bool,
        skipped_raw_line: Option<Vec<u8>>,
        malformed_tail: Option<RawTailSpan>,
    },
}

/// Consumer of decoded JSONL history records produced by [`visit_history_records`].
pub(crate) trait HistoryRecordSink {
    fn collect_repair_data(&self) -> bool {
        false
    }

    fn track_malformed_tail(&self) -> bool {
        false
    }

    fn record(&mut self, record: DecodedHistoryRecord) -> ChatResult<std::ops::ControlFlow<()>>;

    fn finish(&mut self) -> ChatResult<()>;
}

#[derive(Default)]
struct V4DecodeState {
    has_watermark: bool,
    has_items: bool,
    last_item_is_assistant: bool,
    last_assistant_has_batch: bool,
    has_v4_items: bool,
    has_identity_records: bool,
}

// Only used after JSON decoding failed. Inspect top-level keys without
// interpreting quoted user text or nested fields as transcript metadata.
fn recoverable_v4_fragment(raw: &[u8]) -> bool {
    use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};

    struct IdentityProbe<'a>(&'a mut bool);

    impl<'de> Visitor<'de> for IdentityProbe<'_> {
        type Value = ();

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a v4 history record")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
            while let Some(key) = map.next_key::<String>()? {
                match key.as_str() {
                    "acp_identity" => *self.0 = true,
                    "type" => {
                        let kind = map.next_value::<String>()?;
                        if matches!(kind.as_str(), "identity_watermark" | "tool_batch_identity") {
                            *self.0 = true;
                        }
                    }
                    _ => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                if *self.0 {
                    break;
                }
            }
            Ok(())
        }
    }
    let mut identity = false;
    // If the tear is inside a recognizable identifier, complete only that
    // token for this probe. The map visitor still checks its syntactic role.
    // Shorter "tool_" prefixes are ambiguous with ordinary tool_result rows.
    let suffix = raw.rsplit(|&b| b == b'"').next().unwrap_or_default();
    let completion = [
        ("identity_watermark\"", 1),
        ("tool_batch_identity\"", "tool_b".len()),
        ("acp_identity\"", "acp".len()),
    ]
    .into_iter()
    .find_map(|(token, min)| {
        (suffix.len() >= min && token.as_bytes().starts_with(suffix))
            .then(|| &token.as_bytes()[suffix.len()..])
    });
    if let Some(completion) = completion {
        use std::io::Read;
        let _ = serde_json::Deserializer::from_reader(raw.chain(completion))
            .deserialize_map(IdentityProbe(&mut identity));
    } else {
        let _ =
            serde_json::Deserializer::from_slice(raw).deserialize_map(IdentityProbe(&mut identity));
    }
    !identity
}

fn decode_v4_record(
    mut value: serde_json::Value,
    line: u64,
    has_newline: bool,
    state: &mut V4DecodeState,
) -> ChatResult<DecodedHistoryRecord> {
    let obj = value.as_object_mut().ok_or_else(|| {
        ChatError::PersistenceFailed(format!(
            "non-object JSON record in v4 transcript at line {line}"
        ))
    })?;
    let kind = obj.get("type").and_then(|v| v.as_str());
    match kind {
        Some("identity_watermark") => {
            if state.has_watermark || state.has_items {
                return Err(ChatError::PersistenceFailed(format!(
                    "misplaced or duplicate identity_watermark at line {line}"
                )));
            }
            let parsed: WatermarkLineOwned = serde_json::from_value(value).map_err(|error| {
                ChatError::PersistenceFailed(format!(
                    "invalid identity_watermark at line {line}: {error}"
                ))
            })?;
            debug_assert_eq!(parsed.ty, "identity_watermark");
            let watermark = crate::IdentityWatermark {
                version: parsed.version,
                namespace: parsed.namespace,
                history_epoch: parsed.history_epoch,
                next_sequence: parsed.next_sequence,
            };
            crate::identity_batch::validate_watermark(&watermark)?;
            state.has_watermark = true;
            Ok(DecodedHistoryRecord::Watermark {
                watermark,
                has_newline,
            })
        }
        Some("tool_batch_identity") => {
            if !state.has_watermark {
                return Err(ChatError::PersistenceFailed(format!(
                    "tool_batch_identity without identity_watermark at line {line}"
                )));
            }
            if !state.last_item_is_assistant || state.last_assistant_has_batch {
                return Err(ChatError::PersistenceFailed(format!(
                    "orphaned or duplicate tool_batch_identity at line {line}"
                )));
            }
            let parsed: ToolBatchLineOwned = serde_json::from_value(value).map_err(|error| {
                ChatError::PersistenceFailed(format!(
                    "invalid tool_batch_identity at line {line}: {error}"
                ))
            })?;
            debug_assert_eq!(parsed.ty, "tool_batch_identity");
            let record = crate::ToolBatchRecord {
                version: parsed.version,
                batch_id: parsed.batch_id,
                turn_id: parsed.turn_id,
                executor_id: parsed.executor_id,
                history_epoch: parsed.history_epoch,
                mode: parsed.mode,
                assistant_count: parsed.assistant_count,
                entries: parsed.entries,
            };
            state.last_assistant_has_batch = true;
            state.has_identity_records = true;
            Ok(DecodedHistoryRecord::ToolBatch {
                record,
                has_newline,
            })
        }
        _ => {
            let is_tool_result = kind == Some("tool_result");
            let raw_binding = obj.remove("acp_identity");
            let tool_result_binding = match raw_binding {
                Some(raw) => {
                    if !state.has_watermark {
                        return Err(ChatError::PersistenceFailed(format!(
                            "acp_identity without identity_watermark at line {line}"
                        )));
                    }
                    if !is_tool_result {
                        return Err(ChatError::PersistenceFailed(format!(
                            "acp_identity attached to non-tool_result at line {line}"
                        )));
                    }
                    let parsed: crate::ToolResultBinding =
                        serde_json::from_value(raw).map_err(|error| {
                            ChatError::PersistenceFailed(format!(
                                "invalid acp_identity at line {line}: {error}"
                            ))
                        })?;
                    state.has_identity_records = true;
                    Some(parsed)
                }
                None => None,
            };
            let item: ConversationItem = serde_json::from_value(value).map_err(|error| {
                ChatError::PersistenceFailed(format!(
                    "invalid conversation item in v4 transcript at line {line}: {error}"
                ))
            })?;
            state.has_items = true;
            state.last_item_is_assistant = matches!(item, ConversationItem::Assistant(_));
            state.last_assistant_has_batch = false;
            if matches!(
                item,
                ConversationItem::AgentMessage(_) | ConversationItem::TurnAborted(_)
            ) {
                state.has_v4_items = true;
            }
            Ok(DecodedHistoryRecord::Item {
                item: Box::new(item),
                tool_result_binding,
                has_newline,
            })
        }
    }
}

fn malformed_line_record(
    file: &std::fs::File,
    line: u64,
    line_start: u64,
    raw: &[u8],
    has_newline: bool,
    kind: JsonlErrorKind,
    sink: &impl HistoryRecordSink,
) -> ChatResult<DecodedHistoryRecord> {
    if has_newline {
        let skipped_raw_line = sink.collect_repair_data().then(|| raw.to_vec());
        MalformedJsonlSkip::new(line, raw.len(), kind).warn();
        Ok(DecodedHistoryRecord::MalformedLine {
            has_newline,
            skipped_raw_line,
            malformed_tail: None,
        })
    } else {
        let malformed_tail = if sink.track_malformed_tail() {
            RawTailSpan::from_parse(file, line_start, raw)?
        } else {
            None
        };
        Ok(DecodedHistoryRecord::MalformedLine {
            has_newline,
            skipped_raw_line: None,
            malformed_tail,
        })
    }
}

/// Visits decoded JSONL history records with bounded line limits, schema checks, and V4 terminal validation.
///
/// Returns `Ok(())` immediately without calling `sink.finish()` when `sink.record(...)` returns `Break(())`.
pub(crate) fn visit_history_records(
    path: &Path,
    max_schema_version: u32,
    sink: &mut impl HistoryRecordSink,
) -> ChatResult<()> {
    let _ = visit_history_records_cancellable(path, max_schema_version, sink, &mut || false)?;
    Ok(())
}

/// Visits decoded JSONL history records with bounded line limits, schema checks, V4 validation, and cooperative cancellation.
///
/// Stops before inspecting errors, mutating logs, or calling `sink.finish()` once `should_cancel()` returns `true`.
pub(crate) fn visit_history_records_cancellable(
    path: &Path,
    max_schema_version: u32,
    sink: &mut impl HistoryRecordSink,
    should_cancel: &mut impl FnMut() -> bool,
) -> ChatResult<ScanOutcome<()>> {
    if should_cancel() {
        return Ok(ScanOutcome::Cancelled);
    }
    let file = match std::fs::File::open(path) {
        Ok(file) => {
            if should_cancel() {
                return Ok(ScanOutcome::Cancelled);
            }
            file
        }
        Err(err) => {
            if should_cancel() {
                return Ok(ScanOutcome::Cancelled);
            }
            return Err(err.into());
        }
    };
    let mut reader = std::io::BufReader::new(&file);
    let mut buf = Vec::new();
    let mut line = 0u64;
    let mut version = 1u32;
    let mut consumed = 0u64;
    let mut seen_nonempty = false;
    let mut v4_state = V4DecodeState::default();

    loop {
        if should_cancel() {
            return Ok(ScanOutcome::Cancelled);
        }
        let physical = match read_bounded_jsonl_line_cancellable(
            &mut reader,
            &mut buf,
            line + 1,
            should_cancel,
        ) {
            Ok(ScanOutcome::Cancelled) => return Ok(ScanOutcome::Cancelled),
            Ok(ScanOutcome::Completed(None)) => break,
            Ok(ScanOutcome::Completed(Some(physical))) => physical,
            Err(err) => {
                if should_cancel() {
                    return Ok(ScanOutcome::Cancelled);
                }
                return Err(err);
            }
        };
        if should_cancel() {
            return Ok(ScanOutcome::Cancelled);
        }
        line += 1;
        let line_start = consumed;
        consumed += physical.raw.len() as u64;
        let has_newline = physical.has_newline;

        let record = match std::str::from_utf8(physical.content) {
            Ok(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    DecodedHistoryRecord::Blank { has_newline }
                } else {
                    let schema_header = if !seen_nonempty {
                        seen_nonempty = true;
                        parse_schema_header(trimmed)
                    } else {
                        None
                    };
                    if let Some(found) = schema_header {
                        unsupported_schema(found, max_schema_version)?;
                        version = found;
                        DecodedHistoryRecord::SchemaHeader {
                            version,
                            has_newline,
                        }
                    } else if version == JSONL_SCHEMA_VERSION {
                        match serde_json::from_str(trimmed) {
                            Ok(value) => decode_v4_record(value, line, has_newline, &mut v4_state)?,
                            Err(_) if !has_newline && recoverable_v4_fragment(physical.raw) => {
                                malformed_line_record(
                                    &file,
                                    line,
                                    line_start,
                                    physical.raw,
                                    false,
                                    JsonlErrorKind::Json,
                                    sink,
                                )?
                            }
                            Err(error) => {
                                return Err(ChatError::PersistenceFailed(format!(
                                    "malformed JSON in v4 transcript at line {line}: {error}"
                                )))
                            }
                        }
                    } else {
                        match serde_json::from_str::<ConversationItem>(trimmed) {
                            Ok(item) => DecodedHistoryRecord::Item {
                                item: Box::new(item),
                                tool_result_binding: None,
                                has_newline,
                            },
                            Err(_) => malformed_line_record(
                                &file,
                                line,
                                line_start,
                                physical.raw,
                                has_newline,
                                JsonlErrorKind::Json,
                                sink,
                            )?,
                        }
                    }
                }
            }
            Err(_) => {
                if version == JSONL_SCHEMA_VERSION
                    && (has_newline || !recoverable_v4_fragment(physical.raw))
                {
                    return Err(ChatError::PersistenceFailed(format!(
                        "invalid UTF-8 in v4 transcript at line {line}"
                    )));
                }
                malformed_line_record(
                    &file,
                    line,
                    line_start,
                    physical.raw,
                    has_newline,
                    JsonlErrorKind::Utf8,
                    sink,
                )?
            }
        };

        if should_cancel() {
            return Ok(ScanOutcome::Cancelled);
        }
        if sink.record(record)?.is_break() {
            return Ok(ScanOutcome::Completed(()));
        }
    }

    if should_cancel() {
        return Ok(ScanOutcome::Cancelled);
    }
    if version == JSONL_SCHEMA_VERSION
        && !v4_state.has_watermark
        && (v4_state.has_identity_records || !v4_state.has_v4_items)
    {
        return Err(ChatError::PersistenceFailed(
            "v4 transcript missing identity_watermark".into(),
        ));
    }
    sink.finish()?;
    Ok(ScanOutcome::Completed(()))
}

struct TranscriptSink {
    track_tail: bool,
    malformed_tail: Option<RawTailSpan>,
    version: u32,
    items: Vec<ConversationItem>,
    watermark: Option<crate::IdentityWatermark>,
    tool_batches: Vec<Option<crate::ToolBatchRecord>>,
    tool_result_bindings: Vec<Option<crate::ToolResultBinding>>,
    ends_without_newline: bool,
    separate_next_record: bool,
    has_malformed_rows: bool,
    skipped_raw_lines: Vec<Vec<u8>>,
}

impl TranscriptSink {
    fn new(track_tail: bool) -> Self {
        Self {
            track_tail,
            malformed_tail: None,
            version: 1,
            items: Vec::new(),
            watermark: None,
            tool_batches: Vec::new(),
            tool_result_bindings: Vec::new(),
            ends_without_newline: false,
            separate_next_record: false,
            has_malformed_rows: false,
            skipped_raw_lines: Vec::new(),
        }
    }

    fn into_transcript(self) -> JsonlTranscript {
        JsonlTranscript {
            malformed_tail: self.malformed_tail,
            version: self.version,
            items: self.items,
            watermark: self.watermark,
            tool_batches: self.tool_batches,
            tool_result_bindings: self.tool_result_bindings,
            ends_without_newline: self.ends_without_newline,
            separate_next_record: self.separate_next_record,
            skipped_terminated_line: !self.skipped_raw_lines.is_empty(),
            has_malformed_rows: self.has_malformed_rows,
            skipped_raw_lines: self.skipped_raw_lines,
        }
    }
}

impl HistoryRecordSink for TranscriptSink {
    fn collect_repair_data(&self) -> bool {
        true
    }

    fn track_malformed_tail(&self) -> bool {
        self.track_tail
    }

    fn record(&mut self, record: DecodedHistoryRecord) -> ChatResult<std::ops::ControlFlow<()>> {
        match record {
            DecodedHistoryRecord::Blank { has_newline } => {
                // Whitespace alone can already occupy the full physical line.
                // Separate the next record before its bytes can exceed that limit.
                self.ends_without_newline = !has_newline;
                self.separate_next_record = !has_newline;
            }
            DecodedHistoryRecord::SchemaHeader {
                version,
                has_newline,
            } => {
                self.version = version;
                self.ends_without_newline = !has_newline;
                self.separate_next_record = !has_newline;
            }
            DecodedHistoryRecord::Watermark {
                watermark,
                has_newline,
            } => {
                self.watermark = Some(watermark);
                self.ends_without_newline = !has_newline;
                self.separate_next_record = !has_newline;
            }
            DecodedHistoryRecord::ToolBatch {
                record,
                has_newline,
            } => {
                let slot = self.tool_batches.last_mut().ok_or_else(|| {
                    ChatError::PersistenceFailed("orphaned tool_batch_identity".into())
                })?;
                *slot = Some(record);
                self.ends_without_newline = !has_newline;
                self.separate_next_record = !has_newline;
            }
            DecodedHistoryRecord::Item {
                item,
                tool_result_binding,
                has_newline,
            } => {
                self.items.push(*item);
                self.tool_batches.push(None);
                self.tool_result_bindings.push(tool_result_binding);
                self.ends_without_newline = !has_newline;
                self.separate_next_record = !has_newline;
            }
            DecodedHistoryRecord::MalformedLine {
                has_newline,
                skipped_raw_line,
                malformed_tail,
            } => {
                self.has_malformed_rows = true;
                self.ends_without_newline = !has_newline;
                if let Some(raw) = skipped_raw_line {
                    self.skipped_raw_lines.push(raw);
                }
                if malformed_tail.is_some() {
                    self.malformed_tail = malformed_tail;
                }
            }
        }
        Ok(std::ops::ControlFlow::Continue(()))
    }

    fn finish(&mut self) -> ChatResult<()> {
        if self.version == JSONL_SCHEMA_VERSION
            && (self.watermark.is_some()
                || self.tool_batches.iter().any(Option::is_some)
                || self.tool_result_bindings.iter().any(Option::is_some))
        {
            crate::identity_batch::validate_history_identities(
                &self.items,
                &self.tool_batches,
                &self.tool_result_bindings,
            )?;
        }
        Ok(())
    }
}

pub(crate) fn read_history_transcript_with_max(
    path: &Path,
    track_tail: bool,
    max_schema_version: u32,
) -> ChatResult<JsonlTranscript> {
    let mut sink = TranscriptSink::new(track_tail);
    visit_history_records(path, max_schema_version, &mut sink)?;
    Ok(sink.into_transcript())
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

pub fn fill_missing_tool_results(items: &mut Vec<ConversationItem>) -> usize {
    let mut tool_batches = vec![None; items.len()];
    let mut tool_result_bindings = vec![None; items.len()];
    fill_missing_tool_results_inner(
        items,
        &mut tool_batches,
        &mut tool_result_bindings,
        true,
        None,
    )
}

pub(crate) fn fill_missing_tool_results_with_identities(
    items: &mut Vec<ConversationItem>,
    tool_batches: &mut Vec<Option<crate::ToolBatchRecord>>,
    tool_result_bindings: &mut Vec<Option<crate::ToolResultBinding>>,
    waits: Option<&crate::tool_wait::ToolWaits>,
) -> usize {
    fill_missing_tool_results_inner(items, tool_batches, tool_result_bindings, true, waits)
}

fn fill_missing_tool_results_inner(
    items: &mut Vec<ConversationItem>,
    tool_batches: &mut Vec<Option<crate::ToolBatchRecord>>,
    tool_result_bindings: &mut Vec<Option<crate::ToolResultBinding>>,
    include_trailing: bool,
    waits: Option<&crate::tool_wait::ToolWaits>,
) -> usize {
    let interrupted = |index, assistant: &protocol::AssistantItem, id: &str| {
        waits.map_or(protocol::INTERRUPTED_TOOL_RESULT, |waits| {
            crate::tool_wait::interrupted_result(waits, index, assistant, id)
        })
    };
    let mut covered_by_later_batch = vec![false; items.len()];
    for (idx, maybe_batch) in tool_batches.iter().enumerate() {
        if let Some(batch) = maybe_batch {
            if let Ok(window) = crate::identity_batch::batch_assistant_indices(
                items,
                |p| p < idx && tool_batches[p].is_some(),
                idx,
                batch.assistant_count,
            ) {
                for &pos in window.iter().take(window.len().saturating_sub(1)) {
                    covered_by_later_batch[pos] = true;
                }
            }
        }
    }

    type ToolRepairEntries = Vec<(ConversationItem, Option<crate::ToolResultBinding>)>;
    let mut repairs: Vec<(usize, ToolRepairEntries)> = Vec::new();
    let mut index = 0;

    while index < items.len() {
        let ConversationItem::Assistant(assistant) = &items[index] else {
            index += 1;
            continue;
        };
        if covered_by_later_batch[index] {
            index += 1;
            continue;
        }
        if let Some(batch) = tool_batches[index].as_ref() {
            let mut occupied = std::collections::HashSet::new();
            let mut scan = index + 1;
            let mut last_result_end = index + 1;
            let mut saw_following_content = false;
            loop {
                match items.get(scan) {
                    Some(
                        ConversationItem::Reasoning(_)
                        | ConversationItem::BackendToolCall(_)
                        | ConversationItem::SessionMeta(_)
                        | ConversationItem::Route(_),
                    ) => {
                        scan += 1;
                    }
                    Some(
                        ConversationItem::BackgroundTaskNotice(_)
                        | ConversationItem::AgentMessage(_),
                    ) => {
                        saw_following_content = true;
                        scan += 1;
                    }
                    Some(ConversationItem::ToolResult(_)) => {
                        if let Some(binding) = tool_result_bindings[scan].as_ref() {
                            if binding.batch_id == batch.batch_id {
                                occupied.insert((binding.assistant_offset, binding.raw_index));
                            }
                        }
                        last_result_end = scan + 1;
                        scan += 1;
                    }
                    Some(_) => {
                        saw_following_content = true;
                        break;
                    }
                    None => break,
                }
            }
            if include_trailing || saw_following_content {
                let synthesized: Vec<(ConversationItem, Option<crate::ToolResultBinding>)> = batch
                    .entries
                    .iter()
                    .filter(|entry| {
                        entry.selected
                            && !occupied.contains(&(entry.assistant_offset, entry.raw_index))
                    })
                    .filter_map(|entry| {
                        let display_id = entry.display_id.clone()?;
                        let content = interrupted(index, assistant, &display_id);
                        let binding = crate::ToolResultBinding {
                            version: crate::identity_batch::TOOL_RESULT_BINDING_VERSION,
                            batch_id: batch.batch_id.clone(),
                            assistant_offset: entry.assistant_offset,
                            raw_index: entry.raw_index,
                            display_id,
                            provider_call_id: entry.provider_call_id.clone(),
                            source: crate::ToolResultSource::Synthetic,
                        };
                        Some((
                            ConversationItem::tool_result(entry.provider_call_id.clone(), content),
                            Some(binding),
                        ))
                    })
                    .collect();
                if !synthesized.is_empty() {
                    repairs.push((last_result_end, synthesized));
                }
            }
            index = scan;
            continue;
        }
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
        let mut scan = index + 1;
        let mut last_result_end = index + 1;
        let mut saw_following_content = false;
        loop {
            match items.get(scan) {
                Some(
                    ConversationItem::Reasoning(_)
                    | ConversationItem::BackendToolCall(_)
                    | ConversationItem::SessionMeta(_)
                    | ConversationItem::Route(_),
                ) => {
                    scan += 1;
                }
                Some(
                    ConversationItem::BackgroundTaskNotice(_) | ConversationItem::AgentMessage(_),
                ) => {
                    saw_following_content = true;
                    scan += 1;
                }
                Some(ConversationItem::ToolResult(result)) => {
                    answered.insert(result.tool_call_id.clone());
                    last_result_end = scan + 1;
                    scan += 1;
                }
                Some(_) => {
                    saw_following_content = true;
                    break;
                }
                None => break,
            }
        }
        if include_trailing || saw_following_content {
            let synthesized: Vec<(ConversationItem, Option<crate::ToolResultBinding>)> = call_ids
                .into_iter()
                .filter(|id| !answered.contains(id))
                .map(|id| {
                    let content = interrupted(index, assistant, &id);
                    (ConversationItem::tool_result(id, content), None)
                })
                .collect();
            if !synthesized.is_empty() {
                repairs.push((last_result_end, synthesized));
            }
        }
        index = scan;
    }

    let repaired = repairs.iter().map(|(_, items)| items.len()).sum();
    for (insert_at, synthesized) in repairs.into_iter().rev() {
        let count = synthesized.len();
        let mut new_items = Vec::with_capacity(count);
        let mut new_bindings = Vec::with_capacity(count);
        for (item, binding) in synthesized {
            new_items.push(item);
            new_bindings.push(binding);
        }
        items.splice(insert_at..insert_at, new_items);
        tool_batches.splice(insert_at..insert_at, std::iter::repeat_n(None, count));
        tool_result_bindings.splice(insert_at..insert_at, new_bindings);
    }
    repaired
}

struct LineByteCount(usize);

impl io::Write for LineByteCount {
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

fn jsonl_serializable_bytes<T: Serialize + ?Sized>(value: &T) -> ChatResult<usize> {
    let mut count = LineByteCount(0);
    serde_json::to_writer(&mut count, value)?;
    if count.0 > MAX_JSONL_LINE_BYTES {
        return Err(ChatError::OversizedJsonlItem {
            bytes: count.0,
            max: MAX_JSONL_LINE_BYTES,
        });
    }
    Ok(count.0)
}

#[derive(Serialize)]
struct ToolResultWithBindingLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    item: &'a protocol::ToolResultItem,
    acp_identity: &'a crate::ToolResultBinding,
}

fn tool_result_with_binding_line<'a>(
    item: &'a ConversationItem,
    binding: &'a crate::ToolResultBinding,
) -> ChatResult<ToolResultWithBindingLine<'a>> {
    match item {
        ConversationItem::ToolResult(tool_result) => Ok(ToolResultWithBindingLine {
            kind: "tool_result",
            item: tool_result,
            acp_identity: binding,
        }),
        _ => Err(ChatError::PersistenceFailed(
            "acp_identity can only attach to tool_result".into(),
        )),
    }
}

// Count first so the original 16 MiB encoded-line error occurs before any
// file write. On the owned IO lane, serde then borrows the actual std fd:
// no independent heap JSON line or Tokio content buffer is constructed.
fn jsonl_item_bytes(item: &ConversationItem) -> ChatResult<usize> {
    jsonl_serializable_bytes(item)
}

pub(crate) fn jsonl_item_bytes_with_binding(
    item: &ConversationItem,
    binding: Option<&crate::ToolResultBinding>,
) -> ChatResult<usize> {
    match binding {
        None => jsonl_item_bytes(item),
        Some(binding) => {
            let line = tool_result_with_binding_line(item, binding)?;
            jsonl_serializable_bytes(&line)
        }
    }
}

pub(crate) fn validate_jsonl_batch_record(batch: &crate::ToolBatchRecord) -> ChatResult<()> {
    let line = ToolBatchLine {
        ty: "tool_batch_identity",
        version: batch.version,
        batch_id: &batch.batch_id,
        turn_id: &batch.turn_id,
        executor_id: &batch.executor_id,
        history_epoch: batch.history_epoch,
        mode: batch.mode,
        assistant_count: batch.assistant_count,
        entries: &batch.entries,
    };
    jsonl_serializable_bytes(&line).map(|_| ())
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
    prepend_separator: bool,
) -> ChatResult<()> {
    write_file_serializable(path, writer, item, prepend_separator).await
}

pub(crate) async fn write_file_item_with_binding(
    path: &Path,
    writer: &mut PrivateFile,
    item: &ConversationItem,
    binding: Option<&crate::ToolResultBinding>,
    prepend_separator: bool,
) -> ChatResult<()> {
    match binding {
        None => write_file_serializable(path, writer, item, prepend_separator).await,
        Some(binding) => {
            let line = tool_result_with_binding_line(item, binding)?;
            write_file_serializable(path, writer, &line, prepend_separator).await
        }
    }
}

async fn write_file_serializable<T: Serialize + ?Sized>(
    path: &Path,
    writer: &mut PrivateFile,
    value: &T,
    prepend_separator: bool,
) -> ChatResult<()> {
    if let PrivateFile::Direct { file, scratch, .. } = writer {
        use io::Write;
        jsonl_serializable_bytes(value)?;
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
                    observe_history_stream_write();
                    if let Some(result) = maybe_inject_stream_write_failure(
                        self.path,
                        self.file,
                        &self.buffer[..self.len],
                    ) {
                        return result;
                    }
                    self.file.write_all(&self.buffer[..self.len])?;
                    crate::lease::pause_history_stream_write(self.path);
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
        if prepend_separator {
            stream.write_all(b"\n")?;
        }
        serde_json::to_writer(&mut stream, value).map_err(stream_json_error)?;
        stream.write_all(b"\n")?;
        stream.flush()?;
        // No Drop retry. The scratch allocation and claim remain on the real
        // File owner until its actual close, including errors/caller Drop.
        Ok(())
    } else {
        write_serializable_after_separator(writer, value, prepend_separator).await
    }
}

pub(crate) async fn write_file_short_item_with_binding(
    writer: &mut PrivateFile,
    item: &ConversationItem,
    binding: Option<&crate::ToolResultBinding>,
    prepend_separator: bool,
) -> ChatResult<()> {
    match binding {
        None => write_file_short_serializable(writer, item, prepend_separator).await,
        Some(binding) => {
            let line = tool_result_with_binding_line(item, binding)?;
            write_file_short_serializable(writer, &line, prepend_separator).await
        }
    }
}

async fn write_file_short_serializable<T: Serialize + ?Sized>(
    writer: &mut PrivateFile,
    value: &T,
    prepend_separator: bool,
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
        let bytes = jsonl_serializable_bytes(value)?;
        if prepend_separator {
            file.write_all(b"\n")?;
        }
        let mut prefix = Prefix {
            file,
            remaining: bytes.div_ceil(2).max(1),
        };
        serde_json::to_writer(&mut prefix, value).map_err(stream_json_error)?;
        prefix.flush()?;
    } else {
        let mut bytes = serialize_jsonl_serializable(value)?;
        bytes.push(b'\n');
        if prepend_separator {
            writer.write_all(b"\n").await?;
        }
        writer.write_all(&bytes[..(bytes.len() / 2).max(1)]).await?;
        writer.flush().await?;
    }
    Err(io::Error::other("injected short write").into())
}

pub(crate) async fn write_item<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    item: &ConversationItem,
) -> ChatResult<()> {
    write_item_after_separator(writer, item, false).await
}

pub(crate) async fn write_item_with_binding_after_separator<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    item: &ConversationItem,
    binding: Option<&crate::ToolResultBinding>,
    prepend_separator: bool,
) -> ChatResult<()> {
    match binding {
        None => write_serializable_after_separator(writer, item, prepend_separator).await,
        Some(binding) => {
            let line = tool_result_with_binding_line(item, binding)?;
            write_serializable_after_separator(writer, &line, prepend_separator).await
        }
    }
}

async fn write_item_after_separator<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    item: &ConversationItem,
    prepend_separator: bool,
) -> ChatResult<()> {
    write_serializable_after_separator(writer, item, prepend_separator).await
}

async fn write_serializable_after_separator<
    W: AsyncWrite + Unpin + ?Sized,
    T: Serialize + ?Sized,
>(
    writer: &mut W,
    value: &T,
    prepend_separator: bool,
) -> ChatResult<()> {
    let mut line = serialize_jsonl_serializable(value)?;
    line.push(b'\n');
    if prepend_separator {
        writer.write_all(b"\n").await?;
    }
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}

pub(crate) struct OwnedJsonlLine {
    pub(crate) line: Box<[u8]>,
    _content: protocol::ContentReservation,
}

pub(crate) fn serialize_jsonl_item_with_binding_owned(
    item: &ConversationItem,
    binding: Option<&crate::ToolResultBinding>,
    workspace: &std::sync::Arc<protocol::ContentWorkspace>,
) -> ChatResult<OwnedJsonlLine> {
    match binding {
        None => serialize_jsonl_serializable_owned(item, workspace),
        Some(binding) => {
            let line = tool_result_with_binding_line(item, binding)?;
            serialize_jsonl_serializable_owned(&line, workspace)
        }
    }
}

fn serialize_jsonl_serializable_owned<T: Serialize + ?Sized>(
    value: &T,
    workspace: &std::sync::Arc<protocol::ContentWorkspace>,
) -> ChatResult<OwnedJsonlLine> {
    let bytes = jsonl_serializable_bytes(value)?;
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
    serde_json::to_writer(&mut cursor, value)?;
    io::Write::write_all(&mut cursor, b"\n")?;
    Ok(OwnedJsonlLine {
        line,
        _content: content,
    })
}

fn serialize_jsonl_serializable<T: Serialize + ?Sized>(value: &T) -> ChatResult<Vec<u8>> {
    let line = serde_json::to_vec(value)?;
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

pub(crate) fn validate_jsonl_items_v4(
    items: &[ConversationItem],
    tool_batches: &[Option<crate::ToolBatchRecord>],
    tool_result_bindings: &[Option<crate::ToolResultBinding>],
) -> ChatResult<()> {
    for (idx, item) in items.iter().enumerate() {
        let binding = tool_result_bindings.get(idx).and_then(Option::as_ref);
        jsonl_item_bytes_with_binding(item, binding)?;
        if let Some(batch) = tool_batches.get(idx).and_then(Option::as_ref) {
            validate_jsonl_batch_record(batch)?;
        }
    }
    Ok(())
}

pub(crate) async fn rewrite_jsonl_v4(
    path: &Path,
    items: &[ConversationItem],
    v4: V4WriteView<'_>,
) -> ChatResult<PrivateFile> {
    rewrite_jsonl_keeping_raw_v4(path, items, &[], v4).await
}

pub(crate) async fn rewrite_jsonl_keeping_raw_v4(
    path: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
    v4: V4WriteView<'_>,
) -> ChatResult<PrivateFile> {
    write_jsonl_file_atomic_keeping_raw_v4(path, items, raw_lines, v4).await?;
    open_private_append(path).await
}

/// Upgrade a v1/v2 transcript by rewriting it with the new route under header 3.
/// An existing v3/v4 file appends one JSON line. A failed upgrade leaves the old bytes.
/// An append error may leave a separator or a partial new record in the existing file.
pub async fn append_route_item(path: &Path, item: RouteItem) -> ChatResult<()> {
    let mut transcript = read_jsonl_transcript(path)?;
    let _write_lease = if transcript.version < ROUTE_SCHEMA_VERSION {
        // Replacing the canonical inode needs the same authority as a
        // supervised rewrite.
        drop(transcript);
        let lease = crate::SessionWriteLease::acquire(path)?;
        recover_history_stage(path)?;
        transcript = read_history_for_append(path)?;
        Some(lease)
    } else if transcript.version >= JSONL_SCHEMA_VERSION {
        // Serialize repair and append against any active writer.
        drop(transcript);
        let lease = crate::SessionWriteLease::acquire(path)?;
        transcript = read_history_for_append(path)?;
        Some(lease)
    } else {
        None
    };
    let JsonlTranscript {
        version,
        mut items,
        ends_without_newline,
        ..
    } = transcript;
    let route = ConversationItem::Route(item);
    if version >= ROUTE_SCHEMA_VERSION {
        let mut file = open_private_append(path).await?;
        write_item_after_separator(&mut file, &route, ends_without_newline).await?;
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

pub(crate) async fn write_jsonl_file_atomic_keeping_raw_v4(
    path: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
    v4: V4WriteView<'_>,
) -> ChatResult<()> {
    write_jsonl_file_atomic_keeping_raw_and_tail_if_v4(
        path,
        items,
        raw_lines,
        None,
        None,
        None,
        None,
        Some(v4),
    )
    .await
    .map(|_| ())
}

pub(crate) async fn write_jsonl_file_atomic_keeping_raw_if(
    path: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
    precondition: Option<&(dyn Fn() -> bool + Send + Sync)>,
    admit: Option<&(dyn Fn() -> bool + Send + Sync)>,
    commit: Option<crate::commands::HistoryCommit>,
) -> ChatResult<Option<PrivateFile>> {
    write_jsonl_file_atomic_keeping_raw_and_tail_if(
        path,
        items,
        raw_lines,
        None,
        precondition,
        admit,
        commit,
    )
    .await
    .map(|(file, _)| file)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_jsonl_file_atomic_keeping_raw_and_tail_if(
    path: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
    tail: Option<(&PrivateFile, RawTailSpan)>,
    precondition: Option<&(dyn Fn() -> bool + Send + Sync)>,
    admit: Option<&(dyn Fn() -> bool + Send + Sync)>,
    commit: Option<crate::commands::HistoryCommit>,
) -> ChatResult<(Option<PrivateFile>, Option<RawTailSpan>)> {
    write_jsonl_file_atomic_keeping_raw_and_tail_if_v4(
        path,
        items,
        raw_lines,
        tail,
        precondition,
        admit,
        commit,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_jsonl_file_atomic_keeping_raw_and_tail_if_v4(
    path: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
    tail: Option<(&PrivateFile, RawTailSpan)>,
    precondition: Option<&(dyn Fn() -> bool + Send + Sync)>,
    admit: Option<&(dyn Fn() -> bool + Send + Sync)>,
    commit: Option<crate::commands::HistoryCommit>,
    v4: Option<V4WriteView<'_>>,
) -> ChatResult<(Option<PrivateFile>, Option<RawTailSpan>)> {
    // Retire a prior committed witness while the canonical name still
    // authenticates it. Sidecars and ordinary histories have no such stage.
    recover_history_stage(path)?;
    if let Some((source, span)) = tail {
        source.verify_raw_tail(path, Some(span))?;
    }
    let source_len = tail
        .map(|(source, _)| source.direct_file()?.metadata().map(|meta| meta.len()))
        .transpose()?
        .unwrap_or(0);
    let mut stage = tail
        .is_some()
        .then(|| history_stage::Stage::prepare(path))
        .transpose()?;
    let tmp = if let Some(stage) = &stage {
        stage.path()
    } else {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".tmp");
        path.with_file_name(name)
    };
    let mut own_tmp = stage.is_none();
    let result = async {
        let output = if let Some(stage) = &stage {
            open_private_history_temp(&stage.birth())?
        } else {
            open_private_create(&tmp).await?
        };
        own_tmp = true;
        if let Some(stage) = &mut stage {
            stage.own(output.direct_file()?)?;
        }
        let rewritten_tail =
            write_jsonl_raw_into_v4(&tmp, path, output, items, raw_lines, tail, v4.as_ref())
                .await?;
        // A waiting-answer commit must not leave the question consumed if a
        // subsequent reopen fails. Open and fund the exact replacement inode
        // before admission and rename; the handle follows the atomic rename.
        let replacement = if admit.is_some() {
            if take_fail_waiting_preopen(path) {
                return Err(ChatError::PersistenceFailed(
                    "injected waiting writer preparation failure".into(),
                ));
            }
            Some(open_private_append_with_tail(&tmp, rewritten_tail).await?)
        } else {
            None
        };
        crate::lease::pause_rewrite(path).await;
        if precondition.is_some_and(|check| {
            !std::panic::catch_unwind(std::panic::AssertUnwindSafe(check)).unwrap_or(false)
        }) {
            return Err(ChatError::PreconditionRejected);
        }
        if precondition.is_some() {
            crate::lease::pause_rewrite_after_precondition(path).await;
        }
        if take_fail_atomic_replace(path) {
            return Err(ChatError::PersistenceFailed(
                "injected atomic replace failure".into(),
            ));
        }
        if let Some((source, span)) = tail {
            source.verify_raw_tail(path, Some(span))?;
        }
        // Allocate/clone the bounded descriptors before claiming waiting authority.
        let guard = match (&stage, tail) {
            (Some(stage), Some((source, span))) => {
                Some(HistoryPublishGuard::new(stage, source, span, source_len)?)
            }
            _ => None,
        };
        if let Some(guard) = &guard {
            guard.verify(path)?;
        }
        if admit.is_some_and(|claim| {
            !std::panic::catch_unwind(std::panic::AssertUnwindSafe(claim)).unwrap_or(false)
        }) {
            return Err(ChatError::PreconditionRejected);
        }
        if admit.is_some() {
            crate::lease::pause_rewrite_after_admission(path).await;
        }
        if let Some(commit) = commit {
            let from = tmp.clone();
            let to = path.to_path_buf();
            tokio::task::spawn_blocking(move || {
                if let Some(guard) = guard {
                    guard.verify(&to)?;
                }
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| commit(&from, &to)))
                    .unwrap_or_else(|_| {
                        Err(ChatError::PersistenceFailed("history commit failed".into()))
                    })
            })
            .await
            .map_err(|_| ChatError::PersistenceFailed("history commit task failed".into()))??;
        } else if let Some(guard) = guard {
            guard.verify(path)?;
            std::fs::rename(&tmp, path)?;
        } else {
            tokio::fs::rename(&tmp, path).await?;
        }
        // Rename is the commit point. Mode/dir-sync failures must not look
        // like an uncommitted write: the destination already has the new bytes.
        let _ = tighten_file_mode(path);
        let _ = sync_parent_dir(path);
        Ok((replacement, rewritten_tail))
    }
    .await;
    if let Some(stage) = stage {
        stage.finish(path);
    } else if result.is_err() && own_tmp {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

#[cfg(test)]
pub(crate) async fn write_jsonl_file(path: &Path, items: &[ConversationItem]) -> ChatResult<()> {
    write_jsonl_file_keeping_raw(path, items, &[]).await
}

#[cfg(test)]
pub(crate) async fn write_jsonl_file_keeping_raw(
    path: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
) -> ChatResult<()> {
    write_jsonl_file_keeping_raw_with_tail(path, items, raw_lines, None)
        .await
        .map(|_| ())
}

fn open_private_history_temp(path: &Path) -> ChatResult<PrivateFile> {
    let budget = HISTORY_IO_BUDGET.with(|slot| slot.borrow().clone());
    let budget =
        budget.ok_or_else(|| io::Error::other("raw history requires its direct IO lane"))?;
    let scratch = budget.scratch()?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(UNIX_FILE_MODE);
    }
    let file = opts.open(path)?;
    Ok(PrivateFile::Direct {
        file,
        scratch,
        budget,
        raw_tail: None,
        tail_reader: None,
    })
}

#[cfg(test)]
pub(crate) async fn write_jsonl_file_keeping_raw_with_tail(
    path: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
    tail: Option<(&PrivateFile, RawTailSpan)>,
) -> ChatResult<Option<RawTailSpan>> {
    write_jsonl_file_keeping_raw_with_tail_v4(path, path, items, raw_lines, tail, None).await
}

pub(crate) async fn write_jsonl_file_keeping_raw_with_tail_v4(
    path: &Path,
    archive_base: &Path,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
    tail: Option<(&PrivateFile, RawTailSpan)>,
    v4: Option<&V4WriteView<'_>>,
) -> ChatResult<Option<RawTailSpan>> {
    let file = if tail.is_some() {
        open_private_history_temp(path)?
    } else {
        open_private_create(path).await?
    };
    let result =
        write_jsonl_raw_into_v4(path, archive_base, file, items, raw_lines, tail, v4).await;
    if tail.is_some() && result.is_err() {
        let _ = tokio::fs::remove_file(path).await;
    }
    result
}

async fn write_jsonl_raw_into_v4(
    path: &Path,
    archive_base: &Path,
    mut file: PrivateFile,
    items: &[ConversationItem],
    raw_lines: &[Vec<u8>],
    tail: Option<(&PrivateFile, RawTailSpan)>,
    v4: Option<&V4WriteView<'_>>,
) -> ChatResult<Option<RawTailSpan>> {
    let header_version = match v4 {
        Some(v4) => v4.effective_version(items),
        None => jsonl_header_for_items(items),
    };
    write_file_header(&mut file, header_version).await?;
    if header_version == JSONL_SCHEMA_VERSION {
        let has_v4_items = items.iter().any(|item| {
            matches!(
                item,
                ConversationItem::AgentMessage(_) | ConversationItem::TurnAborted(_)
            )
        });
        let has_identity_records = v4.is_some_and(|v| {
            v.tool_batches.iter().any(Option::is_some)
                || v.tool_result_bindings.iter().any(Option::is_some)
        });
        if let Some(wm) = v4.and_then(|v| v.watermark) {
            crate::identity_batch::validate_watermark(wm)?;
            let wm_line = WatermarkLine {
                ty: "identity_watermark",
                version: wm.version,
                namespace: &wm.namespace,
                history_epoch: wm.history_epoch,
                next_sequence: wm.next_sequence,
            };
            write_file_serializable(path, &mut file, &wm_line, false).await?;
        } else if has_identity_records || !has_v4_items {
            return Err(ChatError::PersistenceFailed(
                "v4 transcript write missing identity_watermark".into(),
            ));
        }
    }
    for (idx, item) in items.iter().enumerate() {
        let binding = v4.and_then(|v| v.tool_result_bindings.get(idx).and_then(Option::as_ref));
        write_file_item_with_binding(path, &mut file, item, binding, false).await?;
        if let Some(batch) = v4.and_then(|v| v.tool_batches.get(idx).and_then(Option::as_ref)) {
            let batch_line = ToolBatchLine {
                ty: "tool_batch_identity",
                version: batch.version,
                batch_id: &batch.batch_id,
                turn_id: &batch.turn_id,
                executor_id: &batch.executor_id,
                history_epoch: batch.history_epoch,
                mode: batch.mode,
                assistant_count: batch.assistant_count,
                entries: &batch.entries,
            };
            write_file_serializable(path, &mut file, &batch_line, false).await?;
        }
    }
    // Legacy readers tolerate sealed malformed records. A v4 reader must
    // reject them, so never publish these bytes in the upgraded transcript.
    let (raw_lines, tail) =
        if header_version == JSONL_SCHEMA_VERSION && (!raw_lines.is_empty() || tail.is_some()) {
            archive_fragments(archive_base, |backup| {
                use std::io::Write;
                for line in raw_lines {
                    backup.write_all(line)?;
                }
                if let Some((source, span)) = tail {
                    span.stream(source, |bytes| backup.write_all(bytes))?;
                    if span.sealed {
                        backup.write_all(if span.crlf { b"\r\n" } else { b"\n" })?;
                    }
                }
                Ok(())
            })?;
            (&[][..], None)
        } else {
            (raw_lines, tail)
        };
    for line in raw_lines {
        file.write_all(line).await?;
        if !line.ends_with(b"\n") {
            file.write_all(b"\n").await?;
        }
    }
    let written_tail = tail
        .map(|(source, span)| span.copy(source, &mut file))
        .transpose()?;
    file.flush().await?;
    crate::lease::pause_history_temp_flush(path);
    file.sync_data().await?;
    tighten_file_mode(path)?;
    Ok(written_tail)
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
    write_private_stream_atomic_impl(path, |file, _| write(file), || Ok(()), false, None)
}

pub(crate) fn write_private_projection_atomic(
    path: &Path,
    prefix: Option<&std::fs::File>,
    write: impl FnOnce(&mut std::fs::File, bool) -> io::Result<()>,
    before_replace: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    write_private_stream_atomic_impl(path, write, before_replace, true, prefix)
}

// A journal append normally publishes a new file containing the entire old
// prefix. On filesystems with cloning, share the unchanged blocks and verify
// the staged bytes before appending. Schema upgrades still rewrite the prefix.
fn open_atomic_stage(
    tmp: &Path,
    prefix: Option<&std::fs::File>,
) -> io::Result<(std::fs::File, bool)> {
    #[cfg(target_os = "macos")]
    if let Some(source) = prefix {
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        let metadata = source.metadata()?;
        if metadata.is_file() && metadata.mode() & 0o7777 == UNIX_FILE_MODE {
            let name = std::ffi::CString::new(tmp.as_os_str().as_bytes())?;
            const CLONE_NOOWNERCOPY: u32 = 0x0002;
            // SAFETY: the open source and the NUL-terminated destination stay
            // live through this call. fclonefileat creates a new file only.
            let result = unsafe {
                libc::fclonefileat(
                    source.as_raw_fd(),
                    libc::AT_FDCWD,
                    name.as_ptr(),
                    CLONE_NOOWNERCOPY,
                )
            };
            if result == 0 {
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(tmp)?;
                return Ok((file, true));
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = prefix;
    open_private_create_new_sync(tmp).map(|file| (file, false))
}

fn write_private_stream_atomic_impl(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File, bool) -> io::Result<()>,
    before_replace: impl FnOnce() -> io::Result<()>,
    order_projection_write: bool,
    prefix: Option<&std::fs::File>,
) -> io::Result<()> {
    use std::io::Write;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".atomic-{}.tmp", uuid::Uuid::now_v7()));
    let tmp = path.with_file_name(name);
    let result = (|| {
        let (mut file, cloned) = open_atomic_stage(&tmp, prefix)?;
        write(&mut file, cloned)?;
        file.flush()?;
        #[cfg(target_os = "macos")]
        let ordered_parent = if order_projection_write {
            order_projection_replacement(path, &file)?
        } else {
            None
        };
        #[cfg(target_os = "macos")]
        if ordered_parent.is_none() {
            file.sync_all()?;
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = order_projection_write;
            file.sync_all()?;
        }
        tighten_file_mode(&tmp)?;
        if take_fail_atomic_replace(path) {
            return Err(io::Error::other("injected atomic replace failure"));
        }
        #[cfg(target_os = "macos")]
        if let Some(parent) = &ordered_parent {
            use std::os::unix::fs::MetadataExt;

            let held = parent.metadata()?;
            let named = std::fs::metadata(path.parent().expect("ordered parent path"))?;
            if (held.dev(), held.ino()) != (named.dev(), named.ino()) {
                return Err(io::Error::other(
                    "projection parent changed before replacement",
                ));
            }
        }
        before_replace()?;
        std::fs::rename(&tmp, path)?;
        tighten_file_mode(path)?;
        #[cfg(target_os = "macos")]
        if let Some(parent) = ordered_parent {
            check_parent_sync_fault(path)?;
            return macos_sync(&parent, libc::F_FULLFSYNC);
        }
        sync_parent_dir(path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(target_os = "macos")]
fn order_projection_replacement(
    path: &Path,
    staged_file: &std::fs::File,
) -> io::Result<Option<std::fs::File>> {
    use std::os::unix::fs::MetadataExt;

    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    let directory = std::fs::File::open(parent)?;
    if directory.metadata()?.dev() != staged_file.metadata()?.dev() {
        return Err(io::Error::other(
            "projection stage and parent are on different devices",
        ));
    }
    // The barrier fsyncs the stage and orders those writes ahead of the
    // rename's metadata. The subsequent full sync on the same device is
    // still required before reporting a durable append.
    match macos_sync(staged_file, libc::F_BARRIERFSYNC) {
        Ok(()) => Ok(Some(directory)),
        Err(error)
            if [libc::EINVAL, libc::ENOTTY, libc::ENOTSUP, libc::EOPNOTSUPP]
                .into_iter()
                .any(|code| error.raw_os_error() == Some(code)) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "macos")]
fn macos_sync(file: &std::fs::File, command: libc::c_int) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    loop {
        // SAFETY: the descriptor stays open for the call. Both commands
        // ignore the optional fcntl argument.
        if unsafe { libc::fcntl(file.as_raw_fd(), command) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(crate) fn open_regular_nofollow(path: &Path) -> io::Result<std::fs::File> {
    open_existing_regular(path, false)
}

/// Probe writer access without creating, truncating or changing permissions.
pub(crate) fn open_existing_writable_regular(path: &Path) -> io::Result<std::fs::File> {
    open_existing_regular(path, true)
}

fn open_existing_regular(path: &Path, writable: bool) -> io::Result<std::fs::File> {
    #[cfg(not(unix))]
    {
        let pre = std::fs::symlink_metadata(path)?;
        if pre.file_type().is_symlink() || !pre.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected regular file",
            ));
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(writable);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if writable && meta.permissions().readonly() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected regular file",
        ));
    }
    Ok(file)
}

pub(crate) fn read_regular_bounded(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let file = open_regular_nofollow(path)?;
    read_opened_regular_bounded(file, max_bytes)
}

pub(crate) fn read_opened_regular_bounded(
    file: std::fs::File,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    use std::io::Read;

    let meta = file.metadata()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected regular file",
        ));
    }
    if meta.len() > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum read size ({max_bytes} bytes)"),
        ));
    }
    let mut bytes = Vec::new();
    file.take((max_bytes.saturating_add(1)) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum read size ({max_bytes} bytes)"),
        ));
    }
    Ok(bytes)
}

pub(crate) fn copy_private_file(from: &Path, to: &Path) -> io::Result<()> {
    let bytes = std::fs::read(from)?;
    write_private_bytes(to, &bytes)
}

pub(crate) fn sync_parent_dir(path: &Path) -> io::Result<()> {
    check_parent_sync_fault(path)?;
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            Some(_) => Path::new("."),
            None => return Ok(()),
        };
        let dir = std::fs::File::open(parent)?;
        dir.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(any(test, feature = "test-support"))]
fn check_parent_sync_fault(path: &Path) -> io::Result<()> {
    if fault::take_fail_parent_sync(path) {
        return Err(io::Error::other("injected parent directory sync failure"));
    }
    Ok(())
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn check_parent_sync_fault(_path: &Path) -> io::Result<()> {
    Ok(())
}

macro_rules! define_path_fault_check {
    ($fn_name:ident) => {
        #[cfg(any(test, feature = "test-support"))]
        pub(crate) fn $fn_name(path: &Path) -> bool {
            fault::$fn_name(path)
        }

        #[cfg(not(any(test, feature = "test-support")))]
        #[inline(always)]
        pub(crate) fn $fn_name(_path: &Path) -> bool {
            false
        }
    };
}

define_path_fault_check!(take_fail_history_sync);
define_path_fault_check!(take_short_append);
define_path_fault_check!(take_fail_reopen_after_rewrite);
define_path_fault_check!(take_fail_route_save);
define_path_fault_check!(take_fail_remove);
define_path_fault_check!(take_fail_waiting_preopen);
define_path_fault_check!(take_fail_atomic_replace);

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn take_fail_history_reaper_start() -> bool {
    fault::take_fail_history_reaper_start()
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
pub(crate) fn take_fail_history_reaper_start() -> bool {
    false
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn take_fail_history_close(path: &Path) -> Option<&'static str> {
    fault::take_fail_history_close(path)
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
pub(crate) fn take_fail_history_close(_path: &Path) -> Option<&'static str> {
    None
}

#[cfg(any(test, feature = "test-support"))]
fn observe_history_stream_write() {
    fault::HISTORY_STREAM_WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn observe_history_stream_write() {}

#[cfg(any(test, feature = "test-support"))]
fn maybe_inject_stream_write_failure(
    path: &Path,
    file: &mut std::fs::File,
    bytes: &[u8],
) -> Option<io::Result<()>> {
    use std::io::Write;
    let failure = fault::take_stream_failure(path)?;
    let result = match failure {
        fault::StreamFailure::Partial | fault::StreamFailure::Panic => {
            if let Err(err) = file.write_all(&bytes[..(bytes.len() / 2).max(1)]) {
                return Some(Err(err));
            }
            crate::lease::pause_history_stream_write(path);
            if matches!(failure, fault::StreamFailure::Panic) {
                panic!("injected history IO panic");
            }
            Err(io::Error::other("injected stream partial write"))
        }
        fault::StreamFailure::Flush => {
            if let Err(err) = file.write_all(bytes) {
                return Some(Err(err));
            }
            if let Err(err) = file.flush() {
                return Some(Err(err));
            }
            Err(io::Error::other("injected stream flush failure"))
        }
    };
    Some(result)
}

#[cfg(not(any(test, feature = "test-support")))]
#[inline(always)]
fn maybe_inject_stream_write_failure(
    _path: &Path,
    _file: &mut std::fs::File,
    _bytes: &[u8],
) -> Option<io::Result<()>> {
    None
}

#[cfg(any(test, feature = "test-support"))]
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
mod measurement_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handle::ChatStateHandle;

    const SENTINEL: &str = "SECRET_PAYLOAD_SHOULD_NOT_APPEAR";

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_delete_still_settles_the_admitted_image_unlink() {
        use crate::lease::{arm_writer_pause_for_test, WriterPause, WriterPauseGate};
        use std::sync::Arc;
        use std::time::Duration;

        struct ReleaseOnDrop(WriterPauseGate);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                self.0.release();
            }
        }

        struct Case {
            pause: ReleaseOnDrop,
            session: PathBuf,
            remaining_link: PathBuf,
            later_artifact: PathBuf,
            budget: Arc<protocol::ContentBudget>,
            reserved: usize,
            descendant: bool,
            unlinked_first: bool,
            waiter: tokio::task::JoinHandle<io::Result<()>>,
            _home: tempfile::TempDir,
        }

        let mut cases = Vec::new();
        for (descendant, unlinked_first) in [(false, false), (true, false), (false, true)] {
            let home = tempfile::tempdir().unwrap();
            let session = home.path().join("session.jsonl");
            std::fs::write(&session, b"fixture").unwrap();
            let image_session = if descendant {
                let tree = subagent_dir_for(&session).unwrap();
                std::fs::create_dir_all(&tree).unwrap();
                tree.join("child.jsonl")
            } else {
                session.clone()
            };
            let client_dir = crate::client_content::client_dir_for(&session);
            std::fs::create_dir(&client_dir).unwrap();
            let later_artifact = client_dir.join("later");
            std::fs::write(&later_artifact, b"still owned").unwrap();
            let store = Arc::new(crate::SessionImageStore::open(&image_session).unwrap());
            let budget = protocol::ContentBudget::new(1, 4096);
            let mut images = crate::StagedImages::new(store).with_cleanup_budget(budget.clone());
            let image = images
                .store(&protocol::FittedImage {
                    bytes: b"image fixture".to_vec(),
                    mime: "image/png",
                    width: 1,
                    height: 1,
                    decoded_width: 1,
                    decoded_height: 1,
                })
                .unwrap();
            let remaining_link = image.with_extension("retained");
            std::fs::hard_link(&image, &remaining_link).unwrap();
            assert!(images.reclaim().is_err());
            let reserved = budget.snapshot().bytes;
            assert_ne!(reserved, 0);
            let mutation = if descendant {
                remaining_link.clone()
            } else {
                crate::images::image_dir_for(&image_session)
            };
            let point = if unlinked_first {
                WriterPause::ImageUnlinkComplete
            } else {
                WriterPause::ImageUnlink
            };
            let pause = ReleaseOnDrop(arm_writer_pause_for_test(&mutation, point));
            let task_session = session.clone();
            let generation = CANCELLED_DELETES.load(Ordering::SeqCst);
            let waiter = tokio::spawn(async move { remove_session_artifacts(&task_session).await });
            tokio::time::timeout(Duration::from_secs(2), pause.0.wait_entered())
                .await
                .unwrap();
            assert_eq!(remaining_link.is_file(), !unlinked_first);
            if !unlinked_first || CANCELLED_DELETES.load(Ordering::SeqCst) == generation {
                assert_eq!(budget.snapshot().bytes, reserved);
            }
            cases.push(Case {
                pause,
                session,
                remaining_link,
                later_artifact,
                budget,
                reserved,
                descendant,
                unlinked_first,
                waiter,
                _home: home,
            });
        }
        for case in &cases {
            case.waiter.abort();
        }
        for case in &mut cases {
            assert!((&mut case.waiter).await.unwrap_err().is_cancelled());
            assert_eq!(case.remaining_link.is_file(), !case.unlinked_first);
            let expected = if case.unlinked_first {
                0
            } else {
                case.reserved
            };
            assert_eq!(case.budget.snapshot().bytes, expected);
        }
        for case in cases.iter().rev() {
            case.pause.0.release();
            tokio::time::timeout(Duration::from_secs(2), async {
                while case.budget.snapshot().bytes != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(!case.remaining_link.exists());
            assert_eq!(case.session.is_file(), case.descendant);
            assert_eq!(std::fs::read(&case.later_artifact).unwrap(), b"still owned");
            if case.descendant {
                let root = &cases[0];
                assert_eq!(root.budget.snapshot().bytes, root.reserved);
                assert!(root.remaining_link.is_file());
            }
        }
    }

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
                creation_source: None,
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
                    ConversationItem::ToolResult(tr) if tr.content == protocol::INTERRUPTED_TOOL_RESULT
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
            phase: None,
            responses_tool_ids_paired: None,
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

    #[tokio::test]
    async fn remove_session_artifacts_deletes_tasks_sidecar_before_jsonl_and_preserves_jsonl_on_sidecar_failure(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session_with_tasks.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        let meta = crate::usage::meta_path_for(&session);
        std::fs::write(&meta, "{\"schema_version\":2}\n").unwrap();

        let tasks_dir = tools::task_dir_for(&session);
        std::fs::create_dir_all(&tasks_dir).unwrap();
        let task_log = tasks_dir.join("task1.log");
        std::fs::write(&task_log, "task log output\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Make tasks_dir read-only so deletion of task1.log fails with PermissionDenied
            std::fs::set_permissions(&tasks_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

            let res = remove_session_artifacts(&session).await;
            assert!(
                res.is_err(),
                "expected remove_session_artifacts to fail when tasks sidecar cannot be deleted"
            );

            // On failure, session.jsonl and .meta.json MUST be preserved intact!
            assert!(
                session.exists(),
                "session.jsonl must remain intact when tasks deletion fails"
            );
            assert!(
                meta.exists(),
                ".meta.json must remain intact when tasks deletion fails"
            );

            // Restore write permission on tasks_dir so cleanup can proceed
            std::fs::set_permissions(&tasks_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Now run normal removal; verify it cleans everything including .tasks/
        let res = remove_session_artifacts(&session).await;
        assert!(res.is_ok(), "normal removal must succeed: {:?}", res.err());
        assert!(!session.exists(), "session.jsonl should be removed");
        assert!(!meta.exists(), ".meta.json should be removed");
        assert!(!tasks_dir.exists(), ".tasks directory should be removed");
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
    async fn direct_route_append_separates_complete_and_malformed_v3_eof() {
        let dir = tempfile::tempdir().unwrap();
        for tail in [
            &user_line("complete row").into_bytes()[..],
            &b"{\"broken\":"[..],
            &b"\xff\xfe"[..],
        ] {
            let path = dir.path().join("synthetic.jsonl");
            let mut bytes = b"{\"schema_version\":3}\n".to_vec();
            bytes.extend_from_slice(tail);
            std::fs::write(&path, &bytes).unwrap();
            let (version, mut expected) = read_jsonl(&path).unwrap();
            append_route_item(&path, sample_route(None)).await.unwrap();
            expected.push(ConversationItem::Route(sample_route(None)));
            let written = std::fs::read(&path).unwrap();
            assert!(written.starts_with(&bytes));
            assert_eq!(written.get(bytes.len()), Some(&b'\n'));
            assert_eq!(read_jsonl(&path).unwrap(), (version, expected));
        }
    }

    #[tokio::test]
    async fn direct_route_append_oversize_leaves_unterminated_v3_history_byte_exact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic.jsonl");
        let original = b"{\"schema_version\":3}\n{\"broken\":";
        std::fs::write(&path, original).unwrap();
        let mut route = sample_route(None);
        route.model = "x".repeat(MAX_JSONL_LINE_BYTES);
        assert!(matches!(
            append_route_item(&path, route).await,
            Err(ChatError::OversizedJsonlItem { .. })
        ));
        assert!(std::fs::read(path).unwrap() == original);
    }

    #[tokio::test]
    async fn direct_route_append_keeps_unterminated_unknown_rows_and_their_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic.jsonl");
        let store = crate::ClientContentStore::open(&path).unwrap();
        let stage = store
            .stage(vec![
                serde_json::json!({"type":"text","text":"local fixture"}),
            ])
            .await
            .unwrap();
        let prepared = store.publish_ready(stage).await.unwrap();
        let sidecar = store.resolve(prepared.content_ref()).unwrap();
        let system = serde_json::to_string(&ConversationItem::system("system")).unwrap();
        let original = format!(
            "{{\"schema_version\":3}}\n{system}\n{{\"content_ref\":{}",
            serde_json::to_string(prepared.content_ref()).unwrap(),
        );
        drop(prepared);
        std::fs::write(&path, &original).unwrap();
        append_route_item(&path, sample_route(None)).await.unwrap();
        let written = std::fs::read(&path).unwrap();
        assert!(written.starts_with(original.as_bytes()));
        assert_eq!(written.get(original.len()), Some(&b'\n'));
        let actor = crate::ChatStateHandle::load(path.clone(), "system".into())
            .await
            .unwrap();
        assert!(sidecar.is_file());
        assert!(actor
            .items()
            .await
            .unwrap()
            .contains(&ConversationItem::Route(sample_route(None))));
        actor
            .replace_items(vec![
                ConversationItem::system("system"),
                ConversationItem::Route(sample_route(None)),
                ConversationItem::user("new item in atomic rewrite"),
            ])
            .await
            .unwrap();
        actor.shutdown_history().await.unwrap();
        let (_, original_raw) = original.rsplit_once('\n').unwrap();
        let current = std::fs::read(&path).unwrap();
        assert!(current
            .windows(original_raw.len())
            .any(|bytes| bytes == original_raw.as_bytes()));
        let actor = crate::ChatStateHandle::load(path, "system".into())
            .await
            .unwrap();
        assert!(sidecar.is_file());
        actor.shutdown_history().await.unwrap();
    }

    #[tokio::test]
    async fn route_append_write_failure_leaves_unterminated_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic.jsonl");
        let original = b"{\"schema_version\":3}\n{\"broken\":";
        std::fs::write(&path, original).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let mut read_only = tokio::fs::File::from_std(file);
        let result = write_item_after_separator(
            &mut read_only,
            &ConversationItem::Route(sample_route(None)),
            true,
        )
        .await;
        assert!(matches!(result, Err(ChatError::Io(_))));
        assert!(std::fs::read(path).unwrap() == original);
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
                ConversationItem::ToolResult(result) if result.content == protocol::INTERRUPTED_TOOL_RESULT
            )),
            "{items:?}"
        );
        chat.shutdown_history().await.unwrap();
        drop(chat);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn fill_missing_tool_results_inserts_before_following_agent_message() {
        let mut items = vec![
            ConversationItem::system("sys"),
            ConversationItem::indexed_user("u1", 1),
            ConversationItem::assistant(
                "calling",
                vec![
                    protocol::ToolCall {
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: "{}".into(),
                    },
                    protocol::ToolCall {
                        id: "c2".into(),
                        name: "bash".into(),
                        arguments: "{}".into(),
                    },
                ],
            ),
            ConversationItem::tool_result("c1", "ok"),
            ConversationItem::AgentMessage(protocol::AgentMessageItem {
                notice_seq: 1,
                message_id: "m1".into(),
                sender_session_id: "s-parent".into(),
                sender_path: "/root".into(),
                recipient_session_id: "s-child".into(),
                recipient_path: "/root/worker".into(),
                kind: protocol::AgentMessageKind::Followup,
                turn_id: None,
                status: None,
                body: "follow up".into(),
                background_tasks: None,
                truncated: false,
            }),
        ];
        let repaired = fill_missing_tool_results(&mut items);
        assert_eq!(repaired, 1);
        let c2_idx = items
            .iter()
            .position(|i| matches!(i, ConversationItem::ToolResult(tr) if tr.tool_call_id == "c2"))
            .expect("synthesized c2 tool result");
        let agent_idx = items
            .iter()
            .position(|i| matches!(i, ConversationItem::AgentMessage(_)))
            .expect("agent message kept");
        assert!(
            c2_idx < agent_idx,
            "synthesized ToolResult for c2 must be inserted before following AgentMessage, got c2={c2_idx}, agent={agent_idx}"
        );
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

    #[tokio::test]
    async fn v4_schema_header_is_single_field_and_rejects_downgrade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4.jsonl");
        let wm = crate::IdentityWatermark {
            version: crate::IDENTITY_WATERMARK_VERSION,
            namespace: "0123456789abcdef0123456789abcdef".into(),
            history_epoch: 0,
            next_sequence: 1,
        };
        let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("hi"),
        ];
        let batches = vec![None, None];
        let bindings = vec![None, None];
        write_jsonl_file_atomic_keeping_raw_v4(
            &path,
            &items,
            &[],
            V4WriteView {
                version_floor: JSONL_SCHEMA_VERSION,
                watermark: Some(&wm),
                tool_batches: &batches,
                tool_result_bindings: &bindings,
            },
        )
        .await
        .unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let first_line = text.lines().next().unwrap();
        assert_eq!(first_line, r#"{"schema_version":4}"#);
        let header_val: serde_json::Value = serde_json::from_str(first_line).unwrap();
        assert_eq!(header_val.as_object().unwrap().len(), 1);

        let err = read_history_transcript_with_max(&path, false, ROUTE_SCHEMA_VERSION)
            .err()
            .expect("v3 reader must reject v4 schema");
        assert!(
            matches!(
                err,
                ChatError::UnsupportedSchema {
                    found: 4,
                    supported: 3
                }
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn v2_and_v3_append_route_item_keep_threshold_three() {
        let dir = tempfile::tempdir().unwrap();
        let v2_path = dir.path().join("v2.jsonl");
        let sys = ConversationItem::system("sys");
        write_jsonl_file(&v2_path, std::slice::from_ref(&sys))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&v2_path)
                .unwrap()
                .lines()
                .next()
                .unwrap(),
            r#"{"schema_version":2}"#
        );
        append_route_item(&v2_path, sample_route(None))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&v2_path)
                .unwrap()
                .lines()
                .next()
                .unwrap(),
            r#"{"schema_version":3}"#
        );
        // Second route on v3 stays at 3.
        append_route_item(&v2_path, sample_route(Some(protocol::ThinkingLevel::Low)))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&v2_path)
                .unwrap()
                .lines()
                .next()
                .unwrap(),
            r#"{"schema_version":3}"#
        );

        // V4 stays at 4 on append_route_item (never downgraded to 3).
        let v4_path = dir.path().join("v4.jsonl");
        let wm = crate::IdentityWatermark {
            version: crate::IDENTITY_WATERMARK_VERSION,
            namespace: "fedcba9876543210fedcba9876543210".into(),
            history_epoch: 0,
            next_sequence: 1,
        };
        write_jsonl_file_atomic_keeping_raw_v4(
            &v4_path,
            &[sys],
            &[],
            V4WriteView {
                version_floor: JSONL_SCHEMA_VERSION,
                watermark: Some(&wm),
                tool_batches: &[None],
                tool_result_bindings: &[None],
            },
        )
        .await
        .unwrap();
        append_route_item(&v4_path, sample_route(None))
            .await
            .unwrap();
        let loaded = read_jsonl_transcript(&v4_path).unwrap();
        assert_eq!(loaded.version, 4);
        assert_eq!(loaded.watermark.as_ref().unwrap().namespace, wm.namespace);
        assert!(loaded
            .items
            .iter()
            .any(|i| matches!(i, ConversationItem::Route(_))));

        let _active_lease = crate::SessionWriteLease::acquire(&v4_path).unwrap();
        let err = append_route_item(&v4_path, sample_route(None))
            .await
            .unwrap_err();
        assert!(matches!(err, ChatError::WriterActive), "{err:?}");
    }

    #[tokio::test]
    async fn v4_corrupt_or_truncated_transcript_fails_closed_without_touching_disk() {
        let dir = tempfile::tempdir().unwrap();
        let wm_line = r#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":1}"#;
        let sys_line = serde_json::to_string(&ConversationItem::system("old-sys")).unwrap();

        let cases: &[(&str, &[u8])] = &[
            (
                "missing-watermark",
                format!("{{\"schema_version\":4}}\n{sys_line}\n").leak().as_bytes(),
            ),
            (
                "corrupt-json",
                format!("{{\"schema_version\":4}}\n{wm_line}\n{sys_line}\n{{\"broken\n")
                    .leak()
                    .as_bytes(),
            ),
            (
                "orphaned-batch",
                format!(
                    "{{\"schema_version\":4}}\n{wm_line}\n{sys_line}\n{{\"type\":\"tool_batch_identity\",\"version\":1,\"batch_id\":\"b:0123456789abcdef0123456789abcdef:1\",\"turn_id\":\"t1\",\"executor_id\":\"e1\",\"history_epoch\":0,\"mode\":\"normal\",\"assistant_count\":1,\"entries\":[]}}\n"
                )
                .leak()
                .as_bytes(),
            ),
            (
                "bad-acp-identity",
                format!(
                    "{{\"schema_version\":4}}\n{wm_line}\n{sys_line}\n{{\"type\":\"tool_result\",\"tool_call_id\":\"c1\",\"content\":\"ok\",\"acp_identity\":123}}\n"
                )
                .leak()
                .as_bytes(),
            ),
            (
                "non-utf8",
                b"{\"schema_version\":4}\n{\"type\":\"identity_watermark\",\"version\":1,\"namespace\":\"0123456789abcdef0123456789abcdef\",\"history_epoch\":0,\"next_sequence\":1}\n\xff\xfe\n",
            ),
        ];

        for (name, bytes) in cases {
            let path = dir.path().join(format!("{name}.jsonl"));
            std::fs::write(&path, bytes).unwrap();
            let err = crate::handle::ChatStateHandle::load(path.clone(), "new-sys".into())
                .await
                .map(|_| ())
                .unwrap_err();
            assert!(
                matches!(err, ChatError::PersistenceFailed(_)),
                "{name}: unexpected error {err}"
            );
            assert_eq!(
                std::fs::read(&path).unwrap(),
                *bytes,
                "{name}: corrupt v4 load must preserve disk bytes untouched before system/env/sweep"
            );
        }
    }

    #[tokio::test]
    async fn legacy_damage_is_archived_before_v4_upgrade_and_reload() {
        for version in [2, 3] {
            for append_first in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("session.jsonl");
                let tail = r#"{"type":"user","content":"torn"#;
                std::fs::write(&path, format!(
                    "{{\"schema_version\":{version}}}\n{{\"type\":\"system\",\"content\":\"sys\"}}\nbad row\n{}\n{tail}",
                    user_line("keep")
                )).unwrap();
                let h = crate::ChatStateHandle::load(path.clone(), "sys".into())
                    .await
                    .unwrap();
                if append_first {
                    h.push_user_message("before upgrade".into()).await.unwrap();
                }
                h.push_item(ConversationItem::TurnAborted(protocol::TurnAbortedItem {
                    reason: "interrupted".into(),
                }))
                .await
                .unwrap();
                h.push_user_message("after upgrade".into()).await.unwrap();
                h.shutdown_history().await.unwrap();
                drop(h);
                let transcript = read_history_transcript(&path, true).unwrap();
                assert_eq!(transcript.version, 4);
                assert!(!transcript.has_malformed_rows);
                let h = crate::ChatStateHandle::load(path.clone(), "sys".into())
                    .await
                    .unwrap();
                for expected in ["keep", "after upgrade"] {
                    assert!(h.items().await.unwrap().iter().any(|i| matches!(i,
                        ConversationItem::User(u) if u.content == expected)));
                }
                let backups: Vec<_> = std::fs::read_dir(dir.path())
                    .unwrap()
                    .flatten()
                    .filter(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .starts_with("session.jsonl.torn-")
                    })
                    .map(|e| std::fs::read_to_string(e.path()).unwrap())
                    .collect();
                assert_eq!(
                    backups,
                    [format!(
                        "bad row\n{tail}{}",
                        if append_first { "\n" } else { "" }
                    )]
                );
            }
        }
    }

    #[test]
    fn v4_rejects_identifiable_torn_identity_strings_only_at_top_level() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let wm = r#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":1}"#;
        for (prefix, token, min) in [
            (r#"{"type":""#, "identity_watermark", 1),
            (r#"{"type":""#, "tool_batch_identity", 6),
            (
                r#"{"type":"tool_result","tool_call_id":"c","content":"ok",""#,
                "acp_identity",
                3,
            ),
        ] {
            for end in min..=token.len() {
                let fragment = &token[..end];
                let original = format!("{{\"schema_version\":4}}\n{wm}\n{prefix}{fragment}");
                std::fs::write(&path, &original).unwrap();
                assert!(read_history_for_append(&path).is_err(), "{fragment}");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
                for ordinary in [r#"{"type":"user","content":""#, r#"{"nested":{"type":""#] {
                    assert!(recoverable_v4_fragment(
                        format!("{ordinary}{fragment}").as_bytes()
                    ));
                }
            }
        }
        assert!(recoverable_v4_fragment(br#"{"type":"tool_"#));
    }

    #[test]
    fn v4_invalid_identity_at_eof_is_not_a_recoverable_fragment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.jsonl");
        let wm = r#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":1}"#;
        for tail in [
            r#"{"type":"identity_watermark","version":0}"#,
            r#"{"type":"tool_batch_identity","entries":[]}"#,
            r#"{"type":"tool_result","tool_call_id":"c","content":"ok","acp_identity":123}"#,
            r#"{"type":"tool_batch_identity","version":"#,
            r#"{ "version": 1, "type": "tool_batch_identity", "entries": ["#,
            r#"{"type":"tool_result","tool_call_id":"c","content":"ok","acp_identity":{"#,
        ] {
            let bytes = format!("{{\"schema_version\":4}}\n{wm}\n{tail}");
            std::fs::write(&path, &bytes).unwrap();
            assert!(read_history_for_append(&path).is_err(), "{tail}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        }
    }

    #[tokio::test]
    async fn v4_unterminated_malformed_json_tail_is_recovered_and_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4-tail.jsonl");
        let wm_line = r#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":1}"#;
        let sys_line = serde_json::to_string(&ConversationItem::system("old-sys")).unwrap();
        let user = user_line("keep before crash");
        let original =
            format!("{{\"schema_version\":4}}\n{wm_line}\n{sys_line}\n{user}\n{{\"broken\":");
        std::fs::write(&path, &original).unwrap();
        assert!(matches!(
            crate::inspect_resume_log(&path),
            crate::ResumeEligibility::Resumable(_)
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let chat = crate::handle::ChatStateHandle::load(path.clone(), "new-sys".into())
            .await
            .unwrap();
        chat.push_user_message("after recovery".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let reopened = crate::handle::ChatStateHandle::load(path.clone(), "new-sys".into())
            .await
            .unwrap();
        assert!(reopened.items().await.unwrap().iter().any(|item| matches!(
            item,
            ConversationItem::User(user) if user.content == "after recovery"
        )));
        reopened.shutdown_history().await.unwrap();
        let archive = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().contains(".torn-"))
            .unwrap();
        assert_eq!(std::fs::read(archive.path()).unwrap(), br#"{"broken":"#);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"{\"type\":\"user\",\"content\":\"\xe4");
        std::fs::write(&path, bytes).unwrap();
        append_route_item(&path, sample_route(None)).await.unwrap();
        let loaded = read_jsonl_transcript(&path).unwrap();
        assert!(matches!(
            loaded.items.last(),
            Some(ConversationItem::Route(_))
        ));
        assert!(loaded.watermark.is_some());
        remove_session_artifacts(&path).await.unwrap();
        assert!(!archive.path().exists());
    }

    #[test]
    fn v4_newline_terminated_malformed_json_remains_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4-middle-corrupt.jsonl");
        let wm_line = r#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":1}"#;
        let sys_line = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let user_line = serde_json::to_string(&ConversationItem::user("after")).unwrap();
        std::fs::write(
            &path,
            format!(
                "{{\"schema_version\":4}}\n{wm_line}\n{sys_line}\n{{\"broken\":\n{user_line}\n"
            ),
        )
        .unwrap();

        let error = match read_history_transcript(&path, true) {
            Ok(_) => panic!("newline-terminated malformed JSON must be rejected"),
            Err(error) => error,
        };
        assert!(matches!(error, ChatError::PersistenceFailed(_)), "{error}");
    }

    #[test]
    fn v4_rejects_unknown_fields_in_batch_entries_and_acp_identity() {
        let dir = tempfile::tempdir().unwrap();
        let wm_line = r#"{"type":"identity_watermark","version":1,"namespace":"0123456789abcdef0123456789abcdef","history_epoch":0,"next_sequence":2}"#;
        let sys_line = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let asst_line = serde_json::to_string(&ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        ))
        .unwrap();

        let bad_entry_path = dir.path().join("bad_entry.jsonl");
        let bad_batch_line = r#"{"type":"tool_batch_identity","version":1,"batch_id":"b:0123456789abcdef0123456789abcdef:1","turn_id":"t1","executor_id":"e1","history_epoch":0,"mode":"normal","assistant_count":1,"entries":[{"assistant_offset":0,"raw_index":0,"provider_call_id":"c1","selected":true,"display_id":"tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:1","sequence":1,"extra_entry_field":true}]}"#;
        std::fs::write(
            &bad_entry_path,
            format!(
                "{{\"schema_version\":4}}\n{wm_line}\n{sys_line}\n{asst_line}\n{bad_batch_line}\n"
            ),
        )
        .unwrap();
        let err = read_jsonl_transcript(&bad_entry_path)
            .err()
            .expect("must fail closed on unknown entry field");
        assert!(matches!(err, ChatError::PersistenceFailed(_)), "{err}");

        let bad_binding_path = dir.path().join("bad_binding.jsonl");
        let ok_batch_line = r#"{"type":"tool_batch_identity","version":1,"batch_id":"b:0123456789abcdef0123456789abcdef:1","turn_id":"t1","executor_id":"e1","history_epoch":0,"mode":"normal","assistant_count":1,"entries":[{"assistant_offset":0,"raw_index":0,"provider_call_id":"c1","selected":true,"display_id":"tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:1","sequence":1}]}"#;
        let bad_result_line = r#"{"type":"tool_result","tool_call_id":"c1","content":"ok","acp_identity":{"version":1,"batch_id":"b:0123456789abcdef0123456789abcdef:1","assistant_offset":0,"raw_index":0,"display_id":"tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:1","provider_call_id":"c1","source":"observed","unexpected":42}}"#;
        std::fs::write(
            &bad_binding_path,
            format!("{{\"schema_version\":4}}\n{wm_line}\n{sys_line}\n{asst_line}\n{ok_batch_line}\n{bad_result_line}\n"),
        )
        .unwrap();
        let err = read_jsonl_transcript(&bad_binding_path)
            .err()
            .expect("must fail closed on unknown acp_identity field");
        assert!(matches!(err, ChatError::PersistenceFailed(_)), "{err}");
    }

    #[tokio::test]
    async fn v4_borrowed_tool_result_binding_serialization_matches_expected_json_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("borrowed_roundtrip.jsonl");
        let wm = crate::IdentityWatermark {
            version: crate::IDENTITY_WATERMARK_VERSION,
            namespace: "0123456789abcdef0123456789abcdef".into(),
            history_epoch: 0,
            next_sequence: 2,
        };
        let asst = ConversationItem::assistant(
            "",
            vec![protocol::ToolCall {
                id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            }],
        );
        let batch = crate::ToolBatchRecord {
            version: crate::TOOL_BATCH_IDENTITY_VERSION,
            batch_id: "b:0123456789abcdef0123456789abcdef:1".into(),
            turn_id: "t1".into(),
            executor_id: "e1".into(),
            history_epoch: 0,
            mode: crate::ToolBatchMode::Normal,
            assistant_count: 1,
            entries: vec![crate::ToolBatchCallEntry {
                assistant_offset: 0,
                raw_index: 0,
                provider_call_id: "c1".into(),
                selected: true,
                display_id: Some("tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:1".into()),
                sequence: Some(1),
            }],
        };
        let tr = ConversationItem::ToolResult(protocol::ToolResultItem {
            tool_call_id: "c1".into(),
            content: "hello".into(),
            images: vec![protocol::ImageRef::Url {
                url: "https://example.com/a.png".into(),
            }],
            ok: Some(true),
            display: Some(serde_json::json!({"summary": "done"})),
            outcome: Some(protocol::InvocationOutcome::Succeeded),
            control: None,
        });
        let binding = crate::ToolResultBinding {
            version: crate::TOOL_RESULT_BINDING_VERSION,
            batch_id: batch.batch_id.clone(),
            assistant_offset: 0,
            raw_index: 0,
            display_id: "tool:v4:0123456789abcdef0123456789abcdef:2:e1:0:1".into(),
            provider_call_id: "c1".into(),
            source: crate::ToolResultSource::Observed,
        };

        let budget = protocol::ContentBudget::new(64, 1024 * 1024);
        let workspace = protocol::ContentWorkspace::reserve(&budget, 64 * 1024).unwrap();
        let owned =
            serialize_jsonl_item_with_binding_owned(&tr, Some(&binding), &workspace).unwrap();
        let mut expected_val = serde_json::to_value(&tr).unwrap();
        expected_val.as_object_mut().unwrap().insert(
            "acp_identity".into(),
            serde_json::to_value(&binding).unwrap(),
        );
        let actual_val: serde_json::Value = serde_json::from_slice(&owned.line).unwrap();
        assert_eq!(actual_val, expected_val);

        let items = vec![ConversationItem::system("sys"), asst, tr.clone()];
        write_jsonl_file_atomic_keeping_raw_v4(
            &path,
            &items,
            &[],
            V4WriteView {
                version_floor: JSONL_SCHEMA_VERSION,
                watermark: Some(&wm),
                tool_batches: &[None, Some(batch), None],
                tool_result_bindings: &[None, None, Some(binding.clone())],
            },
        )
        .await
        .unwrap();
        let loaded = read_jsonl_transcript(&path).unwrap();
        assert_eq!(loaded.items, items);
        assert_eq!(loaded.tool_result_bindings[2].as_ref(), Some(&binding));
    }

    #[tokio::test]
    async fn v4_non_acp_session_without_watermark_rewrites_and_reloads_after_dropping_v4_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("non_acp_v4.jsonl");
        let agent_msg = ConversationItem::AgentMessage(protocol::AgentMessageItem {
            notice_seq: 1,
            message_id: "m1".into(),
            sender_session_id: "s1".into(),
            sender_path: "/root".into(),
            recipient_session_id: "s2".into(),
            recipient_path: "/root/worker".into(),
            kind: protocol::AgentMessageKind::Followup,
            turn_id: None,
            status: None,
            body: "hello".into(),
            background_tasks: None,
            truncated: false,
        });
        let initial = vec![
            ConversationItem::system("sys"),
            agent_msg,
            ConversationItem::assistant("done", vec![]),
        ];
        write_jsonl_file_atomic(&path, &initial).await.unwrap();
        let loaded = read_jsonl_transcript(&path).unwrap();
        assert_eq!(loaded.version, JSONL_SCHEMA_VERSION);
        assert!(loaded.watermark.is_none());

        let compacted = vec![
            ConversationItem::system("sys"),
            ConversationItem::assistant("compacted summary", vec![]),
        ];
        write_jsonl_file_atomic_keeping_raw_v4(
            &path,
            &compacted,
            &[],
            V4WriteView {
                version_floor: JSONL_SCHEMA_VERSION,
                watermark: None,
                tool_batches: &[None, None],
                tool_result_bindings: &[None, None],
            },
        )
        .await
        .unwrap();
        let reloaded = read_jsonl_transcript(&path).unwrap();
        assert!(reloaded.version < JSONL_SCHEMA_VERSION);
        assert_eq!(reloaded.items, compacted);
    }

    #[test]
    fn visit_history_records_break_skips_finish_and_eof_validation() {
        struct BreakAfterFirstUser {
            saw_user: bool,
            finished: bool,
        }

        impl HistoryRecordSink for BreakAfterFirstUser {
            fn record(
                &mut self,
                record: DecodedHistoryRecord,
            ) -> ChatResult<std::ops::ControlFlow<()>> {
                if let DecodedHistoryRecord::Item { item, .. } = record {
                    if matches!(&*item, ConversationItem::User(_)) {
                        self.saw_user = true;
                        return Ok(std::ops::ControlFlow::Break(()));
                    }
                }
                Ok(std::ops::ControlFlow::Continue(()))
            }

            fn finish(&mut self) -> ChatResult<()> {
                self.finished = true;
                Err(ChatError::PersistenceFailed(
                    "finish must not run on Break".into(),
                ))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("break_early.jsonl");
        let sys = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let user = serde_json::to_string(&ConversationItem::user("first")).unwrap();
        // Follow with corrupt v4 content that would fail if reading continued.
        std::fs::write(
            &path,
            format!("{{\"schema_version\":4}}\n{sys}\n{user}\n{{\"broken\":\n"),
        )
        .unwrap();

        let mut sink = BreakAfterFirstUser {
            saw_user: false,
            finished: false,
        };
        visit_history_records(&path, JSONL_SCHEMA_VERSION, &mut sink).unwrap();
        assert!(sink.saw_user);
        assert!(!sink.finished);
    }

    #[test]
    fn visit_history_records_cancellable_stops_inside_bounded_loop_and_does_not_finish() {
        use std::cell::Cell;

        struct CancelOnSecondRecordSink {
            records: usize,
            finished: bool,
            cancel_flag: std::rc::Rc<Cell<bool>>,
        }

        impl HistoryRecordSink for CancelOnSecondRecordSink {
            fn record(
                &mut self,
                record: DecodedHistoryRecord,
            ) -> ChatResult<std::ops::ControlFlow<()>> {
                if let DecodedHistoryRecord::Item { .. } = record {
                    self.records += 1;
                    if self.records == 1 {
                        self.cancel_flag.set(true);
                    }
                }
                Ok(std::ops::ControlFlow::Continue(()))
            }

            fn finish(&mut self) -> ChatResult<()> {
                self.finished = true;
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cancel_during_visit.jsonl");
        let sys = serde_json::to_string(&ConversationItem::system("sys")).unwrap();
        let user = serde_json::to_string(&ConversationItem::user("first")).unwrap();
        std::fs::write(
            &path,
            format!("{{\"schema_version\":4}}\n{sys}\n{user}\n{{\"broken\":\n"),
        )
        .unwrap();

        let cancel_flag = std::rc::Rc::new(Cell::new(false));
        let mut sink = CancelOnSecondRecordSink {
            records: 0,
            finished: false,
            cancel_flag: std::rc::Rc::clone(&cancel_flag),
        };
        let outcome =
            visit_history_records_cancellable(&path, JSONL_SCHEMA_VERSION, &mut sink, &mut || {
                cancel_flag.get()
            })
            .expect("cancellation must return Ok(Cancelled) instead of corrupt tail error");
        assert_eq!(outcome, ScanOutcome::Cancelled);
        assert_eq!(sink.records, 1);
        assert!(!sink.finished);

        // Also cancel mid-line inside `read_bounded_jsonl_line_with_limit_cancellable` across fills.
        struct ChunkedReader<'a> {
            data: &'a [u8],
            pos: usize,
            cancel: std::rc::Rc<Cell<bool>>,
            chunks_read: usize,
        }
        impl io::Read for ChunkedReader<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let take = out.len().min(8).min(self.data.len() - self.pos);
                out[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
                self.pos += take;
                self.chunks_read += 1;
                if self.chunks_read == 1 {
                    self.cancel.set(true);
                }
                Ok(take)
            }
        }
        let cancel_mid_line = std::rc::Rc::new(Cell::new(false));
        let line_bytes = b"{\"type\":\"user\",\"content\":\"0123456789abcdef\"}\n";
        let mut reader = io::BufReader::with_capacity(
            8,
            ChunkedReader {
                data: line_bytes,
                pos: 0,
                cancel: std::rc::Rc::clone(&cancel_mid_line),
                chunks_read: 0,
            },
        );
        let mut buf = Vec::new();
        let line_outcome = read_bounded_jsonl_line_with_limit_cancellable(
            &mut reader,
            &mut buf,
            MAX_JSONL_LINE_BYTES,
            &mut || cancel_mid_line.get(),
        )
        .expect("chunk cancellation must succeed");
        assert!(matches!(line_outcome, ScanOutcome::Cancelled));
    }

    #[test]
    fn read_regular_bounded_rejects_oversized_and_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let ok_file = dir.path().join("ok.bin");
        std::fs::write(&ok_file, b"hello").unwrap();
        assert_eq!(read_regular_bounded(&ok_file, 5).unwrap(), b"hello");

        let big_err = read_regular_bounded(&ok_file, 4).unwrap_err();
        assert_eq!(big_err.kind(), io::ErrorKind::InvalidData);

        #[cfg(unix)]
        {
            let link = dir.path().join("link.bin");
            std::os::unix::fs::symlink(&ok_file, &link).unwrap();
            let link_err = read_regular_bounded(&link, 16).unwrap_err();
            assert!(
                link_err.kind() == io::ErrorKind::InvalidInput
                    || link_err.raw_os_error() == Some(libc::ELOOP),
                "unexpected symlink error: {link_err:?}"
            );
        }
    }
}
