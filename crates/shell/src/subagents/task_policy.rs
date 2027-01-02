//! Decide one item at a time from trusted runtime facts.
use tools::TaskPhase;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinishAction {
    Keep,
    Diagnose,
    Handoff,
    Cleanup,
}

pub(crate) fn finish_action(
    phase: TaskPhase,
    first_stall: bool,
    receiver_ready: bool,
    fallback: bool,
) -> FinishAction {
    use FinishAction::*;
    match (phase, first_stall, receiver_ready, fallback) {
        (TaskPhase::Running, true, _, false) => Diagnose,
        (TaskPhase::Running, _, true, _) => Handoff,
        (TaskPhase::Running, _, false, true) => Cleanup,
        _ => Keep,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bg_p1_finish_matrix() {
        use FinishAction::*;
        use TaskPhase::*;
        for phase in [Starting, Draining, Terminal] {
            for fallback in [false, true] {
                assert_eq!(finish_action(phase, false, true, fallback), Keep);
            }
        }
        assert_eq!(finish_action(Running, true, true, false), Diagnose);
        assert_eq!(finish_action(Running, false, true, false), Handoff);
        assert_eq!(finish_action(Running, false, false, false), Keep);
        assert_eq!(finish_action(Running, true, true, true), Handoff);
        assert_eq!(finish_action(Running, false, false, true), Cleanup);
    }
}
