use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use protocol::ConversationItem;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tools::{open_snapshot_nofollow, relative_to_root, SnapshotOpen};

pub use crate::rewind_txn::{
    prepare_rewind_transaction, recover_incomplete_rewind, rewind_txn_path, sidecar_suffix,
    ApplyFiles, FileOp, FileOpPhase, PrepareError, RecoveredRewind, RewindJournal, RewindPhase,
    RewindTransaction, TxnError,
};

pub const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;
pub const MAX_SNAPSHOT_FILES_PER_PROMPT: usize = 256;
pub const MAX_SNAPSHOT_TOTAL_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileSnapshot {
    pub path: PathBuf,
    /// None = 文件当时不存在。
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unix_mode: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CheckpointTaint {
    BashExecuted,
    BackgroundTask,
    IncompleteCheckpoint {
        reason: String,
    },
    UnsupportedFile {
        path: PathBuf,
        reason: String,
    },
    SnapshotIo {
        path: PathBuf,
        message: String,
    },
    /// The parent checkpoint cannot cover a child that has its own transcript.
    Subagent {
        reason: String,
    },
}

impl CheckpointTaint {
    pub fn is_blocking(&self) -> bool {
        match self {
            Self::BackgroundTask | Self::BashExecuted => false,
            Self::IncompleteCheckpoint { .. }
            | Self::UnsupportedFile { .. }
            | Self::SnapshotIo { .. }
            | Self::Subagent { .. } => true,
        }
    }
}

pub fn blocking_taints(taints: &[CheckpointTaint]) -> Vec<CheckpointTaint> {
    taints.iter().filter(|t| t.is_blocking()).cloned().collect()
}

#[derive(Debug)]
pub enum SnapshotOutcome {
    Captured(FileSnapshot),
    Unsupported(String),
    Io(std::io::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum RewindLoadError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid rewind point at line {line}: {source}")]
    InvalidLine {
        line: usize,
        source: serde_json::Error,
    },
    #[error("rewind prompt index is not strictly increasing at line {line}")]
    NonMonotonicIndex { line: usize },
}

#[derive(Debug, thiserror::Error)]
pub enum RewindPersistError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RewindPoint {
    pub prompt_index: u64,
    #[serde(default)]
    pub before: BTreeMap<PathBuf, FileSnapshot>,
    #[serde(default)]
    pub after: BTreeMap<PathBuf, FileSnapshot>,
    #[serde(default)]
    pub taints: Vec<CheckpointTaint>,
}

impl RewindPoint {
    pub fn new(prompt_index: u64) -> Self {
        Self {
            prompt_index,
            before: BTreeMap::new(),
            after: BTreeMap::new(),
            taints: Vec::new(),
        }
    }

    pub fn add_before(&mut self, snapshot: FileSnapshot) {
        self.before.entry(snapshot.path.clone()).or_insert(snapshot);
    }

    pub fn set_after(&mut self, snapshot: FileSnapshot) {
        self.after.insert(snapshot.path.clone(), snapshot);
    }

    pub fn mark_taint(&mut self, taint: CheckpointTaint) {
        if !self.taints.contains(&taint) {
            self.taints.push(taint);
        }
    }

    pub fn snapshot_budget_exceeded(&self, additional_bytes: usize) -> bool {
        if self.before.len() >= MAX_SNAPSHOT_FILES_PER_PROMPT {
            return true;
        }
        let used: usize = self
            .before
            .values()
            .map(|snapshot| snapshot.content.as_ref().map(String::len).unwrap_or(0))
            .sum();
        used.saturating_add(additional_bytes) > MAX_SNAPSHOT_TOTAL_BYTES
    }
}

pub fn rewind_points_path(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".rewind_points");
    session.with_file_name(name)
}

pub fn indexed_prompt_indices(items: &[ConversationItem]) -> Vec<u64> {
    let mut indices: Vec<u64> = items
        .iter()
        .filter_map(|item| match item {
            ConversationItem::User(user) => user.prompt_index,
            _ => None,
        })
        .collect();
    indices.sort_unstable();
    indices.dedup();
    indices
}

pub fn next_index_from_points(points: &[RewindPoint]) -> u64 {
    points
        .iter()
        .map(|point| point.prompt_index)
        .max()
        .map(|max| max.saturating_add(1))
        .unwrap_or(1)
}

pub fn next_index_from_items(items: &[ConversationItem]) -> u64 {
    indexed_prompt_indices(items)
        .into_iter()
        .max()
        .map(|max| max.saturating_add(1))
        .unwrap_or(1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewindFilePlan {
    pub path: PathBuf,
    pub restore_to: FileSnapshot,
    pub expected_now: FileSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    ModifiedExternally,
    DeletedExternally,
    CreatedExternally,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub path: PathBuf,
    pub kind: ConflictKind,
}

pub fn plan_rewind(points: &[RewindPoint], target: u64) -> Vec<RewindFilePlan> {
    let mut restore: BTreeMap<PathBuf, FileSnapshot> = BTreeMap::new();
    let mut expected: BTreeMap<PathBuf, FileSnapshot> = BTreeMap::new();
    for point in points.iter().filter(|p| p.prompt_index >= target) {
        for (path, snap) in &point.before {
            restore.entry(path.clone()).or_insert_with(|| snap.clone());
        }
        for (path, snap) in &point.after {
            expected.insert(path.clone(), snap.clone());
        }
    }
    restore
        .into_iter()
        .map(|(path, restore_to)| RewindFilePlan {
            expected_now: expected
                .get(&path)
                .cloned()
                .unwrap_or_else(|| restore_to.clone()),
            path,
            restore_to,
        })
        .collect()
}

pub async fn detect_conflicts(root: &Path, plans: &[RewindFilePlan]) -> Vec<Conflict> {
    let mut conflicts = Vec::new();
    for plan in plans {
        let current = snapshot_file(root, &plan.path);
        let SnapshotOutcome::Captured(current) = current else {
            conflicts.push(Conflict {
                path: plan.path.clone(),
                kind: ConflictKind::ModifiedExternally,
            });
            continue;
        };
        let mode_changed = cfg!(unix) && current.unix_mode != plan.expected_now.unix_mode;
        if current.content != plan.expected_now.content || mode_changed {
            let kind = match (&current.content, &plan.expected_now.content) {
                (None, Some(_)) => ConflictKind::DeletedExternally,
                (Some(_), None) => ConflictKind::CreatedExternally,
                _ => ConflictKind::ModifiedExternally,
            };
            conflicts.push(Conflict {
                path: plan.path.clone(),
                kind,
            });
        }
    }
    conflicts
}

pub fn range_taints(points: &[RewindPoint], target: u64) -> Vec<CheckpointTaint> {
    points
        .iter()
        .filter(|point| point.prompt_index >= target)
        .flat_map(|point| point.taints.clone())
        .collect()
}

/// Identity path under `root` without following parent directory symlinks.
pub fn snapshot_target_path(root: &Path, path: &Path) -> std::io::Result<PathBuf> {
    let rel = relative_to_root(root, path)?;
    let root_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    Ok(root_canon.join(rel))
}

pub fn snapshot_root_for(cwd: &Path, extra_roots: &[PathBuf], path: &Path) -> Option<PathBuf> {
    if relative_to_root(cwd, path).is_ok() {
        return Some(cwd.to_path_buf());
    }
    extra_roots
        .iter()
        .find(|root| relative_to_root(root, path).is_ok())
        .cloned()
}

fn history_open_io(error: crate::ChatError) -> std::io::Error {
    match error {
        crate::ChatError::Io(error) => error,
        crate::ChatError::ContentBudgetExceeded => std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            "history content budget exceeded",
        ),
        error => std::io::Error::other(error),
    }
}

pub async fn append_point(path: &Path, point: &RewindPoint) -> std::io::Result<()> {
    validate_and_repair_append_tail(path, point.prompt_index).await?;
    let mut file = crate::persist::open_private_append(path)
        .await
        .map_err(history_open_io)?;
    let mut line = serde_json::to_vec(point).map_err(std::io::Error::other)?;
    line.push(b'\n');
    file.write_all(&line).await?;
    file.flush().await?;
    file.sync_data().await
}

/// Merges a checkpoint's taints/snapshots into an existing point with the same `prompt_index`
/// (e.g. a synthetic `BackgroundWake` anchored to an already-finalized user prompt), or appends
/// cleanly if not yet present.
pub async fn merge_or_append_point(path: &Path, point: &RewindPoint) -> std::io::Result<()> {
    let mut points = match scan_points(path).await {
        Ok(loaded) => loaded.points,
        Err(RewindLoadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Vec::new()
        }
        Err(error) => return Err(std::io::Error::other(error.to_string())),
    };
    if let Some(existing) = points
        .iter_mut()
        .find(|p| p.prompt_index == point.prompt_index)
    {
        for (p, snap) in &point.before {
            existing
                .before
                .entry(p.clone())
                .or_insert_with(|| snap.clone());
        }
        for (p, snap) in &point.after {
            existing.after.insert(p.clone(), snap.clone());
        }
        for taint in &point.taints {
            existing.mark_taint(taint.clone());
        }
        return rewrite_points_atomic(path, &points).await;
    }
    if points
        .last()
        .is_some_and(|last| last.prompt_index > point.prompt_index)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "rewind prompt index is not strictly increasing",
        ));
    }
    append_point(path, point).await
}

pub async fn write_points_file(path: &Path, points: &[RewindPoint]) -> std::io::Result<()> {
    validate_strictly_increasing(points)?;
    let mut file = crate::persist::open_private_create(path)
        .await
        .map_err(history_open_io)?;
    for point in points {
        let mut line = serde_json::to_vec(point).map_err(std::io::Error::other)?;
        line.push(b'\n');
        file.write_all(&line).await?;
    }
    file.flush().await?;
    file.sync_data().await?;
    crate::persist::tighten_file_mode(path)?;
    Ok(())
}

pub async fn rewrite_points_atomic(path: &Path, points: &[RewindPoint]) -> std::io::Result<()> {
    validate_strictly_increasing(points)?;
    let tmp = {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".tmp-{}", uuid::Uuid::now_v7()));
        path.with_file_name(name)
    };
    let result: std::io::Result<()> = async {
        write_points_file(&tmp, points).await?;
        #[cfg(test)]
        fault::take_before_rewrite_rename(&tmp);
        #[cfg(test)]
        if fault::take_fail_rewrite(path) {
            return Err(std::io::Error::other("injected rewrite failure"));
        }
        tokio::fs::rename(&tmp, path).await?;
        crate::persist::tighten_file_mode(path)?;
        crate::persist::sync_parent_dir(path)?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    result
}

pub async fn load_points(path: &Path) -> Result<Vec<RewindPoint>, RewindLoadError> {
    Ok(scan_points(path).await?.points)
}

pub async fn repair_points_for_indexed_users(
    path: &Path,
    indexed_prompt_indices: &[u64],
) -> Result<Vec<RewindPoint>, RewindLoadError> {
    let existing = match scan_points(path).await {
        Ok(loaded) => loaded.points,
        Err(RewindLoadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Vec::new()
        }
        Err(error) => return Err(error),
    };
    if indexed_prompt_indices.is_empty() {
        return Ok(existing);
    }
    let present: std::collections::BTreeSet<u64> =
        existing.iter().map(|point| point.prompt_index).collect();
    let mut missing: Vec<u64> = indexed_prompt_indices
        .iter()
        .copied()
        .filter(|index| !present.contains(index))
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if missing.is_empty() {
        return Ok(existing);
    }
    let fillers: Vec<RewindPoint> = missing
        .iter()
        .map(|&index| {
            let mut point = RewindPoint::new(index);
            point.mark_taint(CheckpointTaint::IncompleteCheckpoint {
                reason: "missing rewind point after crash".into(),
            });
            point
        })
        .collect();
    let max_existing = present.iter().copied().max().unwrap_or(0);
    if missing.iter().all(|&index| index > max_existing) {
        for point in &fillers {
            append_point(path, point).await?;
        }
        let mut merged = existing;
        merged.extend(fillers);
        return Ok(merged);
    }
    let mut merged = existing;
    merged.extend(fillers);
    merged.sort_by_key(|point| point.prompt_index);
    rewrite_points_atomic(path, &merged).await?;
    Ok(merged)
}

pub fn snapshot_file(root: &Path, path: &Path) -> SnapshotOutcome {
    #[cfg(test)]
    if let Some(kind) = fault::take_force_open_error() {
        return SnapshotOutcome::Io(std::io::Error::new(kind, "injected snapshot open error"));
    }
    #[cfg(test)]
    fault::take_before_open();

    let mut file = match open_snapshot_nofollow(root, path) {
        Ok(SnapshotOpen::Absent) => {
            return SnapshotOutcome::Captured(FileSnapshot {
                path: path.to_path_buf(),
                content: None,
                unix_mode: None,
            });
        }
        Ok(SnapshotOpen::File(file)) => file,
        Ok(SnapshotOpen::Unsupported(reason)) => return SnapshotOutcome::Unsupported(reason),
        Err(error) => return SnapshotOutcome::Io(error),
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => return SnapshotOutcome::Io(error),
    };
    if !meta.is_file() {
        return SnapshotOutcome::Unsupported("not a regular file".into());
    }
    #[cfg(test)]
    fault::take_after_metadata();

    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_SNAPSHOT_BYTES + 1));
    if let Err(error) = file
        .by_ref()
        .take((MAX_SNAPSHOT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
    {
        return SnapshotOutcome::Io(error);
    }
    if bytes.len() > MAX_SNAPSHOT_BYTES {
        return SnapshotOutcome::Unsupported("file exceeds 1 MiB".into());
    }
    let content = match String::from_utf8(bytes) {
        Ok(content) => content,
        Err(_) => return SnapshotOutcome::Unsupported("file is not UTF-8".into()),
    };
    SnapshotOutcome::Captured(FileSnapshot {
        path: path.to_path_buf(),
        content: Some(content),
        unix_mode: unix_mode(&meta),
    })
}

fn unix_mode(meta: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

struct ScannedPoints {
    points: Vec<RewindPoint>,
    complete_end: u64,
    truncated_tail: bool,
}

async fn scan_points(path: &Path) -> Result<ScannedPoints, RewindLoadError> {
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ScannedPoints {
                points: Vec::new(),
                complete_end: 0,
                truncated_tail: false,
            });
        }
        Err(error) => return Err(error.into()),
    };
    parse_points_bytes(&bytes)
}

fn parse_points_bytes(bytes: &[u8]) -> Result<ScannedPoints, RewindLoadError> {
    let mut points = Vec::new();
    let mut last_index: Option<u64> = None;
    let mut offset = 0usize;
    let mut complete_end = 0usize;
    let mut line = 0usize;
    let mut truncated_tail = false;

    while offset < bytes.len() {
        let rest = &bytes[offset..];
        match rest.iter().position(|&b| b == b'\n') {
            Some(rel) => {
                let raw = &rest[..rel];
                offset += rel + 1;
                complete_end = offset;
                line += 1;
                let content = strip_cr(raw);
                if content.is_empty() {
                    continue;
                }
                let point = parse_complete_line(line, content)?;
                check_monotonic(line, last_index, point.prompt_index)?;
                last_index = Some(point.prompt_index);
                points.push(point);
            }
            None => {
                line += 1;
                let content = strip_cr(rest);
                if content.is_empty() {
                    truncated_tail = true;
                    break;
                }
                match serde_json::from_slice::<RewindPoint>(content) {
                    Ok(point) => {
                        check_monotonic(line, last_index, point.prompt_index)?;
                        points.push(point);
                        complete_end = bytes.len();
                    }
                    Err(_) => {
                        truncated_tail = true;
                    }
                }
                break;
            }
        }
    }

    Ok(ScannedPoints {
        points,
        complete_end: complete_end as u64,
        truncated_tail,
    })
}

fn strip_cr(raw: &[u8]) -> &[u8] {
    raw.strip_suffix(b"\r").unwrap_or(raw)
}

fn parse_complete_line(line: usize, content: &[u8]) -> Result<RewindPoint, RewindLoadError> {
    serde_json::from_slice(content).map_err(|source| RewindLoadError::InvalidLine { line, source })
}

fn check_monotonic(
    line: usize,
    last_index: Option<u64>,
    prompt_index: u64,
) -> Result<(), RewindLoadError> {
    if last_index.is_some_and(|prev| prompt_index <= prev) {
        return Err(RewindLoadError::NonMonotonicIndex { line });
    }
    Ok(())
}

fn validate_strictly_increasing(points: &[RewindPoint]) -> std::io::Result<()> {
    let mut last: Option<u64> = None;
    for point in points {
        if last.is_some_and(|prev| point.prompt_index <= prev) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "rewind prompt index is not strictly increasing",
            ));
        }
        last = Some(point.prompt_index);
    }
    Ok(())
}

async fn validate_and_repair_append_tail(path: &Path, next_index: u64) -> std::io::Result<()> {
    let scanned = match scan_points(path).await {
        Ok(scanned) => scanned,
        Err(RewindLoadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(RewindLoadError::Io(error)) => return Err(error),
        Err(error) => return Err(std::io::Error::other(error)),
    };
    if scanned.truncated_tail {
        let file = tokio::fs::OpenOptions::new().write(true).open(path).await?;
        file.set_len(scanned.complete_end).await?;
        file.sync_data().await?;
    }
    if let Some(last) = scanned.points.last() {
        if next_index <= last.prompt_index {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "rewind prompt index is not strictly increasing",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::type_complexity)]
pub(crate) mod fault {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static BEFORE_OPEN: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);
    static AFTER_METADATA: Mutex<Option<Box<dyn FnOnce() + Send>>> = Mutex::new(None);
    static BEFORE_REWRITE_RENAME: Mutex<Option<Box<dyn FnOnce(PathBuf) + Send>>> = Mutex::new(None);
    static FAIL_REWRITE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    static FORCE_OPEN_ERROR: Mutex<Option<io::ErrorKind>> = Mutex::new(None);

    pub fn set_before_open(hook: impl FnOnce() + Send + 'static) {
        *BEFORE_OPEN.lock().expect("rewind fault") = Some(Box::new(hook));
    }

    pub fn set_after_metadata(hook: impl FnOnce() + Send + 'static) {
        *AFTER_METADATA.lock().expect("rewind fault") = Some(Box::new(hook));
    }

    pub fn set_before_rewrite_rename(hook: impl FnOnce(PathBuf) + Send + 'static) {
        *BEFORE_REWRITE_RENAME.lock().expect("rewind fault") = Some(Box::new(hook));
    }

    pub fn fail_rewrite_rename_for(path: PathBuf) {
        FAIL_REWRITE.lock().expect("rewind fault").push(path);
    }

    pub fn take_fail_rewrite(path: &Path) -> bool {
        let mut pending = FAIL_REWRITE.lock().expect("rewind fault");
        if let Some(index) = pending.iter().position(|p| p == path) {
            pending.remove(index);
            true
        } else {
            false
        }
    }

    pub fn set_force_open_error(kind: io::ErrorKind) {
        *FORCE_OPEN_ERROR.lock().expect("rewind fault") = Some(kind);
    }

    pub fn take_before_open() {
        if let Some(hook) = BEFORE_OPEN.lock().expect("rewind fault").take() {
            hook();
        }
    }

    pub fn take_after_metadata() {
        if let Some(hook) = AFTER_METADATA.lock().expect("rewind fault").take() {
            hook();
        }
    }

    pub fn take_before_rewrite_rename(path: &Path) {
        if let Some(hook) = BEFORE_REWRITE_RENAME.lock().expect("rewind fault").take() {
            hook(path.to_path_buf());
        }
    }

    pub fn take_force_open_error() -> Option<io::ErrorKind> {
        FORCE_OPEN_ERROR.lock().expect("rewind fault").take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn first_before_snapshot_wins_and_after_last_wins() {
        let mut point = RewindPoint::new(3);
        let path = PathBuf::from("/tmp/a.rs");
        point.add_before(FileSnapshot {
            path: path.clone(),
            content: Some("v1".into()),
            unix_mode: None,
        });
        point.add_before(FileSnapshot {
            path: path.clone(),
            content: Some("v2".into()),
            unix_mode: None,
        });
        point.set_after(FileSnapshot {
            path: path.clone(),
            content: Some("v9".into()),
            unix_mode: None,
        });
        point.set_after(FileSnapshot {
            path: path.clone(),
            content: Some("v10".into()),
            unix_mode: None,
        });
        assert_eq!(point.before[&path].content.as_deref(), Some("v1"));
        assert_eq!(point.after[&path].content.as_deref(), Some("v10"));
    }

    #[tokio::test]
    async fn points_roundtrip_through_append_only_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = rewind_points_path(&dir.path().join("s.jsonl"));
        let mut first = RewindPoint::new(1);
        first.add_before(FileSnapshot {
            path: dir.path().join("f.txt"),
            content: None,
            unix_mode: None,
        });
        let second = RewindPoint::new(2);
        append_point(&path, &first).await.unwrap();
        append_point(&path, &second).await.unwrap();
        let loaded = load_points(&path).await.unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].prompt_index, 1);
        assert_eq!(loaded[1].prompt_index, 2);
        assert!(!path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".jsonl"));
    }

    #[tokio::test]
    async fn duplicate_or_decreasing_prompt_index_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = rewind_points_path(&dir.path().join("s.jsonl"));
        let dup = format!(
            "{}\n{}\n",
            serde_json::to_string(&RewindPoint::new(1)).unwrap(),
            serde_json::to_string(&RewindPoint::new(1)).unwrap()
        );
        std::fs::write(&path, &dup).unwrap();
        let err = load_points(&path).await.unwrap_err();
        assert!(
            matches!(err, RewindLoadError::NonMonotonicIndex { line: 2 }),
            "{err:?}"
        );

        let decreasing = format!(
            "{}\n{}\n",
            serde_json::to_string(&RewindPoint::new(2)).unwrap(),
            serde_json::to_string(&RewindPoint::new(1)).unwrap()
        );
        std::fs::write(&path, &decreasing).unwrap();
        let err = load_points(&path).await.unwrap_err();
        assert!(
            matches!(err, RewindLoadError::NonMonotonicIndex { line: 2 }),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn missing_middle_point_is_repaired_by_atomic_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = rewind_points_path(&dir.path().join("s.jsonl"));
        append_point(&path, &RewindPoint::new(1)).await.unwrap();
        append_point(&path, &RewindPoint::new(3)).await.unwrap();
        let repaired = repair_points_for_indexed_users(&path, &[1, 2, 3])
            .await
            .unwrap();
        assert_eq!(
            repaired
                .iter()
                .map(|point| point.prompt_index)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(repaired[1].taints.iter().any(|taint| matches!(
            taint,
            CheckpointTaint::IncompleteCheckpoint { reason }
                if reason.contains("missing rewind point")
        )));
        let loaded = load_points(&path).await.unwrap();
        assert_eq!(
            loaded
                .iter()
                .map(|point| point.prompt_index)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let raw = std::fs::read_to_string(&path).unwrap();
        let indices: Vec<u64> = raw
            .lines()
            .map(|line| {
                serde_json::from_str::<RewindPoint>(line)
                    .unwrap()
                    .prompt_index
            })
            .collect();
        assert_eq!(indices, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn prompt_without_file_changes_still_persists_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = rewind_points_path(&dir.path().join("s.jsonl"));
        append_point(&path, &RewindPoint::new(7)).await.unwrap();
        let loaded = load_points(&path).await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].prompt_index, 7);
        assert!(loaded[0].before.is_empty());
        assert!(loaded[0].after.is_empty());
        assert!(loaded[0].taints.is_empty());
    }

    #[tokio::test]
    async fn truncated_tail_is_repaired_on_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = rewind_points_path(&dir.path().join("s.jsonl"));
        append_point(&path, &RewindPoint::new(1)).await.unwrap();
        let mut raw = std::fs::read(&path).unwrap();
        raw.extend_from_slice(b"{\"prompt_index\":2");
        std::fs::write(&path, &raw).unwrap();
        append_point(&path, &RewindPoint::new(2)).await.unwrap();
        let loaded = load_points(&path).await.unwrap();
        assert_eq!(
            loaded
                .iter()
                .map(|point| point.prompt_index)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[tokio::test]
    async fn complete_corrupt_middle_line_is_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = rewind_points_path(&dir.path().join("s.jsonl"));
        let raw = format!(
            "{}\n{{not-json}}\n{}\n",
            serde_json::to_string(&RewindPoint::new(1)).unwrap(),
            serde_json::to_string(&RewindPoint::new(3)).unwrap()
        );
        std::fs::write(&path, raw).unwrap();
        assert!(matches!(
            load_points(&path).await.unwrap_err(),
            RewindLoadError::InvalidLine { line: 2, .. }
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rewind_points_and_rewrite_temp_are_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = rewind_points_path(&dir.path().join("s.jsonl"));
        append_point(&path, &RewindPoint::new(1)).await.unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let observed = std::sync::Arc::new(std::sync::Mutex::new(None));
        let slot = observed.clone();
        fault::set_before_rewrite_rename(move |tmp| {
            let mode = std::fs::metadata(&tmp).unwrap().permissions().mode() & 0o777;
            *slot.lock().unwrap() = Some(mode);
        });
        rewrite_points_atomic(&path, &[RewindPoint::new(1), RewindPoint::new(2)])
            .await
            .unwrap();
        assert_eq!(*observed.lock().unwrap(), Some(0o600));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn snapshot_skips_large_and_non_utf8_files() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok.txt");
        std::fs::write(&ok, "hello").unwrap();
        match snapshot_file(dir.path(), &ok) {
            SnapshotOutcome::Captured(snapshot) => {
                assert_eq!(snapshot.content.as_deref(), Some("hello"));
                #[cfg(unix)]
                assert!(snapshot.unix_mode.is_some());
            }
            other => panic!("{other:?}"),
        }

        let missing = dir.path().join("missing.txt");
        match snapshot_file(dir.path(), &missing) {
            SnapshotOutcome::Captured(snapshot) => assert!(snapshot.content.is_none()),
            other => panic!("{other:?}"),
        }

        let large = dir.path().join("large.txt");
        std::fs::write(&large, vec![b'x'; MAX_SNAPSHOT_BYTES + 1]).unwrap();
        assert!(matches!(
            snapshot_file(dir.path(), &large),
            SnapshotOutcome::Unsupported(reason) if reason.contains("1 MiB")
        ));

        let binary = dir.path().join("bin.txt");
        std::fs::write(&binary, [0xff, 0xfe]).unwrap();
        assert!(matches!(
            snapshot_file(dir.path(), &binary),
            SnapshotOutcome::Unsupported(reason) if reason.contains("UTF-8")
        ));

        let nested = dir.path().join("dir");
        std::fs::create_dir(&nested).unwrap();
        assert!(matches!(
            snapshot_file(dir.path(), &nested),
            SnapshotOutcome::Unsupported(_)
        ));

        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&ok, &link).unwrap();
            assert!(
                matches!(
                    snapshot_file(dir.path(), &link),
                    SnapshotOutcome::Unsupported(_) | SnapshotOutcome::Io(_)
                ),
                "symlink leaf must not be captured as a regular file"
            );
        }
    }

    #[test]
    fn permission_denied_is_not_treated_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");
        std::fs::write(&path, "nope").unwrap();
        fault::set_force_open_error(io::ErrorKind::PermissionDenied);
        match snapshot_file(dir.path(), &path) {
            SnapshotOutcome::Io(error) => {
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            }
            SnapshotOutcome::Captured(snapshot) => {
                panic!("permission denied must not look absent: {snapshot:?}")
            }
            other => panic!("{other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_uses_one_handle_and_bounded_read_across_races() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("leaked.txt");
        std::fs::write(&sentinel, "OUTSIDE-SECRET").unwrap();

        let leaf = dir.path().join("target.txt");
        std::fs::write(&leaf, "inside").unwrap();
        let leaf_for_hook = leaf.clone();
        let sentinel_for_hook = sentinel.clone();
        fault::set_before_open(move || {
            std::fs::remove_file(&leaf_for_hook).unwrap();
            std::os::unix::fs::symlink(&sentinel_for_hook, &leaf_for_hook).unwrap();
        });
        match snapshot_file(dir.path(), &leaf) {
            SnapshotOutcome::Captured(snapshot) => {
                assert_ne!(snapshot.content.as_deref(), Some("OUTSIDE-SECRET"));
                panic!("leaf symlink race must not capture sentinel: {snapshot:?}");
            }
            SnapshotOutcome::Unsupported(_) | SnapshotOutcome::Io(_) => {}
        }
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "OUTSIDE-SECRET"
        );

        let grow = dir.path().join("grow.txt");
        std::fs::write(&grow, "small").unwrap();
        let grow_for_hook = grow.clone();
        fault::set_after_metadata(move || {
            std::fs::write(&grow_for_hook, vec![b'z'; MAX_SNAPSHOT_BYTES + 64]).unwrap();
        });
        assert!(matches!(
            snapshot_file(dir.path(), &grow),
            SnapshotOutcome::Unsupported(reason) if reason.contains("1 MiB")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_does_not_follow_parent_directory_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("file.txt"), "inside").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("file.txt");
        std::fs::write(&sentinel, "OUTSIDE-SECRET").unwrap();
        std::fs::remove_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(outside.path(), &nested).unwrap();

        let target = nested.join("file.txt");
        match snapshot_file(dir.path(), &target) {
            SnapshotOutcome::Captured(snapshot) => {
                panic!("parent directory symlink must not capture sentinel: {snapshot:?}");
            }
            SnapshotOutcome::Unsupported(_) | SnapshotOutcome::Io(_) => {}
        }
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "OUTSIDE-SECRET"
        );
    }

    #[test]
    fn plan_uses_earliest_before_and_latest_after_across_points() {
        let mut p1 = RewindPoint::new(1);
        p1.add_before(FileSnapshot {
            path: "f".into(),
            content: Some("v1".into()),
            unix_mode: Some(0o644),
        });
        p1.set_after(FileSnapshot {
            path: "f".into(),
            content: Some("v2".into()),
            unix_mode: Some(0o644),
        });
        let mut p2 = RewindPoint::new(2);
        p2.add_before(FileSnapshot {
            path: "f".into(),
            content: Some("v2".into()),
            unix_mode: Some(0o644),
        });
        p2.set_after(FileSnapshot {
            path: "f".into(),
            content: Some("v3".into()),
            unix_mode: Some(0o644),
        });
        let plans = plan_rewind(&[p1.clone(), p2.clone()], 1);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].restore_to.content.as_deref(), Some("v1"));
        assert_eq!(plans[0].expected_now.content.as_deref(), Some("v3"));
        let plans = plan_rewind(&[p1, p2], 2);
        assert_eq!(plans[0].restore_to.content.as_deref(), Some("v2"));
    }

    #[tokio::test]
    async fn conflict_detected_when_file_changed_after_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "external-edit").unwrap();
        let plan = RewindFilePlan {
            path: path.clone(),
            restore_to: FileSnapshot {
                path: path.clone(),
                content: Some("v1".into()),
                unix_mode: None,
            },
            expected_now: FileSnapshot {
                path: path.clone(),
                content: Some("agent-v2".into()),
                unix_mode: None,
            },
        };
        let conflicts = detect_conflicts(dir.path(), &[plan]).await;
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, ConflictKind::ModifiedExternally);
    }

    fn captured(root: &Path, path: &Path) -> FileSnapshot {
        match snapshot_file(root, path) {
            SnapshotOutcome::Captured(snapshot) => snapshot,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn tainted_range_refuses_file_rewind() {
        let mut p1 = RewindPoint::new(1);
        p1.mark_taint(CheckpointTaint::BashExecuted);
        let mut p2 = RewindPoint::new(2);
        p2.mark_taint(CheckpointTaint::UnsupportedFile {
            path: "x".into(),
            reason: "symlink".into(),
        });
        let taints = range_taints(&[p1, p2], 1);
        assert!(taints
            .iter()
            .any(|t| matches!(t, CheckpointTaint::BashExecuted)));
        assert!(taints
            .iter()
            .any(|t| matches!(t, CheckpointTaint::UnsupportedFile { .. })));
    }

    #[tokio::test]
    async fn tainted_prepare_does_not_create_journal_or_touch_files() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "now").unwrap();
        let original = std::fs::read(&file).unwrap();
        let mut point = RewindPoint::new(1);
        point.mark_taint(CheckpointTaint::SnapshotIo {
            path: file.clone(),
            message: "denied".into(),
        });
        point.add_before(captured(dir.path(), &file));
        point.set_after(captured(dir.path(), &file));
        let taints = range_taints(std::slice::from_ref(&point), 1);
        let plans = plan_rewind(std::slice::from_ref(&point), 1);
        let err = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-taint".into(),
            1,
            &plans,
            &[],
            sidecar_suffix(&session, ".dummy-conv"),
            sidecar_suffix(&session, ".dummy-meta"),
            sidecar_suffix(&session, ".dummy-hist"),
            &taints,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, PrepareError::Taints(_)));
        assert!(!rewind_txn_path(&session).exists());
        assert_eq!(std::fs::read(&file).unwrap(), original);
    }

    #[tokio::test]
    async fn rewind_transaction_allows_background_task_taint_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "now").unwrap();

        let mut point = RewindPoint::new(1);
        point.mark_taint(CheckpointTaint::BackgroundTask);
        point.add_before(captured(dir.path(), &file));
        point.set_after(captured(dir.path(), &file));

        let taints = range_taints(std::slice::from_ref(&point), 1);
        assert_eq!(taints, vec![CheckpointTaint::BackgroundTask]);
        assert_eq!(blocking_taints(&taints), Vec::<CheckpointTaint>::new());

        let plans = plan_rewind(std::slice::from_ref(&point), 1);
        let txn_res = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-bg-taint".into(),
            1,
            &plans,
            &[],
            sidecar_suffix(&session, ".dummy-conv"),
            sidecar_suffix(&session, ".dummy-meta"),
            sidecar_suffix(&session, ".dummy-hist"),
            &taints,
            None,
        )
        .await;
        assert!(
            txn_res.is_ok(),
            "prepare_rewind_transaction failed: {:?}",
            txn_res.err()
        );

        // Verify mixed [BackgroundTask, Subagent] still blocks on Subagent
        let mut mixed_point = RewindPoint::new(1);
        mixed_point.mark_taint(CheckpointTaint::BackgroundTask);
        mixed_point.mark_taint(CheckpointTaint::Subagent {
            reason: "subagent active".into(),
        });
        let mixed_taints = range_taints(std::slice::from_ref(&mixed_point), 1);
        let blocking = blocking_taints(&mixed_taints);
        assert_eq!(blocking.len(), 1);
        assert!(matches!(blocking[0], CheckpointTaint::Subagent { .. }));

        let mixed_err = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-mixed-taint".into(),
            1,
            &plans,
            &[],
            sidecar_suffix(&session, ".dummy-conv2"),
            sidecar_suffix(&session, ".dummy-meta2"),
            sidecar_suffix(&session, ".dummy-hist2"),
            &mixed_taints,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(mixed_err, PrepareError::Taints(_)));
    }

    async fn two_file_session() -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        PathBuf,
        Vec<RewindFilePlan>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, "a-old").unwrap();
        std::fs::write(&b, "b-old").unwrap();
        let restore_a = captured(dir.path(), &a);
        let restore_b = captured(dir.path(), &b);
        std::fs::write(&a, "a-new").unwrap();
        std::fs::write(&b, "b-new").unwrap();
        let expected_a = captured(dir.path(), &a);
        let expected_b = captured(dir.path(), &b);
        let chat = crate::handle::ChatStateHandle::spawn(session.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_indexed_user_message("one".into(), 1)
            .await
            .unwrap();
        chat.push_indexed_user_message("two".into(), 2)
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);
        let plans = vec![
            RewindFilePlan {
                path: a.clone(),
                restore_to: restore_a,
                expected_now: expected_a,
            },
            RewindFilePlan {
                path: b.clone(),
                restore_to: restore_b,
                expected_now: expected_b,
            },
        ];
        (dir, session, a, b, plans)
    }

    #[tokio::test]
    async fn transaction_rolls_back_when_second_file_or_conversation_replace_fails() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, plans) = two_file_session().await;
        let a_before = std::fs::read(&a).unwrap();
        let b_before = std::fs::read(&b).unwrap();

        crate::rewind_txn::txn_fault::fail_apply_for(b.clone());
        let chat = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let jsonl_before = std::fs::read(&session).unwrap();
        let meta_path = crate::usage::meta_path_for(&session);
        let meta_before = std::fs::read(&meta_path).ok();
        let items = chat.items().await.unwrap();
        let cut = items
            .iter()
            .position(|item| matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2)))
            .unwrap();
        let new_items = items[..cut].to_vec();
        let guard = chat
            .prepare_rewind(
                new_items.clone(),
                crate::usage::TokenLedger::reseeded_for_items(&new_items),
                "txn-files".into(),
            )
            .await
            .unwrap();
        let mut txn = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-files".into(),
            2,
            &plans,
            &[],
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        txn.set_phase(RewindPhase::Applying).await.unwrap();
        assert!(txn.apply_files().await.is_err());
        txn.rollback().await.unwrap();
        let _ = guard.abort().await;
        assert_eq!(std::fs::read(&a).unwrap(), a_before);
        assert_eq!(std::fs::read(&b).unwrap(), b_before);
        assert_eq!(std::fs::read(&session).unwrap(), jsonl_before);
        assert_eq!(std::fs::read(&meta_path).ok(), meta_before);
        chat.shutdown_history().await.unwrap();
        drop(chat);

        crate::rewind_txn::txn_fault::fail_conversation_rename();
        let chat = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let items = chat.items().await.unwrap();
        let new_items = items[..cut].to_vec();
        let guard = chat
            .prepare_rewind(
                new_items.clone(),
                crate::usage::TokenLedger::reseeded_for_items(&new_items),
                "txn-conv".into(),
            )
            .await
            .unwrap();
        let mut txn = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-conv".into(),
            2,
            &plans,
            &[],
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        txn.set_phase(RewindPhase::Applying).await.unwrap();
        txn.apply_files().await.unwrap();
        assert!(guard.commit().await.is_err());
        txn.rollback().await.unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), a_before);
        assert_eq!(std::fs::read(&b).unwrap(), b_before);
        assert_eq!(std::fs::read(&session).unwrap(), jsonl_before);
        assert_eq!(std::fs::read(&meta_path).ok(), meta_before);
    }

    #[tokio::test]
    async fn rollback_does_not_overwrite_external_edit_made_during_transaction() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, plans) = two_file_session().await;
        crate::rewind_txn::txn_fault::fail_apply_for(b.clone());
        let a_for_hook = a.clone();
        crate::rewind_txn::txn_fault::set_after_apply(move |_| {
            std::fs::write(&a_for_hook, "user-edit-during-txn").unwrap();
        });
        let chat = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let items = chat.items().await.unwrap();
        let cut = items
            .iter()
            .position(|item| matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2)))
            .unwrap();
        let new_items = items[..cut].to_vec();
        let guard = chat
            .prepare_rewind(
                new_items.clone(),
                crate::usage::TokenLedger::reseeded_for_items(&new_items),
                "txn-ext".into(),
            )
            .await
            .unwrap();
        let mut txn = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-ext".into(),
            2,
            &plans,
            &[],
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        txn.set_phase(RewindPhase::Applying).await.unwrap();
        assert!(txn.apply_files().await.is_err());
        let err = txn.rollback().await.unwrap_err();
        assert!(matches!(err, TxnError::RecoveryConflict { .. }), "{err:?}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "user-edit-during-txn");
        assert!(rewind_txn_path(&session).exists());
        let backup = txn.journal.file_backups[0]
            .backup_path
            .as_ref()
            .expect("backup retained");
        assert!(backup.exists());
        let _ = guard.abort().await;
    }

    struct SessionBytes {
        jsonl: Vec<u8>,
        meta: Vec<u8>,
        points: Vec<u8>,
        a: Vec<u8>,
        b: Vec<u8>,
    }

    fn read_session_bytes(session: &Path, a: &Path, b: &Path) -> SessionBytes {
        SessionBytes {
            jsonl: std::fs::read(session).unwrap(),
            meta: std::fs::read(crate::usage::meta_path_for(session)).unwrap(),
            points: std::fs::read(rewind_points_path(session)).unwrap(),
            a: std::fs::read(a).unwrap(),
            b: std::fs::read(b).unwrap(),
        }
    }

    fn assert_matches_pre_rewind(session: &Path, a: &Path, b: &Path, before: &SessionBytes) {
        assert_eq!(
            std::fs::read(session).unwrap(),
            before.jsonl,
            "conversation jsonl mixed"
        );
        assert_eq!(
            std::fs::read(crate::usage::meta_path_for(session)).unwrap(),
            before.meta,
            "session meta mixed"
        );
        assert_eq!(
            std::fs::read(rewind_points_path(session)).unwrap(),
            before.points,
            "rewind points mixed"
        );
        assert_eq!(
            std::fs::read(a).unwrap(),
            before.a,
            "workspace file a mixed"
        );
        assert_eq!(
            std::fs::read(b).unwrap(),
            before.b,
            "workspace file b mixed"
        );
    }

    fn assert_error_hides_payloads(err: &impl ToString) {
        let msg = err.to_string();
        assert!(
            !msg.contains("one")
                && !msg.contains("two")
                && !msg.contains("a-old")
                && !msg.contains("a-new")
                && !msg.contains("b-old")
                && !msg.contains("b-new"),
            "error must not dump payloads: {msg}"
        );
    }

    async fn applying_files_two_file_txn() -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        PathBuf,
        SessionBytes,
        crate::handle::ChatStateHandle,
        crate::handle::ChatRewindGuard,
        RewindTransaction,
    ) {
        let (dir, session, a, b, plans) = two_file_session().await;
        let points_path = rewind_points_path(&session);
        let point_one = RewindPoint::new(1);
        let point_two = RewindPoint::new(2);
        append_point(&points_path, &point_one).await.unwrap();
        append_point(&points_path, &point_two).await.unwrap();
        let chat = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let before = read_session_bytes(&session, &a, &b);
        let items = chat.items().await.unwrap();
        let cut = items
            .iter()
            .position(|item| matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2)))
            .unwrap();
        let new_items = items[..cut].to_vec();
        let remaining_points = vec![point_one];
        let guard = chat
            .prepare_rewind(
                new_items.clone(),
                crate::usage::TokenLedger::reseeded_for_items(&new_items),
                "txn-post-rename".into(),
            )
            .await
            .unwrap();
        let mut txn = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-post-rename".into(),
            2,
            &plans,
            &remaining_points,
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        txn.set_phase(RewindPhase::Applying).await.unwrap();
        txn.apply_files().await.unwrap();
        (dir, session, a, b, before, chat, guard, txn)
    }

    async fn applying_two_file_txn() -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        PathBuf,
        SessionBytes,
        crate::handle::ChatStateHandle,
        crate::handle::ChatRewindGuard,
        RewindTransaction,
    ) {
        let (dir, session, a, b, before, chat, guard, mut txn) =
            applying_files_two_file_txn().await;
        txn.apply_points().await.unwrap();
        (dir, session, a, b, before, chat, guard, txn)
    }

    #[tokio::test]
    async fn journal_atomic_replace_failure_preserves_previous_journal() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, _a, _b, _before, chat, guard, mut txn) =
            applying_files_two_file_txn().await;
        let journal_path = rewind_txn_path(&session);
        let before = std::fs::read(&journal_path).unwrap();
        let before_journal: RewindJournal = serde_json::from_slice(&before).unwrap();

        crate::persist::fault::fail_atomic_replace_for(journal_path.clone());
        let err = txn.set_phase(RewindPhase::RollingBack).await.unwrap_err();
        assert_error_hides_payloads(&err);

        let after = std::fs::read(&journal_path).unwrap();
        let after_journal: RewindJournal = serde_json::from_slice(&after).unwrap();
        assert_eq!(
            after, before,
            "failed replace must not truncate the journal"
        );
        assert_eq!(after_journal.phase, before_journal.phase);
        let _ = guard.abort().await;
        chat.shutdown_history().await.unwrap();
        drop(chat);
        drop(txn);
        let _keep = dir;
    }

    #[tokio::test]
    async fn rollback_recovery_retries_after_points_restore_before_journal_mark() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, before, chat, guard, mut txn) = applying_two_file_txn().await;
        let points_backup = txn.journal.points_backup.clone().unwrap();
        crate::rewind_txn::txn_fault::fail_after_points_restore();
        let err = txn.rollback().await.unwrap_err();
        assert_error_hides_payloads(&err);
        assert!(
            points_backup.exists(),
            "a retryable rollback must retain the points backup"
        );

        guard.release_without_abort();
        chat.shutdown_history().await.unwrap();
        drop(chat);
        drop(txn);
        let loaded = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        assert_matches_pre_rewind(&session, &a, &b, &before);
        assert!(!rewind_txn_path(&session).exists());
        assert!(has_prompt(&loaded.items().await.unwrap(), 2));
        let _keep = dir;
    }

    #[tokio::test]
    async fn transaction_rolls_back_after_conversation_rename_before_journal_mark() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, before, chat, guard, txn) = applying_two_file_txn().await;
        crate::rewind_txn::txn_fault::fail_after_conversation_rename();
        let err = match guard.commit().await {
            Ok(()) => panic!("commit must fail after jsonl rename before journal mark"),
            Err(err) => err,
        };
        assert_error_hides_payloads(&err);
        assert!(
            !txn.journal.conversation_applied,
            "journal in memory must still be unmarked"
        );
        chat.shutdown_history().await.unwrap();
        drop(chat);
        drop(txn);
        let loaded = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let _keep = dir;
        assert_matches_pre_rewind(&session, &a, &b, &before);
        assert!(!rewind_txn_path(&session).exists());
        let items = loaded.items().await.unwrap();
        assert!(items.iter().any(|item| {
            matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2))
        }));
    }

    #[tokio::test]
    async fn transaction_rolls_back_when_meta_rename_fails_after_jsonl_rename() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, before, chat, guard, txn) = applying_two_file_txn().await;
        crate::rewind_txn::txn_fault::fail_meta_rename();
        let err = match guard.commit().await {
            Ok(()) => panic!("commit must fail when meta rename fails after jsonl rename"),
            Err(err) => err,
        };
        assert_error_hides_payloads(&err);
        chat.shutdown_history().await.unwrap();
        drop(chat);
        drop(txn);
        let loaded = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let _keep = dir;
        assert_matches_pre_rewind(&session, &a, &b, &before);
        assert!(!rewind_txn_path(&session).exists());
        let items = loaded.items().await.unwrap();
        assert!(items.iter().any(|item| {
            matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2))
        }));
    }

    fn has_prompt(items: &[protocol::ConversationItem], index: u64) -> bool {
        items.iter().any(|item| {
            matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(index))
        })
    }

    fn jsonl_has_content(path: &Path, needle: &str) -> bool {
        std::fs::read_to_string(path)
            .map(|text| text.contains(needle))
            .unwrap_or(false)
    }

    #[cfg(unix)]
    fn file_ino(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).unwrap().ino()
    }

    #[tokio::test]
    async fn live_handle_keeps_items_and_named_jsonl_when_mark_after_commit_fails() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, before, chat, guard, mut txn) = applying_two_file_txn().await;
        guard.commit().await.unwrap();
        crate::rewind_txn::txn_fault::fail_journal_persist();
        let err = match txn.mark_conversation_applied() {
            Ok(()) => panic!("journal mark must surface persist failure"),
            Err(err) => err,
        };
        assert_error_hides_payloads(&err);
        txn.rollback_live().await.unwrap();
        chat.restore_after_rewind_rollback().await.unwrap();
        let items = chat.items().await.unwrap();
        assert!(
            has_prompt(&items, 2),
            "live items must still contain the rewind target after rollback"
        );
        assert_matches_pre_rewind(&session, &a, &b, &before);
        chat.push_indexed_user_message("after-rollback".into(), 3)
            .await
            .unwrap();
        assert!(
            jsonl_has_content(&session, "after-rollback"),
            "push after live rollback must land in the named JSONL"
        );
        chat.shutdown_history().await.unwrap();
        drop(chat);
        let loaded = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let loaded_items = loaded.items().await.unwrap();
        assert!(has_prompt(&loaded_items, 2));
        assert!(has_prompt(&loaded_items, 3));
        let _keep = dir;
    }

    #[tokio::test]
    async fn live_handle_keeps_writer_inode_when_apply_files_fails() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, plans) = two_file_session().await;
        let chat = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let jsonl_before = std::fs::read(&session).unwrap();
        #[cfg(unix)]
        let ino_before = file_ino(&session);
        let items = chat.items().await.unwrap();
        let cut = items
            .iter()
            .position(|item| matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2)))
            .unwrap();
        let new_items = items[..cut].to_vec();
        let guard = chat
            .prepare_rewind(
                new_items.clone(),
                crate::usage::TokenLedger::reseeded_for_items(&new_items),
                "txn-live-files".into(),
            )
            .await
            .unwrap();
        let mut txn = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-live-files".into(),
            2,
            &plans,
            &[],
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        crate::rewind_txn::txn_fault::fail_apply_for(b.clone());
        txn.set_phase(RewindPhase::Applying).await.unwrap();
        assert!(txn.apply_files().await.is_err());
        let _ = guard.abort().await;
        txn.rollback_live().await.unwrap();
        #[cfg(unix)]
        assert_eq!(
            file_ino(&session),
            ino_before,
            "live rollback must not replace the JSONL inode still held by the actor"
        );
        assert_eq!(std::fs::read(&session).unwrap(), jsonl_before);
        chat.push_indexed_user_message("after-rollback".into(), 3)
            .await
            .unwrap();
        assert!(
            jsonl_has_content(&session, "after-rollback"),
            "push after apply-files rollback must land in the named JSONL"
        );
        chat.shutdown_history().await.unwrap();
        drop(chat);
        let loaded = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let loaded_items = loaded.items().await.unwrap();
        assert!(has_prompt(&loaded_items, 2));
        assert!(has_prompt(&loaded_items, 3));
        assert_eq!(std::fs::read(&a).unwrap(), b"a-new");
        assert_eq!(std::fs::read(&b).unwrap(), b"b-new");
        let _keep = dir;
    }

    #[tokio::test]
    async fn transaction_rolls_back_when_points_rename_fails() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, before, chat, guard, mut txn) =
            applying_files_two_file_txn().await;
        crate::rewind_txn::txn_fault::fail_points_rename();
        let err = txn.apply_points().await.unwrap_err();
        assert_error_hides_payloads(&err);
        guard.abort().await.unwrap();
        txn.rollback_live().await.unwrap();
        chat.restore_after_rewind_rollback().await.unwrap();

        assert_matches_pre_rewind(&session, &a, &b, &before);
        assert!(!rewind_txn_path(&session).exists());
        assert!(has_prompt(&chat.items().await.unwrap(), 2));
        chat.push_indexed_user_message("after-points-failure".into(), 3)
            .await
            .unwrap();
        assert!(jsonl_has_content(&session, "after-points-failure"));
        let _keep = dir;
    }

    #[tokio::test]
    async fn transaction_rollback_removes_new_points_after_post_rename_failure() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, plans) = two_file_session().await;
        let points_path = rewind_points_path(&session);
        assert!(!points_path.exists());
        let chat = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        // Loading repairs missing checkpoints; model an external removal after load.
        std::fs::remove_file(&points_path).unwrap();
        assert!(!points_path.exists());
        let jsonl_before = std::fs::read(&session).unwrap();
        let meta_path = crate::usage::meta_path_for(&session);
        let meta_before = std::fs::read(&meta_path).unwrap();
        let items = chat.items().await.unwrap();
        let cut = items
            .iter()
            .position(|item| matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2)))
            .unwrap();
        let new_items = items[..cut].to_vec();
        let guard = chat
            .prepare_rewind(
                new_items.clone(),
                crate::usage::TokenLedger::reseeded_for_items(&new_items),
                "txn-new-points".into(),
            )
            .await
            .unwrap();
        let mut txn = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-new-points".into(),
            2,
            &plans,
            &[],
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        txn.set_phase(RewindPhase::Applying).await.unwrap();
        txn.apply_files().await.unwrap();
        crate::rewind_txn::txn_fault::fail_after_points_rename();
        let err = txn.apply_points().await.unwrap_err();
        assert_error_hides_payloads(&err);
        guard.abort().await.unwrap();
        txn.rollback_live().await.unwrap();
        chat.restore_after_rewind_rollback().await.unwrap();

        assert_eq!(std::fs::read(&session).unwrap(), jsonl_before);
        assert_eq!(std::fs::read(&meta_path).unwrap(), meta_before);
        assert_eq!(std::fs::read(&a).unwrap(), b"a-new");
        assert_eq!(std::fs::read(&b).unwrap(), b"b-new");
        assert!(
            !points_path.exists(),
            "failed rewind must restore the original absence of a points sidecar"
        );
        assert!(!rewind_txn_path(&session).exists());
        assert!(has_prompt(&chat.items().await.unwrap(), 2));
        let _keep = dir;
    }

    #[tokio::test]
    async fn crash_recovery_removes_new_points_after_post_rename_failure() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let original = b"{\"type\":\"system\",\"content\":\"sys\"}\n";
        std::fs::write(&session, original).unwrap();
        let points_path = rewind_points_path(&session);
        let mut txn = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-new-points-crash".into(),
            1,
            &[],
            &[],
            dir.path().join("conversation.tmp"),
            dir.path().join("meta.tmp"),
            PathBuf::new(),
            &[],
            None,
        )
        .await
        .unwrap();
        txn.set_phase(RewindPhase::Applying).await.unwrap();
        crate::rewind_txn::txn_fault::fail_after_points_rename();
        assert!(txn.apply_points().await.is_err());
        drop(txn);

        assert!(recover_incomplete_rewind(&session).await.unwrap().recovered);
        assert_eq!(std::fs::read(&session).unwrap(), original);
        assert!(
            !points_path.exists(),
            "crash recovery must restore the original absence of a points sidecar"
        );
        assert!(!rewind_txn_path(&session).exists());
    }

    #[tokio::test]
    async fn transaction_rolls_back_points_when_journal_fails_after_points_rename() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, before, chat, guard, mut txn) =
            applying_files_two_file_txn().await;
        crate::rewind_txn::txn_fault::fail_after_points_rename();
        let err = match txn.apply_points().await {
            Ok(()) => panic!("apply_points must fail after rename before journal mark"),
            Err(err) => err,
        };
        assert_error_hides_payloads(&err);
        assert!(
            !txn.journal.points_applied,
            "in-memory journal must still be unmarked when persist has not run"
        );
        let rollback = txn.rollback().await;
        if let Err(rollback_err) = &rollback {
            assert_error_hides_payloads(rollback_err);
        }
        rollback.unwrap();
        let _ = guard.abort().await;
        assert_eq!(
            std::fs::read(rewind_points_path(&session)).unwrap(),
            before.points,
            "points must be restored after post-rename journal failure"
        );
        assert_matches_pre_rewind(&session, &a, &b, &before);
        chat.shutdown_history().await.unwrap();
        drop(chat);
        let _keep = dir;
    }

    #[tokio::test]
    async fn mark_conversation_applied_must_not_clear_actor_meta_applied() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, _a, _b, _before, chat, guard, mut txn) = applying_two_file_txn().await;
        guard.commit().await.unwrap();
        let journal_path = rewind_txn_path(&session);
        let before: RewindJournal =
            serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
        assert!(
            before.conversation_applied && before.meta_applied && before.history_applied,
            "actor commit must persist conversation, meta, and history flags"
        );
        txn.mark_conversation_applied().unwrap();
        let after: RewindJournal =
            serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
        assert!(
            after.meta_applied,
            "mark_conversation_applied must not rewrite meta_applied=false over the actor journal"
        );
        assert!(after.conversation_applied);
        chat.shutdown_history().await.unwrap();
        drop(chat);
        let _keep = dir;
    }

    #[tokio::test]
    async fn finish_after_actor_commit_does_not_rollback_when_journal_persist_fails() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, _a, _b, _before, chat, guard, mut txn) = applying_two_file_txn().await;
        guard.commit().await.unwrap();
        txn.note_session_artifacts_applied();
        crate::rewind_txn::txn_fault::fail_journal_persist();
        let err = match txn.finish_committed().await {
            Ok(()) => panic!("finish_committed must surface journal persist failure"),
            Err(err) => err,
        };
        assert_error_hides_payloads(&err);
        chat.shutdown_history().await.unwrap();
        drop(chat);
        drop(txn);

        let loaded = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let items = loaded.items().await.unwrap();
        assert!(
            has_prompt(&items, 1),
            "applied rewind must keep the remaining conversation"
        );
        assert!(
            !has_prompt(&items, 2),
            "must not roll back an already-applied rewind after post-commit journal persist failure"
        );
        let _keep = dir;
    }

    #[tokio::test]
    async fn mark_conversation_applied_failure_does_not_leave_truncated_conversation() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, before, chat, guard, mut txn) = applying_two_file_txn().await;
        guard.commit().await.unwrap();
        crate::rewind_txn::txn_fault::fail_journal_persist();
        let err = match txn.mark_conversation_applied() {
            Ok(()) => panic!("journal mark must surface persist failure"),
            Err(err) => err,
        };
        assert_error_hides_payloads(&err);
        let rollback = txn.rollback().await;
        if let Err(rollback_err) = &rollback {
            assert_error_hides_payloads(rollback_err);
        }
        rollback.unwrap();
        chat.shutdown_history().await.unwrap();
        drop(chat);
        let loaded = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let _keep = dir;
        assert_matches_pre_rewind(&session, &a, &b, &before);
        assert!(!rewind_txn_path(&session).exists());
        let items = loaded.items().await.unwrap();
        assert!(items.iter().any(|item| {
            matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2))
        }));
    }

    #[tokio::test]
    async fn finish_committed_persist_failure_does_not_rollback_applied_rewind_on_load() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, _before, chat, guard, mut txn) = applying_two_file_txn().await;
        guard.commit().await.unwrap();
        txn.mark_conversation_applied().unwrap();
        txn.mark_meta_applied().unwrap();
        crate::rewind_txn::txn_fault::fail_journal_persist();
        let err = match txn.finish_committed().await {
            Ok(()) => panic!("finish_committed must surface journal persist failure"),
            Err(err) => err,
        };
        assert_error_hides_payloads(&err);
        chat.shutdown_history().await.unwrap();
        drop(chat);
        drop(txn);

        let loaded = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let items = loaded.items().await.unwrap();
        assert!(
            has_prompt(&items, 1),
            "applied rewind must keep the remaining conversation"
        );
        assert!(
            !has_prompt(&items, 2),
            "load must not roll back an already-applied rewind after finish_committed persist failure"
        );
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a-old");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "b-old");
        assert!(
            !rewind_txn_path(&session).exists(),
            "recover must finish the committed journal instead of leaving it behind"
        );
        let _keep = dir;
    }

    #[tokio::test]
    async fn load_recovers_crash_after_meta_before_history_commit() {
        let _fault = crate::rewind_txn::txn_fault::lock().await;
        let (dir, session, a, b, plans) = two_file_session().await;
        let chat = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let live = chat.items().await.unwrap();
        chat.capture_rewind_history(&live).await.unwrap();
        let sidecar = crate::persist::rewind_history_path(&session);
        let sidecar_before = std::fs::read(&sidecar).unwrap();
        let jsonl_before = std::fs::read(&session).unwrap();
        let a_before = std::fs::read(&a).unwrap();
        let b_before = std::fs::read(&b).unwrap();
        let cut = live
            .iter()
            .position(|item| matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2)))
            .unwrap();
        let new_items = live[..cut].to_vec();
        let guard = chat
            .prepare_rewind(
                new_items.clone(),
                crate::usage::TokenLedger::reseeded_for_items(&new_items),
                "txn-history".into(),
            )
            .await
            .unwrap();
        let mut txn = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-history".into(),
            2,
            &plans,
            &[],
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        txn.set_phase(RewindPhase::Applying).await.unwrap();
        txn.apply_files().await.unwrap();
        txn.apply_points().await.unwrap();
        crate::rewind_txn::txn_fault::fail_history_rename();
        let err = guard.commit().await.unwrap_err();
        assert!(
            err.to_string().contains("injected history rename failure"),
            "{err}"
        );
        chat.shutdown_history().await.unwrap();
        drop(chat);
        drop(txn);

        let loaded = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&sidecar).unwrap(), sidecar_before);
        assert_eq!(std::fs::read(&session).unwrap(), jsonl_before);
        assert_eq!(std::fs::read(&a).unwrap(), a_before);
        assert_eq!(std::fs::read(&b).unwrap(), b_before);
        assert!(!rewind_txn_path(&session).exists());
        assert!(has_prompt(&loaded.items().await.unwrap(), 2));
        let _keep = dir;
    }

    #[tokio::test]
    async fn load_recovers_crash_after_files_before_conversation_commit() {
        let (dir, session, a, b, plans) = two_file_session().await;
        let jsonl_before = std::fs::read(&session).unwrap();
        let a_before = std::fs::read(&a).unwrap();
        let b_before = std::fs::read(&b).unwrap();
        let chat = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let items = chat.items().await.unwrap();
        let cut = items
            .iter()
            .position(|item| matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2)))
            .unwrap();
        let new_items = items[..cut].to_vec();
        let guard = chat
            .prepare_rewind(
                new_items.clone(),
                crate::usage::TokenLedger::reseeded_for_items(&new_items),
                "txn-crash".into(),
            )
            .await
            .unwrap();
        let mut txn = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-crash".into(),
            2,
            &plans,
            &[],
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        txn.set_phase(RewindPhase::Applying).await.unwrap();
        guard.release_without_abort();
        txn.journal.file_backups[0].phase = FileOpPhase::Applying;
        txn.persist_journal().unwrap();
        apply_one_file_for_test(&txn.journal.write_root, &mut txn.journal.file_backups[0]).await;
        chat.shutdown_history().await.unwrap();
        drop(chat);

        let loaded = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&a).unwrap(), a_before);
        assert_eq!(std::fs::read(&b).unwrap(), b_before);
        assert_eq!(std::fs::read(&session).unwrap(), jsonl_before);
        assert!(!rewind_txn_path(&session).exists());
        let items = loaded.items().await.unwrap();
        assert!(items.iter().any(|item| {
            matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2))
        }));
    }

    async fn apply_one_file_for_test(root: &Path, op: &mut FileOp) {
        tools::rename_nofollow(root, op.staged_path.as_ref().unwrap(), &op.path).unwrap();
        if let Some(mode) = op.unix_mode {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&op.path).unwrap().permissions();
                perms.set_mode(mode);
                std::fs::set_permissions(&op.path, perms).unwrap();
            }
            let _ = mode;
        }
    }

    #[tokio::test]
    async fn load_recovers_crash_after_file_rollback_before_journal_mark() {
        let (dir, session, a, b, before, chat, guard, mut txn) =
            applying_files_two_file_txn().await;
        let index = txn.journal.file_backups.len() - 1;
        txn.journal.phase = RewindPhase::RollingBack;
        txn.journal.file_backups[index].phase = FileOpPhase::RollingBack;
        txn.persist_journal().unwrap();
        let op = &txn.journal.file_backups[index];
        let root = &op.write_root;
        tools::rename_nofollow(root, op.backup_path.as_ref().unwrap(), &op.path).unwrap();
        guard.release_without_abort();
        chat.shutdown_history().await.unwrap();
        drop(chat);
        drop(txn);

        let loaded = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        assert_matches_pre_rewind(&session, &a, &b, &before);
        assert!(!rewind_txn_path(&session).exists());
        loaded.shutdown_history().await.unwrap();
        drop(loaded);
        let _keep = dir;
    }

    #[tokio::test]
    async fn transaction_uses_the_matching_extra_writable_root() {
        use tools::{SessionPolicy, WritePathGuard};

        let workspace = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        let session = workspace.path().join("s.jsonl");
        std::fs::write(&session, "{\"schema_version\":2}\n").unwrap();
        let target = extra.path().join("outside.txt");
        std::fs::write(&target, "now").unwrap();
        let plan = RewindFilePlan {
            path: target.clone(),
            restore_to: FileSnapshot {
                path: target.clone(),
                content: Some("before".into()),
                unix_mode: None,
            },
            expected_now: captured(extra.path(), &target),
        };
        let policy = SessionPolicy {
            writable_roots: vec![extra.path().to_path_buf()],
            enforce_workspace_boundary: true,
            ..SessionPolicy::default()
        };
        let write_guard = WritePathGuard::from_policy(&policy, workspace.path().to_path_buf());
        let mut txn = prepare_rewind_transaction(
            &session,
            workspace.path(),
            "txn-extra-root".into(),
            1,
            &[plan],
            &[],
            workspace.path().join("conversation.tmp"),
            workspace.path().join("meta.tmp"),
            workspace.path().join("history.tmp"),
            &[],
            Some(&write_guard),
        )
        .await
        .unwrap();

        assert_eq!(txn.journal.file_backups[0].write_root, extra.path());
        txn.set_phase(RewindPhase::Applying).await.unwrap();
        txn.apply_files().await.unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "before");
        txn.rollback().await.unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "now");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transaction_journal_staging_and_backups_are_mode_0600() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, session, _a, _b, plans) = two_file_session().await;
        let chat = crate::handle::ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        let items = chat.items().await.unwrap();
        let cut = items
            .iter()
            .position(|item| matches!(item, protocol::ConversationItem::User(u) if u.prompt_index == Some(2)))
            .unwrap();
        let new_items = items[..cut].to_vec();
        let guard = chat
            .prepare_rewind(
                new_items.clone(),
                crate::usage::TokenLedger::reseeded_for_items(&new_items),
                "txn-mode".into(),
            )
            .await
            .unwrap();
        let mut txn = prepare_rewind_transaction(
            &session,
            dir.path(),
            "txn-mode".into(),
            2,
            &plans,
            &[],
            guard.conversation_tmp().to_path_buf(),
            guard.meta_tmp().to_path_buf(),
            guard.history_tmp().to_path_buf(),
            &[],
            None,
        )
        .await
        .unwrap();
        let mode_of = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_of(&rewind_txn_path(&session)), 0o600);
        assert_eq!(mode_of(guard.conversation_tmp()), 0o600);
        assert_eq!(mode_of(guard.meta_tmp()), 0o600);
        assert_eq!(mode_of(guard.history_tmp()), 0o600);
        assert_eq!(mode_of(&txn.journal.points_tmp), 0o600);
        for op in &txn.journal.file_backups {
            if let Some(path) = &op.backup_path {
                assert_eq!(mode_of(path), 0o600, "{}", path.display());
            }
            if let Some(path) = &op.staged_path {
                assert_eq!(mode_of(path), 0o600, "{}", path.display());
            }
        }
        txn.abort_prepared().await.unwrap();
        let _ = guard.abort().await;
        assert!(!rewind_txn_path(&session).exists());
    }

    #[test]
    fn snapshot_budget_detects_file_and_byte_limits() {
        let mut point = RewindPoint::new(1);
        for i in 0..MAX_SNAPSHOT_FILES_PER_PROMPT {
            point.add_before(FileSnapshot {
                path: PathBuf::from(format!("f{i}")),
                content: Some("x".into()),
                unix_mode: None,
            });
        }
        assert!(point.snapshot_budget_exceeded(0));

        let mut point = RewindPoint::new(1);
        point.add_before(FileSnapshot {
            path: PathBuf::from("big"),
            content: Some("a".repeat(MAX_SNAPSHOT_TOTAL_BYTES)),
            unix_mode: None,
        });
        assert!(point.snapshot_budget_exceeded(1));
        assert!(!point.snapshot_budget_exceeded(0));
    }
}
