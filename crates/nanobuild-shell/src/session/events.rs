use super::TurnOutcome;

#[derive(Clone, Debug)]
pub enum SessionEvent {
    TextDelta { text: String },
    ReasoningDelta { text: String },
    ToolStarted { name: String, summary: String },
    ToolFinished { name: String, ok: bool },
    Error { message: String },
    TurnEnded { outcome: TurnOutcome },
}

#[derive(Debug)]
pub enum SubscribeError {
    AlreadySubscribed,
}
