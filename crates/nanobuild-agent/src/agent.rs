use std::sync::Arc;

use nanobuild_tools::ToolBridge;

use crate::config::AgentDefinition;

pub struct Agent {
    pub definition: AgentDefinition,
    pub system_prompt: String,
    pub tools: Arc<ToolBridge>,
}
