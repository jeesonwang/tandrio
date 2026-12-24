use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

#[cfg(any(test, feature = "test-support"))]
use super::RewindRecheckHold;

use chat::rewind::{
    append_point, load_points, merge_or_append_point, rewind_points_path, snapshot_file,
    snapshot_root_for, snapshot_target_path, CheckpointTaint, RewindPersistError, RewindPoint,
    SnapshotOutcome,
};
use tools::{normalize_path, resolve_session_path, CaptureStatus, SnapshotObserver};

type CancellationFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
type CancellationHook = Arc<dyn Fn() -> CancellationFuture + Send + Sync>;

#[derive(Clone)]
pub(crate) struct RewindAdmission {
    pub close: Arc<dyn Fn() + Send + Sync>,
    pub restore: Arc<dyn Fn() + Send + Sync>,
    pub cancel_uncommitted: CancellationHook,
}

#[derive(Default)]
struct SubagentTaintMeta {
    prompt_index: u64,
    permanent: bool,
    last_marked_epoch: u64,
    next_epoch: u64,
}

impl SubagentTaintMeta {
    fn sync_prompt(&mut self, prompt_index: u64) {
        if self.prompt_index != prompt_index {
            self.prompt_index = prompt_index;
            self.permanent = false;
            self.last_marked_epoch = 0;
        }
    }
}

#[derive(Default)]
struct ActiveRewind {
    current: Option<RewindPoint>,
    background_wake_anchor: Option<u64>,
    opened_for_background_wake: bool,
}

/// Latest affected prompt per category. A rewind removes the entire suffix.
#[derive(Default)]
pub struct RewindPreview {
    pub last_subagent: Option<u64>,
    pub last_background: Option<u64>,
    pub open_agents: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub active_tasks: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl RewindPreview {
    fn include(&mut self, point: &RewindPoint) {
        for taint in &point.taints {
            let latest = match taint {
                CheckpointTaint::Subagent { .. } => &mut self.last_subagent,
                CheckpointTaint::BackgroundTask => &mut self.last_background,
                _ => continue,
            };
            *latest = (*latest).max(Some(point.prompt_index));
        }
    }

    /// Recheck live activity even when the picker has been open for a while.
    pub fn blocked(&self, target: u64) -> bool {
        self.last_subagent >= Some(target) && self.open_agents.as_ref().is_some_and(|probe| probe())
    }

    pub fn has_active_tasks(&self) -> bool {
        self.active_tasks.as_ref().is_some_and(|probe| probe())
    }
}

pub struct RewindState {
    session_path: PathBuf,
    extra_roots: Vec<PathBuf>,
    snapshot_cwd: Mutex<Option<PathBuf>>,
    active: Mutex<ActiveRewind>,
    persist_lock: tokio::sync::Mutex<()>,
    subagent_meta: Mutex<SubagentTaintMeta>,
    open_agents: Mutex<Arc<dyn Fn() -> bool + Send + Sync>>,
    admission: Mutex<Option<RewindAdmission>>,
    #[cfg(any(test, feature = "test-support"))]
    recheck_hold: Mutex<Option<RewindRecheckHold>>,
}

impl RewindState {
    pub fn new(session_path: PathBuf) -> Self {
        Self {
            session_path,
            extra_roots: Vec::new(),
            snapshot_cwd: Mutex::new(None),
            active: Mutex::new(ActiveRewind::default()),
            persist_lock: tokio::sync::Mutex::new(()),
            subagent_meta: Mutex::new(SubagentTaintMeta::default()),
            open_agents: Mutex::new(Arc::new(|| false)),
            admission: Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            recheck_hold: Mutex::new(None),
        }
    }

    pub(crate) fn set_open_agents_probe(&self, probe: Arc<dyn Fn() -> bool + Send + Sync>) {
        *self.open_agents.lock().expect("open agents") = probe;
    }

    pub(crate) fn agents_are_open(&self) -> bool {
        let probe = self.open_agents.lock().expect("open agents").clone();
        probe()
    }

    pub(crate) fn set_admission(&self, admission: Option<RewindAdmission>) {
        *self.admission.lock().expect("rewind admission") = admission;
    }

    pub(crate) fn admission(&self) -> Option<RewindAdmission> {
        self.admission.lock().expect("rewind admission").clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_recheck_hold(&self, hold: Option<RewindRecheckHold>) {
        *self.recheck_hold.lock().expect("recheck hold") = hold;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn wait_recheck_hold(&self) {
        let hold = self.recheck_hold.lock().expect("recheck hold").clone();
        if let Some(hold) = hold {
            let release = hold.release.notified();
            tokio::pin!(release);
            release.as_mut().enable();
            hold.started.notify_one();
            release.await;
        }
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline(always)]
    pub(crate) async fn wait_recheck_hold(&self) {}

    pub(crate) fn range_has_subagent(&self, points: &[RewindPoint], target: u64) -> bool {
        if points.iter().any(|point| subagent_in_point(point, target)) {
            return true;
        }
        self.active
            .lock()
            .expect("rewind point")
            .current
            .as_ref()
            .is_some_and(|point| subagent_in_point(point, target))
    }

    pub fn with_writable_roots(mut self, extra_roots: Vec<PathBuf>) -> Self {
        self.extra_roots = extra_roots;
        self
    }

    fn open_prompt_locked(&self, current: &mut Option<RewindPoint>, index: u64) {
        *current = Some(RewindPoint::new(index));
        let mut meta = self.subagent_meta.lock().expect("subagent meta");
        meta.sync_prompt(index);
        meta.permanent = false;
        meta.last_marked_epoch = 0;
    }

    pub fn set_background_wake_anchor(&self, anchor: Option<u64>) {
        let mut active = self.active.lock().expect("rewind point");
        active.background_wake_anchor = anchor;
        active.opened_for_background_wake = false;
    }

    pub fn begin_prompt(&self, index: u64) {
        let mut active = self.active.lock().expect("rewind point");
        active.background_wake_anchor = None;
        active.opened_for_background_wake = false;
        self.open_prompt_locked(&mut active.current, index);
    }

    pub fn ensure_prompt_open(&self, index: u64) {
        let mut active = self.active.lock().expect("rewind point");
        active.background_wake_anchor = None;
        active.opened_for_background_wake = false;
        if active
            .current
            .as_ref()
            .is_some_and(|point| point.prompt_index == index)
        {
            return;
        }
        self.open_prompt_locked(&mut active.current, index);
    }

    pub fn capture_before(&self, cwd: &Path, raw_path: &str) -> CaptureStatus {
        self.capture(cwd, None, raw_path, true)
    }

    pub fn capture_before_with_home(
        &self,
        cwd: &Path,
        session_home: Option<&Path>,
        raw_path: &str,
    ) -> CaptureStatus {
        self.capture(cwd, session_home, raw_path, true)
    }

    pub fn capture_read(&self, cwd: &Path, raw_path: &str) -> CaptureStatus {
        self.capture(cwd, None, raw_path, false)
    }

    pub fn capture_read_with_home(
        &self,
        cwd: &Path,
        session_home: Option<&Path>,
        raw_path: &str,
    ) -> CaptureStatus {
        self.capture(cwd, session_home, raw_path, false)
    }

    fn capture(
        &self,
        cwd: &Path,
        session_home: Option<&Path>,
        raw_path: &str,
        taint_on_failure: bool,
    ) -> CaptureStatus {
        let mut active = self.active.lock().expect("rewind point");
        let Some(point) = active.current.as_mut() else {
            return CaptureStatus::Tainted;
        };
        let resolved = resolve_session_path(cwd, session_home, raw_path);
        *self.snapshot_cwd.lock().expect("snapshot cwd") = Some(cwd.to_path_buf());
        let Some(root) = snapshot_root_for(cwd, &self.extra_roots, &resolved) else {
            return Self::capture_fail(
                point,
                taint_on_failure,
                CheckpointTaint::SnapshotIo {
                    path: normalize_path(resolved),
                    message: "path is not under an approved snapshot root".into(),
                },
            );
        };
        let path = match snapshot_target_path(&root, &resolved) {
            Ok(path) => path,
            Err(error) => {
                return Self::capture_fail(
                    point,
                    taint_on_failure,
                    CheckpointTaint::SnapshotIo {
                        path: normalize_path(resolved),
                        message: error.to_string(),
                    },
                );
            }
        };
        if let Some(existing) = point.before.get(&path) {
            return CaptureStatus::AlreadyCaptured {
                existed: existing.content.is_some(),
            };
        }
        match snapshot_file(&root, &path) {
            SnapshotOutcome::Captured(snapshot) => {
                let additional = snapshot.content.as_ref().map(String::len).unwrap_or(0);
                if point.snapshot_budget_exceeded(additional) {
                    return Self::capture_fail(
                        point,
                        taint_on_failure,
                        CheckpointTaint::IncompleteCheckpoint {
                            reason: "snapshot budget exceeded".into(),
                        },
                    );
                }
                let existed = snapshot.content.is_some();
                point.add_before(snapshot);
                CaptureStatus::Captured { existed }
            }
            SnapshotOutcome::Unsupported(reason) => Self::capture_fail(
                point,
                taint_on_failure,
                CheckpointTaint::UnsupportedFile { path, reason },
            ),
            SnapshotOutcome::Io(error) => Self::capture_fail(
                point,
                taint_on_failure,
                CheckpointTaint::SnapshotIo {
                    path,
                    message: error.to_string(),
                },
            ),
        }
    }

    fn capture_fail(
        point: &mut RewindPoint,
        taint_on_failure: bool,
        taint: CheckpointTaint,
    ) -> CaptureStatus {
        if taint_on_failure {
            point.mark_taint(taint);
        }
        CaptureStatus::Tainted
    }

    pub fn mark_taint(&self, taint: CheckpointTaint) {
        let mut active = self.active.lock().expect("rewind point");
        if let Some(point) = active.current.as_mut() {
            if matches!(taint, CheckpointTaint::Subagent { .. }) {
                let mut meta = self.subagent_meta.lock().expect("subagent meta");
                meta.sync_prompt(point.prompt_index);
                meta.permanent = true;
            }
            point.mark_taint(taint);
        }
    }

    /// Marks the open parent checkpoint and returns `(checkpoint_id, taint_epoch)`.
    pub fn mark_open_subagent_with_epoch(&self, reason: &str) -> Result<(u64, u64), String> {
        let mut active = self.active.lock().expect("rewind point");
        if active.current.is_none() {
            if let Some(anchor) = active.background_wake_anchor {
                self.open_prompt_locked(&mut active.current, anchor);
                active.opened_for_background_wake = true;
            }
        }
        let Some(point) = active.current.as_mut() else {
            return Err("no open parent checkpoint".into());
        };
        let checkpoint_id = point.prompt_index;
        let epoch = {
            let mut meta = self.subagent_meta.lock().expect("subagent meta");
            meta.sync_prompt(checkpoint_id);
            meta.next_epoch = meta.next_epoch.saturating_add(1);
            meta.last_marked_epoch = meta.next_epoch;
            meta.last_marked_epoch
        };
        point.mark_taint(CheckpointTaint::Subagent {
            reason: reason.to_string(),
        });
        Ok((checkpoint_id, epoch))
    }

    /// Marks the open parent checkpoint and returns its id. Does not create a checkpoint.
    pub fn mark_open_subagent(&self, reason: &str) -> Result<u64, String> {
        self.mark_open_subagent_with_epoch(reason).map(|(id, _)| id)
    }

    /// Drops subagent marks from the open checkpoint. A missing checkpoint is success.
    pub fn clear_open_subagent_taint(&self) {
        self.clear_open_subagent_taint_unless_epoch(None, None, None);
    }

    /// Clears the open subagent mark unless that checkpoint is `preserve`.
    pub fn clear_open_subagent_taint_unless(&self, preserve: Option<u64>) {
        self.clear_open_subagent_taint_unless_epoch(None, preserve, None);
    }

    /// Clears the open subagent mark unless preserved, targeting a different checkpoint, permanently tainted, or superseded by a newer epoch.
    pub fn clear_open_subagent_taint_unless_epoch(
        &self,
        target: Option<u64>,
        preserve: Option<u64>,
        max_epoch: Option<u64>,
    ) {
        let mut active = self.active.lock().expect("rewind point");
        let opened_wake = active.opened_for_background_wake;
        let Some(point) = active.current.as_mut() else {
            return;
        };
        if target.is_some_and(|t| t != point.prompt_index) {
            return;
        }
        if preserve == Some(point.prompt_index) {
            return;
        }
        {
            let mut meta = self.subagent_meta.lock().expect("subagent meta");
            meta.sync_prompt(point.prompt_index);
            if meta.permanent || max_epoch.is_some_and(|max_e| meta.last_marked_epoch > max_e) {
                return;
            }
        }
        point
            .taints
            .retain(|taint| !matches!(taint, CheckpointTaint::Subagent { .. }));
        if opened_wake
            && point.before.is_empty()
            && point.after.is_empty()
            && point.taints.is_empty()
        {
            active.current = None;
            active.opened_for_background_wake = false;
        }
    }

    pub(super) async fn preview(&self) -> Result<RewindPreview, String> {
        let mut preview = RewindPreview {
            open_agents: Some(self.open_agents.lock().expect("open agents").clone()),
            ..Default::default()
        };
        for point in load_points(&self.points_path())
            .await
            .map_err(|e| e.to_string())?
        {
            preview.include(&point);
        }
        if let Some(point) = &self.active.lock().expect("rewind point").current {
            preview.include(point);
        }
        Ok(preview)
    }

    pub fn open_taints(&self) -> Option<Vec<CheckpointTaint>> {
        self.active
            .lock()
            .expect("rewind point")
            .current
            .as_ref()
            .map(|point| point.taints.clone())
    }

    pub fn points_path(&self) -> PathBuf {
        rewind_points_path(&self.session_path)
    }

    pub fn current_touched_paths(&self) -> Vec<PathBuf> {
        let active = self.active.lock().expect("rewind point");
        let Some(point) = active.current.as_ref() else {
            return Vec::new();
        };
        let mut paths: Vec<PathBuf> = point
            .before
            .keys()
            .cloned()
            .chain(point.after.keys().cloned())
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    pub async fn recently_touched_paths(&self) -> Vec<PathBuf> {
        let mut paths: BTreeSet<PathBuf> = self.current_touched_paths().into_iter().collect();
        if let Ok(points) = load_points(&self.points_path()).await {
            for point in points {
                for (path, after) in &point.after {
                    let changed = match point.before.get(path) {
                        Some(before) => before.content != after.content,
                        None => after.content.is_some(),
                    };
                    if changed {
                        paths.insert(path.clone());
                    }
                }
            }
        }
        paths.into_iter().collect()
    }

    pub async fn persist_accepted_background_wake_taint(
        &self,
        checkpoint_id: u64,
    ) -> Result<(), RewindPersistError> {
        let point = {
            let active = self.active.lock().expect("rewind point");
            if !active.opened_for_background_wake {
                return Ok(());
            }
            let Some(point) = active
                .current
                .as_ref()
                .filter(|point| point.prompt_index == checkpoint_id)
            else {
                return Ok(());
            };
            if !point
                .taints
                .iter()
                .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. }))
            {
                return Ok(());
            }
            point.clone()
        };
        let _persist = self.persist_lock.lock().await;
        merge_or_append_point(&self.points_path(), &point).await?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn hold_persistence(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.persist_lock.lock().await
    }

    pub async fn finalize(&self) -> Result<(), RewindPersistError> {
        let (merge_existing, point) = {
            let mut active = self.active.lock().expect("rewind point");
            let merge_existing = std::mem::take(&mut active.opened_for_background_wake);
            active.background_wake_anchor = None;
            let point = active.current.take();
            (merge_existing, point)
        };
        let Some(mut point) = point else {
            return Ok(());
        };
        let paths: Vec<PathBuf> = point.before.keys().cloned().collect();
        let cwd = self
            .snapshot_cwd
            .lock()
            .expect("snapshot cwd")
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));
        for path in paths {
            let root =
                snapshot_root_for(&cwd, &self.extra_roots, &path).unwrap_or_else(|| cwd.clone());
            match snapshot_file(&root, &path) {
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
        let _persist = self.persist_lock.lock().await;
        if merge_existing {
            merge_or_append_point(&self.points_path(), &point).await?;
        } else {
            append_point(&self.points_path(), &point).await?;
        }
        Ok(())
    }
}

fn subagent_in_point(point: &RewindPoint, target: u64) -> bool {
    point.prompt_index >= target
        && point
            .taints
            .iter()
            .any(|taint| matches!(taint, CheckpointTaint::Subagent { .. }))
}

impl SnapshotObserver for RewindState {
    fn capture_before(&self, cwd: &Path, raw_path: &str) -> CaptureStatus {
        RewindState::capture_before(self, cwd, raw_path)
    }

    fn capture_before_with_home(
        &self,
        cwd: &Path,
        session_home: Option<&Path>,
        raw_path: &str,
    ) -> CaptureStatus {
        RewindState::capture_before_with_home(self, cwd, session_home, raw_path)
    }

    fn capture_read(&self, cwd: &Path, raw_path: &str) -> CaptureStatus {
        RewindState::capture_read(self, cwd, raw_path)
    }

    fn capture_read_with_home(
        &self,
        cwd: &Path,
        session_home: Option<&Path>,
        raw_path: &str,
    ) -> CaptureStatus {
        RewindState::capture_read_with_home(self, cwd, session_home, raw_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat::rewind::{load_points, MAX_SNAPSHOT_BYTES};

    #[test]
    fn current_touched_paths_lists_captured_files() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let state = RewindState::new(session);
        state.begin_prompt(1);
        std::fs::write(dir.path().join("edited.rs"), "fn main() {}").unwrap();
        assert!(matches!(
            state.capture_before(dir.path(), "edited.rs"),
            CaptureStatus::Captured { existed: true }
        ));
        let paths = state.current_touched_paths();
        assert!(
            paths.iter().any(|path| path.ends_with("edited.rs")),
            "{paths:?}"
        );
    }

    #[tokio::test]
    async fn preview_uses_committed_ranges_and_live_agent_state() {
        let dir = tempfile::tempdir().unwrap();
        let state = RewindState::new(dir.path().join("s.jsonl"));
        let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let probe = live.clone();
        state.set_open_agents_probe(Arc::new(move || {
            probe.load(std::sync::atomic::Ordering::Relaxed)
        }));
        state.begin_prompt(2);
        state.mark_taint(CheckpointTaint::Subagent {
            reason: "spawn".into(),
        });
        state.finalize().await.unwrap();
        state.begin_prompt(4);
        state.mark_taint(CheckpointTaint::BackgroundTask);
        state.finalize().await.unwrap();
        let preview = state.preview().await.unwrap();
        assert_eq!(preview.last_background, Some(4));
        assert!(preview.blocked(2));
        assert!(!preview.blocked(3));
        live.store(false, std::sync::atomic::Ordering::Relaxed);
        assert!(!preview.blocked(2));
    }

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

    #[cfg(unix)]
    #[test]
    fn capture_before_does_not_follow_parent_directory_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let state = RewindState::new(session);
        state.begin_prompt(1);

        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("file.txt"), "inside").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("file.txt");
        std::fs::write(&sentinel, "OUTSIDE-SECRET").unwrap();
        std::fs::remove_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(outside.path(), &nested).unwrap();

        let status = state.capture_before(dir.path(), "nested/file.txt");
        assert_eq!(status, CaptureStatus::Tainted);
        let point = state
            .active
            .lock()
            .expect("rewind point")
            .current
            .clone()
            .unwrap();
        assert!(
            point
                .before
                .values()
                .all(|snapshot| { snapshot.content.as_deref() != Some("OUTSIDE-SECRET") }),
            "parent directory symlink must not store sentinel content: {:?}",
            point.before
        );
        assert!(
            point.taints.iter().any(|taint| {
                matches!(taint, CheckpointTaint::UnsupportedFile { .. })
                    || matches!(taint, CheckpointTaint::SnapshotIo { .. })
            }),
            "parent directory symlink must taint the checkpoint: {:?}",
            point.taints
        );
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "OUTSIDE-SECRET"
        );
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

    #[test]
    fn capture_read_of_regular_file_is_first_wins_for_later_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let state = RewindState::new(session);
        state.begin_prompt(1);
        std::fs::write(dir.path().join("note.txt"), "v1").unwrap();
        assert_eq!(
            state.capture_read(dir.path(), "note.txt"),
            CaptureStatus::Captured { existed: true }
        );
        std::fs::write(dir.path().join("note.txt"), "v2").unwrap();
        assert_eq!(
            state.capture_before(dir.path(), "note.txt"),
            CaptureStatus::AlreadyCaptured { existed: true }
        );
        let point = state
            .active
            .lock()
            .expect("rewind point")
            .current
            .clone()
            .unwrap();
        let snap = point.before.values().next().expect("before snapshot");
        assert_eq!(snap.content.as_deref(), Some("v1"));
        assert!(point.taints.is_empty(), "{:?}", point.taints);
    }

    #[test]
    fn capture_read_of_large_file_does_not_taint() {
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
            state.capture_read(dir.path(), "big.txt"),
            CaptureStatus::Tainted
        );
        let point = state
            .active
            .lock()
            .expect("rewind point")
            .current
            .clone()
            .unwrap();
        assert!(point.taints.is_empty(), "{:?}", point.taints);
        assert!(point.before.is_empty(), "{:?}", point.before);
    }

    #[test]
    fn open_agents_permanent_taint_survives_pre_accept_subagent_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let state = RewindState::new(session);
        state.begin_prompt(7);
        state.mark_taint(CheckpointTaint::Subagent {
            reason: "subagents remained open".into(),
        });
        let cp = state.mark_open_subagent("v2").unwrap();
        assert_eq!(cp, 7);
        state.clear_open_subagent_taint_unless(None);
        let point = state
            .active
            .lock()
            .expect("rewind point")
            .current
            .clone()
            .unwrap();
        assert!(
            point
                .taints
                .iter()
                .any(|t| matches!(t, CheckpointTaint::Subagent { .. })),
            "pre-existing agents_are_open() taint must survive a failed pre-accept rollback: {:?}",
            point.taints
        );
    }

    #[tokio::test]
    async fn persist_accepted_background_wake_taint_writes_immediately_without_closing_current() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let state = RewindState::new(session);
        state.begin_prompt(1);
        state.finalize().await.unwrap();

        state.set_background_wake_anchor(Some(1));
        let (cp, _epoch) = state.mark_open_subagent_with_epoch("wake-spawn").unwrap();
        assert_eq!(cp, 1);

        // Accepting a subagent effect persists taint onto prompt 1 immediately while keeping current open.
        state
            .persist_accepted_background_wake_taint(1)
            .await
            .unwrap();
        assert!(state.active.lock().unwrap().current.is_some());

        let loaded = load_points(&state.points_path()).await.unwrap();
        assert_eq!(loaded.len(), 1);
        assert!(loaded[0]
            .taints
            .iter()
            .any(|t| matches!(t, CheckpointTaint::Subagent { reason } if reason == "wake-spawn")));

        // Subsequent finalize remains monotonic and merges cleanly.
        state.finalize().await.unwrap();
        let loaded_after = load_points(&state.points_path()).await.unwrap();
        assert_eq!(loaded_after.len(), 1);
        assert_eq!(loaded_after[0].prompt_index, 1);
    }

    #[tokio::test]
    async fn atomic_background_wake_finalize_keeps_merge_existing_aligned() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        let state = RewindState::new(session);
        state.begin_prompt(1);
        state.finalize().await.unwrap();

        state.set_background_wake_anchor(Some(1));
        state.finalize().await.unwrap();
        // After finalize clears background_wake_anchor atomically, late mark_open_subagent fails instead of opening an unmerged point.
        assert!(state.mark_open_subagent_with_epoch("late").is_err());
        let loaded = load_points(&state.points_path()).await.unwrap();
        assert_eq!(loaded.len(), 1);
    }
}
