use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use nanobuild_tools::{open_snapshot_nofollow, SnapshotOpen};
use nanobuild_types::ConversationItem;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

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
    IncompleteCheckpoint { reason: String },
    UnsupportedFile { path: PathBuf, reason: String },
    SnapshotIo { path: PathBuf, message: String },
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

/// Canonicalize the parent without following a leaf symlink/reparse-point.
pub fn canonicalize_snapshot_target(path: &Path) -> std::io::Result<PathBuf> {
    let Some(leaf) = path.file_name() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path has no leaf component",
        ));
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match std::fs::canonicalize(parent) {
        Ok(canon_parent) => Ok(canon_parent.join(leaf)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            nanobuild_tools::canonicalize_nearest_existing(path)
        }
        Err(error) => Err(error),
    }
}

pub async fn append_point(path: &Path, point: &RewindPoint) -> std::io::Result<()> {
    validate_and_repair_append_tail(path, point.prompt_index).await?;
    let mut file = crate::persist::open_private_append(path).await?;
    let mut line = serde_json::to_vec(point).map_err(std::io::Error::other)?;
    line.push(b'\n');
    file.write_all(&line).await?;
    file.flush().await?;
    file.sync_data().await
}

pub async fn rewrite_points_atomic(path: &Path, points: &[RewindPoint]) -> std::io::Result<()> {
    validate_strictly_increasing(points)?;
    let tmp = {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".tmp-{}", uuid::Uuid::now_v7()));
        path.with_file_name(name)
    };
    let result: std::io::Result<()> = async {
        let mut file = crate::persist::open_private_create(&tmp).await?;
        for point in points {
            let mut line = serde_json::to_vec(point).map_err(std::io::Error::other)?;
            line.push(b'\n');
            file.write_all(&line).await?;
        }
        file.flush().await?;
        file.sync_data().await?;
        drop(file);
        #[cfg(test)]
        fault::take_before_rewrite_rename(&tmp);
        #[cfg(test)]
        if fault::take_fail_rewrite(path) {
            return Err(std::io::Error::other("injected rewrite failure"));
        }
        tokio::fs::rename(&tmp, path).await?;
        crate::persist::tighten_file_mode(path)?;
        if let Some(parent) = path.parent() {
            if let Ok(dir) = tokio::fs::File::open(parent).await {
                let _ = dir.sync_data().await;
            }
        }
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

pub fn snapshot_file(path: &Path) -> SnapshotOutcome {
    #[cfg(test)]
    if let Some(kind) = fault::take_force_open_error() {
        return SnapshotOutcome::Io(std::io::Error::new(kind, "injected snapshot open error"));
    }
    #[cfg(test)]
    fault::take_before_open();

    let mut file = match open_snapshot_nofollow(path) {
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
        match snapshot_file(&ok) {
            SnapshotOutcome::Captured(snapshot) => {
                assert_eq!(snapshot.content.as_deref(), Some("hello"));
                #[cfg(unix)]
                assert!(snapshot.unix_mode.is_some());
            }
            other => panic!("{other:?}"),
        }

        let missing = dir.path().join("missing.txt");
        match snapshot_file(&missing) {
            SnapshotOutcome::Captured(snapshot) => assert!(snapshot.content.is_none()),
            other => panic!("{other:?}"),
        }

        let large = dir.path().join("large.txt");
        std::fs::write(&large, vec![b'x'; MAX_SNAPSHOT_BYTES + 1]).unwrap();
        assert!(matches!(
            snapshot_file(&large),
            SnapshotOutcome::Unsupported(reason) if reason.contains("1 MiB")
        ));

        let binary = dir.path().join("bin.txt");
        std::fs::write(&binary, [0xff, 0xfe]).unwrap();
        assert!(matches!(
            snapshot_file(&binary),
            SnapshotOutcome::Unsupported(reason) if reason.contains("UTF-8")
        ));

        let nested = dir.path().join("dir");
        std::fs::create_dir(&nested).unwrap();
        assert!(matches!(
            snapshot_file(&nested),
            SnapshotOutcome::Unsupported(_)
        ));

        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&ok, &link).unwrap();
            assert!(
                matches!(
                    snapshot_file(&link),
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
        match snapshot_file(&path) {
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
        match snapshot_file(&leaf) {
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
            snapshot_file(&grow),
            SnapshotOutcome::Unsupported(reason) if reason.contains("1 MiB")
        ));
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
