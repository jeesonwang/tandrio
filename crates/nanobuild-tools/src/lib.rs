mod bridge;
mod dispatch;
pub mod implementations;
mod paths;
mod permission;
mod preview;
mod serde_lenient;
mod tool;

pub use bridge::{BashRegistry, ToolBridge};
pub use dispatch::{ErasedTool, ToolAdapter};
pub use paths::resolve_path;
pub use permission::{
    is_auto_allow, AtomicPermission, PermissionDecision, PermissionHandle, AUTO_ALLOW_TOOLS,
};
pub use preview::preview_summary;
pub use tool::{Tool, ToolContext, ToolRunResult};
