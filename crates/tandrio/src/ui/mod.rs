mod input_event;
mod overlay;
mod session_view;
mod snapshots;

/// Terminals without key release events report held shortcuts as repeated presses.
pub(crate) const LEGACY_KEY_IDLE_UNLOCK: std::time::Duration =
    std::time::Duration::from_millis(750);

pub(crate) use input_event::{image_chip_text, image_display_high_water, image_display_number};
pub use input_event::{
    ComposerDraft, InputEvent, PermissionAction, QuestionAction, QueueEditThen, Submission,
};
pub use overlay::*;
pub use session_view::{
    HistoryNotice, PermissionCardSnapshot, QuestionCardSnapshot, RailTaskLoadState,
    RailTaskSnapshot, SessionView,
};
pub use snapshots::*;
