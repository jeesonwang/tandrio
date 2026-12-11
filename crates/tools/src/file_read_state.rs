use std::cmp::Reverse;
use std::collections::HashMap;
use std::io::Read;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use protocol::file_mention::MentionLines;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::paths::{canonicalize_nearest_existing, logical_workspace_path, normalize_lexically};
use crate::rules::ReadPathAccess;
use crate::{
    BackendError, FileBackend, ReadGuardPhase, TextRevision, TextSnapshot, ToolContext,
    WorkspaceIdentity,
};

pub const MAX_FILE_READS: usize = 4096;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FileReadPathMode {
    #[default]
    Native,
    Logical,
}

impl FileReadPathMode {
    /// Select the path interpretation for one file authority.
    pub fn for_operation(
        workspace: Option<&WorkspaceIdentity>,
        backend: Option<&dyn FileBackend>,
    ) -> Self {
        let nonlocal = |name: &str| !matches!(name, "native" | "local");
        if workspace.is_some_and(|workspace| nonlocal(workspace.namespace()))
            || backend.is_some_and(|backend| nonlocal(&backend.authority()))
        {
            Self::Logical
        } else {
            Self::Native
        }
    }

    /// Use one mode for both the edit and standalone text authorities.
    pub fn for_workspace(
        workspace: Option<&WorkspaceIdentity>,
        edit_backend: Option<&dyn FileBackend>,
    ) -> Self {
        if Self::for_operation(workspace, edit_backend) == Self::Logical {
            return Self::Logical;
        }
        let reader = edit_backend.and_then(FileBackend::standalone_source_reader);
        Self::for_operation(workspace, reader.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileReadKey {
    namespace: String,
    workspace_root: PathBuf,
    path: PathBuf,
}

impl FileReadKey {
    pub fn heap_bytes(&self) -> usize {
        self.namespace
            .capacity()
            .saturating_add(self.workspace_root.capacity())
            .saturating_add(self.path.capacity())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalFileStat {
    pub mtime: std::time::SystemTime,
    pub len: u64,
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
    #[cfg(unix)]
    pub ctime: i64,
    #[cfg(unix)]
    pub ctime_nsec: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalReadCache {
    pub key: FileReadKey,
    pub digest: [u8; 32],
    pub local_stat: Option<LocalFileStat>,
    pub revision: Option<TextRevision>,
}

pub fn local_stat_if_matching_len(path: &Path, expected_len: u64) -> Option<LocalFileStat> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() != expected_len {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(LocalFileStat {
            mtime: meta.modified().ok()?,
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        })
    }
    #[cfg(not(unix))]
    Some(LocalFileStat {
        mtime: meta.modified().ok()?,
        len: meta.len(),
    })
}

fn has_ambiguous_local_parent_traversal(cwd: &Path, path: &Path) -> bool {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if !joined
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return false;
    }
    if joined.file_name().is_none() {
        return true;
    }
    let Some(parent) = joined.parent() else {
        return true;
    };
    let mut cur = PathBuf::new();
    for component in parent.components() {
        match component {
            std::path::Component::Prefix(prefix) => cur.push(prefix.as_os_str()),
            std::path::Component::RootDir => cur.push(std::path::Component::RootDir.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::Normal(part) => cur.push(part),
            std::path::Component::ParentDir => {
                // Reject if the directory being popped is a symlink, missing, or root.
                let Ok(meta) = std::fs::symlink_metadata(&cur) else {
                    return true;
                };
                if !meta.is_dir() || !cur.pop() {
                    return true;
                }
            }
        }
    }
    false
}

pub fn admissible_track_key(
    cwd: &Path,
    workspace: Option<&WorkspaceIdentity>,
    mode: FileReadPathMode,
    path: &Path,
    native_fallback: bool,
) -> Option<FileReadKey> {
    if native_fallback && has_ambiguous_local_parent_traversal(cwd, path) {
        return None;
    }
    Some(track_key(cwd, workspace, mode, path))
}

pub fn track_key(
    cwd: &Path,
    workspace: Option<&WorkspaceIdentity>,
    mode: FileReadPathMode,
    path: &Path,
) -> FileReadKey {
    let namespace = workspace.map_or("native", WorkspaceIdentity::namespace);
    let namespace = if namespace == "local" {
        "native"
    } else {
        namespace
    };
    let workspace_root = workspace
        .and_then(|workspace| workspace.roots().first().map(PathBuf::as_path))
        .unwrap_or(cwd);
    let path = logical_workspace_path(cwd, path);
    let (workspace_root, path) = match mode {
        FileReadPathMode::Native => {
            let root = canonicalize_nearest_existing(workspace_root)
                .unwrap_or_else(|_| normalize_lexically(workspace_root));
            let path = match (path.parent(), path.file_name()) {
                (Some(parent), Some(leaf)) => canonicalize_nearest_existing(parent)
                    .map(|parent| parent.join(leaf))
                    .unwrap_or(path),
                _ => path,
            };
            (root, path)
        }
        FileReadPathMode::Logical => (normalize_lexically(workspace_root), path),
    };
    FileReadKey {
        namespace: namespace.to_owned(),
        workspace_root,
        path,
    }
}

/// Digest the precise text from an operation after removing a leading UTF-8 BOM
/// and normalizing CRLF. Other bytes, including lone CR and final LF, matter.
pub fn file_read_digest(text: &str) -> [u8; 32] {
    let mut digest = FileReadDigest::new();
    digest.push(text);
    digest.finish()
}

struct FileReadDigest {
    hash: Sha256,
    first: bool,
    pending_cr: bool,
}

impl FileReadDigest {
    fn new() -> Self {
        Self {
            hash: Sha256::new(),
            first: true,
            pending_cr: false,
        }
    }

    fn push(&mut self, mut text: &str) {
        if text.is_empty() {
            return;
        }
        if std::mem::take(&mut self.first) {
            text = text.strip_prefix('\u{feff}').unwrap_or(text);
        }
        if std::mem::take(&mut self.pending_cr) && !text.starts_with('\n') {
            self.hash.update(b"\r");
        }
        if let Some(prefix) = text.strip_suffix('\r') {
            self.pending_cr = true;
            text = prefix;
        }
        while let Some((prefix, suffix)) = text.split_once("\r\n") {
            self.hash.update(prefix.as_bytes());
            self.hash.update(b"\n");
            text = suffix;
        }
        self.hash.update(text.as_bytes());
    }

    fn finish(mut self) -> [u8; 32] {
        if self.pending_cr {
            self.hash.update(b"\r");
        }
        self.hash.finalize().into()
    }
}

const MAX_MENTION_BODY_BYTES: usize = 256 * 1024;
const MENTION_READ_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum MentionReadError {
    Unavailable,
    Binary,
    TooLarge,
}

#[derive(Debug)]
pub struct MentionRead {
    pub body: String,
    pub digest: [u8; 32],
    pub total_lines: usize,
    pub covered_range: Option<RangeInclusive<usize>>,
}

/// Open a regular file below the authorized root for a bounded attachment read.
pub fn read_native_mention(
    root: &Path,
    path: &Path,
    lines: MentionLines,
    cancel: &CancellationToken,
) -> Result<MentionRead, MentionReadError> {
    if cancel.is_cancelled() {
        return Err(MentionReadError::Unavailable);
    }
    let file = crate::anchored::open_regular_nofollow(root, path)
        .map_err(|_| MentionReadError::Unavailable)?;
    let len = file
        .metadata()
        .map_err(|_| MentionReadError::Unavailable)?
        .len();
    read_mention_text(file, len, lines, cancel)
}

/// Read a bounded selection and derive complete-file evidence from the same byte stream.
pub fn read_mention_text(
    mut reader: impl Read,
    len: u64,
    lines: MentionLines,
    cancel: &CancellationToken,
) -> Result<MentionRead, MentionReadError> {
    let selection = match lines {
        MentionLines::Whole if len > MAX_MENTION_BODY_BYTES as u64 => {
            return Err(MentionReadError::TooLarge);
        }
        MentionLines::Whole => None,
        MentionLines::Inclusive { start, end } if start > 0 && start <= end => {
            Some(start as usize..=end as usize)
        }
        _ => return Err(MentionReadError::Unavailable),
    };
    let mut body = MentionBody {
        text: String::with_capacity(len.min(MAX_MENTION_BODY_BYTES as u64) as usize),
        selection,
        complete_lines: 0,
        line_continues: false,
        pending_cr: false,
    };
    let mut digest = FileReadDigest::new();
    let mut buffer = [0; MENTION_READ_CHUNK_BYTES];
    let mut carry = 0;
    let mut remaining = len;
    while remaining > 0 {
        if cancel.is_cancelled() {
            return Err(MentionReadError::Unavailable);
        }
        let limit = carry + remaining.min((buffer.len() - carry) as u64) as usize;
        let read = reader
            .read(&mut buffer[carry..limit])
            .map_err(|_| MentionReadError::Unavailable)?;
        if read == 0 || cancel.is_cancelled() {
            return Err(MentionReadError::Unavailable);
        }
        if buffer[carry..carry + read].contains(&0) {
            return Err(MentionReadError::Binary);
        }
        remaining -= read as u64;
        let bytes = &buffer[..carry + read];
        let text = match std::str::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() => {
                std::str::from_utf8(&bytes[..error.valid_up_to()]).expect("validated UTF-8 prefix")
            }
            Err(_) => return Err(MentionReadError::Binary),
        };
        digest.push(text);
        body.push(text)?;
        let valid = text.len();
        let read_end = bytes.len();
        carry = read_end - valid;
        buffer.copy_within(valid..read_end, 0);
    }
    if cancel.is_cancelled()
        || reader
            .read(&mut buffer[..1])
            .map_err(|_| MentionReadError::Unavailable)?
            != 0
        || cancel.is_cancelled()
    {
        return Err(MentionReadError::Unavailable);
    }
    if carry != 0 {
        return Err(MentionReadError::Binary);
    }
    body.finish(digest.finish())
}

struct MentionBody {
    text: String,
    selection: Option<RangeInclusive<usize>>,
    complete_lines: usize,
    line_continues: bool,
    pending_cr: bool,
}

impl MentionBody {
    fn append(&mut self, text: &str) -> Result<(), MentionReadError> {
        if text.len() > MAX_MENTION_BODY_BYTES - self.text.len() {
            return Err(MentionReadError::TooLarge);
        }
        self.text.push_str(text);
        Ok(())
    }

    fn push(&mut self, text: &str) -> Result<(), MentionReadError> {
        if text.is_empty() {
            return Ok(());
        }
        if self.selection.is_none() {
            self.append(text)?;
            self.complete_lines += text.bytes().filter(|byte| *byte == b'\n').count();
            self.line_continues = !text.ends_with('\n');
            return Ok(());
        }
        for fragment in text.split_inclusive('\n') {
            let line = self.complete_lines + 1;
            let newline = fragment.ends_with('\n');
            if let Some(selection) = self
                .selection
                .as_ref()
                .filter(|range| range.contains(&line))
            {
                if !self.line_continues && line != *selection.start() {
                    self.append("\n")?;
                }
                let content = fragment.strip_suffix('\n').unwrap_or(fragment);
                if std::mem::take(&mut self.pending_cr) && !content.is_empty() {
                    self.append("\r")?;
                }
                if let Some(prefix) = content.strip_suffix('\r') {
                    self.pending_cr = !newline;
                    self.append(prefix)?;
                } else {
                    self.append(content)?;
                }
            }
            self.line_continues = !newline;
            self.complete_lines += usize::from(newline);
        }
        Ok(())
    }

    fn finish(mut self, digest: [u8; 32]) -> Result<MentionRead, MentionReadError> {
        let total_lines = self.complete_lines + usize::from(self.line_continues);
        if self
            .selection
            .as_ref()
            .is_some_and(|range| *range.end() > total_lines)
        {
            return Err(MentionReadError::Unavailable);
        }
        if self.pending_cr {
            self.append("\r")?;
        }
        Ok(MentionRead {
            body: self.text,
            digest,
            total_lines,
            covered_range: self
                .selection
                .or_else(|| (total_lines != 0).then_some(1..=total_lines)),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileReadEvidence {
    Read {
        key: FileReadKey,
        digest: [u8; 32],
        total_lines: usize,
        covered_range: Option<RangeInclusive<usize>>,
        truncated_for_context: bool,
    },
    Write {
        key: FileReadKey,
        digest: [u8; 32],
        total_lines: usize,
    },
    Replace {
        key: FileReadKey,
        before_digest: [u8; 32],
        after_digest: [u8; 32],
        total_lines: usize,
        retain_partial_ranges: bool,
    },
}

impl FileReadEvidence {
    /// Admission for versioned display metadata. A path that cannot be
    /// represented as JSON text cannot supply persisted evidence.
    pub fn fits_display_metadata(&self) -> bool {
        let key = self.key();
        let (Some(root), Some(path)) = (key.workspace_root.to_str(), key.path.to_str()) else {
            return false;
        };
        // JSON escapes a single input byte to at most six bytes. Reserve room
        // for both digests, counts, the range, version and field names.
        let escaped_len = |text: &str| {
            text.bytes()
                .map(|byte| match byte {
                    b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 2,
                    0..=31 => 6,
                    _ => 1,
                })
                .sum::<usize>()
        };
        [key.namespace.as_str(), root, path]
            .into_iter()
            .try_fold(1024usize, |n, part| {
                (part.len() <= crate::MAX_DISPLAY_BYTES)
                    .then(|| n.saturating_add(escaped_len(part)))
                    .filter(|size| *size <= crate::MAX_DISPLAY_BYTES)
            })
            .is_some()
    }

    pub fn key(&self) -> &FileReadKey {
        match self {
            Self::Read { key, .. } | Self::Write { key, .. } | Self::Replace { key, .. } => key,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileReadEntry {
    pub digest: [u8; 32],
    pub total_lines: usize,
    pub covered_lines: Vec<RangeInclusive<usize>>,
    pub full_read: bool,
    pub local_stat: Option<LocalFileStat>,
    pub revision: Option<TextRevision>,
    lru_stamp: u64,
}

impl FileReadEntry {
    fn new(digest: [u8; 32], total_lines: usize) -> Self {
        Self {
            digest,
            total_lines,
            covered_lines: Vec::new(),
            full_read: false,
            local_stat: None,
            revision: None,
            lru_stamp: 0,
        }
    }

    fn full(digest: [u8; 32], total_lines: usize) -> Self {
        let mut entry = Self::new(digest, total_lines);
        entry.full_read = true;
        if total_lines != 0 {
            entry.covered_lines.push(1..=total_lines);
        }
        entry
    }

    pub fn merge_coverage(&mut self, other: &Self) {
        if self.digest != other.digest || self.total_lines != other.total_lines {
            return;
        }
        if other.full_read {
            self.full_read = true;
            self.covered_lines.clone_from(&other.covered_lines);
        } else {
            for range in &other.covered_lines {
                self.cover(range);
            }
        }
    }

    fn cover(&mut self, range: &RangeInclusive<usize>) {
        if self.full_read
            || range.is_empty()
            || *range.start() == 0
            || *range.end() > self.total_lines
        {
            return;
        }

        let mut start = *range.start();
        let mut end = *range.end();
        let first = self
            .covered_lines
            .partition_point(|existing| existing.end().saturating_add(1) < start);
        let mut next = first;
        while let Some(existing) = self.covered_lines.get(next) {
            if *existing.start() > end.saturating_add(1) {
                break;
            }
            start = start.min(*existing.start());
            end = end.max(*existing.end());
            next += 1;
        }
        self.covered_lines.splice(first..next, [start..=end]);
        self.full_read = start == 1 && end == self.total_lines;
    }
}

pub type FileReadSnapshot = HashMap<FileReadKey, FileReadEntry>;

#[derive(Default)]
struct FileReadStateInner {
    entries: FileReadSnapshot,
    stamp: u64,
}

impl FileReadStateInner {
    fn next_stamp(&mut self) -> u64 {
        self.stamp = self.stamp.saturating_add(1);
        self.stamp
    }
}

/// Version evidence for a session or batch. Clone shares the state. A snapshot
/// can be installed in a separate default state to give it an independent copy.
#[derive(Clone, Default)]
pub struct FileReadState {
    inner: Arc<Mutex<FileReadStateInner>>,
}

impl FileReadState {
    pub fn get(&self, key: &FileReadKey) -> Option<FileReadEntry> {
        let mut inner = self.inner.lock().expect("file read state");
        let stamp = inner.next_stamp();
        let entry = inner.entries.get_mut(key)?;
        entry.lru_stamp = stamp;
        Some(entry.clone())
    }

    pub fn remove(&self, key: &FileReadKey) {
        self.inner
            .lock()
            .expect("file read state")
            .entries
            .remove(key);
    }

    pub fn snapshot(&self) -> FileReadSnapshot {
        self.inner.lock().expect("file read state").entries.clone()
    }

    pub fn replace(&self, mut entries: FileReadSnapshot) {
        if entries.len() > MAX_FILE_READS {
            let mut ordered: Vec<_> = entries.into_iter().collect();
            ordered.sort_unstable_by_key(|(_, entry)| Reverse(entry.lru_stamp));
            entries = ordered.into_iter().take(MAX_FILE_READS).collect();
        }
        let stamp = entries
            .values()
            .map(|entry| entry.lru_stamp)
            .max()
            .unwrap_or(0);
        *self.inner.lock().expect("file read state") = FileReadStateInner { entries, stamp };
    }

    pub fn set_local_cache(
        &self,
        key: &FileReadKey,
        digest: [u8; 32],
        local_stat: Option<LocalFileStat>,
        revision: Option<TextRevision>,
    ) {
        let mut inner = self.inner.lock().expect("file read state");
        if let Some(entry) = inner.entries.get_mut(key) {
            if entry.digest == digest {
                entry.local_stat = local_stat;
                if revision.is_some() {
                    entry.revision = revision;
                }
            }
        }
    }

    pub fn apply(&self, evidence: &FileReadEvidence) {
        let mut inner = self.inner.lock().expect("file read state");
        let key = evidence.key();
        let previous = inner.entries.remove(key);
        let mut entry = match evidence {
            FileReadEvidence::Read {
                digest,
                total_lines,
                covered_range,
                truncated_for_context,
                ..
            } => {
                let mut entry = previous
                    .filter(|entry| entry.digest == *digest && entry.total_lines == *total_lines)
                    .unwrap_or_else(|| FileReadEntry::new(*digest, *total_lines));
                if !truncated_for_context {
                    if let Some(range) = covered_range {
                        entry.cover(range);
                    } else if *total_lines == 0 {
                        entry.full_read = true;
                    }
                }
                entry
            }
            FileReadEvidence::Write {
                digest,
                total_lines,
                ..
            } => FileReadEntry::full(*digest, *total_lines),
            FileReadEvidence::Replace {
                before_digest,
                after_digest,
                total_lines,
                retain_partial_ranges,
                ..
            } => match previous.filter(|entry| entry.digest == *before_digest) {
                Some(entry) if entry.full_read => FileReadEntry::full(*after_digest, *total_lines),
                Some(mut entry)
                    if entry.total_lines == *total_lines
                        && (before_digest == after_digest || *retain_partial_ranges) =>
                {
                    entry.digest = *after_digest;
                    entry
                }
                _ => FileReadEntry::new(*after_digest, *total_lines),
            },
        };
        if inner.entries.len() == MAX_FILE_READS {
            if let Some(oldest) = inner
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.lru_stamp)
                .map(|(key, _)| key.clone())
            {
                inner.entries.remove(&oldest);
            }
        }
        entry.lru_stamp = inner.next_stamp();
        inner.entries.insert(key.clone(), entry);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditOpKind {
    WriteFile,
    EditFile,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EditPrecondition {
    Untracked,
    ConfidentialWrite,
    DeferredReadApproval,
    Missing,
    VerifiedUnchanged {
        revision: Option<TextRevision>,
    },
    Verified {
        text: String,
        revision: TextRevision,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum EditGuardError {
    #[error("read this file with read_file before editing it")]
    Unread,
    #[error("the file changed since it was read. Read it again with read_file before editing it")]
    Stale,
    #[error("read the entire file with read_file before overwriting it")]
    IncompleteCoverage,
    #[error("read denied by permission policy")]
    BlockedRead,
    #[error(
        "read denied by Read Ask policy: write_file cannot re-verify this file without read approval; use edit_file instead"
    )]
    WriteRequiresReadApproval,
    #[error("{}", .0.user_message())]
    Backend(#[source] BackendError),
}

impl EditGuardError {
    pub fn tool_result(&self, summary: &str) -> crate::ToolRunResult {
        let outcome = match self {
            Self::BlockedRead | Self::WriteRequiresReadApproval => {
                protocol::InvocationOutcome::Denied
            }
            Self::Backend(error) if error.kind() == crate::BackendErrorKind::Denied => {
                protocol::InvocationOutcome::Denied
            }
            Self::Backend(error) if error.kind() == crate::BackendErrorKind::Cancelled => {
                protocol::InvocationOutcome::Cancelled
            }
            _ => protocol::InvocationOutcome::Failed,
        };
        let message = if outcome == protocol::InvocationOutcome::Denied {
            format!("permission denied: {self}")
        } else {
            self.to_string()
        };
        crate::ToolRunResult::from_outcome(outcome, message, summary)
    }
}

pub async fn validate_edit_precondition(
    ctx: &ToolContext,
    path: &Path,
    op: EditOpKind,
) -> Result<EditPrecondition, EditGuardError> {
    let policy_path = ctx.policy_path(path);
    let write_guard = ctx.write_guard.as_ref();
    let create_only =
        op == EditOpKind::WriteFile && write_guard.is_some_and(crate::WritePathGuard::create_only);
    // A create prepared before Read was denied cannot reveal an existence
    // conflict or switch to a confidential overwrite after approval.
    if create_only
        && ctx.read_guard.as_ref().is_some_and(|guard| {
            guard.is_create_read_denied(
                &policy_path,
                write_guard.and_then(crate::WritePathGuard::approved_target),
            )
        })
    {
        if ctx.cancel.is_cancelled() {
            return Err(EditGuardError::Backend(
                BackendError::cancelled_before_start(),
            ));
        }
        return Err(EditGuardError::BlockedRead);
    }
    ctx.check_write_intent(&policy_path, create_only)
        .map_err(|error| EditGuardError::Backend(error.into()))?;
    // Preflight authorized creation. Revalidate absence at atomic publication
    // without letting a newly appeared file turn this call into an overwrite.
    if create_only {
        return Ok(EditPrecondition::Missing);
    }
    let Some(reads) = &ctx.file_reads else {
        return Ok(EditPrecondition::Untracked);
    };

    // write_file requests only Edit access. An approval of Read belongs to
    // edit_file and cannot authorize a write_file snapshot.
    let phase = match op {
        EditOpKind::WriteFile => &ReadGuardPhase::Preview,
        EditOpKind::EditFile => &ctx.read_phase,
    };
    let access = ctx
        .read_guard
        .as_ref()
        .map_or(ReadPathAccess::Allowed, |guard| {
            guard.access(&policy_path, phase)
        });
    if access == ReadPathAccess::Denied {
        return match op {
            EditOpKind::WriteFile => Ok(EditPrecondition::ConfidentialWrite),
            EditOpKind::EditFile => Err(EditGuardError::BlockedRead),
        };
    }

    let key = ctx.file_read_key(path).ok_or_else(|| {
        EditGuardError::Backend(BackendError::denied(
            "use a path without '..' for a tracked edit with the local file backend",
        ))
    })?;
    let baseline = reads.get(&key);
    if access == ReadPathAccess::Unapproved {
        if op == EditOpKind::WriteFile
            && ctx.file_backend().supports_conditional_create()
            && ctx
                .is_absent_for_write(&policy_path)
                .await
                .map_err(EditGuardError::Backend)?
        {
            return Ok(EditPrecondition::Missing);
        }
        let baseline = baseline.ok_or(EditGuardError::Unread)?;
        return match op {
            EditOpKind::EditFile if matches!(phase, ReadGuardPhase::Preview) => {
                Ok(EditPrecondition::DeferredReadApproval)
            }
            EditOpKind::WriteFile if !baseline.full_read => Err(EditGuardError::IncompleteCoverage),
            EditOpKind::WriteFile => Err(EditGuardError::WriteRequiresReadApproval),
            EditOpKind::EditFile => Err(EditGuardError::BlockedRead),
        };
    }

    if op == EditOpKind::WriteFile && ctx.is_local_native_file_io() {
        if let Some(ref baseline) = baseline {
            if let Some(expected_stat) = baseline.local_stat {
                if local_stat_if_matching_len(&policy_path, expected_stat.len)
                    == Some(expected_stat)
                {
                    if !baseline.full_read {
                        return Err(EditGuardError::IncompleteCoverage);
                    }
                    return Ok(EditPrecondition::VerifiedUnchanged {
                        revision: baseline.revision.clone(),
                    });
                }
            }
        }
    }

    let snapshot = ctx
        .read_text_snapshot(&policy_path)
        .await
        .map_err(EditGuardError::Backend)?;
    let TextSnapshot::Present { text, revision } = snapshot else {
        if op == EditOpKind::WriteFile && !ctx.file_backend().supports_conditional_create() {
            return Err(EditGuardError::Backend(BackendError::unsupported(
                "backend cannot atomically create a file",
            )));
        }
        return Ok(EditPrecondition::Missing);
    };
    let baseline = baseline.ok_or(EditGuardError::Unread)?;
    if file_read_digest(&text) != baseline.digest {
        return Err(EditGuardError::Stale);
    }
    if ctx.is_local_native_file_io() {
        let local_stat = local_stat_if_matching_len(&policy_path, text.len() as u64);
        reads.set_local_cache(&key, baseline.digest, local_stat, Some(revision.clone()));
    }
    if op == EditOpKind::WriteFile && !baseline.full_read {
        return Err(EditGuardError::IncompleteCoverage);
    }
    Ok(EditPrecondition::Verified { text, revision })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use async_trait::async_trait;
    use tokio_util::sync::CancellationToken;

    use crate::{
        ApprovedAccessSet, BackendError, BackendOperationContext, BackendResult, DirectoryEntry,
        FileBackend, FileIntent, PathIdentity, PermissionPolicy, PermissionRule, ReadGuardPhase,
        ReadPathGuard, RuleAction, RuleTool, SessionPolicy, TextRevision, TextSnapshot, ToolAccess,
        ToolContext, WorkspaceIdentity, WritePathGuard, WritePrecondition, WriteReceipt,
    };

    fn key(cwd: &Path, path: &str) -> FileReadKey {
        track_key(cwd, None, FileReadPathMode::Logical, Path::new(path))
    }

    #[test]
    fn mention_native_range_keeps_bounded_buffer_and_full_file_evidence() {
        use protocol::file_mention::MentionLines::{Inclusive, Whole};

        let text = format!(
            "\u{feff}{}🦀\r\npicked\r\nfinal",
            "x".repeat(MAX_MENTION_BODY_BYTES + 13)
        );
        let cancel = CancellationToken::new();
        for chunk_size in [1, 3, 4096, MENTION_READ_CHUNK_BYTES] {
            let mut reader = MentionChunkReader::new(&text, chunk_size);
            let read = read_mention_text(
                &mut reader,
                text.len() as u64,
                Inclusive { start: 2, end: 3 },
                &cancel,
            )
            .unwrap();
            assert_eq!(read.body, "picked\nfinal");
            assert_eq!(read.digest, file_read_digest(&text));
            assert_eq!(
                read.digest,
                file_read_digest(&text[3..].replace("\r\n", "\n"))
            );
            assert_eq!(read.total_lines, 3);
            assert_eq!(read.covered_range, Some(2..=3));
            assert!(reader.largest_request <= MENTION_READ_CHUNK_BYTES);
        }
        for lines in [Whole, Inclusive { start: 1, end: 3 }] {
            let read = read_mention_text(text.as_bytes(), text.len() as u64, lines, &cancel);
            assert_eq!(read.unwrap_err(), MentionReadError::TooLarge);
        }
        for lines in [
            Inclusive { start: 3, end: 4 },
            Inclusive { start: 0, end: 1 },
        ] {
            let read = read_mention_text(text.as_bytes(), text.len() as u64, lines, &cancel);
            assert_eq!(read.unwrap_err(), MentionReadError::Unavailable);
        }
    }

    #[test]
    fn mention_native_range_discards_partial_or_cancelled_reads() {
        use protocol::file_mention::MentionLines::Inclusive;

        let text = "picked\r\nlonger final line";
        let lines = Inclusive { start: 1, end: 1 };
        for len in [text.len() - 1, text.len() + 1] {
            let read = read_mention_text(
                text.as_bytes(),
                len as u64,
                lines,
                &CancellationToken::new(),
            );
            assert_eq!(read.unwrap_err(), MentionReadError::Unavailable);
        }
        let mut reader = MentionChunkReader::new(text, 3);
        reader.fail_after = Some(12);
        let read = read_mention_text(reader, text.len() as u64, lines, &CancellationToken::new());
        assert_eq!(read.unwrap_err(), MentionReadError::Unavailable);
        let cancel = CancellationToken::new();
        let mut reader = MentionChunkReader::new(text, 3);
        reader.cancel_after = Some((12, cancel.clone()));
        let read = read_mention_text(reader, text.len() as u64, lines, &cancel);
        assert_eq!(read.unwrap_err(), MentionReadError::Unavailable);

        for bytes in [
            b"picked\n\xff".as_slice(),
            b"picked\n\0".as_slice(),
            b"picked\n\xf0\x9f".as_slice(),
        ] {
            let read =
                read_mention_text(bytes, bytes.len() as u64, lines, &CancellationToken::new());
            assert_eq!(read.unwrap_err(), MentionReadError::Binary);
        }
    }

    #[test]
    fn mention_rejects_nul_beyond_the_initial_read() {
        let text = format!("{}\nselected\0data\n", "x".repeat(MENTION_READ_CHUNK_BYTES));
        for line in [1, 2] {
            let range = MentionLines::Inclusive {
                start: line,
                end: line,
            };
            let read = read_mention_text(
                text.as_bytes(),
                text.len() as u64,
                range,
                &CancellationToken::new(),
            );
            assert_eq!(read.unwrap_err(), MentionReadError::Binary);
        }
    }

    struct MentionChunkReader<'a> {
        remaining: &'a [u8],
        chunk_size: usize,
        bytes_read: usize,
        largest_request: usize,
        fail_after: Option<usize>,
        cancel_after: Option<(usize, CancellationToken)>,
    }

    impl<'a> MentionChunkReader<'a> {
        fn new(text: &'a str, chunk_size: usize) -> Self {
            Self {
                remaining: text.as_bytes(),
                chunk_size,
                bytes_read: 0,
                largest_request: 0,
                fail_after: None,
                cancel_after: None,
            }
        }
    }

    impl std::io::Read for MentionChunkReader<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self
                .fail_after
                .is_some_and(|limit| self.bytes_read >= limit)
            {
                return Err(std::io::Error::other("fixture read error"));
            }
            self.largest_request = self.largest_request.max(buffer.len());
            let size = self.chunk_size.min(buffer.len()).min(self.remaining.len());
            buffer[..size].copy_from_slice(&self.remaining[..size]);
            self.remaining = &self.remaining[size..];
            self.bytes_read += size;
            if let Some((limit, cancel)) = &self.cancel_after {
                if self.bytes_read >= *limit {
                    cancel.cancel();
                }
            }
            Ok(size)
        }
    }

    #[test]
    fn read_state_merges_ranges_only_for_matching_digest() {
        let cwd = Path::new("/workspace");
        let state = FileReadState::default();
        let target = key(cwd, "file.txt");
        let read = |digest, total_lines, covered_range, truncated_for_context| {
            state.apply(&FileReadEvidence::Read {
                key: target.clone(),
                digest,
                total_lines,
                covered_range,
                truncated_for_context,
            });
        };
        let replace = |before_digest, after_digest, total_lines, retain_partial_ranges| {
            state.apply(&FileReadEvidence::Replace {
                key: target.clone(),
                before_digest,
                after_digest,
                total_lines,
                retain_partial_ranges,
            });
        };
        read([1; 32], 4, Some(1..=2), false);
        read([1; 32], 4, Some(3..=4), true);
        let partial = state.get(&target).unwrap();
        assert_eq!(partial.covered_lines, vec![1..=2]);
        assert!(!partial.full_read);

        read([1; 32], 4, Some(3..=4), false);
        let full = state.get(&target).unwrap();
        assert_eq!(full.covered_lines, vec![1..=4]);
        assert!(full.full_read);
        replace([1; 32], [2; 32], 3, false);
        let full = state.get(&target).unwrap();
        assert_eq!(full.covered_lines, vec![1..=3]);
        assert!(full.full_read);

        replace([9; 32], [3; 32], 3, true);
        let unchained = state.get(&target).unwrap();
        assert_eq!(unchained.digest, [3; 32]);
        assert!(unchained.covered_lines.is_empty());
        assert!(!unchained.full_read);

        read([3; 32], 3, Some(1..=1), false);
        replace([3; 32], [3; 32], 3, false);
        assert_eq!(state.get(&target).unwrap().covered_lines, vec![1..=1]);
        replace([3; 32], [4; 32], 3, true);
        assert_eq!(state.get(&target).unwrap().covered_lines, vec![1..=1]);
        read([5; 32], 3, Some(2..=3), false);
        assert_eq!(state.get(&target).unwrap().covered_lines, vec![2..=3]);
        read([6; 32], 3, Some(1..=3), true);
        let truncated = state.get(&target).unwrap();
        assert_eq!(truncated.digest, [6; 32]);
        assert!(truncated.covered_lines.is_empty());

        read(file_read_digest(""), 0, None, false);
        let empty = state.get(&target).unwrap();
        assert_eq!(empty.total_lines, 0);
        assert!(empty.full_read);
    }

    #[test]
    fn read_state_evicts_the_least_recently_used_entry_at_capacity() {
        let cwd = Path::new("/workspace");
        let state = FileReadState::default();
        let store = |idx| {
            state.apply(&FileReadEvidence::Write {
                key: key(cwd, &format!("{idx}.txt")),
                digest: [7; 32],
                total_lines: 2,
            });
        };
        for idx in 0..4096 {
            store(idx);
        }
        let hot = key(cwd, "0.txt");
        let written = state.get(&hot).unwrap();
        assert!(written.full_read);
        assert_eq!(written.covered_lines, vec![1..=2]);

        store(4096);
        let snapshot = state.snapshot();
        assert_eq!(snapshot.len(), 4096);
        assert!(snapshot.contains_key(&hot));
        assert!(!snapshot.contains_key(&key(cwd, "1.txt")));

        let restored = FileReadState::default();
        restored.replace(snapshot);
        assert_eq!(restored.get(&hot).unwrap().digest, [7; 32]);
        assert_eq!(restored.snapshot().len(), 4096);
    }

    #[test]
    fn read_state_normalizes_bom_and_crlf() {
        assert_eq!(
            file_read_digest("\u{feff}a\r\nb\r\n"),
            file_read_digest("a\nb\n")
        );
        assert_ne!(file_read_digest("a\rb\n"), file_read_digest("a\nb\n"));
        assert_ne!(file_read_digest("a\nb"), file_read_digest("a\nc"));
        assert_eq!(
            file_read_digest("abc"),
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
                0xf2, 0x00, 0x15, 0xad,
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn logical_keys_ignore_host_symlink_layout() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        fs::create_dir(cwd.join("real")).unwrap();
        fs::write(cwd.join("real/file.txt"), "hello").unwrap();
        symlink(cwd.join("real"), cwd.join("alias")).unwrap();
        symlink(cwd.join("real/file.txt"), cwd.join("real/leaf.txt")).unwrap();

        let workspace = WorkspaceIdentity::new("ssh:other".into(), cwd.into(), vec![]).unwrap();
        let mode = FileReadPathMode::for_workspace(Some(&workspace), None);
        assert_eq!(mode, FileReadPathMode::Logical);
        let native_workspace = WorkspaceIdentity::new("native".into(), cwd.into(), vec![]).unwrap();
        let backend = CountingBackend::default();
        assert_eq!(
            FileReadPathMode::for_workspace(Some(&native_workspace), Some(&backend)),
            FileReadPathMode::Logical
        );
        let split = CountingBackend {
            native_edit_with_editor_read: true,
            ..CountingBackend::default()
        };
        assert_eq!(split.authority(), "native");
        assert_eq!(
            FileReadPathMode::for_workspace(Some(&native_workspace), Some(&split)),
            FileReadPathMode::Logical
        );
        assert_eq!(
            FileReadPathMode::for_workspace(Some(&native_workspace), None),
            FileReadPathMode::Native
        );

        let logical_key = |path| track_key(cwd, Some(&workspace), mode, Path::new(path));
        assert_ne!(logical_key("alias/file.txt"), logical_key("real/file.txt"));
        assert_eq!(
            logical_key("alias/file.txt"),
            track_key(cwd, Some(&workspace), mode, &cwd.join("alias/file.txt"))
        );

        let native_key = |path| {
            track_key(
                cwd,
                Some(&native_workspace),
                FileReadPathMode::Native,
                Path::new(path),
            )
        };
        assert_eq!(native_key("alias/file.txt"), native_key("real/file.txt"));
        assert_eq!(
            native_key("alias/new/file.txt"),
            native_key("real/new/file.txt")
        );
        assert_ne!(native_key("real/file.txt"), native_key("real/leaf.txt"));

        let remote_ctx = ToolContext::new(cwd.into(), CancellationToken::new())
            .with_workspace(workspace.clone())
            .with_files(Arc::new(backend))
            .with_file_reads(mode, FileReadState::default());
        assert_eq!(
            remote_ctx.file_read_key(Path::new("alias/../real/file.txt")),
            Some(logical_key("real/file.txt"))
        );

        let native_ctx = ToolContext::new(cwd.into(), CancellationToken::new())
            .with_workspace(native_workspace.clone())
            .with_files(Arc::new(crate::NativeFileBackend::new(
                native_workspace.clone(),
                SessionPolicy::default(),
                crate::FileOpLock::new(),
            )))
            .with_file_reads(FileReadPathMode::Native, FileReadState::default());
        assert_eq!(
            native_ctx.file_read_key(Path::new("alias/../real/file.txt")),
            Some(native_key("real/file.txt"))
        );
    }

    const WORKSPACE: &str = "/workspace";
    const TARGET: &str = "/workspace/file.txt";

    #[derive(Default)]
    struct CountingBackend {
        resolves: AtomicUsize,
        reads: AtomicUsize,
        writes: AtomicUsize,
        first_error: Option<BackendError>,
        native_edit_with_editor_read: bool,
    }

    #[async_trait]
    impl FileBackend for CountingBackend {
        fn authority(&self) -> String {
            if self.native_edit_with_editor_read {
                "native".into()
            } else {
                "fake:editor".into()
            }
        }

        fn standalone_source_reader(&self) -> Option<Arc<dyn FileBackend>> {
            self.native_edit_with_editor_read
                .then(|| Arc::new(Self::default()) as Arc<dyn FileBackend>)
        }

        async fn resolve(
            &self,
            path: &Path,
            intent: FileIntent,
            _op: &BackendOperationContext,
        ) -> BackendResult<PathIdentity> {
            assert_eq!(path, Path::new(TARGET));
            assert_eq!(intent, FileIntent::Read);
            self.resolves.fetch_add(1, Ordering::SeqCst);
            Ok(PathIdentity {
                authority: self.authority(),
                namespace: "fake".into(),
                logical_path: path.to_path_buf(),
                verified: "resolved".into(),
            })
        }

        async fn read_text(
            &self,
            _path: &PathIdentity,
            _op: &BackendOperationContext,
        ) -> BackendResult<TextSnapshot> {
            if self.reads.fetch_add(1, Ordering::SeqCst) == 0 {
                if let Some(error) = &self.first_error {
                    return Err(error.clone());
                }
            }
            Ok(TextSnapshot::Present {
                text: "old\nother\n".into(),
                revision: TextRevision {
                    token: "current".into(),
                },
            })
        }

        async fn write_text(
            &self,
            _path: &PathIdentity,
            _text: &str,
            _precondition: WritePrecondition,
            _op: &BackendOperationContext,
        ) -> BackendResult<WriteReceipt> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            panic!("precondition checks cannot write");
        }

        async fn read_binary(
            &self,
            _path: &PathIdentity,
            _op: &BackendOperationContext,
        ) -> BackendResult<Vec<u8>> {
            panic!("unexpected binary read");
        }

        async fn list_dir(
            &self,
            _path: &PathIdentity,
            _op: &BackendOperationContext,
        ) -> BackendResult<Vec<DirectoryEntry>> {
            panic!("unexpected directory list");
        }
    }

    fn context(
        session: &SessionPolicy,
        phase: ReadGuardPhase,
        backend: Arc<CountingBackend>,
        reads: &FileReadState,
    ) -> ToolContext {
        let cwd = PathBuf::from(WORKSPACE);
        ToolContext::new(cwd.clone(), CancellationToken::new())
            .with_files(backend)
            .with_read_phase(phase)
            .with_guards(
                Some(ReadPathGuard::from_policy(session, cwd.clone())),
                Some(WritePathGuard::from_policy(session, cwd)),
            )
            .with_file_reads(FileReadPathMode::Logical, reads.clone())
    }

    fn session_with_rules(rules: &[(RuleAction, RuleTool)]) -> SessionPolicy {
        let rules: Vec<_> = rules
            .iter()
            .map(|&(action, tool)| PermissionRule {
                action,
                tool,
                pattern: Some("file.txt".into()),
            })
            .collect();
        SessionPolicy {
            policy: PermissionPolicy::compile(&rules)
                .unwrap()
                .with_remote_paths(),
            ..SessionPolicy::default()
        }
    }

    fn record_read(
        reads: &FileReadState,
        text: &str,
        covered_range: std::ops::RangeInclusive<usize>,
    ) {
        reads.apply(&FileReadEvidence::Read {
            key: key(Path::new(WORKSPACE), "file.txt"),
            digest: file_read_digest(text),
            total_lines: 2,
            covered_range: Some(covered_range),
            truncated_for_context: false,
        });
    }

    #[tokio::test]
    async fn read_ask_write_requires_current_read_proof() {
        let backend = Arc::new(CountingBackend::default());
        let reads = FileReadState::default();
        let session = session_with_rules(&[(RuleAction::Ask, RuleTool::Read)]);
        let preview = context(&session, ReadGuardPhase::Preview, backend.clone(), &reads);
        let path = Path::new(TARGET);
        assert!(!preview.read_guard.as_ref().unwrap().is_read_denied(path));

        assert!(matches!(
            validate_edit_precondition(&preview, path, EditOpKind::WriteFile).await,
            Err(EditGuardError::Unread)
        ));
        record_read(&reads, "old\nother\n", 1..=1);
        assert!(matches!(
            validate_edit_precondition(&preview, path, EditOpKind::WriteFile).await,
            Err(EditGuardError::IncompleteCoverage)
        ));
        record_read(&reads, "old\nother\n", 2..=2);
        assert!(matches!(
            validate_edit_precondition(&preview, path, EditOpKind::WriteFile).await,
            Err(EditGuardError::WriteRequiresReadApproval)
        ));
        let err = validate_edit_precondition(&preview, path, EditOpKind::WriteFile)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("edit_file"), "{err}");
        assert!(matches!(
            validate_edit_precondition(&preview, path, EditOpKind::EditFile).await,
            Ok(EditPrecondition::DeferredReadApproval)
        ));
        let execution = preview
            .clone()
            .with_read_phase(ReadGuardPhase::Execute(ApprovedAccessSet::default()));
        assert!(matches!(
            validate_edit_precondition(&execution, path, EditOpKind::EditFile).await,
            Err(EditGuardError::BlockedRead)
        ));
        assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
        assert_eq!(backend.reads.load(Ordering::SeqCst), 0);
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);

        let ask = session.policy.evaluate_all(
            &[
                ToolAccess::Read(Some(path.to_path_buf())),
                ToolAccess::Edit(path.to_path_buf()),
            ],
            Path::new(WORKSPACE),
        );
        let approved = ApprovedAccessSet::for_call("call", "edit_file", &ask.ask_matches);
        let execution = preview.with_read_phase(ReadGuardPhase::Execute(approved));
        assert!(matches!(
            validate_edit_precondition(&execution, path, EditOpKind::WriteFile).await,
            Err(EditGuardError::WriteRequiresReadApproval)
        ));
        assert_eq!(backend.reads.load(Ordering::SeqCst), 0);
        assert_eq!(
            validate_edit_precondition(&execution, path, EditOpKind::EditFile)
                .await
                .unwrap(),
            EditPrecondition::Verified {
                text: "old\nother\n".into(),
                revision: TextRevision {
                    token: "current".into()
                },
            }
        );
        assert_eq!(backend.reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn edit_guard_respects_hard_read_and_edit_denials() {
        let backend = Arc::new(CountingBackend::default());
        let reads = FileReadState::default();
        let session = session_with_rules(&[(RuleAction::Deny, RuleTool::Read)]);
        let ctx = context(&session, ReadGuardPhase::Preview, backend.clone(), &reads);
        let path = Path::new(TARGET);
        assert!(ctx.read_guard.as_ref().unwrap().is_read_denied(path));
        assert!(matches!(
            validate_edit_precondition(&ctx, path, EditOpKind::WriteFile).await,
            Ok(EditPrecondition::ConfidentialWrite)
        ));
        assert!(matches!(
            validate_edit_precondition(&ctx, path, EditOpKind::EditFile).await,
            Err(EditGuardError::BlockedRead)
        ));

        let session = session_with_rules(&[
            (RuleAction::Deny, RuleTool::Read),
            (RuleAction::Deny, RuleTool::Edit),
        ]);
        let ctx = context(&session, ReadGuardPhase::Preview, backend.clone(), &reads);
        assert!(matches!(
            validate_edit_precondition(&ctx, path, EditOpKind::WriteFile).await,
            Err(EditGuardError::Backend(error)) if error.kind() == crate::BackendErrorKind::Denied
        ));
        assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
        assert_eq!(backend.reads.load(Ordering::SeqCst), 0);
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn edit_guard_rejects_paths_outside_remote_workspace_before_lookup() {
        let backend = Arc::new(CountingBackend::default());
        let cwd = Path::new(WORKSPACE);
        let outside = Path::new("/outside/file.txt");
        let workspace = WorkspaceIdentity::new("fake".into(), cwd.into(), vec![]).unwrap();
        let reads = FileReadState::default();
        reads.apply(&FileReadEvidence::Write {
            key: track_key(cwd, Some(&workspace), FileReadPathMode::Logical, outside),
            digest: file_read_digest("old\nother\n"),
            total_lines: 2,
        });
        let original = reads.snapshot();

        for enforce_workspace_boundary in [false, true] {
            for (action, op) in [
                (RuleAction::Deny, EditOpKind::WriteFile),
                (RuleAction::Ask, EditOpKind::EditFile),
                (RuleAction::Allow, EditOpKind::WriteFile),
            ] {
                let session = SessionPolicy {
                    policy: PermissionPolicy::compile(&[PermissionRule {
                        action,
                        tool: RuleTool::Read,
                        pattern: None,
                    }])
                    .unwrap()
                    .with_remote_paths(),
                    writable_roots: vec![PathBuf::from("/outside")],
                    enforce_workspace_boundary,
                    ..SessionPolicy::default()
                };
                let ctx = context(&session, ReadGuardPhase::Preview, backend.clone(), &reads)
                    .with_workspace(workspace.clone());

                let result = validate_edit_precondition(&ctx, outside, op).await;
                assert!(
                    matches!(&result, Err(EditGuardError::Backend(error))
                        if error.kind() == crate::BackendErrorKind::Denied),
                    "{action:?} {op:?} with boundary {enforce_workspace_boundary}: {result:?}"
                );
                assert_eq!(reads.snapshot(), original);
            }
        }

        assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
        assert_eq!(backend.reads.load(Ordering::SeqCst), 0);
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn edit_guard_refuses_ambiguous_local_fallback_path_with_identical_bytes() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("workspace");
        let lexical_root = dir.path().join("lexical");
        let physical_root = dir.path().join("physical");
        fs::create_dir(&cwd).unwrap();
        fs::create_dir(&lexical_root).unwrap();
        fs::create_dir_all(physical_root.join("child")).unwrap();
        symlink(physical_root.join("child"), lexical_root.join("link")).unwrap();
        let lexical = lexical_root.join("file.txt");
        let physical = physical_root.join("file.txt");
        let raw = lexical_root.join("link/../file.txt");
        let contents = "same contents\n";
        fs::write(&lexical, contents).unwrap();
        fs::write(&physical, contents).unwrap();
        assert_eq!(
            fs::canonicalize(&raw).unwrap(),
            fs::canonicalize(&physical).unwrap()
        );
        assert_ne!(
            fs::canonicalize(&raw).unwrap(),
            fs::canonicalize(&lexical).unwrap()
        );

        let reads = FileReadState::default();
        reads.apply(&FileReadEvidence::Read {
            key: track_key(&cwd, None, FileReadPathMode::Native, &lexical),
            digest: file_read_digest(contents),
            total_lines: 1,
            covered_range: Some(1..=1),
            truncated_for_context: false,
        });
        let policy = SessionPolicy::default();
        assert!(!policy.enforce_workspace_boundary);
        let ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
            .with_guards(None, Some(WritePathGuard::from_policy(&policy, cwd)))
            .with_file_reads(FileReadPathMode::Native, reads);

        assert!(ctx.file_read_key(&raw).is_none());
        assert!(ctx.file_read_key(&lexical).is_some());
        assert!(matches!(
            ctx.read_text_snapshot(&raw).await.unwrap(),
            TextSnapshot::Present { text, .. } if text == contents
        ));
        assert!(matches!(
            validate_edit_precondition(&ctx, &lexical, EditOpKind::WriteFile).await,
            Ok(EditPrecondition::Verified { .. })
        ));
        let ambiguous = validate_edit_precondition(&ctx, &raw, EditOpKind::WriteFile).await;
        assert!(
            matches!(&ambiguous, Err(EditGuardError::Backend(error))
                if error.kind() == crate::BackendErrorKind::Denied),
            "{ambiguous:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn edit_guard_reads_relative_path_from_context_cwd() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("child");
        std::fs::create_dir(&cwd).unwrap();
        let path = Path::new("file.txt");
        std::fs::write(root.path().join(path), "primary root text").unwrap();
        let target = cwd.join(path);
        let expected = "context working directory text";
        std::fs::write(&target, expected).unwrap();

        let workspace =
            WorkspaceIdentity::new("native".into(), root.path().into(), vec![]).unwrap();
        let backend = crate::NativeFileBackend::new(
            workspace.clone(),
            SessionPolicy::default(),
            crate::FileOpLock::new(),
        );
        let reads = FileReadState::default();
        let ctx = ToolContext::new(cwd, CancellationToken::new())
            .with_workspace(workspace)
            .with_files(Arc::new(backend))
            .with_file_reads(FileReadPathMode::Native, reads.clone());
        reads.apply(&FileReadEvidence::Write {
            key: ctx.file_read_key(path).unwrap(),
            digest: file_read_digest(expected),
            total_lines: 1,
        });

        let TextSnapshot::Present { revision, .. } = ctx.read_text_snapshot(&target).await.unwrap()
        else {
            panic!("context target must exist");
        };
        assert_eq!(
            validate_edit_precondition(&ctx, path, EditOpKind::WriteFile)
                .await
                .unwrap(),
            EditPrecondition::Verified {
                text: expected.into(),
                revision
            }
        );
    }

    #[tokio::test]
    async fn edit_guard_returns_snapshot_error_without_retry() {
        let error = BackendError::io("sensitive backend detail").with_untrusted_detail();
        let backend = Arc::new(CountingBackend {
            first_error: Some(error.clone()),
            ..CountingBackend::default()
        });
        let reads = FileReadState::default();
        record_read(&reads, "old\nother\n", 1..=2);
        let ctx = context(
            &SessionPolicy::default(),
            ReadGuardPhase::Preview,
            backend.clone(),
            &reads,
        );
        let result =
            validate_edit_precondition(&ctx, Path::new(TARGET), EditOpKind::WriteFile).await;
        assert!(matches!(result, Err(EditGuardError::Backend(ref returned)) if returned == &error));
        assert_eq!(backend.reads.load(Ordering::SeqCst), 1);
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn edit_guard_compares_content_before_providing_a_revision() {
        let backend = Arc::new(CountingBackend::default());
        let reads = FileReadState::default();
        record_read(&reads, "new\nother\n", 1..=2);
        let ctx = context(
            &SessionPolicy::default(),
            ReadGuardPhase::Preview,
            backend.clone(),
            &reads,
        );
        assert!(matches!(
            validate_edit_precondition(&ctx, Path::new(TARGET), EditOpKind::EditFile).await,
            Err(EditGuardError::Stale)
        ));
        assert_eq!(backend.reads.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_fallback_allows_unambiguous_parent_traversal_but_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let src = ws.join("src");
        let sibling = dir.path().join("sibling");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(src.join("lib.rs"), "fn lib() {}\n").unwrap();
        std::fs::write(sibling.join("shared.rs"), "fn shared() {}\n").unwrap();
        std::os::unix::fs::symlink(&sibling, ws.join("sym")).unwrap();

        let reads = FileReadState::default();
        let ctx = ToolContext::new(ws.clone(), CancellationToken::new())
            .with_file_reads(FileReadPathMode::Native, reads.clone());
        let ok_inner = ctx.file_read_key(Path::new("src/../src/lib.rs"));
        assert!(ok_inner.is_some());
        assert_eq!(ok_inner, ctx.file_read_key(Path::new("src/lib.rs")));
        assert!(ctx
            .file_read_key(Path::new("../sibling/shared.rs"))
            .is_some());
        assert!(ctx
            .file_read_key(Path::new("sym/../sibling/shared.rs"))
            .is_none());
        assert!(ctx
            .file_read_key(Path::new("missing/../src/lib.rs"))
            .is_none());
    }

    #[tokio::test]
    async fn local_stat_fast_path_skips_read_for_unchanged_write_and_refreshes_on_touch() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let path = cwd.join("note.txt");
        let body = "hello fast path\n";
        std::fs::write(&path, body).unwrap();

        let reads = FileReadState::default();
        let ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
            .with_file_reads(FileReadPathMode::Native, reads.clone());
        let key = ctx.file_read_key(&path).unwrap();
        let digest = file_read_digest(body);
        reads.apply(&FileReadEvidence::Write {
            key: key.clone(),
            digest,
            total_lines: 1,
        });
        let initial_stat = local_stat_if_matching_len(&path, body.len() as u64).unwrap();
        reads.set_local_cache(
            &key,
            digest,
            Some(initial_stat),
            Some(TextRevision {
                token: "rev-1".into(),
            }),
        );

        let checked = validate_edit_precondition(&ctx, &path, EditOpKind::WriteFile)
            .await
            .unwrap();
        assert_eq!(
            checked,
            EditPrecondition::VerifiedUnchanged {
                revision: Some(TextRevision {
                    token: "rev-1".into()
                })
            }
        );

        // Simulate mtime change with identical bytes (touch): slow path verifies digest
        // and refreshes cached local_stat + revision.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, body).unwrap();
        let after_touch = local_stat_if_matching_len(&path, body.len() as u64).unwrap();
        assert_ne!(after_touch.mtime, initial_stat.mtime);

        let rechecked = validate_edit_precondition(&ctx, &path, EditOpKind::WriteFile)
            .await
            .unwrap();
        assert!(matches!(rechecked, EditPrecondition::Verified { .. }));
        assert_eq!(reads.get(&key).unwrap().local_stat, Some(after_touch));
    }
}
