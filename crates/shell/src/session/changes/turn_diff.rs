use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tools::{
    text_line_delta, ChangesAvailability, FileChangeSnapshot, ToolContext, TurnDiffSnapshot,
};

use super::{apply_diff, record, Inner, RawSnap};

pub(super) type ObservedChange = (String, RawSnap, RawSnap);

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct TurnDiffReport {
    pub(super) generation: u64,
    pub(super) revision: u64,
    pub(super) turn_id: String,
    pub(super) files: Vec<FileChangeSnapshot>,
    complete: bool,
}

impl TurnDiffReport {
    fn snapshot(&self, parent_session_id: &str, revision: u64) -> TurnDiffSnapshot {
        TurnDiffSnapshot {
            parent_session_id: parent_session_id.to_owned(),
            turn_id: Some(self.turn_id.clone()),
            revision,
            availability: if self.complete {
                ChangesAvailability::Ready
            } else {
                ChangesAvailability::Unavailable
            },
            files: self.files.clone(),
        }
    }

    fn storage_cost(&self) -> usize {
        // Count a conservative upper bound for names escaped in the JSON sidecar.
        self.files.iter().fold(
            128usize.saturating_add(self.turn_id.len().saturating_mul(6)),
            |size, file| {
                size.saturating_add(128usize.saturating_add(file.path.len().saturating_mul(6)))
            },
        )
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct TurnDiffHistory {
    cleared_through: u64,
    reports: BTreeMap<u64, TurnDiffReport>,
}

impl TurnDiffHistory {
    const BYTE_BUDGET: usize = 4 * 1024 * 1024;

    pub(super) fn is_empty(&self) -> bool {
        self.cleared_through == 0 && self.reports.is_empty()
    }

    pub(super) fn validates_paths(&self) -> bool {
        self.reports.iter().all(|(&generation, report)| {
            generation == report.generation
                && generation > self.cleared_through
                && report.files.iter().all(|file| super::valid_rel(&file.path))
        })
    }

    fn generation(&self) -> u64 {
        self.reports
            .last_key_value()
            .map_or(self.cleared_through, |(&generation, _)| generation)
    }

    fn latest(&self) -> Option<&TurnDiffReport> {
        self.reports.last_key_value().map(|(_, report)| report)
    }

    pub(super) fn supersedes(&self, generation: u64, revision: u64) -> bool {
        generation <= self.cleared_through
            || self
                .reports
                .get(&generation)
                .is_some_and(|report| report.revision > revision)
    }

    pub(super) fn insert(&mut self, report: TurnDiffReport) -> bool {
        let generation = report.generation;
        if self.supersedes(generation, report.revision)
            || self
                .reports
                .get(&generation)
                .is_some_and(|old| old.revision == report.revision)
        {
            return false;
        }
        self.reports.insert(generation, report);
        let mut remaining = Self::BYTE_BUDGET;
        let mut earliest = self.generation();
        for (generation, report) in self.reports.iter().rev() {
            let Some(budget) = remaining.checked_sub(report.storage_cost()) else {
                break;
            };
            remaining = budget;
            earliest = *generation;
        }
        self.reports.retain(|generation, _| *generation >= earliest);
        self.reports.contains_key(&generation)
    }

    pub(super) fn clear(&mut self, generation: u64) -> bool {
        if generation <= self.cleared_through {
            return false;
        }
        self.cleared_through = generation;
        self.reports.retain(|key, _| *key > generation);
        true
    }

    #[cfg(test)]
    pub(super) fn report(&self, generation: u64) -> Option<&TurnDiffReport> {
        self.reports.get(&generation)
    }
}

/// A write owns its original turn until confirmation, even after the parent advances.
pub(super) struct TurnDiff {
    generation: u64,
    turn_id: String,
    inner: Mutex<Inner>,
    complete: std::sync::atomic::AtomicBool,
}

impl TurnDiff {
    pub(super) fn apply(&self, changes: Vec<ObservedChange>, complete: bool) -> TurnDiffReport {
        let mut inner = lock(&self.inner);
        if !complete {
            self.complete
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        for (path, before, after) in changes {
            if let Some(job) = record(&mut inner, &path, &before, &after) {
                let (added, removed) = text_line_delta(&job.before, &job.after);
                apply_diff(&mut inner, &job.path, job.version, added, removed);
            }
        }
        inner.revision = inner.revision.saturating_add(1);
        TurnDiffReport {
            generation: self.generation,
            revision: inner.revision,
            turn_id: self.turn_id.clone(),
            files: inner.view("").files,
            complete: self.complete.load(std::sync::atomic::Ordering::Relaxed),
        }
    }
}

pub(super) struct TurnDiffTracker {
    state: Arc<Mutex<State>>,
}

struct State {
    active: Option<TrackedTurn>,
    generation: u64,
    snapshots: watch::Sender<TurnDiffSnapshot>,
}

struct TrackedTurn {
    turn: Arc<TurnDiff>,
    open: bool,
    published_revision: u64,
}

pub(in crate::session) struct TurnDiffGuard {
    generation: u64,
    target: Weak<Mutex<State>>,
}

impl TurnDiffTracker {
    pub(super) fn new(parent_session_id: &str, history: &TurnDiffHistory) -> Self {
        let generation = history.generation();
        let snapshot = history.latest().map_or_else(
            || empty_snapshot(parent_session_id),
            |report| report.snapshot(parent_session_id, 0),
        );
        let (snapshots, _) = watch::channel(snapshot);
        Self {
            state: Arc::new(Mutex::new(State {
                active: None,
                generation,
                snapshots,
            })),
        }
    }

    pub(super) fn start(&self, turn_id: &str) -> (TurnDiffGuard, TurnDiffReport) {
        let mut state = lock(&self.state);
        state.generation = state.generation.saturating_add(1);
        let generation = state.generation;
        let turn = Arc::new(TurnDiff {
            generation,
            turn_id: turn_id.to_owned(),
            inner: Mutex::new(Inner::default()),
            complete: std::sync::atomic::AtomicBool::new(true),
        });
        let report = TurnDiffReport {
            generation,
            revision: 0,
            turn_id: turn_id.to_owned(),
            files: Vec::new(),
            complete: true,
        };
        state.active = Some(TrackedTurn {
            turn,
            open: true,
            published_revision: 0,
        });
        state.snapshots.send_modify(|snapshot| {
            *snapshot = report.snapshot(
                &snapshot.parent_session_id,
                snapshot.revision.saturating_add(1),
            );
        });
        (
            TurnDiffGuard {
                generation,
                target: Arc::downgrade(&self.state),
            },
            report,
        )
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<TurnDiffSnapshot> {
        lock(&self.state).snapshots.subscribe()
    }

    pub(super) fn clear(&self) -> Option<u64> {
        let mut state = lock(&self.state);
        state.snapshots.borrow().turn_id.as_ref()?;
        state.active = None;
        state.snapshots.send_modify(|snapshot| {
            let revision = snapshot.revision.saturating_add(1);
            *snapshot = empty_snapshot(&snapshot.parent_session_id);
            snapshot.revision = revision;
        });
        Some(state.generation)
    }

    pub(super) fn capture(&self, ctx: &ToolContext) -> Option<Arc<TurnDiff>> {
        let call = ctx.change_call.as_ref()?;
        let state = lock(&self.state);
        let active = state.active.as_ref().filter(|turn| turn.open)?;
        let snapshot = state.snapshots.borrow();
        // Child tools have their own IDs and join the parent turn open at admission.
        (call.executor_session_id != snapshot.parent_session_id || ctx.turn_id == snapshot.turn_id)
            .then(|| Arc::clone(&active.turn))
    }

    pub(super) fn publish(&self, report: &TurnDiffReport) {
        let mut state = lock(&self.state);
        let Some(active) = state.active.as_mut() else {
            return;
        };
        if active.turn.generation != report.generation
            || active.published_revision >= report.revision
        {
            return;
        }
        active.published_revision = report.revision;
        state.snapshots.send_modify(|snapshot| {
            *snapshot = report.snapshot(
                &snapshot.parent_session_id,
                snapshot.revision.saturating_add(1),
            );
        });
    }
}

impl Drop for TurnDiffGuard {
    fn drop(&mut self) {
        if let Some(target) = self.target.upgrade() {
            let mut state = lock(&target);
            if let Some(active) = state
                .active
                .as_mut()
                .filter(|turn| turn.turn.generation == self.generation)
            {
                active.open = false;
            }
        }
    }
}

fn empty_snapshot(parent_session_id: &str) -> TurnDiffSnapshot {
    TurnDiffSnapshot {
        parent_session_id: parent_session_id.to_owned(),
        turn_id: None,
        revision: 0,
        availability: ChangesAvailability::Ready,
        files: Vec::new(),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
