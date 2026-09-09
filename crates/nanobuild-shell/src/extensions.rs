use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use nanobuild_mcp::{McpRuntime, McpServerConfig};

#[derive(Clone, Default)]
pub struct ExtensionRuntime {
    pub mcp: Option<Arc<McpRuntime>>,
}

impl ExtensionRuntime {
    pub fn new(configs: BTreeMap<String, McpServerConfig>, cwd: PathBuf) -> Self {
        if configs.values().any(|config| config.enabled) {
            Self {
                mcp: Some(Arc::new(McpRuntime::new(configs, cwd))),
            }
        } else {
            Self { mcp: None }
        }
    }
}
