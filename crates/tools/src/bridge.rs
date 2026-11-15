use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use protocol::ToolSpec;

use ignore::gitignore::Gitignore;

use crate::agents_md::AgentsMdTracker;
use skills::SkillCatalog;

use crate::dispatch::ToolAdapter;
use crate::file_op_lock::FileOpLock;
use crate::implementations::load_skill::LoadSkillTool;
use crate::implementations::todo::{TodoItem, TodoState};
use crate::registry::{
    RegisteredTool, RegistrationAccess, RegistrationError, ToolOrigin, ToolSnapshot,
};
use crate::shell_state::ShellState;
use crate::subagents::{
    InterruptSubagentTool, ListSubagentsTool, SendSubagentMessageTool, SpawnSubagentTool,
    SubagentControl, SubagentError, WaitSubagentTool,
};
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
    registry: RwLock<ToolSnapshot>,
    pub bash: Arc<BashRegistry>,
    pub tasks: Arc<TaskRegistry>,
    pub todos: Arc<Mutex<TodoState>>,
    shell_state: Arc<Mutex<ShellState>>,
    agents_md: Arc<Mutex<AgentsMdTracker>>,
    file_op_lock: FileOpLock,
    subagents: Option<Arc<dyn SubagentControl>>,
}

impl ToolBridge {
    pub fn new() -> Self {
        Self {
            registry: RwLock::new(ToolSnapshot::default()),
            bash: Arc::new(BashRegistry::new()),
            tasks: Arc::new(TaskRegistry::new()),
            todos: Arc::new(Mutex::new(TodoState::default())),
            shell_state: Arc::new(Mutex::new(ShellState::new(PathBuf::new()))),
            agents_md: Arc::new(Mutex::new(AgentsMdTracker::new())),
            file_op_lock: FileOpLock::new(),
            subagents: None,
        }
    }

    pub fn file_op_lock(&self) -> &FileOpLock {
        &self.file_op_lock
    }

    pub fn with_file_op_lock(mut self, lock: FileOpLock) -> Self {
        self.file_op_lock = lock;
        self
    }

    pub fn bind_owner_session_id(&self, session_id: impl Into<String>) {
        self.tasks.set_owner_session_id(session_id);
    }

    pub fn seed_agents_md(
        &self,
        initial_paths: Vec<PathBuf>,
        git_root: Option<PathBuf>,
        initial_chain: Vec<PathBuf>,
        gitignore: Option<Gitignore>,
    ) {
        self.agents_md.lock().expect("agents md tracker").seed(
            initial_paths,
            git_root,
            initial_chain,
            gitignore,
        );
    }

    pub fn discover_agents_md(&self, path: &std::path::Path) -> Vec<PathBuf> {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .check_path(path)
    }

    pub fn on_agents_md_compaction(&self) {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .on_compaction();
    }

    pub fn reminded_agents_md_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self
            .agents_md
            .lock()
            .expect("agents md tracker")
            .reminded_paths()
            .iter()
            .cloned()
            .collect();
        paths.sort();
        paths
    }

    pub fn restore_agents_md_reminded(&self, paths: impl IntoIterator<Item = PathBuf>) {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .restore_reminded(paths);
    }

    pub fn agents_md_needs_history_restore(&self) -> bool {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .needs_history_restore()
    }

    pub fn mark_agents_md_history_restored(&self) {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .mark_history_restored();
    }

    pub fn shell_state(&self) -> Arc<Mutex<ShellState>> {
        Arc::clone(&self.shell_state)
    }

    pub fn todo_items(&self) -> Vec<TodoItem> {
        self.todos.lock().expect("todos").items().to_vec()
    }

    pub fn mvp() -> Self {
        let mut b = Self::new();
        b.register(crate::implementations::read_file::ReadFileTool);
        b.register(crate::implementations::list_dir::ListDirTool);
        b.register(crate::implementations::grep::GrepTool);
        b.register(crate::implementations::write_file::WriteFileTool);
        b.register(crate::implementations::search_replace::SearchReplaceTool);
        let bash = b.bash.clone();
        let state = b.shell_state();
        let tasks = b.tasks.clone();
        b.register(crate::implementations::bash::BashTool {
            registry: bash,
            state,
            tasks: tasks.clone(),
            pipe_drain_timeout: crate::tasks::DEFAULT_PIPE_DRAIN,
        });
        b.register(crate::implementations::task_output::TaskOutputTool {
            tasks: tasks.clone(),
        });
        b.register(crate::implementations::kill_task::KillTaskTool { tasks });
        b.register(crate::implementations::todo::TodoWriteTool {
            todos: b.todos.clone(),
        });
        b
    }

    pub fn register_subagents(&mut self, control: Arc<dyn SubagentControl>) {
        self.subagents = Some(Arc::clone(&control));
        self.register(SpawnSubagentTool {
            control: Arc::clone(&control),
        });
        self.register(SendSubagentMessageTool {
            control: Arc::clone(&control),
        });
        self.register(WaitSubagentTool {
            control: Arc::clone(&control),
        });
        self.register(InterruptSubagentTool {
            control: Arc::clone(&control),
        });
        self.register(ListSubagentsTool { control });
    }

    pub async fn close_all_subagents(&self) -> Result<(), SubagentError> {
        match &self.subagents {
            Some(control) => control.close_all().await,
            None => Ok(()),
        }
    }

    pub async fn shutdown_subagents(&self) -> Result<(), SubagentError> {
        match &self.subagents {
            Some(control) => control.shutdown().await,
            None => Ok(()),
        }
    }

    pub fn has_open_subagents(&self) -> bool {
        self.subagents
            .as_ref()
            .is_some_and(|control| control.has_open_agents())
    }

    pub fn subagent_control(&self) -> Option<Arc<dyn SubagentControl>> {
        self.subagents.clone()
    }

    pub fn register<T: Tool>(&mut self, tool: T) {
        let registered = RegisteredTool {
            tool: Arc::new(ToolAdapter(tool)),
            origin: ToolOrigin::Builtin,
            access: RegistrationAccess::Builtin,
        };
        let mut registry = self.registry.write().expect("tool registry");
        let next = registry
            .insert_host(registered)
            .expect("register builtin tool");
        *registry = next;
    }

    pub fn register_skill_loader(&mut self, catalog: Arc<SkillCatalog>) {
        let mut registry = self.registry.write().expect("tool registry");
        let next = registry
            .insert_host(skill_loader_registration(catalog))
            .expect("register skill loader");
        *registry = next;
    }

    pub fn replace_skill_loader(&self, catalog: Arc<SkillCatalog>) {
        self.set_skill_loader(Some(catalog));
    }

    pub fn set_skill_loader(&self, catalog: Option<Arc<SkillCatalog>>) {
        let mut registry = self.registry.write().expect("tool registry");
        let next = match catalog {
            Some(catalog) => {
                let registered = skill_loader_registration(catalog);
                if registry.contains("load_skill") {
                    registry.replace_skill_loader(registered)
                } else {
                    registry.insert_host(registered)
                }
            }
            None => Ok(registry.clear_skill_loader()),
        }
        .expect("set skill loader");
        *registry = next;
    }

    pub fn snapshot(&self) -> ToolSnapshot {
        self.registry.read().expect("tool registry").clone()
    }

    pub fn replace_mcp_tools(
        &self,
        generation: u64,
        tools: Vec<RegisteredTool>,
    ) -> Result<(), RegistrationError> {
        let mut registry = self.registry.write().expect("tool registry");
        let next = registry.replace_mcp(generation, tools)?;
        *registry = next;
        Ok(())
    }

    pub fn tool_definitions(&self) -> Vec<ToolSpec> {
        self.registry.read().expect("tool registry").definitions()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.registry.read().expect("tool registry").contains(name)
    }

    pub async fn call(
        &self,
        ctx: ToolContext,
        name: &str,
        args_json: serde_json::Value,
        _call_id: &str,
    ) -> ToolRunResult {
        self.snapshot().call(ctx, name, args_json).await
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

fn skill_loader_registration(catalog: Arc<SkillCatalog>) -> RegisteredTool {
    RegisteredTool {
        tool: Arc::new(ToolAdapter(LoadSkillTool::new(Arc::clone(&catalog)))),
        origin: ToolOrigin::SkillLoader,
        access: RegistrationAccess::Skill { catalog },
    }
}
