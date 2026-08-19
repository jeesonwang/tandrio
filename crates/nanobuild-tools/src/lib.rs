mod bridge;
mod dispatch;
pub mod implementations;
mod paths;
mod permission;
mod preview;
mod serde_lenient;
mod shell_state;
mod tasks;
mod tool;

pub use bridge::{BashRegistry, ToolBridge};
pub use dispatch::{ErasedTool, ToolAdapter};
pub use paths::resolve_path;
pub use permission::{
    grant_for, is_auto_allow, is_edit_tool, AtomicPermission, PermissionDecision, PermissionGrant,
    PermissionHandle, AUTO_ALLOW_TOOLS,
};
pub use preview::preview_summary;
pub use shell_state::{private_state_file, ShellState};
pub use tasks::{BackgroundTask, TaskRegistry, TaskSnapshot, TaskStatus};
pub use tool::{Tool, ToolContext, ToolOutputDelta, ToolRunResult};
