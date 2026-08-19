use super::TurnOutcome;

#[derive(Clone, Debug)]
pub enum SessionEvent {
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    ToolStarted {
        name: String,
        summary: String,
    },
    ToolFinished {
        name: String,
        ok: bool,
    },
    Error {
        message: String,
    },
    PromptQueued {
        prompt_id: String,
        preview: String,
    },
    PromptQueueState {
        running_prompt_id: Option<String>,
        queued_count: usize,
    },
    TurnEnded {
        prompt_id: String,
        outcome: TurnOutcome,
    },
}

#[derive(Debug)]
pub enum SubscribeError {
    AlreadySubscribed,
}
