pub mod client_content;
pub mod conversation;
pub mod display;
pub mod error;
pub mod image;
pub mod thinking;
pub mod types;
pub mod workspace;

pub use client_content::*;
pub use conversation::*;
pub use display::*;
pub use error::*;
pub use image::*;
pub use thinking::*;
pub use types::*;
pub use workspace::{ExecutionOwner, WorkspaceError, WorkspaceIdentity};

impl PartialOrd for ThinkingLevel {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ThinkingLevel {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        thinking_level_index(*self).cmp(&thinking_level_index(*other))
    }
}

fn thinking_level_index(level: ThinkingLevel) -> usize {
    ThinkingLevel::ORDER
        .iter()
        .position(|candidate| *candidate == level)
        .unwrap_or(0)
}
