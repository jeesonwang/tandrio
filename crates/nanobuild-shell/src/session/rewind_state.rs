use std::path::{Path, PathBuf};
use std::sync::Mutex;

use nanobuild_chat::rewind::{
    append_point, canonicalize_snapshot_target, rewind_points_path, snapshot_file, CheckpointTaint,
    RewindPersistError, RewindPoint, SnapshotOutcome,
};
use nanobuild_tools::{normalize_path, resolve_path, CaptureStatus, SnapshotObserver};

pub struct RewindState {
    session_path: PathBuf,
    current: Mutex<Option<RewindPoint>>,
}

impl RewindState {
    pub fn new(session_path: PathBuf) -> Self {
        Self {
            session_path,
            current: Mutex::new(None),
        }
    }

    pub fn begin_prompt(&self, index: u64) {
        *self.current.lock().expect("rewind point") = Some(RewindPoint::new(index));
    }

    pub fn capture_before(&self, cwd: &Path, raw_path: &str) -> CaptureStatus {
        let mut current = self.current.lock().expect("rewind point");
        let Some(point) = current.as_mut() else {
            return CaptureStatus::Tainted;
        };
        let path = match canonicalize_snapshot_target(&resolve_path(cwd, raw_path)) {
            Ok(path) => path,
            Err(error) => {
                point.mark_taint(CheckpointTaint::SnapshotIo {
                    path: normalize_path(resolve_path(cwd, raw_path)),
                    message: error.to_string(),
                });
                return CaptureStatus::Tainted;
            }
        };
        if let Some(existing) = point.before.get(&path) {
            return CaptureStatus::AlreadyCaptured {
                existed: existing.content.is_some(),
            };
        }
        match snapshot_file(&path) {
            SnapshotOutcome::Captured(snapshot) => {
                let additional = snapshot.content.as_ref().map(String::len).unwrap_or(0);
                if point.snapshot_budget_exceeded(additional) {
                    point.mark_taint(CheckpointTaint::IncompleteCheckpoint {
                        reason: "snapshot budget exceeded".into(),
                    });
                    return CaptureStatus::Tainted;
                }
                let existed = snapshot.content.is_some();
                point.add_before(snapshot);
                CaptureStatus::Captured { existed }
            }
            SnapshotOutcome::Unsupported(reason) => {
                point.mark_taint(CheckpointTaint::UnsupportedFile { path, reason });
                CaptureStatus::Tainted
            }
            SnapshotOutcome::Io(error) => {
                point.mark_taint(CheckpointTaint::SnapshotIo {
                    path,
                    message: error.to_string(),
                });
                CaptureStatus::Tainted
            }
        }
    }

    pub fn mark_taint(&self, taint: CheckpointTaint) {
        let mut current = self.current.lock().expect("rewind point");
        if let Some(point) = current.as_mut() {
            point.mark_taint(taint);
        }
    }

    pub fn points_path(&self) -> PathBuf {
        rewind_points_path(&self.session_path)
    }

    pub async fn finalize(&self) -> Result<(), RewindPersistError> {
        let point = self.current.lock().expect("rewind point").take();
        let Some(mut point) = point else {
            return Ok(());
        };
        let paths: Vec<PathBuf> = point.before.keys().cloned().collect();
        for path in paths {
            match snapshot_file(&path) {
                SnapshotOutcome::Captured(snapshot) => point.set_after(snapshot),
                SnapshotOutcome::Unsupported(reason) => {
                    point.mark_taint(CheckpointTaint::UnsupportedFile { path, reason });
                }
                SnapshotOutcome::Io(error) => {
                    point.mark_taint(CheckpointTaint::SnapshotIo {
                        path,
                        message: error.to_string(),
                    });
                }
            }
        }
        append_point(&self.points_path(), &point).await?;
        Ok(())
    }
}

impl SnapshotObserver for RewindState {
    fn capture_before(&self, cwd: &Path, raw_path: &str) -> CaptureStatus {
        RewindState::capture_before(self, cwd, raw_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nanobuild_chat::rewind::{load_points, MAX_SNAPSHOT_BYTES};

    #[tokio::test]
    async fn prompt_without_file_changes_still_persists_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let state = RewindState::new(session);
        state.begin_prompt(7);
        state.finalize().await.unwrap();
        let loaded = load_points(&state.points_path()).await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].prompt_index, 7);
        assert!(loaded[0].before.is_empty());
        assert!(loaded[0].after.is_empty());
        assert!(loaded[0].taints.is_empty());
    }

    #[tokio::test]
    async fn snapshot_budget_taints_instead_of_dropping_silently() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let state = RewindState::new(session);
        state.begin_prompt(1);
        for i in 0..257 {
            let name = format!("f{i}.txt");
            std::fs::write(dir.path().join(&name), "x").unwrap();
            let _ = state.capture_before(dir.path(), &name);
        }
        state.finalize().await.unwrap();
        let loaded = load_points(&state.points_path()).await.unwrap();
        assert!(loaded[0].taints.iter().any(|taint| matches!(
            taint,
            CheckpointTaint::IncompleteCheckpoint { reason } if reason.contains("budget")
        )));
        assert!(loaded[0].before.len() <= 256);
    }

    #[test]
    fn large_file_taints_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let state = RewindState::new(session);
        state.begin_prompt(1);
        std::fs::write(
            dir.path().join("big.txt"),
            vec![b'a'; MAX_SNAPSHOT_BYTES + 1],
        )
        .unwrap();
        assert_eq!(
            state.capture_before(dir.path(), "big.txt"),
            CaptureStatus::Tainted
        );
    }
}
