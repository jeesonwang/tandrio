use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use protocol::ToolSpec;
use tokio_util::sync::CancellationToken;

use ignore::gitignore::Gitignore;

use crate::agents_md::AgentsMdTracker;
use skills::SkillCatalog;

use crate::backends::{CommandBackend, FileBackend, NativeCommandBackend, NativeFileBackend};
use crate::deferred::{ReviewedDeclarations, ToolsConfig};
use crate::dispatch::ToolAdapter;
use crate::file_op_lock::FileOpLock;
use crate::file_read_state::FileReadState;
use crate::implementations::load_skill::LoadSkillTool;
use crate::implementations::todo::{TodoItem, TodoState};
use crate::implementations::tool_call::ToolCallTool;
use crate::implementations::tool_search::ToolSearchTool;
use crate::interaction::InteractionHandle;
use crate::registry::{
    RegisteredTool, RegistrationAccess, RegistrationError, ToolOrigin, ToolSnapshot,
};
use crate::shell_state::ShellState;
use crate::subagents::{
    AgentControl, InterruptAgentTool, ListAgentsTool, SendAgentMessageTool, SpawnAgentTool,
    ToolScope, WaitAgentTool, WaitBounds,
};
use crate::tasks::TaskRegistry;
use crate::tool::{Tool, ToolContext, ToolRunResult};

struct ForegroundSlot {
    generation: u64,
    cancel: CancellationToken,
}

struct ForegroundBashEntry {
    call_id: String,
    pgid: i32,
    term_sent: bool,
}

/// Unregister before reaping the leader or handing the process to a background waiter.
pub(crate) struct ForegroundBashGuard {
    registry: Arc<BashRegistry>,
    pgid: Option<i32>,
}

impl ForegroundBashGuard {
    // Take the signal result under the same lock as kill(). Once removed,
    // only the waiter can signal or reap this process group.
    pub(crate) fn unregister(mut self) -> bool {
        let pgid = self.pgid.take().expect("live foreground registration");
        let mut entries = self.registry.entries.lock().expect("bash registry");
        entries
            .iter()
            .position(|entry| entry.pgid == pgid)
            .is_some_and(|index| entries.remove(index).term_sent)
    }
}

impl Drop for ForegroundBashGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.pgid {
            self.registry.clear(pgid);
        }
    }
}

#[derive(Clone)]
pub struct BashRegistry {
    entries: Arc<Mutex<Vec<ForegroundBashEntry>>>,
    slots: Arc<Mutex<Vec<ForegroundSlot>>>,
    next: Arc<AtomicU64>,
}

impl Default for BashRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl BashRegistry {
    pub fn new() -> Self {
        Self {
            entries: Arc::new(Mutex::new(Vec::new())),
            slots: Arc::new(Mutex::new(Vec::new())),
            next: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn arm(&self) -> (u64, CancellationToken) {
        let generation = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = CancellationToken::new();
        self.slots
            .lock()
            .expect("bash registry")
            .push(ForegroundSlot {
                generation,
                cancel: cancel.clone(),
            });
        (generation, cancel)
    }

    pub fn disarm(&self, generation: u64) {
        self.slots
            .lock()
            .expect("bash registry")
            .retain(|item| item.generation != generation);
    }

    pub(crate) fn register_foreground(
        self: &Arc<Self>,
        call_id: String,
        pgid: i32,
    ) -> ForegroundBashGuard {
        self.entries
            .lock()
            .expect("bash registry")
            .push(ForegroundBashEntry {
                call_id,
                pgid,
                term_sent: false,
            });
        ForegroundBashGuard {
            registry: Arc::clone(self),
            pgid: Some(pgid),
        }
    }

    pub fn register(&self, pgid: i32) {
        let mut entries = self.entries.lock().expect("bash registry");
        if !entries.iter().any(|entry| entry.pgid == pgid) {
            entries.push(ForegroundBashEntry {
                call_id: String::new(),
                pgid,
                term_sent: false,
            });
        }
    }

    pub fn clear(&self, pgid: i32) {
        self.entries
            .lock()
            .expect("bash registry")
            .retain(|entry| entry.pgid != pgid);
    }

    pub fn kill(&self) {
        {
            let mut entries = self.entries.lock().expect("bash registry");
            for entry in entries.iter_mut().filter(|entry| !entry.term_sent) {
                // Hold the lock until signaling finishes so the owner cannot reap
                // the leader (and allow its PGID to be reused) in between.
                entry.term_sent = unsafe { libc::kill(-entry.pgid, libc::SIGTERM) } == 0;
            }
        }
        let cancels: Vec<CancellationToken> = self
            .slots
            .lock()
            .expect("bash registry")
            .iter()
            .map(|item| item.cancel.clone())
            .collect();
        for cancel in cancels {
            cancel.cancel();
        }
    }

    pub fn active_calls(&self) -> Vec<String> {
        let entries = self.entries.lock().expect("bash registry");
        entries.iter().map(|entry| entry.call_id.clone()).collect()
    }
}

/// Whether the committed session evidence can seed another tool batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileReadInitialization {
    Ready,
    Pending,
    UnconfirmedRewind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FinishPolicy {
    ChildBlock,
    HeadlessBlock,
    #[default]
    InteractiveRoot,
}

impl FinishPolicy {
    pub fn blocks(self) -> bool {
        !matches!(self, Self::InteractiveRoot)
    }
}

/// Effective session policy, independent of temporary wake suppression.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BackgroundTaskPolicy {
    pub can_background_bash: bool,
    pub auto_wake: bool,
    pub finish_policy: FinishPolicy,
}

impl BackgroundTaskPolicy {
    pub fn wake_guidance(self) -> &'static str {
        if self.auto_wake {
            "Completion may wake an eligible idle session."
        } else if self.can_background_bash && self.finish_policy != FinishPolicy::HeadlessBlock {
            "Completion will not wake this session for ordinary tasks. Stall alerts and final results of transferred or retained tasks can wake an eligible owner."
        } else {
            "Completion will not wake this session."
        }
    }

    pub(crate) fn finish_guidance(self) -> &'static str {
        match self.finish_policy {
            FinishPolicy::InteractiveRoot => {
                r#"Verify terminal status and exit code before claiming success. After handoff use the bare ID. Answer normally unless the host lists tasks for retention. Then return only {"answer":"...","retain_task_ids":["b-42"]} with every listed ID exactly once and no others. Retained tasks remain pending."#
            }
            FinishPolicy::HeadlessBlock => {
                "Before finishing, wait for all tasks, including transferred ones, and check terminal status and exit code. This root cannot hand off its own tasks or retain them."
            }
            FinishPolicy::ChildBlock => {
                "Wait for your tests to finish and check terminal status and exit code yourself. Diagnose stalls. Never submit early. Verify service readiness separately. Report IDs of processes to keep running. The host can hand them off individually to your direct parent. You own them until each transfer commits. In an isolated workspace, handoff and retention are unavailable. Stop services and verify cleanup there."
            }
        }
    }

    pub fn guidance(self) -> String {
        let wake = self.wake_guidance();
        if !self.can_background_bash {
            return format!("{wake} Shell commands are foreground only where permitted.");
        }
        format!("{wake} {}", self.finish_guidance())
    }
}

pub struct ToolBridge {
    registry: Arc<RwLock<ToolSnapshot>>,
    reviewed_declarations: ReviewedDeclarations,
    pub bash: Arc<BashRegistry>,
    pub tasks: Arc<TaskRegistry>,
    pub todos: Arc<Mutex<TodoState>>,
    shell_state: Arc<Mutex<ShellState>>,
    agents_md: Arc<Mutex<AgentsMdTracker>>,
    file_op_lock: FileOpLock,
    file_reads: FileReadState,
    file_read_initialization: tokio::sync::Mutex<FileReadInitialization>,
    files: Option<Arc<dyn FileBackend>>,
    native_shell_files: Option<Arc<NativeFileBackend>>,
    commands: Arc<dyn CommandBackend>,
    interaction: Arc<Mutex<Option<Arc<dyn InteractionHandle>>>>,
    agents: Option<Arc<dyn AgentControl>>,
    policy: BackgroundTaskPolicy,
}

impl ToolBridge {
    pub fn new() -> Self {
        Self {
            registry: Arc::new(RwLock::new(ToolSnapshot::default())),
            reviewed_declarations: ReviewedDeclarations::new(),
            bash: Arc::new(BashRegistry::new()),
            tasks: Arc::new(TaskRegistry::new()),
            todos: Arc::new(Mutex::new(TodoState::default())),
            shell_state: Arc::new(Mutex::new(ShellState::new(PathBuf::new()))),
            agents_md: Arc::new(Mutex::new(AgentsMdTracker::new())),
            file_op_lock: FileOpLock::new(),
            file_reads: FileReadState::default(),
            file_read_initialization: tokio::sync::Mutex::new(FileReadInitialization::Ready),
            files: None,
            native_shell_files: None,
            commands: Arc::new(NativeCommandBackend::new()),
            interaction: Arc::new(Mutex::new(None)),
            agents: None,
            policy: BackgroundTaskPolicy {
                can_background_bash: true,
                auto_wake: true,
                finish_policy: FinishPolicy::InteractiveRoot,
            },
        }
    }

    pub fn set_interaction(&self, handle: Arc<dyn InteractionHandle>) {
        *self.interaction.lock().expect("interaction") = Some(handle);
    }

    pub fn interaction(&self) -> Option<Arc<dyn InteractionHandle>> {
        self.interaction.lock().expect("interaction").clone()
    }

    /// Serializes installation of a complete history reconstruction.
    pub fn file_read_initialization(&self) -> &tokio::sync::Mutex<FileReadInitialization> {
        &self.file_read_initialization
    }

    pub fn file_reads(&self) -> &FileReadState {
        &self.file_reads
    }

    pub fn files(&self) -> Option<Arc<dyn FileBackend>> {
        self.files.clone()
    }

    /// Returns the concrete native handle for the selected file backend, when available.
    pub fn native_shell_files(&self) -> Option<&Arc<NativeFileBackend>> {
        self.native_shell_files.as_ref()
    }

    /// Retains a concrete handle only if it is the same allocation as the selected backend.
    pub fn with_native_shell_files(mut self, native: Option<Arc<NativeFileBackend>>) -> Self {
        self.native_shell_files = native.filter(|native| {
            let erased: Arc<dyn FileBackend> = native.clone();
            self.files
                .as_ref()
                .is_some_and(|files| Arc::ptr_eq(files, &erased))
        });
        self
    }

    pub fn commands(&self) -> Arc<dyn CommandBackend> {
        Arc::clone(&self.commands)
    }

    pub fn files_addr(&self) -> Option<usize> {
        self.files
            .as_ref()
            .map(|files| Arc::as_ptr(files) as *const () as usize)
    }

    pub fn commands_addr(&self) -> usize {
        Arc::as_ptr(&self.commands) as *const () as usize
    }

    pub fn shell_state_owner(&self) -> usize {
        Arc::as_ptr(&self.shell_state) as *const () as usize
    }

    pub fn with_tools_config(self, config: ToolsConfig) -> Self {
        self.set_tools_config(config);
        self
    }

    pub fn set_tools_config(&self, config: ToolsConfig) {
        let mut registry = self.registry.write().expect("tool registry");
        *registry = registry.with_tools_config(config);
    }

    pub fn set_inherited_declared_names(&self, names: Option<std::collections::BTreeSet<String>>) {
        let mut registry = self.registry.write().expect("tool registry");
        *registry = registry.with_inherited_declared_names(names);
    }

    pub fn with_inherited_declared_names(
        self,
        names: Option<std::collections::BTreeSet<String>>,
    ) -> Self {
        self.set_inherited_declared_names(names);
        self
    }

    /// Bind once during child assembly, before publishing the bridge.
    pub fn bind_inherited_task_specs(&mut self, specs: Vec<ToolSpec>) {
        let mut registry = self.registry.write().expect("tool registry");
        assert!(registry.inherited_task_specs.is_empty());
        registry.inherited_task_specs = specs.into();
    }

    pub fn reviewed_declarations(&self) -> &ReviewedDeclarations {
        &self.reviewed_declarations
    }

    pub fn with_tool_scope(self, scope: ToolScope) -> Self {
        {
            let mut registry = self.registry.write().expect("tool registry");
            let next_scope = registry.scope().intersect(&scope);
            *registry = registry.with_scope(next_scope);
        }
        self
    }

    pub fn tool_scope(&self) -> ToolScope {
        self.registry.read().expect("tool registry").scope().clone()
    }

    pub fn can_background_bash(&self) -> bool {
        self.policy.can_background_bash
    }

    pub fn background_policy(&self) -> BackgroundTaskPolicy {
        self.policy
    }

    pub fn with_can_background_bash(self, enabled: bool) -> Self {
        let policy = BackgroundTaskPolicy {
            can_background_bash: enabled,
            ..self.policy
        };
        self.with_background_policy(policy)
    }

    pub fn with_background_policy(mut self, policy: BackgroundTaskPolicy) -> Self {
        self.policy = policy;
        let enabled = policy.can_background_bash;
        {
            let mut registry = self.registry.write().expect("tool registry");
            let mut next = registry.clone();
            if next.has_registered("bash") {
                let bash = RegisteredTool {
                    tool: Arc::new(ToolAdapter(crate::implementations::bash::BashTool {
                        registry: Arc::clone(&self.bash),
                        state: self.shell_state(),
                        tasks: Arc::clone(&self.tasks),
                        backend: Arc::clone(&self.commands),
                        background_max_runtime:
                            crate::implementations::bash::DEFAULT_BACKGROUND_MAX_RUNTIME,
                        pipe_drain_timeout: crate::tasks::DEFAULT_PIPE_DRAIN,
                        can_background_bash: enabled,
                        auto_wake: policy.auto_wake,
                        finish_policy: policy.finish_policy,
                        defaults_seeded: AtomicBool::new(false),
                    })),
                    origin: ToolOrigin::Builtin,
                    access: RegistrationAccess::Builtin,
                };
                next = next.replace_host(bash).expect("replace bash tool");
            }
            if !enabled {
                next = next.remove_host("get_task_output").remove_host("kill_task");
            } else if next.has_registered("bash") {
                if !next.has_registered("get_task_output") {
                    next = next
                        .insert_host(RegisteredTool {
                            tool: Arc::new(ToolAdapter(
                                crate::implementations::task_output::TaskOutputTool {
                                    tasks: Arc::clone(&self.tasks),
                                },
                            )),
                            origin: ToolOrigin::Builtin,
                            access: RegistrationAccess::Builtin,
                        })
                        .expect("restore get_task_output");
                }
                if !next.has_registered("kill_task") {
                    next = next
                        .insert_host(RegisteredTool {
                            tool: Arc::new(ToolAdapter(
                                crate::implementations::kill_task::KillTaskTool {
                                    tasks: Arc::clone(&self.tasks),
                                },
                            )),
                            origin: ToolOrigin::Builtin,
                            access: RegistrationAccess::Builtin,
                        })
                        .expect("restore kill_task");
                }
            }
            *registry = next;
        }
        self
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

    pub fn set_agents_md_remote_paths(&self, remote: bool) {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .set_remote_paths(remote);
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

    pub fn replace_agents_md_seed(
        &self,
        initial_paths: Vec<PathBuf>,
        git_root: Option<PathBuf>,
        initial_chain: Vec<PathBuf>,
        gitignore: Option<Gitignore>,
    ) {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .replace_startup_seed(initial_paths, git_root, initial_chain, gitignore);
    }

    pub fn initial_agents_md_paths(&self) -> Option<std::collections::HashSet<PathBuf>> {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .initial_agents_md_paths()
    }

    pub fn agents_md_git_root(&self) -> Option<PathBuf> {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .git_root()
            .map(PathBuf::from)
    }

    pub fn is_agents_md_ignored(&self, path: &std::path::Path) -> bool {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .is_ignored_path(path)
    }

    pub fn pending_unchecked_logical_dirs(
        &self,
        start_dir: &std::path::Path,
        allowed_roots: &[PathBuf],
    ) -> Vec<PathBuf> {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .pending_unchecked_logical_dirs(start_dir, allowed_roots)
    }

    pub fn commit_checked_logical_dir(
        &self,
        dir: &std::path::Path,
        present_agent: Option<PathBuf>,
    ) -> Option<PathBuf> {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .commit_checked_logical_dir(dir, present_agent)
    }

    pub fn release_in_flight_logical_dirs(&self, dirs: &[PathBuf]) {
        self.agents_md
            .lock()
            .expect("agents md tracker")
            .release_in_flight_logical_dirs(dirs);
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
        Self::mvp_with(
            None,
            Arc::new(NativeCommandBackend::new()),
            FileOpLock::new(),
        )
    }

    pub fn mvp_with(
        files: Option<Arc<dyn FileBackend>>,
        commands: Arc<dyn CommandBackend>,
        lock: FileOpLock,
    ) -> Self {
        let mut b = Self::new();
        b.files = files;
        b.commands = Arc::clone(&commands);
        b.file_op_lock = lock;
        b.register(crate::implementations::read_file::ReadFileTool);
        b.register(crate::implementations::list_dir::ListDirTool);
        b.register(crate::implementations::grep::GrepTool);
        b.register(crate::implementations::write_file::WriteFileTool);
        b.register(crate::implementations::edit_file::EditFileTool);
        let bash = b.bash.clone();
        let state = b.shell_state();
        let tasks = b.tasks.clone();
        b.register(crate::implementations::bash::BashTool {
            registry: bash,
            state,
            tasks: tasks.clone(),
            backend: commands,
            background_max_runtime: crate::implementations::bash::DEFAULT_BACKGROUND_MAX_RUNTIME,
            pipe_drain_timeout: crate::tasks::DEFAULT_PIPE_DRAIN,
            can_background_bash: true,
            auto_wake: true,
            finish_policy: FinishPolicy::InteractiveRoot,
            defaults_seeded: AtomicBool::new(false),
        });
        b.register(crate::implementations::task_output::TaskOutputTool {
            tasks: tasks.clone(),
        });
        b.register(crate::implementations::kill_task::KillTaskTool { tasks });
        b.register(crate::implementations::todo::TodoWriteTool {
            todos: b.todos.clone(),
        });
        b.register(crate::implementations::ask_user::AskUserTool {
            interaction: Arc::clone(&b.interaction),
        });
        let registry = Arc::downgrade(&b.registry);
        let reviewed = b.reviewed_declarations.clone();
        b.register(ToolSearchTool::new(registry, reviewed));
        b.register(ToolCallTool);
        b
    }

    pub fn register_agents(&mut self, control: Arc<dyn AgentControl>, wait_bounds: WaitBounds) {
        self.register_agents_with_grades(control, wait_bounds, false);
    }

    /// Expose model grades only when this session has a configured small model.
    pub fn register_agents_with_grades(
        &mut self,
        control: Arc<dyn AgentControl>,
        wait_bounds: WaitBounds,
        model_grades: bool,
    ) {
        self.agents = Some(Arc::clone(&control));
        self.register(SpawnAgentTool {
            control: Arc::clone(&control),
            model_grades,
        });
        self.register(SendAgentMessageTool::new(Arc::clone(&control)));
        self.register(InterruptAgentTool::new(Arc::clone(&control)));
        self.register(ListAgentsTool::new(Arc::clone(&control)));
        self.register(WaitAgentTool::new(control, wait_bounds));
    }

    /// Refresh both direct and deferred schemas together. In-flight snapshots
    /// retain the previous declaration and its matching argument validation.
    pub fn refresh_spawn_grades(&self, enabled: bool) {
        let Some(control) = &self.agents else { return };
        let mut registry = self.registry.write().expect("tool registry");
        let Some(mut spawn) = registry.get("spawn_agent") else {
            return;
        };
        if spawn.origin != ToolOrigin::Builtin
            || spawn.tool.definition().parameters["properties"]
                .get("model")
                .is_some()
                == enabled
        {
            return;
        }
        spawn.tool = Arc::new(ToolAdapter(SpawnAgentTool {
            control: control.clone(),
            model_grades: enabled,
        }));
        *registry = registry
            .replace_host(spawn)
            .expect("replace registered spawn_agent");
    }

    pub fn agent_control(&self) -> Option<Arc<dyn AgentControl>> {
        self.agents.clone()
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
                if registry.has_registered("load_skill") {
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

    pub fn active_tool_names(&self) -> std::collections::BTreeSet<String> {
        self.snapshot()
            .definitions()
            .into_iter()
            .map(|spec| spec.name)
            .collect()
    }

    pub fn hidden_deferred_names(&self) -> std::collections::BTreeSet<String> {
        self.snapshot().hidden_deferred_names()
    }

    pub fn callable_tool_names(&self) -> std::collections::BTreeSet<String> {
        self.registry
            .read()
            .expect("tool registry")
            .callable_tool_names()
    }

    pub fn dropped_without_bridge(&self) -> std::collections::BTreeSet<String> {
        self.registry
            .read()
            .expect("tool registry")
            .dropped_without_bridge()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.registry.read().expect("tool registry").contains(name)
    }

    pub async fn call(
        &self,
        ctx: ToolContext,
        name: &str,
        args_json: serde_json::Value,
        call_id: &str,
    ) -> ToolRunResult {
        let ctx = if ctx.call_id.is_none() && !call_id.is_empty() {
            ctx.with_call_id(call_id)
        } else {
            ctx
        };
        self.snapshot().call(ctx, name, args_json).await
    }

    /// Reserve an idle command boundary without waiting for active work.
    pub fn try_pause_commands(&self) -> Option<crate::CommandPause> {
        let pause = self.tasks.try_pause_commands()?;
        (!self.has_live_commands()).then_some(pause)
    }

    /// Includes foreground-only commands, pending handoffs and draining tasks.
    pub fn has_live_commands(&self) -> bool {
        !self.bash.slots.lock().expect("bash registry").is_empty()
            || !self.bash.entries.lock().expect("bash registry").is_empty()
            || self.tasks.has_active_tasks()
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
