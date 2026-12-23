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

struct CompactSuppressState {
    mode: u8,
    sticky_window: Option<u64>,
}

pub struct CompactPolicy {
    state: Mutex<CompactSuppressState>,
    active_request_id: Arc<Mutex<Option<String>>>,
}

impl CompactPolicy {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(CompactSuppressState {
                mode: SUPPRESS_NONE,
                sticky_window: None,
            }),
            active_request_id: Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) fn active_request_id(&self) -> Arc<Mutex<Option<String>>> {
        self.active_request_id.clone()
    }

    /// Clear TURN suppress for a new user prompt; Sticky is unchanged.
    pub fn begin_prompt(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.mode == SUPPRESS_TURN {
            state.mode = SUPPRESS_NONE;
        }
    }

    pub fn load(&self) -> u8 {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).mode
    }

    pub(crate) fn load_for(&self, current_window: Option<u64>) -> u8 {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        invalidate_stale_sticky(&mut state, current_window);
        state.mode
    }

    pub(crate) fn sync_window(&self, current_window: Option<u64>) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        invalidate_stale_sticky(&mut state, current_window);
    }

    pub fn suppress_turn(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.mode == SUPPRESS_NONE {
            state.mode = SUPPRESS_TURN;
        }
    }

    pub fn suppress_sticky(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.mode = SUPPRESS_STICKY;
        state.sticky_window = None;
    }

    pub(crate) fn suppress_sticky_for(&self, window: Option<u64>) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        invalidate_stale_sticky(&mut state, window);
        match window {
            Some(w) if w > 0 => {
                state.mode = SUPPRESS_STICKY;
                state.sticky_window = Some(w);
            }
            _ => {
                if state.mode == SUPPRESS_NONE {
                    state.mode = SUPPRESS_TURN;
                }
            }
        }
    }

    pub fn clear_sticky(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.mode = SUPPRESS_NONE;
        state.sticky_window = None;
    }
}

fn invalidate_stale_sticky(state: &mut CompactSuppressState, current_window: Option<u64>) {
    if state.mode == SUPPRESS_STICKY
        && state
            .sticky_window
            .is_some_and(|w| Some(w) != current_window)
    {
        state.mode = SUPPRESS_NONE;
        state.sticky_window = None;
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
    fn sticky_is_gated_on_known_window_and_invalidates_on_expiry() {
        let policy = CompactPolicy::new();

        // Unknown window only suppresses the current turn.
        policy.suppress_sticky_for(None);
        assert_eq!(policy.load_for(None), SUPPRESS_TURN);
        policy.begin_prompt();
        assert_eq!(policy.load_for(None), SUPPRESS_NONE);

        // Known window scopes sticky to that window.
        policy.suppress_sticky_for(Some(3_600));
        assert_eq!(policy.load_for(Some(3_600)), SUPPRESS_STICKY);
        policy.begin_prompt();
        assert_eq!(policy.load_for(Some(3_600)), SUPPRESS_STICKY);

        // Changing or expiring the window invalidates sticky, even if the same value returns later.
        policy.sync_window(None);
        assert_eq!(policy.load_for(Some(3_600)), SUPPRESS_NONE);

        policy.suppress_sticky_for(Some(3_600));
        assert_eq!(policy.load_for(Some(7_200)), SUPPRESS_NONE);

        // Unknown failure after an expired known sticky clears the stale sticky and only suppresses the turn.
        policy.suppress_sticky_for(Some(3_600));
        policy.suppress_sticky_for(None);
        assert_eq!(policy.load_for(None), SUPPRESS_TURN);
        policy.begin_prompt();
        assert_eq!(policy.load_for(Some(3_600)), SUPPRESS_NONE);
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
