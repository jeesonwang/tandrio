//! A fixed, prepaid completion allocation shared by two IO owners and waiters.

use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use protocol::ContentReservation;
use tokio::sync::Notify;

use crate::ServerLimits;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StdioCleanupStatus {
    pub pending_directions: usize,
    pub pending_input: bool,
    pub pending_output: bool,
    pub failed_directions: usize,
    pub failed_input: bool,
    pub failed_output: bool,
    pub io_failed: bool,
    pub input_io_failed: bool,
    pub output_io_failed: bool,
    pub soft_deadline_exceeded: bool,
    pub retirement_thread_joined: bool,
    pub retirement_thread_failed: bool,
}

impl StdioCleanupStatus {
    /// Physical retirement, independently of whether the IO operation succeeded.
    pub fn confirmed(self) -> bool {
        self.pending_directions == 0 && self.failed_directions == 0 && self.retirement_thread_joined
    }
}

struct State {
    references: AtomicUsize,
    pending: AtomicUsize,
    failed: AtomicUsize,
    io_failed: AtomicUsize,
    #[cfg(unix)]
    stop_input: AtomicBool,
    soft_exceeded: AtomicBool,
    joined: AtomicBool,
    thread_failed: AtomicBool,
    changed: Notify,
    started: Mutex<Option<Instant>>,
    output_idle: Mutex<OutputIdle>,
    soft: Duration,
    hard: Duration,
    generation: usize,
    credit: ManuallyDrop<ContentReservation>,
}

struct OutputIdle {
    deadline: Option<Instant>,
    limit: Duration,
    timer_in_use: bool,
    progress: Option<crate::sdk_transport::PhysicalProgress>,
}

/// Private counted ownership avoids assuming the standard Arc allocation layout.
/// The prepaid credit covers this State and one output idle timer.
pub(crate) struct Receipt(NonNull<State>);

pub(crate) struct OutputTimerPermit(Receipt);

impl Drop for OutputTimerPermit {
    fn drop(&mut self) {
        let mut idle = self
            .0
            .state()
            .output_idle
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        idle.timer_in_use = false;
        idle.deadline = None;
        idle.progress = None;
    }
}

// SAFETY: State is shared only through atomic/Mutex operations. Every handle
// counts a reference to the same original Box. The unique last drop reconstructs
// it and frees the allocation before releasing its guard. No mutation of the
// reservation occurs while another handle can access State.
unsafe impl Send for Receipt {}
unsafe impl Sync for Receipt {}

impl Receipt {
    pub(crate) fn bytes() -> usize {
        size_of::<State>() + size_of::<tokio::time::Sleep>()
    }

    pub(crate) fn new(credit: ContentReservation, limits: ServerLimits, generation: usize) -> Self {
        debug_assert_eq!(credit.bytes(), Self::bytes());
        Self(NonNull::from(Box::leak(Box::new(State {
            references: AtomicUsize::new(1),
            pending: AtomicUsize::new(3),
            failed: AtomicUsize::new(0),
            io_failed: AtomicUsize::new(0),
            #[cfg(unix)]
            stop_input: AtomicBool::new(false),
            soft_exceeded: AtomicBool::new(false),
            joined: AtomicBool::new(false),
            thread_failed: AtomicBool::new(false),
            changed: Notify::new(),
            started: Mutex::new(None),
            output_idle: Mutex::new(OutputIdle {
                deadline: None,
                limit: Duration::ZERO,
                timer_in_use: false,
                progress: None,
            }),
            soft: limits.cleanup_soft.min(limits.cleanup_hard),
            hard: limits.cleanup_hard,
            generation,
            credit: ManuallyDrop::new(credit),
        }))))
    }

    fn state(&self) -> &State {
        // SAFETY: this counted handle keeps the original allocation live.
        unsafe { self.0.as_ref() }
    }

    pub(crate) fn generation(&self) -> usize {
        self.state().generation
    }

    #[cfg(unix)]
    pub(crate) fn request_input_stop(&self) {
        self.state().stop_input.store(true, Ordering::Release);
    }

    #[cfg(unix)]
    pub(super) fn input_stop_requested(&self) -> bool {
        self.state().stop_input.load(Ordering::Acquire)
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    pub(crate) fn reserve_output_timer(
        &self,
        progress: crate::sdk_transport::PhysicalProgress,
    ) -> Option<OutputTimerPermit> {
        let mut idle = self
            .state()
            .output_idle
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if idle.timer_in_use {
            return None;
        }
        idle.timer_in_use = true;
        idle.progress = Some(progress);
        Some(OutputTimerPermit(self.clone()))
    }

    /// Arm once per pending write/flush. Physical writes extend this deadline
    /// only while it has not already expired.
    pub(crate) fn output_idle_deadline(&self, limit: Duration) -> Instant {
        let mut idle = self
            .state()
            .output_idle
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if idle.deadline.is_none() {
            idle.limit = limit;
            idle.deadline = Some(Instant::now() + limit);
        }
        idle.deadline.expect("output idle deadline")
    }

    pub(crate) fn note_output_progress(&self) {
        let progress = {
            let mut idle = self
                .state()
                .output_idle
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let now = Instant::now();
            if idle.deadline.is_some_and(|deadline| now > deadline) {
                None
            } else {
                if idle.deadline.is_some() {
                    idle.deadline = Some(now + idle.limit);
                }
                idle.progress.clone()
            }
        };
        if let Some(progress) = progress {
            progress.report();
        }
    }

    pub(crate) fn clear_output_idle(&self) {
        self.state()
            .output_idle
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .deadline = None;
    }

    pub(crate) fn status(&self) -> StdioCleanupStatus {
        let state = self.state();
        let pending = state.pending.load(Ordering::Acquire);
        let failed = state.failed.load(Ordering::Acquire);
        let io_failed = state.io_failed.load(Ordering::Acquire);
        StdioCleanupStatus {
            pending_directions: pending.count_ones() as usize,
            pending_input: pending & 1 != 0,
            pending_output: pending & 2 != 0,
            failed_directions: failed.count_ones() as usize,
            failed_input: failed & 1 != 0,
            failed_output: failed & 2 != 0,
            io_failed: io_failed != 0,
            input_io_failed: io_failed & 1 != 0,
            output_io_failed: io_failed & 2 != 0,
            soft_deadline_exceeded: state.soft_exceeded.load(Ordering::Acquire),
            retirement_thread_joined: state.joined.load(Ordering::Acquire),
            retirement_thread_failed: state.thread_failed.load(Ordering::Acquire),
        }
    }

    pub(crate) fn recorded_deadline(&self) -> Option<Instant> {
        self.state()
            .started
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map(|start| start + self.state().hard)
    }

    pub(crate) fn deadline(&self) -> Instant {
        let state = self.state();
        let start = *state
            .started
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_or_insert_with(Instant::now);
        start + state.hard
    }

    fn wake(&self) {
        // An external waker panic cannot unwind through a real IO owner Drop.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.state().changed.notify_waiters();
        }));
    }

    pub(crate) fn complete(&self, direction: usize, io_failed: bool) {
        if io_failed {
            self.state()
                .io_failed
                .fetch_or(direction, Ordering::Release);
        }
        self.state().failed.fetch_and(!direction, Ordering::Release);
        self.state()
            .pending
            .fetch_and(!direction, Ordering::Release);
        self.wake();
    }

    pub(crate) fn failed(&self, direction: usize) {
        self.state().failed.fetch_or(direction, Ordering::Release);
        self.wake();
    }

    pub(crate) fn retry(&self, direction: usize) {
        self.state().failed.fetch_and(!direction, Ordering::Release);
    }
    pub(crate) fn thread_failed(&self) {
        self.state().thread_failed.store(true, Ordering::Release);
    }

    pub(crate) fn joined(&self) {
        self.state().joined.store(true, Ordering::Release);
    }

    pub(crate) async fn wait(&self) -> bool {
        let hard = self.deadline();
        let soft = hard - self.state().hard + self.state().soft;
        loop {
            let changed = self.state().changed.notified();
            tokio::pin!(changed);
            // Registration is inline in this actual waiting future; Notify has
            // no separate per-waiter allocation or unbounded Vec/queue buffer.
            changed.as_mut().enable();
            let status = self.status();
            if status.failed_directions > 0 {
                return false;
            }
            if status.pending_directions == 0 {
                return true;
            }
            let now = Instant::now();
            if now >= hard {
                return false;
            }
            if now >= soft {
                self.state().soft_exceeded.store(true, Ordering::Release);
            }
            let wake_at = if now < soft { soft } else { hard };
            tokio::select! {
                _ = &mut changed => {},
                _ = tokio::time::sleep_until(wake_at.into()) => {},
            }
        }
    }
}

impl Clone for Receipt {
    fn clone(&self) -> Self {
        let old = self.state().references.fetch_add(1, Ordering::Relaxed);
        if old > isize::MAX as usize {
            std::process::abort();
        }
        Self(self.0)
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        if self.state().references.fetch_sub(1, Ordering::Release) != 1 {
            return;
        }
        fence(Ordering::Acquire);
        // SAFETY: no counted handle remains. Move the guard out, free the exact
        // original Box, then refund. AtomicWaker/Mutex contain no borrowed IO.
        unsafe {
            let mut state = Box::from_raw(self.0.as_ptr());
            let credit = ManuallyDrop::take(&mut state.credit);
            drop(state);
            drop(credit);
        }
    }
}
