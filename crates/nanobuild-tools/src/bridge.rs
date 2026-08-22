use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nanobuild_types::ToolSpec;

use crate::dispatch::{ErasedTool, ToolAdapter};
use crate::shell_state::ShellState;
use crate::tasks::TaskRegistry;
use crate::tool::{Tool, ToolContext, ToolRunResult};

#[derive(Clone, Default)]
pub struct BashRegistry {
    pgid: Arc<Mutex<Option<i32>>>,
}

impl BashRegistry {
    pub fn new() -> Self {
        Self {
            pgid: Arc::new(Mutex::new(None)),
        }
    }

    pub fn register(&self, pgid: i32) {
        *self.pgid.lock().expect("bash registry") = Some(pgid);
    }

    pub fn clear(&self, pgid: i32) {
        let mut slot = self.pgid.lock().expect("bash registry");
        if *slot == Some(pgid) {
            *slot = None;
        }
    }

    pub fn kill(&self) {
        let pgid = self.pgid.lock().expect("bash registry").as_ref().copied();
        let Some(pgid) = pgid else {
            return;
        };
        // Safety: `pgid` is a process group this registry created. `kill(-pgid, …)`
        // signals that group only; it does not wait and does not take call() locks.
        let _ = unsafe { libc::kill(-pgid, libc::SIGTERM) };
    }
}

pub struct ToolBridge {
    tools: HashMap<String, Arc<dyn ErasedTool>>,
    pub bash: Arc<BashRegistry>,
    pub tasks: Arc<TaskRegistry>,
    shell_state: Arc<Mutex<ShellState>>,
}

impl ToolBridge {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
            bash: Arc::new(BashRegistry::new()),
            tasks: Arc::new(TaskRegistry::new()),
            shell_state: Arc::new(Mutex::new(ShellState::new(PathBuf::new()))),
        }
    }

    pub fn shell_state(&self) -> Arc<Mutex<ShellState>> {
        Arc::clone(&self.shell_state)
    }

    pub fn mvp() -> Self {
        let mut b = Self::new();
        b.register(crate::implementations::read_file::ReadFileTool);
        b.register(crate::implementations::list_dir::ListDirTool);
        b.register(crate::implementations::grep::GrepTool);
        b.register(crate::implementations::write_file::WriteFileTool);
        b.register(crate::implementations::search_replace::SearchReplaceTool);
        b.register(crate::implementations::delete_file::DeleteFileTool);
        let bash = b.bash.clone();
        let state = b.shell_state();
        let tasks = b.tasks.clone();
        b.register(crate::implementations::bash::BashTool {
            registry: bash,
            state,
            tasks: tasks.clone(),
        });
        b.register(crate::implementations::await_bash::AwaitBashTool { tasks });
        b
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
        self.bash.kill();
    }

    pub async fn kill_all_background(&self) {
        self.tasks.kill_all().await;
    }
}

impl Default for ToolBridge {
    fn default() -> Self {
        Self::new()
    }
}
