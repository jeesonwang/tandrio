use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

pub const SUPPRESS_NONE: u8 = 0;
pub const SUPPRESS_TURN: u8 = 1;
pub const SUPPRESS_STICKY: u8 = 2;

pub const MAX_SUCCESSFUL_COMPACTS_PER_PROMPT: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactTrigger {
    Auto,
    Hard,
}

pub struct CompactPolicy {
    suppressed: AtomicU8,
    active_request_id: Arc<Mutex<Option<String>>>,
}

impl CompactPolicy {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            suppressed: AtomicU8::new(SUPPRESS_NONE),
            active_request_id: Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) fn active_request_id(&self) -> Arc<Mutex<Option<String>>> {
        self.active_request_id.clone()
    }

    /// Clear TURN suppress for a new user prompt; Sticky is unchanged.
    pub fn begin_prompt(&self) {
        let _ = self.suppressed.compare_exchange(
            SUPPRESS_TURN,
            SUPPRESS_NONE,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    pub fn load(&self) -> u8 {
        self.suppressed.load(Ordering::Relaxed)
    }

    pub fn suppress_turn(&self) {
        let _ = self.suppressed.compare_exchange(
            SUPPRESS_NONE,
            SUPPRESS_TURN,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    pub fn suppress_sticky(&self) {
        self.suppressed.store(SUPPRESS_STICKY, Ordering::Relaxed);
    }

    pub fn clear_sticky(&self) {
        self.suppressed.store(SUPPRESS_NONE, Ordering::Relaxed);
    }
}

pub struct CompactTurnState {
    pub successful: u8,
    pub last_before: u64,
    pub last_after: u64,
}

impl CompactTurnState {
    pub fn allow(&self, trigger: CompactTrigger, suppressed: u8, current_estimate: u64) -> bool {
        if suppressed == SUPPRESS_STICKY {
            return false;
        }
        if trigger == CompactTrigger::Auto && suppressed == SUPPRESS_TURN {
            return false;
        }
        if self.successful >= MAX_SUCCESSFUL_COMPACTS_PER_PROMPT {
            return false;
        }
        if self.successful >= 1 && !self.made_progress() {
            return false;
        }
        if self.successful >= 1 && current_estimate <= self.last_after {
            return false;
        }
        true
    }

    pub fn record_success(&mut self, before: u64, after: u64) {
        self.successful = self.successful.saturating_add(1);
        self.last_before = before;
        self.last_after = after;
    }

    pub fn made_progress(&self) -> bool {
        self.last_after < self.last_before
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CompactPolicy, CompactTrigger, CompactTurnState, MAX_SUCCESSFUL_COMPACTS_PER_PROMPT,
        SUPPRESS_NONE, SUPPRESS_STICKY, SUPPRESS_TURN,
    };

    #[test]
    fn compact_turn_state_allow_table() {
        let fresh = CompactTurnState {
            successful: 0,
            last_before: 0,
            last_after: 0,
        };
        assert!(fresh.allow(CompactTrigger::Auto, SUPPRESS_NONE, 0));
        assert!(!fresh.allow(CompactTrigger::Auto, SUPPRESS_TURN, 0));
        assert!(fresh.allow(CompactTrigger::Hard, SUPPRESS_TURN, 0));
        assert!(!fresh.allow(CompactTrigger::Auto, SUPPRESS_STICKY, 0));
        assert!(!fresh.allow(CompactTrigger::Hard, SUPPRESS_STICKY, 0));

        let at_cap = CompactTurnState {
            successful: MAX_SUCCESSFUL_COMPACTS_PER_PROMPT,
            last_before: 100,
            last_after: 50,
        };
        assert!(!at_cap.allow(CompactTrigger::Auto, SUPPRESS_NONE, 200));
        assert!(!at_cap.allow(CompactTrigger::Hard, SUPPRESS_NONE, 200));

        let no_progress = CompactTurnState {
            successful: 1,
            last_before: 100,
            last_after: 100,
        };
        assert!(!no_progress.allow(CompactTrigger::Auto, SUPPRESS_NONE, 200));
        assert!(!no_progress.allow(CompactTrigger::Hard, SUPPRESS_NONE, 200));

        let progressed = CompactTurnState {
            successful: 1,
            last_before: 100,
            last_after: 50,
        };
        assert!(progressed.allow(CompactTrigger::Auto, SUPPRESS_NONE, 200));
        assert!(progressed.allow(CompactTrigger::Hard, SUPPRESS_NONE, 200));
        assert!(!progressed.allow(CompactTrigger::Auto, SUPPRESS_NONE, 50));
        assert!(!progressed.allow(CompactTrigger::Hard, SUPPRESS_NONE, 50));
        assert!(!progressed.allow(CompactTrigger::Hard, SUPPRESS_NONE, 40));
    }

    #[test]
    fn begin_prompt_clears_turn_keeps_sticky() {
        let policy = CompactPolicy::new();
        assert_eq!(policy.load(), SUPPRESS_NONE);

        policy.suppress_turn();
        assert_eq!(policy.load(), SUPPRESS_TURN);
        policy.begin_prompt();
        assert_eq!(policy.load(), SUPPRESS_NONE);

        policy.suppress_sticky();
        assert_eq!(policy.load(), SUPPRESS_STICKY);
        policy.begin_prompt();
        assert_eq!(policy.load(), SUPPRESS_STICKY);

        policy.clear_sticky();
        assert_eq!(policy.load(), SUPPRESS_NONE);
    }

    #[test]
    fn record_success_tracks_progress() {
        let mut state = CompactTurnState {
            successful: 0,
            last_before: 0,
            last_after: 0,
        };
        assert!(!state.made_progress());
        state.record_success(200, 80);
        assert_eq!(state.successful, 1);
        assert_eq!(state.last_before, 200);
        assert_eq!(state.last_after, 80);
        assert!(state.made_progress());
        state.record_success(80, 80);
        assert_eq!(state.successful, 2);
        assert!(!state.made_progress());
    }
}
