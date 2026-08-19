use tokio::sync::oneshot;

pub enum SessionCommand {
    Prompt {
        prompt_id: String,
        text: String,
        respond_to: oneshot::Sender<TurnOutcome>,
    },
    Cancel {
        respond_to: oneshot::Sender<()>,
    },
    Compact {
        respond_to: oneshot::Sender<Result<bool, String>>,
    },
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed { final_text: String },
    Cancelled,
    Empty,
    Error { message: String },
    StationarityEnded,
    MaxTurnsReached { limit: u32 },
}
