use std::path::PathBuf;
use std::sync::Arc;

use nanobuild_tools::ToolBridge;

use crate::agent::Agent;
use crate::config::AgentDefinition;
use crate::prompt::render_system_prompt;

pub struct AgentBuilder {
    cwd: PathBuf,
    definition: AgentDefinition,
    tools: Option<Arc<ToolBridge>>,
}

impl AgentBuilder {
    pub fn new(cwd: PathBuf, definition: AgentDefinition) -> Self {
        Self {
            cwd,
            definition,
            tools: None,
        }
    }

    pub fn tools(mut self, tools: Arc<ToolBridge>) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn build(self) -> Agent {
        let tools = self
            .tools
            .unwrap_or_else(|| Arc::new(ToolBridge::mvp()));
        let now = chrono::Local::now().date_naive();
        let system_prompt = render_system_prompt(&self.cwd, &self.definition, now);
        Agent {
            definition: self.definition,
            system_prompt,
            tools,
        }
    }
}
