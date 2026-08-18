use std::collections::HashMap;
use std::sync::Arc;

use nanobuild_types::ToolSpec;

use crate::dispatch::{ErasedTool, ToolAdapter};
use crate::tool::{Tool, ToolContext, ToolRunResult};

/// Placeholder until Task 10 adds pgid / kill. Do not introduce `BashHandle`.
#[derive(Default)]
pub struct BashRegistry;

impl BashRegistry {
    pub fn new() -> Self {
        Self
    }
}

pub struct ToolBridge {
    tools: HashMap<String, Arc<dyn ErasedTool>>,
    bash: Option<Arc<BashRegistry>>,
}

impl ToolBridge {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
            bash: None,
        }
    }

    pub fn register<T: Tool>(&mut self, tool: T) {
        let adapter = ToolAdapter(tool);
        self.tools
            .insert(adapter.id().to_string(), Arc::new(adapter));
    }

    pub fn tool_definitions(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|tool| tool.definition()).collect()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub async fn call(
        &self,
        ctx: ToolContext,
        name: &str,
        args_json: serde_json::Value,
        _call_id: &str,
    ) -> ToolRunResult {
        match self.tools.get(name) {
            Some(tool) => tool.call(ctx, args_json).await,
            None => ToolRunResult {
                ok: false,
                prompt_text: format!("unknown tool: {name}"),
                summary: format!("unknown tool: {name}"),
            },
        }
    }

    pub fn kill_foreground_bash(&self) {
        let Some(_bash) = &self.bash else {
            return;
        };
    }
}

impl Default for ToolBridge {
    fn default() -> Self {
        Self::new()
    }
}
