//! Trusted facts for a normal child finish. Never infer purpose from shell text.
use tools::TaskPhase;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FinishAction {
    Block,
    Handoff,
    Complete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Result,
    RetainedService,
}

#[derive(Clone, Copy)]
pub(crate) struct FinishFacts {
    pub normal: bool,
    pub purpose: Purpose,
    pub verified: bool,
    pub phase: TaskPhase,
    pub receiver_ready: bool,
}

pub(crate) fn finish_action(input: &FinishFacts) -> FinishAction {
    if !input.normal {
        return FinishAction::Block;
    }
    match input.phase {
        TaskPhase::Terminal if input.verified => FinishAction::Complete,
        TaskPhase::Running if input.purpose == Purpose::RetainedService && input.receiver_ready => {
            FinishAction::Handoff
        }
        _ => FinishAction::Block,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bg_p1_finish_matrix() {
        use FinishAction::*;
        use TaskPhase::*;
        let service = FinishFacts {
            normal: true,
            purpose: Purpose::RetainedService,
            verified: false,
            phase: Running,
            receiver_ready: true,
        };
        let test = FinishFacts {
            purpose: Purpose::Result,
            ..service
        };
        for (label, facts, expected) in [
            ("unverified test named server", test, Block),
            (
                "verified exit 7",
                FinishFacts {
                    phase: Terminal,
                    verified: true,
                    ..test
                },
                Complete,
            ),
            ("authorized live service", service, Handoff),
            (
                "interrupted",
                FinishFacts {
                    normal: false,
                    ..service
                },
                Block,
            ),
            (
                "unconfirmed exit",
                FinishFacts {
                    phase: Terminal,
                    ..service
                },
                Block,
            ),
            (
                "draining",
                FinishFacts {
                    phase: Draining,
                    ..service
                },
                Block,
            ),
            (
                "not started",
                FinishFacts {
                    phase: Starting,
                    ..service
                },
                Block,
            ),
            (
                "verified service exit",
                FinishFacts {
                    phase: Terminal,
                    verified: true,
                    ..service
                },
                Complete,
            ),
        ] {
            assert_eq!(finish_action(&facts), expected, "{label}");
        }
        for label in ["parent absent", "receiver denied", "disposable workspace"] {
            assert_eq!(
                finish_action(&FinishFacts {
                    receiver_ready: false,
                    ..service
                }),
                Block,
                "{label}"
            );
        }
    }
}
