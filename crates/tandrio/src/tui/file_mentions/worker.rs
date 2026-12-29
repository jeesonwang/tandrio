use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{
    list_shallow_dir_entries, parse_mention_scope, rank_bounded_mentions, relative_posix,
    resolve_prefix_dir, DirCacheKey, MentionDirCache, MentionRankSignals, MentionScope,
    OwnedMentionHit, DEEP_SEARCH_TIMEOUT, MAX_MENTION_CANDIDATES, SKIP_DIR_NAMES,
};

const CUSTOM_CLOCK_WAIT_SLICE: Duration = Duration::from_millis(5);
const GIT_POLL_SLICE: Duration = Duration::from_millis(5);

/// Identifies which composer input originated a file mention search.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ComposerTarget {
    Root,
    Subagent(String),
}

/// Request payload dispatched from the UI thread to the background mention worker.
#[derive(Clone, Debug)]
pub(crate) struct MentionQuery {
    pub query_id: u64,
    pub walk_generation: u64,
    pub workspace_root: PathBuf,
    pub target: ComposerTarget,
    pub needle: String,
    pub retained_path: Option<String>,
    pub recent_files: HashSet<String>,
}

/// Lifecycle phase of a background file mention update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MentionSearchPhase {
    Searching,
    Finished,
}

/// Search results delivered from the background mention worker to the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MentionSearchUpdate {
    pub query_id: u64,
    pub workspace_root: PathBuf,
    pub target: ComposerTarget,
    pub hits: Vec<OwnedMentionHit>,
    pub phase: MentionSearchPhase,
    #[cfg_attr(not(test), allow(dead_code))] // Inspected in worker unit tests.
    pub from_shallow_fallback: bool,
    #[cfg_attr(not(test), allow(dead_code))] // Inspected in worker unit tests.
    pub timed_out: bool,
    pub preserved_cache_fallback: bool,
    #[cfg_attr(not(test), allow(dead_code))] // Inspected in worker unit tests.
    pub cache_preview: bool,
}

#[cfg(test)]
pub(crate) type DeepEnumerateFn =
    Arc<dyn Fn(&Path, &Path, &dyn Fn(String) -> bool) -> bool + Send + Sync>;
#[cfg(test)]
pub(crate) type ShallowEnumerateFn =
    Arc<dyn Fn(&Path, &str, &Path) -> Option<Vec<String>> + Send + Sync>;
#[cfg(test)]
pub(crate) type GitDirtyFn = Arc<dyn Fn(&Path) -> HashSet<String> + Send + Sync>;
#[cfg(test)]
pub(crate) type NowFn = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Deterministic test hooks replacing enumeration, git status, and clock access.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct MentionWorkerHooks {
    /// Emits workspace-relative POSIX paths under `(workspace_root, dir_path)`.
    /// Return `false` from sink to stop early (cancelled); return `true` if walk completed.
    pub enumerate_deep: DeepEnumerateFn,
    pub enumerate_shallow: ShallowEnumerateFn,
    pub git_dirty: GitDirtyFn,
    pub now: NowFn,
}

#[derive(Clone)]
struct WorkerBackend {
    #[cfg(test)]
    hooks: Option<MentionWorkerHooks>,
}

impl WorkerBackend {
    fn production() -> Self {
        Self {
            #[cfg(test)]
            hooks: None,
        }
    }

    #[cfg(test)]
    fn with_hooks(hooks: MentionWorkerHooks) -> Self {
        Self { hooks: Some(hooks) }
    }

    fn has_custom_clock(&self) -> bool {
        #[cfg(test)]
        {
            self.hooks.is_some()
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(hooks) = &self.hooks {
            return (hooks.now)();
        }
        Instant::now()
    }

    fn enumerate_deep(
        &self,
        workspace_root: &Path,
        dir_path: &Path,
        cancel: &AtomicBool,
        sink: &dyn Fn(String) -> bool,
    ) -> bool {
        #[cfg(test)]
        if let Some(hooks) = &self.hooks {
            return (hooks.enumerate_deep)(workspace_root, dir_path, sink);
        }
        default_enumerate_deep(workspace_root, dir_path, cancel, sink)
    }

    fn enumerate_shallow(
        &self,
        workspace_root: &Path,
        dir_prefix: &str,
        dir_path: &Path,
    ) -> Option<Vec<String>> {
        #[cfg(test)]
        if let Some(hooks) = &self.hooks {
            return (hooks.enumerate_shallow)(workspace_root, dir_prefix, dir_path);
        }
        list_shallow_dir_entries(workspace_root, dir_prefix, dir_path)
    }

    fn git_dirty(&self, workspace_root: &Path, cancel: &AtomicBool) -> HashSet<String> {
        #[cfg(test)]
        if let Some(hooks) = &self.hooks {
            return (hooks.git_dirty)(workspace_root);
        }
        default_git_dirty(workspace_root, cancel)
    }
}

struct WalkProgress {
    paths: Vec<String>,
    timestamps: Vec<Instant>,
    completed_paths: Option<Arc<Vec<String>>>,
    walk_done: bool,
    walk_completed: bool,
    walk_finished_at: Option<Instant>,
    dirty_files: HashSet<String>,
    dirty_done: bool,
}

struct WalkState {
    generation: u64,
    workspace_root: PathBuf,
    dir_prefix: String,
    cancel: Arc<AtomicBool>,
    progress: Mutex<WalkProgress>,
    condvar: Condvar,
}

struct ActiveQueryControl {
    query_id: u64,
    workspace_root: PathBuf,
    target: ComposerTarget,
    cancelled: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    retained_path: Arc<Mutex<Option<String>>>,
}

/// Asynchronous file mention coordinator decoupling popup directory walks from
/// 1.5s-bounded per-query ranking and shallow fallback.
pub(crate) struct MentionSearchEngine {
    backend: WorkerBackend,
    cache: Arc<Mutex<MentionDirCache>>,
    active_walk: Option<Arc<WalkState>>,
    #[cfg(test)]
    walk_history: Vec<Arc<WalkState>>,
    #[cfg(test)]
    query_handles: Vec<JoinHandle<()>>,
    next_walk_generation: u64,
    active_query: Option<ActiveQueryControl>,
    updates_tx: mpsc::Sender<MentionSearchUpdate>,
    updates_rx: mpsc::Receiver<MentionSearchUpdate>,
    buffered_updates: Vec<MentionSearchUpdate>,
}

impl MentionSearchEngine {
    pub(crate) fn new() -> Self {
        Self::with_backend(WorkerBackend::production())
    }

    #[cfg(test)]
    pub(crate) fn with_hooks(hooks: MentionWorkerHooks) -> Self {
        Self::with_backend(WorkerBackend::with_hooks(hooks))
    }

    fn with_backend(backend: WorkerBackend) -> Self {
        let (updates_tx, updates_rx) = mpsc::channel();
        Self {
            backend,
            cache: Arc::new(Mutex::new(MentionDirCache::new())),
            active_walk: None,
            #[cfg(test)]
            walk_history: Vec::new(),
            #[cfg(test)]
            query_handles: Vec::new(),
            next_walk_generation: 1,
            active_query: None,
            updates_tx,
            updates_rx,
            buffered_updates: Vec::new(),
        }
    }

    /// Cancels any previous directory walk and starts a fresh background scan for
    /// `(workspace_root, dir_prefix)` when the popup opens or its prefix scope changes.
    pub(crate) fn begin_popup_walk(&mut self, workspace_root: PathBuf, dir_prefix: String) -> u64 {
        self.cancel_active_query_only();
        if let Some(prev) = self.active_walk.take() {
            prev.cancel.store(true, Ordering::Release);
            prev.condvar.notify_all();
        }

        let generation = self.next_walk_generation;
        self.next_walk_generation += 1;

        let resolved = resolve_prefix_dir(&workspace_root, &dir_prefix);
        let (normalized_prefix, dir_path, scope_valid) = match resolved {
            Some((prefix, path)) if validate_dir_in_workspace(&workspace_root, &path).is_some() => {
                (prefix, path, true)
            }
            Some((prefix, path)) => (prefix, path, false),
            None => (dir_prefix, PathBuf::new(), false),
        };

        let walk = Arc::new(WalkState {
            generation,
            workspace_root: workspace_root.clone(),
            dir_prefix: normalized_prefix.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
            progress: Mutex::new(WalkProgress {
                paths: Vec::new(),
                timestamps: Vec::new(),
                completed_paths: None,
                walk_done: !scope_valid,
                walk_completed: false,
                walk_finished_at: None,
                dirty_files: HashSet::new(),
                dirty_done: !scope_valid,
            }),
            condvar: Condvar::new(),
        });

        self.active_walk = Some(Arc::clone(&walk));
        #[cfg(test)]
        self.walk_history.push(Arc::clone(&walk));

        if !scope_valid {
            return generation;
        }

        // Thread 1: streaming deep enumeration.
        {
            let walk_deep = Arc::clone(&walk);
            let backend = self.backend.clone();
            let cache = Arc::clone(&self.cache);
            let ws_root = workspace_root.clone();
            let prefix = normalized_prefix;
            std::thread::spawn(move || {
                let completed =
                    backend.enumerate_deep(&ws_root, &dir_path, &walk_deep.cancel, &|path| {
                        if walk_deep.cancel.load(Ordering::Acquire) {
                            return false;
                        }
                        let ts = backend.now();
                        let mut progress =
                            walk_deep.progress.lock().unwrap_or_else(|e| e.into_inner());
                        progress.paths.push(path);
                        progress.timestamps.push(ts);
                        drop(progress);
                        !walk_deep.cancel.load(Ordering::Acquire)
                    });

                let fully_completed = completed && !walk_deep.cancel.load(Ordering::Acquire);
                if fully_completed {
                    let paths_arc = {
                        let mut progress =
                            walk_deep.progress.lock().unwrap_or_else(|e| e.into_inner());
                        let arc = Arc::new(std::mem::take(&mut progress.paths));
                        progress.completed_paths = Some(Arc::clone(&arc));
                        arc
                    };
                    let finished_at = backend.now();
                    let wrote_cache = {
                        let mut cache_guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                        if walk_deep.cancel.load(Ordering::Acquire) {
                            false
                        } else {
                            cache_guard.insert_deep_arc(
                                DirCacheKey {
                                    workspace_root: ws_root,
                                    dir_prefix: prefix,
                                },
                                Arc::clone(&paths_arc),
                                finished_at,
                            );
                            true
                        }
                    };
                    let mut progress = walk_deep.progress.lock().unwrap_or_else(|e| e.into_inner());
                    progress.walk_done = true;
                    progress.walk_completed =
                        wrote_cache && !walk_deep.cancel.load(Ordering::Acquire);
                    if progress.walk_completed {
                        progress.walk_finished_at = Some(finished_at);
                    }
                } else {
                    let mut progress = walk_deep.progress.lock().unwrap_or_else(|e| e.into_inner());
                    progress.walk_done = true;
                    progress.walk_completed = false;
                }
                walk_deep.condvar.notify_all();
            });
        }

        // Thread 2: workspace git dirty status in parallel.
        {
            let walk_dirty = Arc::clone(&walk);
            let backend = self.backend.clone();
            std::thread::spawn(move || {
                let dirty = backend.git_dirty(&workspace_root, &walk_dirty.cancel);
                let mut progress = walk_dirty
                    .progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                progress.dirty_files = dirty;
                progress.dirty_done = true;
                drop(progress);
                walk_dirty.condvar.notify_all();
            });
        }

        generation
    }

    /// Submits a mention query for background matching/ranking and returns an immediate
    /// O(1) pre-ranked cache preview if available (without matching or sorting on the UI thread).
    pub(crate) fn submit_query(&mut self, query: MentionQuery) -> Option<Vec<OwnedMentionHit>> {
        self.cancel_active_query_only();

        let scope = parse_mention_scope(&query.workspace_root, &query.needle);
        if validate_mention_scope(&query.workspace_root, &scope).is_none() {
            self.finish_empty_immediately(query);
            return None;
        }

        let walk = self.resolve_walk_for_query(&query, &scope);
        let Some(walk) = walk else {
            self.finish_empty_immediately(query);
            return None;
        };

        let submitted_at = self.backend.now();
        let cache_key = DirCacheKey {
            workspace_root: query.workspace_root.clone(),
            dir_prefix: scope.dir_prefix.clone(),
        };
        let immediate_ranked = {
            let cache_guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache_guard.get_ranked(&cache_key, &scope.normalized_needle, submitted_at)
        };

        let cancelled = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let retained_handle = Arc::new(Mutex::new(query.retained_path.clone()));

        self.active_query = Some(ActiveQueryControl {
            query_id: query.query_id,
            workspace_root: query.workspace_root.clone(),
            target: query.target.clone(),
            cancelled: Arc::clone(&cancelled),
            finished: Arc::clone(&finished),
            retained_path: Arc::clone(&retained_handle),
        });

        let task = QueryTaskContext {
            query,
            scope,
            cache_key,
            submitted_at,
            immediate_ranked: immediate_ranked.clone(),
            walk,
            backend: self.backend.clone(),
            cache: Arc::clone(&self.cache),
            cancelled,
            finished,
            retained_handle,
            updates_tx: self.updates_tx.clone(),
        };

        let handle = std::thread::spawn(move || run_query_task(task));
        #[cfg(test)]
        self.query_handles.push(handle);
        #[cfg(not(test))]
        drop(handle);

        immediate_ranked
    }

    /// Updates the currently selected path anchored for an in-flight query so background
    /// finalization honors selection movements during `Searching…`.
    pub(crate) fn set_retained_path(&mut self, query_id: u64, path: Option<String>) {
        if let Some(active) = &self.active_query {
            if active.query_id == query_id {
                *active
                    .retained_path
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = path;
            }
        }
    }

    /// Marks the active query stale without cancelling any running directory walk.
    pub(crate) fn invalidate_query(&mut self) {
        self.cancel_active_query_only();
        self.buffered_updates.clear();
    }

    /// Returns all pending updates belonging to the currently active query, workspace, and composer.
    pub(crate) fn poll_updates(&mut self) -> Vec<MentionSearchUpdate> {
        let mut drained = std::mem::take(&mut self.buffered_updates);
        while let Ok(update) = self.updates_rx.try_recv() {
            drained.push(update);
        }
        let Some(active) = &self.active_query else {
            return Vec::new();
        };
        drained
            .into_iter()
            .filter(|u| {
                u.query_id == active.query_id
                    && u.workspace_root == active.workspace_root
                    && u.target == active.target
            })
            .collect()
    }

    /// Returns true while the currently active query has not yet published its `Finished` update.
    pub(crate) fn has_in_flight(&self) -> bool {
        self.active_query
            .as_ref()
            .is_some_and(|active| !active.finished.load(Ordering::Acquire))
    }

    #[cfg(test)]
    pub(crate) fn drain_for_test(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while self.has_in_flight() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let slice = (deadline - now).min(CUSTOM_CLOCK_WAIT_SLICE);
            match self.updates_rx.recv_timeout(slice) {
                Ok(update) => self.buffered_updates.push(update),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        while let Ok(update) = self.updates_rx.try_recv() {
            self.buffered_updates.push(update);
        }
    }

    #[cfg(test)]
    pub(crate) fn wait_for_walk_done_for_test(&self, generation: u64, timeout: Duration) {
        self.wait_for_walk_condition_for_test(generation, timeout, |progress| progress.walk_done);
    }

    #[cfg(test)]
    pub(crate) fn wait_for_walk_and_dirty_done_for_test(&self, generation: u64, timeout: Duration) {
        self.wait_for_walk_condition_for_test(generation, timeout, |progress| {
            progress.walk_done && progress.dirty_done
        });
    }

    #[cfg(test)]
    fn wait_for_walk_condition_for_test(
        &self,
        generation: u64,
        timeout: Duration,
        predicate: impl Fn(&WalkProgress) -> bool,
    ) {
        let Some(walk) = self
            .walk_history
            .iter()
            .find(|w| w.generation == generation)
        else {
            return;
        };
        let deadline = Instant::now() + timeout;
        let mut progress = walk.progress.lock().unwrap_or_else(|e| e.into_inner());
        while !predicate(&progress) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let slice = (deadline - now).min(CUSTOM_CLOCK_WAIT_SLICE);
            let (guard, _) = walk
                .condvar
                .wait_timeout(progress, slice)
                .unwrap_or_else(|e| e.into_inner());
            progress = guard;
        }
    }

    #[cfg(test)]
    pub(crate) fn join_queries_for_test(&mut self) {
        for handle in self.query_handles.drain(..) {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    pub(crate) fn cached_scan_for_test(
        &self,
        workspace_root: &Path,
        dir_prefix: &str,
    ) -> Option<super::CachedDirScan> {
        let now = self.backend.now();
        let cache_guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache_guard
            .get(
                &DirCacheKey {
                    workspace_root: workspace_root.to_path_buf(),
                    dir_prefix: dir_prefix.to_string(),
                },
                now,
            )
            .cloned()
    }

    #[cfg(test)]
    pub(crate) fn walk_cancelled_for_test(&self, generation: u64) -> bool {
        self.walk_history
            .iter()
            .find(|w| w.generation == generation)
            .is_some_and(|w| w.cancel.load(Ordering::Acquire))
    }

    fn cancel_active_query_only(&mut self) {
        if let Some(prev) = self.active_query.take() {
            prev.cancelled.store(true, Ordering::Release);
        }
        if let Some(walk) = &self.active_walk {
            walk.condvar.notify_all();
        }
    }

    fn finish_empty_immediately(&mut self, query: MentionQuery) {
        let finished = Arc::new(AtomicBool::new(true));
        self.active_query = Some(ActiveQueryControl {
            query_id: query.query_id,
            workspace_root: query.workspace_root.clone(),
            target: query.target.clone(),
            cancelled: Arc::new(AtomicBool::new(false)),
            finished,
            retained_path: Arc::new(Mutex::new(query.retained_path)),
        });
        self.buffered_updates.push(MentionSearchUpdate {
            query_id: query.query_id,
            workspace_root: query.workspace_root,
            target: query.target,
            hits: Vec::new(),
            phase: MentionSearchPhase::Finished,
            from_shallow_fallback: false,
            timed_out: false,
            preserved_cache_fallback: false,
            cache_preview: false,
        });
    }

    fn resolve_walk_for_query(
        &mut self,
        query: &MentionQuery,
        scope: &MentionScope,
    ) -> Option<Arc<WalkState>> {
        if let Some(walk) = &self.active_walk {
            if query.walk_generation != 0 && query.walk_generation < walk.generation {
                return None;
            }
            if walk.workspace_root == query.workspace_root
                && walk.dir_prefix == scope.dir_prefix
                && (query.walk_generation == 0 || query.walk_generation == walk.generation)
            {
                return Some(Arc::clone(walk));
            }
        }
        self.begin_popup_walk(query.workspace_root.clone(), scope.dir_prefix.clone());
        self.active_walk.clone()
    }
}

impl Drop for MentionSearchEngine {
    fn drop(&mut self) {
        self.invalidate_query();
        if let Some(walk) = self.active_walk.take() {
            walk.cancel.store(true, Ordering::Release);
            walk.condvar.notify_all();
        }
    }
}

struct QueryTaskContext {
    query: MentionQuery,
    scope: MentionScope,
    cache_key: DirCacheKey,
    submitted_at: Instant,
    immediate_ranked: Option<Vec<OwnedMentionHit>>,
    walk: Arc<WalkState>,
    backend: WorkerBackend,
    cache: Arc<Mutex<MentionDirCache>>,
    cancelled: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    retained_handle: Arc<Mutex<Option<String>>>,
    updates_tx: mpsc::Sender<MentionSearchUpdate>,
}

impl QueryTaskContext {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn current_retained_path(&self) -> Option<String> {
        self.retained_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn send_update(&self, update: MentionSearchUpdate) {
        let _ = self.updates_tx.send(update);
    }

    fn with_live_cache(&self, f: impl FnOnce(&mut MentionDirCache)) -> bool {
        let mut cache_guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_cancelled() {
            return false;
        }
        if !self.walk.cancel.load(Ordering::Acquire) {
            f(&mut cache_guard);
        }
        true
    }

    fn finish_with(
        &self,
        hits: Vec<OwnedMentionHit>,
        from_shallow_fallback: bool,
        timed_out: bool,
        preserved_cache_fallback: bool,
    ) {
        self.send_update(MentionSearchUpdate {
            query_id: self.query.query_id,
            workspace_root: self.query.workspace_root.clone(),
            target: self.query.target.clone(),
            hits,
            phase: MentionSearchPhase::Finished,
            from_shallow_fallback,
            timed_out,
            preserved_cache_fallback,
            cache_preview: false,
        });
        self.finished.store(true, Ordering::Release);
    }
}

enum DeepPaths {
    Shared(Arc<Vec<String>>),
    Owned(Vec<String>),
}

struct DeepSnapshot {
    paths: DeepPaths,
    dirty_files: HashSet<String>,
    timed_out: bool,
    walk_completed: bool,
    ranked_cache_dirty_ready: bool,
}

fn is_walk_ready(progress: &WalkProgress) -> bool {
    let empty_walk = progress
        .completed_paths
        .as_ref()
        .map_or(progress.paths.is_empty(), |p| p.is_empty());
    progress.walk_done && (!progress.walk_completed || progress.dirty_done || empty_walk)
}

fn rank_paths_for_query(
    paths: impl IntoIterator<Item = String>,
    ctx: &QueryTaskContext,
    dirty_files: &HashSet<String>,
    retained: Option<&str>,
) -> Vec<OwnedMentionHit> {
    let signals = MentionRankSignals {
        dirty_files,
        recent_files: &ctx.query.recent_files,
    };
    rank_bounded_mentions(
        paths,
        &ctx.scope.normalized_needle,
        &signals,
        MAX_MENTION_CANDIDATES,
        retained,
    )
}

fn run_query_task(ctx: QueryTaskContext) {
    if ctx.is_cancelled() {
        return;
    }

    let deadline = ctx.submitted_at + DEEP_SEARCH_TIMEOUT;

    // 1. If walk is still running, compute a background cache preview if valid deep_files exist.
    let mut preserved_candidates = ctx
        .immediate_ranked
        .as_ref()
        .filter(|hits| !hits.is_empty())
        .cloned();
    let walk_already_ready = {
        let progress = ctx.walk.progress.lock().unwrap_or_else(|e| e.into_inner());
        is_walk_ready(&progress)
    };
    if !walk_already_ready && ctx.immediate_ranked.is_none() {
        let cached_deep = {
            let cache_guard = ctx.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache_guard
                .get(&ctx.cache_key, ctx.submitted_at)
                .and_then(|scan| scan.deep_files.clone())
        };
        if let Some(cached_files) = cached_deep.filter(|files| !files.is_empty()) {
            let dirty_snapshot = {
                let progress = ctx.walk.progress.lock().unwrap_or_else(|e| e.into_inner());
                progress.dirty_files.clone()
            };
            let retained = ctx.current_retained_path();
            let cached_hits = rank_paths_for_query(
                cached_files.iter().cloned(),
                &ctx,
                &dirty_snapshot,
                retained.as_deref(),
            );
            if !cached_hits.is_empty() {
                preserved_candidates = Some(cached_hits.clone());
                if ctx.immediate_ranked.is_none() && !ctx.is_cancelled() {
                    let walk_now_ready = {
                        let progress = ctx.walk.progress.lock().unwrap_or_else(|e| e.into_inner());
                        is_walk_ready(&progress)
                    };
                    if !walk_now_ready {
                        ctx.send_update(MentionSearchUpdate {
                            query_id: ctx.query.query_id,
                            workspace_root: ctx.query.workspace_root.clone(),
                            target: ctx.query.target.clone(),
                            hits: cached_hits,
                            phase: MentionSearchPhase::Searching,
                            from_shallow_fallback: false,
                            timed_out: false,
                            preserved_cache_fallback: false,
                            cache_preview: true,
                        });
                    }
                }
            }
        }
    }

    // 2. Wait for the open walk + git dirty signals up to this query's 1.5s deadline.
    let Some(snapshot) = wait_for_walk_or_deadline(&ctx, deadline) else {
        return;
    };

    if ctx.is_cancelled() {
        return;
    }

    let retained = ctx.current_retained_path();
    let timed_out = snapshot.timed_out;
    let walk_completed = snapshot.walk_completed;
    let ranked_cache_dirty_ready = snapshot.ranked_cache_dirty_ready;
    let dirty_files = snapshot.dirty_files;
    let deep_hits = match snapshot.paths {
        DeepPaths::Shared(paths) => rank_paths_for_query(
            paths.iter().cloned(),
            &ctx,
            &dirty_files,
            retained.as_deref(),
        ),
        DeepPaths::Owned(paths) => {
            rank_paths_for_query(paths, &ctx, &dirty_files, retained.as_deref())
        }
    };

    if ctx.is_cancelled() {
        return;
    }

    // 3. Publish deep matches when non-empty.
    if !deep_hits.is_empty() {
        if !timed_out && walk_completed && ranked_cache_dirty_ready {
            let ranked_at = ctx.backend.now();
            if !ctx.with_live_cache(|cache_guard| {
                cache_guard.insert_ranked(
                    ctx.cache_key.clone(),
                    ctx.scope.normalized_needle.clone(),
                    deep_hits.clone(),
                    ranked_at,
                );
            }) {
                return;
            }
        }
        if ctx.is_cancelled() {
            return;
        }
        ctx.finish_with(deep_hits, false, timed_out, false);
        return;
    }

    // 4. Deep returned 0 hits -> shallow fallback on current prefix directory.
    let now_shallow = ctx.backend.now();
    let (cached_shallow, has_nonempty_deep_cache) = {
        let cache_guard = ctx.cache.lock().unwrap_or_else(|e| e.into_inner());
        let scan = cache_guard.get(&ctx.cache_key, now_shallow);
        let shallow = scan.and_then(|s| s.shallow_entries.clone());
        let nonempty_deep = scan
            .and_then(|s| s.deep_files.as_ref())
            .is_some_and(|files| !files.is_empty());
        (shallow, nonempty_deep)
    };

    let mut can_cache_ranked =
        ranked_cache_dirty_ready && (walk_completed || !has_nonempty_deep_cache);
    let shallow_entries = if let Some(cached) = cached_shallow {
        Some(cached)
    } else {
        if ctx.is_cancelled() {
            return;
        }
        let enumerated = ctx.backend.enumerate_shallow(
            &ctx.query.workspace_root,
            &ctx.scope.dir_prefix,
            &ctx.scope.dir_path,
        );
        if ctx.is_cancelled() {
            return;
        }
        enumerated.map(|entries| {
            // Avoid extending an older walk's unexpired deep_files TTL when the current walk timed out.
            if walk_completed || !has_nonempty_deep_cache {
                let shallow_at = ctx.backend.now();
                let _ = ctx.with_live_cache(|cache_guard| {
                    cache_guard.insert_shallow(ctx.cache_key.clone(), entries.clone(), shallow_at);
                });
            } else {
                can_cache_ranked = false;
            }
            Arc::new(entries)
        })
    };

    if ctx.is_cancelled() {
        return;
    }

    let retained = ctx.current_retained_path();
    let shallow_hits = shallow_entries
        .as_deref()
        .map(|entries| {
            rank_paths_for_query(
                entries.iter().cloned(),
                &ctx,
                &dirty_files,
                retained.as_deref(),
            )
        })
        .unwrap_or_default();

    if ctx.is_cancelled() {
        return;
    }

    if !shallow_hits.is_empty() {
        if can_cache_ranked {
            let ranked_at = ctx.backend.now();
            if !ctx.with_live_cache(|cache_guard| {
                cache_guard.insert_ranked(
                    ctx.cache_key.clone(),
                    ctx.scope.normalized_needle.clone(),
                    shallow_hits.clone(),
                    ranked_at,
                );
            }) {
                return;
            }
        }
        if ctx.is_cancelled() {
            return;
        }
        ctx.finish_with(shallow_hits, true, timed_out, false);
        return;
    }

    // 5. If deep timed out AND shallow found nothing, preserve valid cached candidates if any.
    if timed_out {
        if let Some(cached_hits) = preserved_candidates {
            if ctx.is_cancelled() {
                return;
            }
            ctx.finish_with(cached_hits, false, true, true);
            return;
        }
    }

    if !timed_out && walk_completed && ranked_cache_dirty_ready {
        let ranked_at = ctx.backend.now();
        if !ctx.with_live_cache(|cache_guard| {
            cache_guard.insert_ranked(
                ctx.cache_key.clone(),
                ctx.scope.normalized_needle.clone(),
                Vec::new(),
                ranked_at,
            );
        }) {
            return;
        }
    }

    if ctx.is_cancelled() {
        return;
    }
    ctx.finish_with(Vec::new(), false, timed_out, false);
}

fn wait_for_walk_or_deadline(ctx: &QueryTaskContext, deadline: Instant) -> Option<DeepSnapshot> {
    let custom_clock = ctx.backend.has_custom_clock();
    let mut progress = ctx.walk.progress.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if ctx.is_cancelled() {
            return None;
        }

        let now = ctx.backend.now();
        if now >= deadline {
            if progress.walk_done
                && progress.walk_completed
                && progress.walk_finished_at.is_some_and(|at| at <= deadline)
            {
                let paths = progress
                    .completed_paths
                    .clone()
                    .unwrap_or_else(|| Arc::new(progress.paths.clone()));
                return Some(DeepSnapshot {
                    paths: DeepPaths::Shared(paths),
                    dirty_files: progress.dirty_files.clone(),
                    timed_out: false,
                    walk_completed: true,
                    ranked_cache_dirty_ready: progress.dirty_done,
                });
            }
            let paths = slice_paths_before_deadline(&progress, deadline);
            return Some(DeepSnapshot {
                paths: DeepPaths::Owned(paths),
                dirty_files: progress.dirty_files.clone(),
                timed_out: true,
                walk_completed: progress.walk_completed,
                ranked_cache_dirty_ready: progress.dirty_done,
            });
        }

        if progress.walk_done {
            if progress.walk_finished_at.is_some_and(|at| at > deadline) {
                let paths = slice_paths_before_deadline(&progress, deadline);
                return Some(DeepSnapshot {
                    paths: DeepPaths::Owned(paths),
                    dirty_files: progress.dirty_files.clone(),
                    timed_out: true,
                    walk_completed: progress.walk_completed,
                    ranked_cache_dirty_ready: progress.dirty_done,
                });
            }
            if !progress.walk_completed {
                let paths = Arc::new(progress.paths.clone());
                return Some(DeepSnapshot {
                    paths: DeepPaths::Shared(paths),
                    dirty_files: progress.dirty_files.clone(),
                    timed_out: false,
                    walk_completed: false,
                    ranked_cache_dirty_ready: progress.dirty_done,
                });
            }
            let empty_walk = progress
                .completed_paths
                .as_ref()
                .is_some_and(|paths| paths.is_empty());
            if progress.dirty_done || empty_walk {
                let paths = progress
                    .completed_paths
                    .clone()
                    .unwrap_or_else(|| Arc::new(progress.paths.clone()));
                return Some(DeepSnapshot {
                    paths: DeepPaths::Shared(paths),
                    dirty_files: progress.dirty_files.clone(),
                    timed_out: false,
                    walk_completed: true,
                    ranked_cache_dirty_ready: progress.dirty_done,
                });
            }
        }

        let remaining = deadline.saturating_duration_since(now);
        let slice = if custom_clock {
            remaining.min(CUSTOM_CLOCK_WAIT_SLICE)
        } else {
            remaining
        };
        if slice.is_zero() {
            continue;
        }
        let (guard, _) = ctx
            .walk
            .condvar
            .wait_timeout(progress, slice)
            .unwrap_or_else(|e| e.into_inner());
        progress = guard;
    }
}

fn slice_paths_before_deadline(progress: &WalkProgress, deadline: Instant) -> Vec<String> {
    let source: &[String] = progress
        .completed_paths
        .as_deref()
        .unwrap_or(&progress.paths);
    source
        .iter()
        .zip(&progress.timestamps)
        .filter(|(_, ts)| **ts < deadline)
        .map(|(path, _)| path.clone())
        .collect()
}

fn validate_dir_in_workspace(workspace_root: &Path, dir_path: &Path) -> Option<(PathBuf, PathBuf)> {
    if workspace_root.as_os_str().is_empty() || dir_path.as_os_str().is_empty() {
        return None;
    }
    let canon_root = workspace_root.canonicalize().ok()?;
    let canon_dir = dir_path.canonicalize().ok()?;
    if !canon_dir.is_dir() || !canon_dir.starts_with(&canon_root) {
        return None;
    }
    Some((canon_root, canon_dir))
}

fn validate_mention_scope(
    workspace_root: &Path,
    scope: &MentionScope,
) -> Option<(PathBuf, PathBuf)> {
    if scope.escaped_workspace {
        return None;
    }
    validate_dir_in_workspace(workspace_root, &scope.dir_path)
}

fn default_enumerate_deep(
    workspace_root: &Path,
    dir_path: &Path,
    cancel: &AtomicBool,
    sink: &dyn Fn(String) -> bool,
) -> bool {
    let Some((canon_root, canon_dir)) = validate_dir_in_workspace(workspace_root, dir_path) else {
        return true;
    };

    let rel_dir = dir_path
        .strip_prefix(workspace_root)
        .ok()
        .and_then(|p| relative_posix(Path::new(""), p))
        .or_else(|| {
            canon_dir
                .strip_prefix(&canon_root)
                .ok()
                .and_then(|p| relative_posix(Path::new(""), p))
        });
    let pathspec = rel_dir.as_deref().unwrap_or(".");

    match stream_git_mention_files(workspace_root, &canon_root, pathspec, cancel, sink) {
        GitStreamOutcome::Completed => true,
        GitStreamOutcome::Cancelled | GitStreamOutcome::FailedPartial => false,
        GitStreamOutcome::NotGitOrFailed => {
            walk_mention_files_streaming(workspace_root, dir_path, cancel, sink)
        }
    }
}

enum GitStreamOutcome {
    Completed,
    Cancelled,
    FailedPartial,
    NotGitOrFailed,
}

fn stream_git_mention_files(
    workspace_root: &Path,
    canon_root: &Path,
    pathspec: &str,
    cancel: &AtomicBool,
    sink: &dyn Fn(String) -> bool,
) -> GitStreamOutcome {
    if cancel.load(Ordering::Acquire) {
        return GitStreamOutcome::Cancelled;
    }
    let Ok(mut child) = Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .arg("--no-optional-locks")
        .arg("-c")
        .arg("core.quotePath=false")
        .args(["ls-files", "-co", "-z", "--exclude-standard", "--"])
        .arg(pathspec)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return GitStreamOutcome::NotGitOrFailed;
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return GitStreamOutcome::NotGitOrFailed;
    };

    let mut reader = BufReader::new(stdout);
    let mut record = Vec::new();
    let mut emitted_any = false;
    loop {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            return GitStreamOutcome::Cancelled;
        }
        record.clear();
        match reader.read_until(0, &mut record) {
            Ok(0) => break,
            Ok(_) => {
                if record.last() == Some(&0) {
                    record.pop();
                }
                if record.is_empty() {
                    continue;
                }
                let Ok(name) = std::str::from_utf8(&record) else {
                    continue;
                };
                let Some(posix) = relative_posix(Path::new(""), Path::new(name)) else {
                    continue;
                };
                let full_path = workspace_root.join(name);
                let Ok(meta) = fs::symlink_metadata(&full_path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    let Ok(canon_file) = full_path.canonicalize() else {
                        continue;
                    };
                    if !canon_file.starts_with(canon_root) || !canon_file.is_file() {
                        continue;
                    }
                } else if !meta.is_file() {
                    continue;
                }
                emitted_any = true;
                if !sink(posix) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return GitStreamOutcome::Cancelled;
                }
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return if emitted_any {
                    GitStreamOutcome::FailedPartial
                } else {
                    GitStreamOutcome::NotGitOrFailed
                };
            }
        }
    }

    match child.wait() {
        Ok(status) if status.success() => GitStreamOutcome::Completed,
        _ if emitted_any => GitStreamOutcome::FailedPartial,
        _ => GitStreamOutcome::NotGitOrFailed,
    }
}

fn walk_mention_files_streaming(
    workspace_root: &Path,
    dir_path: &Path,
    cancel: &AtomicBool,
    sink: &dyn Fn(String) -> bool,
) -> bool {
    let mut stack = vec![dir_path.to_path_buf()];
    while !cancel.load(Ordering::Acquire) {
        let Some(dir) = stack.pop() else {
            return true;
        };
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.load(Ordering::Acquire) {
                return false;
            }
            let name = entry.file_name();
            let Some(name) = name
                .to_str()
                .filter(|name| !name.chars().any(char::is_control))
            else {
                continue;
            };
            let is_dot = name.starts_with('.');
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if is_dot || SKIP_DIR_NAMES.contains(&name) {
                    continue;
                }
                stack.push(entry.path());
                continue;
            }
            if !file_type.is_file() || is_dot {
                continue;
            }
            if let Some(rel) = relative_posix(workspace_root, &entry.path()) {
                if !sink(rel) {
                    return false;
                }
            }
        }
    }
    false
}

fn default_git_dirty(workspace_root: &Path, cancel: &AtomicBool) -> HashSet<String> {
    if cancel.load(Ordering::Acquire) || workspace_root.as_os_str().is_empty() {
        return HashSet::new();
    }

    let Some(prefix_out) = run_git_cancellable(
        workspace_root,
        &[
            "--no-optional-locks",
            "-c",
            "core.quotePath=false",
            "rev-parse",
            "--show-prefix",
        ],
        cancel,
    ) else {
        return HashSet::new();
    };
    if !prefix_out.status.success() {
        return HashSet::new();
    }
    let show_prefix = String::from_utf8_lossy(&prefix_out.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();

    let Some(status_out) = run_git_cancellable(
        workspace_root,
        &[
            "--no-optional-locks",
            "-c",
            "core.quotePath=false",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
            ".",
        ],
        cancel,
    ) else {
        return HashSet::new();
    };
    if !status_out.status.success() {
        return HashSet::new();
    }

    parse_git_status_porcelain_z(&status_out.stdout, &show_prefix)
}

fn parse_git_status_porcelain_z(stdout: &[u8], show_prefix: &str) -> HashSet<String> {
    let mut dirty = HashSet::new();
    let mut records = stdout.split(|&byte| byte == 0);
    while let Some(rec) = records.next() {
        if rec.len() < 4 || rec[2] != b' ' {
            continue;
        }
        let is_rename_or_copy = matches!(rec[0], b'R' | b'C') || matches!(rec[1], b'R' | b'C');
        if is_rename_or_copy {
            // In `status --porcelain=v1 -z`, R/C entries are followed by a second
            // NUL-terminated old path; skip it before prefix filtering so it is never
            // misinterpreted as a status record.
            let _ = records.next();
        }
        let Ok(repo_rel) = std::str::from_utf8(&rec[3..]) else {
            continue;
        };
        let workspace_rel = if show_prefix.is_empty() {
            repo_rel
        } else if let Some(stripped) = repo_rel.strip_prefix(show_prefix) {
            stripped
        } else {
            continue;
        };
        if let Some(posix) = relative_posix(Path::new(""), Path::new(workspace_rel)) {
            dirty.insert(posix);
        }
    }
    dirty
}

fn run_git_cancellable(cwd: &Path, args: &[&str], cancel: &AtomicBool) -> Option<Output> {
    if cancel.load(Ordering::Acquire) {
        return None;
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let stdout_handle = child.stdout.take().map(spawn_pipe_reader);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if cancel.load(Ordering::Acquire) {
                    let _ = child.kill();
                    let _ = child.wait();
                    join_pipe_reader(stdout_handle);
                    return None;
                }
                std::thread::sleep(GIT_POLL_SLICE);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                join_pipe_reader(stdout_handle);
                return None;
            }
        }
    };

    Some(Output {
        status,
        stdout: join_pipe_reader(stdout_handle),
        stderr: Vec::new(),
    })
}

fn spawn_pipe_reader<R: Read + Send + 'static>(mut pipe: R) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

fn join_pipe_reader(handle: Option<JoinHandle<Vec<u8>>>) -> Vec<u8> {
    handle.and_then(|h| h.join().ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::*;

    #[derive(Clone)]
    struct FakeClock {
        now: Arc<Mutex<Instant>>,
    }

    impl FakeClock {
        fn new(start: Instant) -> Self {
            Self {
                now: Arc::new(Mutex::new(start)),
            }
        }

        fn now_fn(&self) -> Arc<dyn Fn() -> Instant + Send + Sync> {
            let now = Arc::clone(&self.now);
            Arc::new(move || *now.lock().unwrap())
        }

        fn advance(&self, delta: Duration) {
            *self.now.lock().unwrap() += delta;
        }
    }

    fn make_query(
        query_id: u64,
        walk_generation: u64,
        workspace_root: PathBuf,
        needle: &str,
    ) -> MentionQuery {
        MentionQuery {
            query_id,
            walk_generation,
            workspace_root,
            target: ComposerTarget::Root,
            needle: needle.to_string(),
            retained_path: None,
            recent_files: HashSet::new(),
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_init(dir: &Path) {
        git(dir, &["init"]);
        git(dir, &["config", "user.email", "t@example.com"]);
        git(dir, &["config", "user.name", "t"]);
        let excludes = dir.join(".git/info/empty-excludes");
        fs::write(&excludes, "").unwrap();
        git(
            dir,
            &[
                "config",
                "core.excludesFile",
                excludes.to_str().expect("utf-8 path"),
            ],
        );
    }

    #[test]
    fn per_query_timeout_starts_on_submit_and_walk_still_finishes_to_populate_cache() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let t0 = Instant::now();
        let clock = FakeClock::new(t0);

        let (early_tx, early_rx) = mpsc::channel();
        let (gate1_tx, gate1_rx) = mpsc::channel();
        let (pre_tx, pre_rx) = mpsc::channel();
        let (gate2_tx, gate2_rx) = mpsc::channel();
        let gate1_rx = Mutex::new(gate1_rx);
        let gate2_rx = Mutex::new(gate2_rx);
        let deep_calls = Arc::new(AtomicUsize::new(0));
        let deep_calls_hook = Arc::clone(&deep_calls);

        let hooks = MentionWorkerHooks {
            enumerate_deep: Arc::new(move |_root, _dir, sink| {
                deep_calls_hook.fetch_add(1, Ordering::SeqCst);
                if !sink("a_early.rs".to_string()) {
                    return false;
                }
                let _ = early_tx.send(());
                let _ = gate1_rx.lock().unwrap().recv();
                if !sink("a_pre_deadline.rs".to_string()) {
                    return false;
                }
                let _ = pre_tx.send(());
                let _ = gate2_rx.lock().unwrap().recv();
                sink("a_late.rs".to_string())
            }),
            enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: clock.now_fn(),
        };

        let mut engine = MentionSearchEngine::with_hooks(hooks);
        let gen = engine.begin_popup_walk(root.clone(), String::new());
        early_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        clock.advance(Duration::from_millis(1400));
        assert!(engine
            .submit_query(make_query(1, gen, root.clone(), "@a"))
            .is_none());

        // At t0 + 1500ms, query 1 has only spent 100ms of its 1500ms budget.
        clock.advance(Duration::from_millis(100));
        assert!(engine.has_in_flight());
        assert!(engine.poll_updates().is_empty());

        // At t0 + 2800ms (1400ms after submit), pre-deadline item arrives before t0 + 2900ms.
        clock.advance(Duration::from_millis(1300));
        gate1_tx.send(()).unwrap();
        pre_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Hit query 1's deadline at t0 + 2900ms.
        clock.advance(Duration::from_millis(100));
        engine.drain_for_test(Duration::from_secs(2));
        let updates = engine.poll_updates();
        assert_eq!(updates.len(), 1);
        let u1 = &updates[0];
        assert_eq!(u1.query_id, 1);
        assert_eq!(u1.phase, MentionSearchPhase::Finished);
        assert!(u1.timed_out);
        assert!(!u1.from_shallow_fallback);
        let paths: Vec<&str> = u1.hits.iter().map(|h| h.path.as_str()).collect();
        assert!(paths.contains(&"a_early.rs"), "{paths:?}");
        assert!(paths.contains(&"a_pre_deadline.rs"), "{paths:?}");
        assert!(!paths.contains(&"a_late.rs"), "{paths:?}");

        // Underlying walk continues after query timeout and populates cache.
        clock.advance(Duration::from_millis(100));
        gate2_tx.send(()).unwrap();
        engine.wait_for_walk_and_dirty_done_for_test(gen, Duration::from_secs(2));

        // Next query within 2s TTL reuses the completed walk/cache without re-enumerating.
        assert!(engine
            .submit_query(make_query(2, gen, root.clone(), "@a"))
            .is_none());
        engine.drain_for_test(Duration::from_secs(2));
        let updates2 = engine.poll_updates();
        assert_eq!(updates2.len(), 1);
        assert!(!updates2[0].timed_out);
        let paths2: Vec<&str> = updates2[0].hits.iter().map(|h| h.path.as_str()).collect();
        assert!(paths2.contains(&"a_late.rs"), "{paths2:?}");
        assert_eq!(deep_calls.load(Ordering::SeqCst), 1);

        // Now ranked_queries has `@a` cached for O(1) UI preview.
        let instant_preview = engine
            .submit_query(make_query(3, gen, root, "@a"))
            .expect("pre-ranked cache should return immediate O(1) preview");
        assert!(instant_preview.iter().any(|h| h.path == "a_late.rs"));
    }

    #[test]
    fn nonexistent_or_escaped_prefix_dir_returns_empty_without_root_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join("root.rs"), "pub fn r() {}\n").unwrap();

        #[cfg(unix)]
        let outside_dir = {
            let out = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(out.path(), root.join("escape_dir")).unwrap();
            out
        };
        #[cfg(not(unix))]
        let outside_dir = ();
        let _keep_outside = &outside_dir;

        let deep_calls = Arc::new(AtomicUsize::new(0));
        let shallow_calls = Arc::new(AtomicUsize::new(0));
        let deep_hook = Arc::clone(&deep_calls);
        let shallow_hook = Arc::clone(&shallow_calls);

        let hooks = MentionWorkerHooks {
            enumerate_deep: Arc::new(move |_, _, _| {
                deep_hook.fetch_add(1, Ordering::SeqCst);
                true
            }),
            enumerate_shallow: Arc::new(move |_, _, _| {
                shallow_hook.fetch_add(1, Ordering::SeqCst);
                Some(vec!["root.rs".to_string()])
            }),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: Arc::new(Instant::now),
        };

        let mut engine = MentionSearchEngine::with_hooks(hooks);

        let gen1 = engine.begin_popup_walk(root.clone(), "missing_dir".to_string());
        assert!(engine
            .submit_query(make_query(1, gen1, root.clone(), "@missing_dir/foo"))
            .is_none());
        engine.drain_for_test(Duration::from_secs(2));
        let u1 = engine.poll_updates();
        assert_eq!(u1.len(), 1);
        assert_eq!(u1[0].phase, MentionSearchPhase::Finished);
        assert!(u1[0].hits.is_empty());

        assert!(engine
            .submit_query(make_query(2, gen1, root.clone(), "@../outside/foo"))
            .is_none());
        engine.drain_for_test(Duration::from_secs(2));
        let u2 = engine.poll_updates();
        assert_eq!(u2.len(), 1);
        assert_eq!(u2[0].phase, MentionSearchPhase::Finished);
        assert!(u2[0].hits.is_empty());

        #[cfg(unix)]
        {
            let gen2 = engine.begin_popup_walk(root.clone(), "escape_dir".to_string());
            assert!(engine
                .submit_query(make_query(3, gen2, root.clone(), "@escape_dir/foo"))
                .is_none());
            engine.drain_for_test(Duration::from_secs(2));
            let u3 = engine.poll_updates();
            assert_eq!(u3.len(), 1);
            assert_eq!(u3[0].phase, MentionSearchPhase::Finished);
            assert!(u3[0].hits.is_empty());
        }

        assert_eq!(deep_calls.load(Ordering::SeqCst), 0);
        assert_eq!(shallow_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn zero_deep_matches_and_zero_timeout_both_trigger_shallow_fallback_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("src/sub_dir")).unwrap();
        fs::write(root.join("src/.env.example"), "K=1\n").unwrap();
        fs::write(root.join("src/sub_dir/nested.rs"), "pub fn n() {}\n").unwrap();
        for i in 0..30 {
            fs::write(root.join(format!("src/extra_{i:02}.rs")), "x\n").unwrap();
        }

        // Part 1: Normal completion with 0 deep matches in `src/` triggers real shallow fallback <= 25 items.
        let mut engine_normal = MentionSearchEngine::with_hooks(MentionWorkerHooks {
            enumerate_deep: Arc::new(|_, _, _sink| true),
            enumerate_shallow: Arc::new(list_shallow_dir_entries),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: Arc::new(Instant::now),
        });
        let gen1 = engine_normal.begin_popup_walk(root.clone(), "src".to_string());
        engine_normal.submit_query(make_query(1, gen1, root.clone(), "@src/"));
        engine_normal.drain_for_test(Duration::from_secs(2));
        let u1 = engine_normal.poll_updates();
        assert_eq!(u1.len(), 1);
        assert_eq!(u1[0].phase, MentionSearchPhase::Finished);
        assert!(u1[0].from_shallow_fallback);
        assert!(!u1[0].timed_out);
        assert!(u1[0].hits.len() <= MAX_MENTION_CANDIDATES);

        // Specific dotfile/dir query finds both `src/.env.example` and `src/sub_dir`.
        engine_normal.submit_query(make_query(2, gen1, root.clone(), "@src/.env"));
        engine_normal.drain_for_test(Duration::from_secs(2));
        let u2 = engine_normal.poll_updates();
        assert!(u2[0].from_shallow_fallback);
        assert!(u2[0].hits.iter().any(|h| h.path == "src/.env.example"));

        engine_normal.submit_query(make_query(3, gen1, root.clone(), "@src/sub_dir"));
        engine_normal.drain_for_test(Duration::from_secs(2));
        let u3 = engine_normal.poll_updates();
        assert!(u3[0].from_shallow_fallback);
        assert!(u3[0].hits.iter().any(|h| h.path == "src/sub_dir"));

        // Part 2: Deadline timeout with 0 deep matches runs shallow once and caches for 2s TTL.
        let t0 = Instant::now();
        let clock = FakeClock::new(t0);
        let shallow_calls = Arc::new(AtomicUsize::new(0));
        let shallow_calls_hook = Arc::clone(&shallow_calls);
        let (deep_release_tx, deep_release_rx) = mpsc::channel();
        let deep_release_rx = Mutex::new(deep_release_rx);

        let mut engine_timeout = MentionSearchEngine::with_hooks(MentionWorkerHooks {
            enumerate_deep: Arc::new(move |_, _, _| {
                let _ = deep_release_rx.lock().unwrap().recv();
                true
            }),
            enumerate_shallow: Arc::new(move |ws, prefix, dir_path| {
                shallow_calls_hook.fetch_add(1, Ordering::SeqCst);
                list_shallow_dir_entries(ws, prefix, dir_path)
            }),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: clock.now_fn(),
        });

        let gen2 = engine_timeout.begin_popup_walk(root.clone(), "src".to_string());
        engine_timeout.submit_query(make_query(10, gen2, root.clone(), "@src/.env"));
        clock.advance(DEEP_SEARCH_TIMEOUT);
        engine_timeout.drain_for_test(Duration::from_secs(2));
        let t_u1 = engine_timeout.poll_updates();
        assert_eq!(t_u1.len(), 1);
        assert_eq!(t_u1[0].query_id, 10);
        assert!(t_u1[0].timed_out);
        assert!(t_u1[0].from_shallow_fallback);
        assert!(t_u1[0].hits.iter().any(|h| h.path == "src/.env.example"));
        assert_eq!(shallow_calls.load(Ordering::SeqCst), 1);

        // Second query finishing within 2s TTL reuses shallow cache without calling read_dir again.
        clock.advance(Duration::from_millis(100));
        engine_timeout.submit_query(make_query(11, gen2, root.clone(), "@src/sub"));
        clock.advance(DEEP_SEARCH_TIMEOUT);
        engine_timeout.drain_for_test(Duration::from_secs(2));
        let t_u2 = engine_timeout.poll_updates();
        assert_eq!(t_u2.len(), 1);
        assert_eq!(t_u2[0].query_id, 11);
        assert!(t_u2[0].from_shallow_fallback);
        assert!(t_u2[0].hits.iter().any(|h| h.path == "src/sub_dir"));
        assert_eq!(shallow_calls.load(Ordering::SeqCst), 1);

        // Once 2s TTL expires, a new query triggers a fresh shallow read_dir.
        clock.advance(Duration::from_millis(600));
        engine_timeout.submit_query(make_query(12, gen2, root, "@src/.env"));
        clock.advance(DEEP_SEARCH_TIMEOUT);
        engine_timeout.drain_for_test(Duration::from_secs(2));
        let t_u3 = engine_timeout.poll_updates();
        assert_eq!(t_u3.len(), 1);
        assert!(t_u3[0].from_shallow_fallback);
        assert_eq!(shallow_calls.load(Ordering::SeqCst), 2);

        let _ = deep_release_tx.send(());
    }

    #[test]
    fn query_sequence_reuses_open_walk_and_drops_stale_same_needle_result() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let t0 = Instant::now();
        let clock = FakeClock::new(t0);

        let deep_calls = Arc::new(AtomicUsize::new(0));
        let deep_calls_hook = Arc::clone(&deep_calls);
        let (deep_gate_tx, deep_gate_rx) = mpsc::channel();
        let deep_gate_rx = Mutex::new(deep_gate_rx);

        let (shallow_started_tx, shallow_started_rx) = mpsc::channel();
        let (shallow_gate_tx, shallow_gate_rx) = mpsc::channel();
        let (shallow_done_tx, shallow_done_rx) = mpsc::channel();
        let shallow_gate_rx = Mutex::new(shallow_gate_rx);

        let hooks = MentionWorkerHooks {
            enumerate_deep: Arc::new(move |_, _, sink| {
                deep_calls_hook.fetch_add(1, Ordering::SeqCst);
                let _ = deep_gate_rx.lock().unwrap().recv();
                sink("a_fresh.rs".to_string()) && sink("ab_fresh.rs".to_string())
            }),
            enumerate_shallow: Arc::new(move |_, _, _| {
                let _ = shallow_started_tx.send(());
                let _ = shallow_gate_rx.lock().unwrap().recv();
                let _ = shallow_done_tx.send(());
                Some(vec!["a_stale_shallow.rs".to_string()])
            }),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: clock.now_fn(),
        };

        let mut engine = MentionSearchEngine::with_hooks(hooks);
        let gen = engine.begin_popup_walk(root.clone(), String::new());

        // Submit id 1 ("a"), advance to its deadline so it enters shallow barrier.
        engine.submit_query(make_query(1, gen, root.clone(), "@a"));
        clock.advance(DEEP_SEARCH_TIMEOUT);
        shallow_started_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();

        // Now open walk completes with fresh deep files; submit id 2 ("ab") and id 3 ("a").
        deep_gate_tx.send(()).unwrap();
        engine.wait_for_walk_and_dirty_done_for_test(gen, Duration::from_secs(2));

        engine.submit_query(make_query(2, gen, root.clone(), "@ab"));
        engine.submit_query(make_query(3, gen, root.clone(), "@a"));
        engine.drain_for_test(Duration::from_secs(2));

        // Release blocked id 1 AFTER id 3 already completed.
        shallow_gate_tx.send(()).unwrap();
        shallow_done_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();

        let updates = engine.poll_updates();
        assert_eq!(deep_calls.load(Ordering::SeqCst), 1);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].query_id, 3);
        assert!(updates[0].hits.iter().any(|h| h.path == "a_fresh.rs"));
        assert!(!updates[0]
            .hits
            .iter()
            .any(|h| h.path == "a_stale_shallow.rs"));

        // Even when an earlier query finished into channel before later queries were submitted,
        // poll_updates discards the stale same-needle result.
        engine.submit_query(make_query(4, gen, root.clone(), "@a"));
        engine.drain_for_test(Duration::from_secs(2));
        engine.submit_query(make_query(5, gen, root.clone(), "@ab"));
        engine.submit_query(make_query(6, gen, root, "@a"));
        engine.drain_for_test(Duration::from_secs(2));
        let updates2 = engine.poll_updates();
        assert!(updates2.iter().all(|u| u.query_id == 6));
        assert!(!updates2.is_empty());
        assert_eq!(deep_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn closing_popup_invalidates_query_without_cancelling_walk_reopen_cancels_previous_walk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();

        let (walk1_started_tx, walk1_started_rx) = mpsc::channel();
        let (walk1_continue_tx, walk1_continue_rx) = mpsc::channel();
        let (walk1_sink_cancelled_tx, walk1_sink_cancelled_rx) = mpsc::channel();
        let walk1_continue_rx = Mutex::new(walk1_continue_rx);

        let call_num = Arc::new(AtomicUsize::new(0));
        let call_num_hook = Arc::clone(&call_num);

        let hooks = MentionWorkerHooks {
            enumerate_deep: Arc::new(move |_, _, sink| {
                let idx = call_num_hook.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    if !sink("old_file.rs".to_string()) {
                        return false;
                    }
                    let _ = walk1_started_tx.send(());
                    let _ = walk1_continue_rx.lock().unwrap().recv();
                    let ok = sink("after_reopen.rs".to_string());
                    let _ = walk1_sink_cancelled_tx.send(!ok);
                    ok
                } else {
                    sink("new_created.rs".to_string())
                }
            }),
            enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: Arc::new(Instant::now),
        };

        let mut engine = MentionSearchEngine::with_hooks(hooks);
        let gen1 = engine.begin_popup_walk(root.clone(), String::new());
        walk1_started_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();

        engine.submit_query(make_query(1, gen1, root.clone(), "@old"));
        assert!(engine.has_in_flight());

        // 1. Closing popup invalidates query without cancelling running walk.
        engine.invalidate_query();
        assert!(!engine.has_in_flight());
        assert!(!engine.walk_cancelled_for_test(gen1));

        // 2. Reopening popup calls begin_popup_walk -> cancels previous walk and starts fresh scan.
        let gen2 = engine.begin_popup_walk(root.clone(), String::new());
        assert_ne!(gen1, gen2);
        assert!(engine.walk_cancelled_for_test(gen1));

        walk1_continue_tx.send(()).unwrap();
        let cancelled = walk1_sink_cancelled_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        assert!(cancelled, "walk 1 sink must observe cancellation on reopen");

        engine.submit_query(make_query(2, gen2, root, "@new"));
        engine.drain_for_test(Duration::from_secs(2));
        let updates = engine.poll_updates();
        assert!(!updates.is_empty());
        assert!(updates.iter().all(|u| u.query_id == 2));
        assert!(updates
            .iter()
            .all(|u| !u.hits.iter().any(|h| h.path == "old_file.rs")));
        let final_update = updates.last().unwrap();
        assert_eq!(final_update.phase, super::MentionSearchPhase::Finished);
        assert!(final_update.hits.iter().any(|h| h.path == "new_created.rs"));
    }

    #[test]
    fn deep_timeout_plus_empty_shallow_preserves_valid_cached_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir(root.join("src")).unwrap();

        let t0 = Instant::now();
        let clock = FakeClock::new(t0);
        let walk_idx = Arc::new(AtomicUsize::new(0));
        let walk_idx_hook = Arc::clone(&walk_idx);
        let (walk2_gate_tx, walk2_gate_rx) = mpsc::channel();
        let walk2_gate_rx = Mutex::new(walk2_gate_rx);

        let hooks = MentionWorkerHooks {
            enumerate_deep: Arc::new(move |_, _, sink| {
                let idx = walk_idx_hook.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    sink("src/cached_alpha.rs".to_string())
                        && sink("src/cached_beta.rs".to_string())
                } else {
                    let _ = walk2_gate_rx.lock().unwrap().recv();
                    true
                }
            }),
            enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: clock.now_fn(),
        };

        let mut engine = MentionSearchEngine::with_hooks(hooks);
        let gen1 = engine.begin_popup_walk(root.clone(), "src".to_string());
        engine.submit_query(make_query(1, gen1, root.clone(), "@src/cached"));
        engine.drain_for_test(Duration::from_secs(2));
        let init = engine.poll_updates();
        let init_final = init
            .iter()
            .rfind(|u| u.phase == MentionSearchPhase::Finished)
            .expect("expected Finished update for query 1");
        assert_eq!(init_final.hits.len(), 2);

        // Reopen within 2s TTL: fresh walk times out with 0 matches and shallow also finds 0.
        clock.advance(Duration::from_millis(400));
        let gen2 = engine.begin_popup_walk(root.clone(), "src".to_string());
        // Query a slightly different needle that misses ranked_queries yet hits cached deep_files.
        let preview = engine.submit_query(make_query(2, gen2, root.clone(), "@src/ca"));
        assert!(preview.is_none());

        clock.advance(DEEP_SEARCH_TIMEOUT);
        engine.drain_for_test(Duration::from_secs(2));
        let updates = engine.poll_updates();
        assert!(
            updates
                .iter()
                .any(|u| u.phase == MentionSearchPhase::Searching
                    && u.cache_preview
                    && u.hits.len() == 2),
            "expected Searching cache_preview update before timeout: {updates:?}"
        );
        let final_update = updates
            .iter()
            .rfind(|u| u.phase == MentionSearchPhase::Finished)
            .expect("expected Finished update");
        assert_eq!(final_update.query_id, 2);
        assert!(final_update.timed_out);
        assert!(final_update.preserved_cache_fallback);
        assert!(!final_update.from_shallow_fallback);
        let paths: Vec<&str> = final_update.hits.iter().map(|h| h.path.as_str()).collect();
        // Shorter `src/cached_beta.rs` scores 1 point higher than `src/cached_alpha.rs`.
        assert_eq!(paths, vec!["src/cached_beta.rs", "src/cached_alpha.rs"]);

        // Also when ranked_queries hits on UI thread while fresh walk times out with empty shallow.
        let ranked_preview = engine
            .submit_query(make_query(3, gen2, root, "@src/cached"))
            .expect("expected O(1) ranked_queries hit within 2s TTL");
        assert_eq!(ranked_preview.len(), 2);
        clock.advance(DEEP_SEARCH_TIMEOUT);
        engine.drain_for_test(Duration::from_secs(2));
        let updates3 = engine.poll_updates();
        let final3 = updates3
            .iter()
            .rfind(|u| u.phase == MentionSearchPhase::Finished)
            .expect("expected Finished update for query 3");
        assert!(final3.timed_out);
        assert!(final3.preserved_cache_fallback);
        assert_eq!(final3.hits.len(), 2);

        let _ = walk2_gate_tx.send(());
    }

    #[test]
    fn live_retained_path_sync_preserves_updated_selection_in_top_25() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let (gate_tx, gate_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let gate_rx = Mutex::new(gate_rx);

        let hooks = MentionWorkerHooks {
            enumerate_deep: Arc::new(move |_, _, sink| {
                let _ = started_tx.send(());
                let _ = gate_rx.lock().unwrap().recv();
                for i in 0..35 {
                    if !sink(format!("item_{i:02}.rs")) {
                        return false;
                    }
                }
                true
            }),
            enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: Arc::new(Instant::now),
        };

        let mut engine = MentionSearchEngine::with_hooks(hooks);
        let gen = engine.begin_popup_walk(root.clone(), String::new());
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let mut q = make_query(1, gen, root, "@item");
        q.retained_path = Some("item_27.rs".to_string());
        engine.submit_query(q);
        // Simulate user moving selection while `Searching...` is in-flight.
        engine.set_retained_path(1, Some("item_31.rs".to_string()));
        gate_tx.send(()).unwrap();
        engine.drain_for_test(Duration::from_secs(2));

        let updates = engine.poll_updates();
        // The walk can populate the cache before git_dirty finishes. In that
        // case the worker publishes a preview before the single final result.
        let (finished, previews) = updates.split_last().expect("missing final update");
        assert!(previews.len() <= 1);
        for preview in previews {
            assert_eq!(preview.phase, MentionSearchPhase::Searching);
            assert!(preview.cache_preview);
        }
        assert_eq!(finished.phase, MentionSearchPhase::Finished);
        assert!(!finished.cache_preview);
        for update in &updates {
            assert_eq!(update.hits.len(), MAX_MENTION_CANDIDATES);
            assert!(update.hits.iter().any(|h| h.path == "item_31.rs"));
            assert!(!update.hits.iter().any(|h| h.path == "item_27.rs"));
        }
    }

    #[test]
    fn workspace_and_composer_target_isolation_drops_mismatched_updates() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let r1 = dir1.path().to_path_buf();
        let r2 = dir2.path().to_path_buf();

        let hooks = MentionWorkerHooks {
            enumerate_deep: Arc::new(|ws, _, sink| {
                let label = ws.file_name().and_then(|n| n.to_str()).unwrap_or("ws");
                sink(format!("{label}_match.rs"))
            }),
            enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: Arc::new(Instant::now),
        };

        let mut engine = MentionSearchEngine::with_hooks(hooks);
        let g1 = engine.begin_popup_walk(r1.clone(), String::new());
        let mut q_root = make_query(1, g1, r1.clone(), "@match");
        q_root.target = ComposerTarget::Root;
        engine.submit_query(q_root);
        engine.drain_for_test(Duration::from_secs(2));

        // Switch composer target to Subagent and workspace to r2 before polling q_root.
        let g2 = engine.begin_popup_walk(r2.clone(), String::new());
        let mut q_sub = make_query(2, g2, r2.clone(), "@match");
        q_sub.target = ComposerTarget::Subagent("sub-1".to_string());
        engine.submit_query(q_sub);
        engine.drain_for_test(Duration::from_secs(2));

        let updates = engine.poll_updates();
        assert!(!updates.is_empty());
        for u in &updates {
            assert_eq!(u.query_id, 2);
            assert_eq!(u.workspace_root, r2);
            assert_eq!(u.target, ComposerTarget::Subagent("sub-1".to_string()));
        }
        assert_eq!(updates.last().unwrap().phase, MentionSearchPhase::Finished);
    }

    #[test]
    fn production_git_subdir_handles_renames_dirty_signals_and_uncapped_non_git_walk() {
        // 1. Git repo with workspace_root at a subdir, rename + untracked + modified + escape symlink.
        let repo_dir = tempfile::tempdir().unwrap();
        let repo = repo_dir.path();
        git_init(repo);
        fs::create_dir_all(repo.join("packages/app/src")).unwrap();
        fs::write(repo.join("outside.rs"), "outer\n").unwrap();
        fs::write(repo.join("packages/app/src/a_clean.rs"), "clean\n").unwrap();
        fs::write(repo.join("packages/app/src/a_oldxx.rs"), "rename me\n").unwrap();
        fs::write(repo.join("packages/app/src/a_dirty.rs"), "v1\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-m", "init"]);

        // Equal-length names so fuzzy_match scores match identically and dirty tie-breaker decides:
        // rename `a_oldxx.rs` -> `a_renam.rs` (staged R), modify `a_dirty.rs`, add untracked `a_newxx.rs`.
        git(
            repo,
            &[
                "mv",
                "packages/app/src/a_oldxx.rs",
                "packages/app/src/a_renam.rs",
            ],
        );
        fs::write(repo.join("packages/app/src/a_dirty.rs"), "v2\n").unwrap();
        fs::write(repo.join("packages/app/src/a_newxx.rs"), "untracked\n").unwrap();

        #[cfg(unix)]
        {
            let outside = tempfile::NamedTempFile::new().unwrap();
            std::os::unix::fs::symlink(outside.path(), repo.join("packages/app/src/a_escape.rs"))
                .unwrap();
        }

        let ws = repo.join("packages/app");
        let dirty = default_git_dirty(&ws, &AtomicBool::new(false));
        assert!(dirty.contains("src/a_dirty.rs"), "{dirty:?}");
        assert!(dirty.contains("src/a_newxx.rs"), "{dirty:?}");
        assert!(dirty.contains("src/a_renam.rs"), "{dirty:?}");
        assert!(
            !dirty.iter().any(|p| p.contains("a_oldxx")),
            "old rename source must never be parsed as dirty: {dirty:?}"
        );
        assert!(!dirty.contains("src/a_clean.rs"));

        // Real engine ranks dirty/untracked/renamed equal-score files ahead of clean file,
        // and excludes escaping symlinks & files outside `packages/app`.
        let mut engine = MentionSearchEngine::new();
        let gen = engine.begin_popup_walk(ws.clone(), "src".to_string());
        engine.submit_query(make_query(1, gen, ws, "@src/a_"));
        engine.drain_for_test(Duration::from_secs(5));
        let updates = engine.poll_updates();
        let final_update = updates
            .iter()
            .rfind(|u| u.phase == MentionSearchPhase::Finished)
            .expect("expected Finished update");
        let paths: Vec<&str> = final_update.hits.iter().map(|h| h.path.as_str()).collect();
        assert!(!paths.iter().any(|p| p.contains("outside")));
        assert!(!paths.iter().any(|p| p.contains("a_escape")));
        assert!(!paths.iter().any(|p| p.contains("a_oldxx")));
        assert_eq!(paths.last().copied(), Some("src/a_clean.rs"));

        // 2. Non-git workspace with > 5,000 files has NO 5,000-file truncation.
        let non_git = tempfile::tempdir().unwrap();
        let ng_root = non_git.path().to_path_buf();
        for i in 0..5050 {
            fs::write(ng_root.join(format!("f_{i:04}.txt")), b"").unwrap();
        }
        let mut ng_engine = MentionSearchEngine::new();
        let ng_gen = ng_engine.begin_popup_walk(ng_root.clone(), String::new());
        ng_engine.submit_query(make_query(1, ng_gen, ng_root, "@f_5049"));
        ng_engine.drain_for_test(Duration::from_secs(5));
        let ng_updates = ng_engine.poll_updates();
        let ng_final = ng_updates
            .iter()
            .rfind(|u| u.phase == MentionSearchPhase::Finished)
            .expect("expected Finished update");
        assert_eq!(
            ng_final.hits.first().map(|h| h.path.as_str()),
            Some("f_5049.txt")
        );
    }

    #[test]
    fn cancelled_walk_and_cancelled_query_do_not_overwrite_newer_cache_entries() {
        use std::sync::atomic::AtomicBool;

        // 1. Walk 1 returns true right as begin_popup_walk starts Walk 2 and populates cache;
        //    Walk 1's subsequent cancel check inside cache.lock() prevents overwriting Walk 2.
        let dir1 = tempfile::tempdir().unwrap();
        let root1 = dir1.path().to_path_buf();
        let t0 = Instant::now();

        let walk_idx = Arc::new(AtomicUsize::new(0));
        let walk_idx_hook = Arc::clone(&walk_idx);
        let w1_arm_now_gate = Arc::new(AtomicBool::new(false));
        let w1_arm_now_gate_enum = Arc::clone(&w1_arm_now_gate);
        let w1_arm_now_gate_clock = Arc::clone(&w1_arm_now_gate);
        let (w1_before_cache_tx, w1_before_cache_rx) = mpsc::channel();
        let (w1_release_tx, w1_release_rx) = mpsc::channel();
        let w1_release_rx = Mutex::new(w1_release_rx);

        let hooks_walk = MentionWorkerHooks {
            enumerate_deep: Arc::new(move |_, _, sink| {
                let idx = walk_idx_hook.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    let ok = sink("stale_walk1.rs".to_string());
                    w1_arm_now_gate_enum.store(true, Ordering::SeqCst);
                    ok
                } else {
                    sink("fresh_walk2.rs".to_string())
                }
            }),
            enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: Arc::new(move || {
                if w1_arm_now_gate_clock.swap(false, Ordering::SeqCst) {
                    let _ = w1_before_cache_tx.send(());
                    let _ = w1_release_rx.lock().unwrap().recv();
                }
                t0
            }),
        };

        let mut engine = MentionSearchEngine::with_hooks(hooks_walk);
        let gen1 = engine.begin_popup_walk(root1.clone(), String::new());
        w1_before_cache_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();

        let gen2 = engine.begin_popup_walk(root1.clone(), String::new());
        engine.wait_for_walk_and_dirty_done_for_test(gen2, Duration::from_secs(2));
        engine.submit_query(make_query(1, gen2, root1.clone(), "@fresh"));
        engine.drain_for_test(Duration::from_secs(2));
        let _ = engine.poll_updates();

        // Unblock Walk 1 right before cache.lock() and verify Walk 2's cache stays intact.
        w1_release_tx.send(()).unwrap();
        engine.wait_for_walk_done_for_test(gen1, Duration::from_secs(2));
        assert!(engine.walk_cancelled_for_test(gen1));

        let scan = engine
            .cached_scan_for_test(&root1, "")
            .expect("walk 2 cache entry must survive");
        assert_eq!(
            scan.deep_files.as_deref(),
            Some(&vec!["fresh_walk2.rs".to_string()])
        );
        assert!(
            engine
                .submit_query(make_query(2, gen2, root1, "@fresh"))
                .is_some(),
            "stale walk 1 must not clear walk 2's ranked_queries"
        );

        // 2. Query 1 returns from enumerate_shallow right as Query 2 supersedes it and populates cache;
        //    Query 1's cancel check inside cache.lock() prevents writing stale shallow/ranked data.
        let dir2 = tempfile::tempdir().unwrap();
        let root2 = dir2.path().to_path_buf();
        fs::create_dir(root2.join("src")).unwrap();

        let shallow_idx = Arc::new(AtomicUsize::new(0));
        let shallow_idx_hook = Arc::clone(&shallow_idx);
        let q1_arm_now_gate = Arc::new(AtomicBool::new(false));
        let q1_arm_now_gate_shallow = Arc::clone(&q1_arm_now_gate);
        let q1_arm_now_gate_clock = Arc::clone(&q1_arm_now_gate);
        let (q1_before_cache_tx, q1_before_cache_rx) = mpsc::channel();
        let (q1_release_tx, q1_release_rx) = mpsc::channel();
        let q1_release_rx = Mutex::new(q1_release_rx);

        let hooks_query = MentionWorkerHooks {
            enumerate_deep: Arc::new(|_, _, _| true),
            enumerate_shallow: Arc::new(move |_, _, _| {
                let idx = shallow_idx_hook.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    q1_arm_now_gate_shallow.store(true, Ordering::SeqCst);
                    Some(vec!["src/stale_item.rs".to_string()])
                } else {
                    Some(vec!["src/fresh_item.rs".to_string()])
                }
            }),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: Arc::new(move || {
                if q1_arm_now_gate_clock.swap(false, Ordering::SeqCst) {
                    let _ = q1_before_cache_tx.send(());
                    let _ = q1_release_rx.lock().unwrap().recv();
                }
                t0
            }),
        };

        let mut engine2 = MentionSearchEngine::with_hooks(hooks_query);
        let g = engine2.begin_popup_walk(root2.clone(), "src".to_string());
        engine2.wait_for_walk_and_dirty_done_for_test(g, Duration::from_secs(2));

        engine2.submit_query(make_query(10, g, root2.clone(), "@src/item"));
        q1_before_cache_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();

        engine2.submit_query(make_query(11, g, root2.clone(), "@src/item"));
        engine2.drain_for_test(Duration::from_secs(2));
        let _ = engine2.poll_updates();

        q1_release_tx.send(()).unwrap();
        engine2.join_queries_for_test();

        let scan2 = engine2
            .cached_scan_for_test(&root2, "src")
            .expect("query 2 shallow cache must survive");
        assert_eq!(
            scan2.shallow_entries.as_deref(),
            Some(&vec!["src/fresh_item.rs".to_string()])
        );
        let preview = engine2
            .submit_query(make_query(12, g, root2, "@src/item"))
            .expect("query 2 ranked_queries must remain intact");
        assert_eq!(preview.len(), 1);
        assert_eq!(preview[0].path, "src/fresh_item.rs");
    }

    #[test]
    fn cache_preview_emits_while_waiting_on_git_dirty_after_walk_done() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let (dirty_started_tx, dirty_started_rx) = mpsc::channel();
        let (dirty_gate_tx, dirty_gate_rx) = mpsc::channel();
        let dirty_gate_rx = Mutex::new(dirty_gate_rx);

        let hooks = MentionWorkerHooks {
            enumerate_deep: Arc::new(|_, _, sink| {
                sink("a_clean.rs".to_string()) && sink("a_dirty.rs".to_string())
            }),
            enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
            git_dirty: Arc::new(move |_| {
                let _ = dirty_started_tx.send(());
                let _ = dirty_gate_rx.lock().unwrap().recv();
                HashSet::from(["a_dirty.rs".to_string()])
            }),
            now: Arc::new(Instant::now),
        };

        let mut engine = MentionSearchEngine::with_hooks(hooks);
        let gen = engine.begin_popup_walk(root.clone(), String::new());
        engine.wait_for_walk_done_for_test(gen, Duration::from_secs(2));
        dirty_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("git_dirty thread must start");

        assert!(engine
            .submit_query(make_query(1, gen, root, "@a_"))
            .is_none());

        let preview = {
            let wait_deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let updates = engine.poll_updates();
                if let Some(found) = updates
                    .into_iter()
                    .find(|u| u.phase == MentionSearchPhase::Searching)
                {
                    break found;
                }
                assert!(
                    Instant::now() < wait_deadline,
                    "expected Searching cache_preview update while git_dirty is blocked"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        assert_eq!(preview.query_id, 1);
        assert!(preview.cache_preview);
        assert!(!preview.timed_out);
        assert_eq!(
            preview
                .hits
                .iter()
                .map(|h| h.path.as_str())
                .collect::<Vec<_>>(),
            vec!["a_clean.rs", "a_dirty.rs"]
        );
        assert!(engine.has_in_flight());

        dirty_gate_tx.send(()).unwrap();
        engine.drain_for_test(Duration::from_secs(2));
        let updates = engine.poll_updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].query_id, 1);
        assert_eq!(updates[0].phase, MentionSearchPhase::Finished);
        assert!(!updates[0].cache_preview);
        assert!(!updates[0].timed_out);
        assert_eq!(
            updates[0]
                .hits
                .iter()
                .map(|h| h.path.as_str())
                .collect::<Vec<_>>(),
            vec!["a_dirty.rs", "a_clean.rs"]
        );
    }

    #[test]
    fn completed_walk_with_slow_git_dirty_does_not_timeout_or_resurrect_cache() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir(root.join("src")).unwrap();

        let t0 = Instant::now();
        let clock = FakeClock::new(t0);
        let walk_idx = Arc::new(AtomicUsize::new(0));
        let walk_idx_hook = Arc::clone(&walk_idx);
        let dirty_idx = Arc::new(AtomicUsize::new(0));
        let dirty_idx_hook = Arc::clone(&dirty_idx);

        let (walk2_started_tx, walk2_started_rx) = mpsc::channel();
        let (walk2_gate_tx, walk2_gate_rx) = mpsc::channel();
        let walk2_gate_rx = Mutex::new(walk2_gate_rx);
        let (dirty2_started_tx, dirty2_started_rx) = mpsc::channel();
        let (dirty2_gate_tx, dirty2_gate_rx) = mpsc::channel();
        let dirty2_gate_rx = Mutex::new(dirty2_gate_rx);

        let hooks = MentionWorkerHooks {
            enumerate_deep: Arc::new(move |_, _, sink| {
                let idx = walk_idx_hook.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    sink("src/deleted_file.rs".to_string()) && sink("src/kept_file.rs".to_string())
                } else {
                    let _ = walk2_started_tx.send(());
                    let _ = walk2_gate_rx.lock().unwrap().recv();
                    sink("src/kept_file.rs".to_string())
                }
            }),
            enumerate_shallow: Arc::new(|_, _, _| Some(vec!["src/kept_file.rs".to_string()])),
            git_dirty: Arc::new(move |_| {
                let idx = dirty_idx_hook.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    HashSet::new()
                } else {
                    let _ = dirty2_started_tx.send(());
                    let _ = dirty2_gate_rx.lock().unwrap().recv();
                    HashSet::from(["src/kept_file.rs".to_string()])
                }
            }),
            now: clock.now_fn(),
        };

        let mut engine = MentionSearchEngine::with_hooks(hooks);
        let gen1 = engine.begin_popup_walk(root.clone(), "src".to_string());
        engine.submit_query(make_query(1, gen1, root.clone(), "@src/deleted"));
        engine.drain_for_test(Duration::from_secs(2));
        let init = engine.poll_updates();
        let init_final = init
            .iter()
            .rfind(|u| u.phase == MentionSearchPhase::Finished)
            .expect("expected Finished update for query 1");
        assert_eq!(
            init_final
                .hits
                .iter()
                .map(|h| h.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/deleted_file.rs"]
        );

        // Reopen within 2s TTL after `src/deleted_file.rs` was removed on disk.
        clock.advance(Duration::from_millis(400));
        let gen2 = engine.begin_popup_walk(root.clone(), "src".to_string());
        walk2_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("walk 2 must start");
        dirty2_started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("dirty 2 must start");

        // Submit query while cached `ranked_queries` still holds `src/deleted_file.rs`,
        // so `preserved_candidates` is populated before walk 2 finishes.
        let preview = engine
            .submit_query(make_query(2, gen2, root.clone(), "@src/deleted"))
            .expect("expected immediate ranked preview before walk 2 finishes");
        assert_eq!(preview.len(), 1);
        assert_eq!(preview[0].path, "src/deleted_file.rs");

        // Walk 2 completes before query 2's 1500ms deadline with 0 matches for `@src/deleted`,
        // while `git_dirty` remains stalled past the deadline.
        clock.advance(Duration::from_millis(200));
        walk2_gate_tx.send(()).unwrap();
        engine.wait_for_walk_done_for_test(gen2, Duration::from_secs(2));

        clock.advance(DEEP_SEARCH_TIMEOUT);
        engine.drain_for_test(Duration::from_secs(2));
        let updates = engine.poll_updates();
        let final_update = updates
            .iter()
            .rfind(|u| u.phase == MentionSearchPhase::Finished)
            .expect("expected Finished update");
        assert_eq!(final_update.query_id, 2);
        assert!(!final_update.timed_out);
        assert!(!final_update.preserved_cache_fallback);
        assert!(final_update.hits.is_empty(), "{final_update:?}");
        assert!(
            engine
                .cached_scan_for_test(&root, "src")
                .is_some_and(|scan| scan.ranked_queries.is_empty()),
            "ranked_queries must stay empty when git_dirty did not finish"
        );

        let _ = dirty2_gate_tx.send(());
    }

    #[test]
    fn begin_popup_walk_cancels_stale_active_query_and_walk_stops_on_empty_dir_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("empty_a/nested")).unwrap();
        fs::create_dir_all(root.join("empty_b/nested")).unwrap();

        let cancel = AtomicBool::new(true);
        assert!(!walk_mention_files_streaming(
            &root,
            &root,
            &cancel,
            &|_| true
        ));

        let (walk1_started_tx, walk1_started_rx) = mpsc::channel();
        let (walk1_gate_tx, walk1_gate_rx) = mpsc::channel();
        let walk1_gate_rx = Mutex::new(walk1_gate_rx);
        let walk_idx = Arc::new(AtomicUsize::new(0));
        let walk_idx_hook = Arc::clone(&walk_idx);

        let hooks = MentionWorkerHooks {
            enumerate_deep: Arc::new(move |_, _, sink| {
                if walk_idx_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                    let _ = walk1_started_tx.send(());
                    let _ = walk1_gate_rx.lock().unwrap().recv();
                    sink("stale_partial.rs".to_string())
                } else {
                    true
                }
            }),
            enumerate_shallow: Arc::new(|_, _, _| Some(Vec::new())),
            git_dirty: Arc::new(|_| HashSet::new()),
            now: Arc::new(Instant::now),
        };

        let mut engine = MentionSearchEngine::with_hooks(hooks);
        let gen1 = engine.begin_popup_walk(root.clone(), String::new());
        walk1_started_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        engine.submit_query(make_query(1, gen1, root.clone(), "@stale"));
        assert!(engine.has_in_flight());

        // Switching scope via `begin_popup_walk` without calling `invalidate_query` first
        // cancels the stale query so cancelled walk 1 never emits partial results.
        let _gen2 = engine.begin_popup_walk(root, "empty_a".to_string());
        assert!(!engine.has_in_flight());
        walk1_gate_tx.send(()).unwrap();
        engine.join_queries_for_test();
        assert!(engine.poll_updates().is_empty());
    }
}
