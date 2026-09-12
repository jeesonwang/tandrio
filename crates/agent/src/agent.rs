use std::sync::Arc;

use tools::ToolBridge;

use crate::config::AgentDefinition;

pub struct Agent {
    pub definition: AgentDefinition,
    pub system_prompt: String,
    pub environment_context: String,
    pub tools: Arc<ToolBridge>,
}
