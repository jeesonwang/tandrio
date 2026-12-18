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

enum ForegroundBashEntry {
    Spawned {
        call_id: String,
        pgid: i32,
        transfer_tx: tokio::sync::oneshot::Sender<TransferRequest>,
    },
    Transferring {
        call_id: String,
    },
    Transferred {
        call_id: String,
    },
    Finishing {
        call_id: String,
        pgid: i32,
    },
}

impl ForegroundBashEntry {
    fn call_id(&self) -> &str {
        match self {
            Self::Spawned { call_id, .. }
            | Self::Transferring { call_id }
            | Self::Transferred { call_id }
            | Self::Finishing { call_id, .. } => call_id,
        }
    }
}

#[derive(Debug)]
pub enum ActiveBashCallState {
    Idle,
    Spawned {
        call_id: String,
        pgid: i32,
        transfer_tx: tokio::sync::oneshot::Sender<TransferRequest>,
    },
    Transferring {
        call_id: String,
    },
    Transferred {
        call_id: String,
    },
    Finishing {
        call_id: String,
    },
}

impl Default for ActiveBashCallState {
    fn default() -> Self {
        Self::Idle
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundTransferOutcome {
    pub task_ids: Vec<String>,
    pub remaining_foreground: usize,
    pub failure_reason: Option<String>,
}

#[derive(Debug)]
pub struct TransferRequest {
    pub reply_to: tokio::sync::oneshot::Sender<Result<String, TransferError>>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransferError {
    #[error("no active spawned bash process to background")]
    NoActiveSpawnedBash,
    #[error("bash process is already finishing")]
    AlreadyFinishing,
    #[error("bash process was already transferred")]
    AlreadyTransferred,
    #[error("capacity full: {0}")]
    CapacityFull(String),
    #[error("{0}")]
    Other(String),
}

impl From<&str> for TransferError {
    fn from(s: &str) -> Self {
        Self::Other(s.to_string())
    }
}

impl From<String> for TransferError {
    fn from(s: String) -> Self {
        Self::Other(s)
    }
}

impl From<crate::tasks::CapacityError> for TransferError {
    fn from(err: crate::tasks::CapacityError) -> Self {
        Self::CapacityFull(err.to_string())
    }
}

pub struct ForegroundBashGuard {
    registry: Arc<BashRegistry>,
    call_id: String,
    transferred: bool,
}

impl ForegroundBashGuard {
    pub fn mark_transferred(&mut self) {
        self.transferred = true;
    }
}

impl Drop for ForegroundBashGuard {
    fn drop(&mut self) {
        if self.transferred {
            self.registry.finish_transferred(&self.call_id);
        } else {
            self.registry.clear_foreground(&self.call_id);
        }
    }
}

#[derive(Clone)]
pub struct BashRegistry {
    entries: Arc<Mutex<Vec<ForegroundBashEntry>>>,
    event_sink: Arc<Mutex<Option<crate::tasks::TaskEventSink>>>,
    can_background_bash: Arc<AtomicBool>,
    slots: Arc<Mutex<Vec<ForegroundSlot>>>,
    next: Arc<AtomicU64>,
    transfer_lock: Arc<tokio::sync::Mutex<()>>,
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
            event_sink: Arc::new(Mutex::new(None)),
            can_background_bash: Arc::new(AtomicBool::new(true)),
            slots: Arc::new(Mutex::new(Vec::new())),
            next: Arc::new(AtomicU64::new(0)),
            transfer_lock: Arc::new(tokio::sync::Mutex::new(())),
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

    pub fn set_can_background_bash(&self, enabled: bool) {
        self.can_background_bash.store(enabled, Ordering::Release);
    }

    pub fn can_background_bash(&self) -> bool {
        self.can_background_bash.load(Ordering::Acquire)
    }

    pub fn set_event_sink(&self, sink: crate::tasks::TaskEventSink) {
        *self.event_sink.lock().expect("bash registry") = Some(sink);
    }

    pub fn emit_spawned(&self, call_id: &str) {
        if let Some(sink) = self.event_sink.lock().expect("bash registry").as_ref() {
            sink.emit_foreground_spawned(call_id.to_string());
        }
    }

    pub fn emit_cleared(&self, call_id: &str) {
        if let Some(sink) = self.event_sink.lock().expect("bash registry").as_ref() {
            sink.emit_foreground_cleared(call_id.to_string());
        }
    }

    pub fn register_foreground(
        self: &Arc<Self>,
        call_id: String,
        pgid: i32,
    ) -> (
        tokio::sync::oneshot::Receiver<TransferRequest>,
        ForegroundBashGuard,
    ) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut entries = self.entries.lock().expect("bash registry");
            entries.retain(|entry| entry.call_id() != call_id);
            entries.push(ForegroundBashEntry::Spawned {
                call_id: call_id.clone(),
                pgid,
                transfer_tx: tx,
            });
        }
        self.emit_spawned(&call_id);
        (
            rx,
            ForegroundBashGuard {
                registry: Arc::clone(self),
                call_id,
                transferred: false,
            },
        )
    }

    pub fn mark_finishing(&self, call_id: &str) -> bool {
        let mut entries = self.entries.lock().expect("bash registry");
        for entry in entries.iter_mut() {
            if let ForegroundBashEntry::Spawned {
                call_id: ref active_id,
                pgid,
                ..
            } = *entry
            {
                if active_id == call_id {
                    *entry = ForegroundBashEntry::Finishing {
                        call_id: call_id.to_string(),
                        pgid,
                    };
                    return true;
                }
            }
        }
        false
    }

    pub fn rollback_transfer(
        &self,
        call_id: &str,
        pgid: i32,
        new_transfer_tx: tokio::sync::oneshot::Sender<TransferRequest>,
    ) {
        let mut entries = self.entries.lock().expect("bash registry");
        for entry in entries.iter_mut() {
            if let ForegroundBashEntry::Transferring { call_id: ref id } = *entry {
                if id == call_id {
                    *entry = ForegroundBashEntry::Spawned {
                        call_id: call_id.to_string(),
                        pgid,
                        transfer_tx: new_transfer_tx,
                    };
                    break;
                }
            }
        }
    }

    pub fn mark_transferred(&self, call_id: &str) {
        let should_emit = {
            let mut entries = self.entries.lock().expect("bash registry");
            let mut matched = false;
            for entry in entries.iter_mut() {
                match entry {
                    ForegroundBashEntry::Transferring { call_id: id }
                    | ForegroundBashEntry::Spawned { call_id: id, .. }
                        if id == call_id =>
                    {
                        *entry = ForegroundBashEntry::Transferred {
                            call_id: call_id.to_string(),
                        };
                        matched = true;
                        break;
                    }
                    _ => {}
                }
            }
            matched
        };
        if should_emit {
            self.emit_cleared(call_id);
        }
    }

    pub fn finish_transferred(&self, call_id: &str) {
        let mut entries = self.entries.lock().expect("bash registry");
        if let Some(pos) = entries.iter().position(|entry| {
            matches!(entry, ForegroundBashEntry::Transferred { call_id: id } if id == call_id)
        }) {
            entries.remove(pos);
        }
    }

    pub fn clear_foreground(&self, call_id: &str) {
        let cleared = {
            let mut entries = self.entries.lock().expect("bash registry");
            if let Some(pos) = entries.iter().position(|entry| match entry {
                ForegroundBashEntry::Spawned { call_id: id, .. }
                | ForegroundBashEntry::Finishing { call_id: id, .. }
                | ForegroundBashEntry::Transferring { call_id: id } => id == call_id,
                ForegroundBashEntry::Transferred { .. } => false,
            }) {
                entries.remove(pos);
                true
            } else {
                false
            }
        };
        if cleared {
            self.emit_cleared(call_id);
        }
    }

    pub fn register(&self, pgid: i32) {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut entries = self.entries.lock().expect("bash registry");
        entries.retain(|entry| {
            !matches!(
                entry,
                ForegroundBashEntry::Spawned {
                    call_id,
                    pgid: existing,
                    ..
                } if call_id.is_empty() && *existing == pgid
            )
        });
        entries.push(ForegroundBashEntry::Spawned {
            call_id: String::new(),
            pgid,
            transfer_tx: tx,
        });
    }

    pub fn clear(&self, pgid: i32) {
        let cleared_call_id = {
            let mut entries = self.entries.lock().expect("bash registry");
            if let Some(pos) = entries.iter().position(|entry| {
                matches!(
                    entry,
                    ForegroundBashEntry::Spawned {
                        pgid: current_pgid,
                        ..
                    } if *current_pgid == pgid
                )
            }) {
                let removed = entries.remove(pos);
                Some(removed.call_id().to_string())
            } else if let Some(pos) = entries.iter().position(|entry| {
                matches!(
                    entry,
                    ForegroundBashEntry::Finishing {
                        pgid: current_pgid,
                        ..
                    } if *current_pgid == pgid
                )
            }) {
                let removed = entries.remove(pos);
                Some(removed.call_id().to_string())
            } else {
                None
            }
        };
        if let Some(id) = cleared_call_id {
            if !id.is_empty() {
                self.emit_cleared(&id);
            }
        }
    }

    pub fn kill(&self) {
        {
            let entries = self.entries.lock().expect("bash registry");
            for entry in entries.iter() {
                if let ForegroundBashEntry::Spawned { pgid, .. } = entry {
                    // Keep the entries lock through the signal: the owner must acquire it
                    // before it can enter Finishing and reap the process-group leader.
                    let _ = unsafe { libc::kill(-*pgid, libc::SIGTERM) };
                }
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
        entries
            .iter()
            .filter_map(|entry| match entry {
                ForegroundBashEntry::Spawned { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect()
    }

    pub async fn transfer(&self) -> Result<String, TransferError> {
        if !self.can_background_bash() {
            return Err(TransferError::Other(
                "background bash is disabled for this role".into(),
            ));
        }
        let _transfer_guard = self.transfer_lock.lock().await;
        let rx = {
            let mut entries = self.entries.lock().expect("bash registry");
            let spawned_count = entries
                .iter()
                .filter(|entry| matches!(entry, ForegroundBashEntry::Spawned { .. }))
                .count();
            if spawned_count > 1 {
                return Err(TransferError::Other(
                    "multiple foreground bash commands are running".into(),
                ));
            }
            if spawned_count == 0 {
                return Err(no_spawned_error(&entries));
            }
            let idx = entries
                .iter()
                .position(|entry| matches!(entry, ForegroundBashEntry::Spawned { .. }))
                .expect("spawned_count == 1");
            begin_transfer_at(&mut entries, idx)?
        };
        match rx.await {
            Ok(res) => res,
            Err(_) => Err(TransferError::AlreadyFinishing),
        }
    }

    /// Move all currently spawned foreground bash commands to the background one by one.
    /// Items that cannot be moved (for example because the background task limit is full)
    /// stay in the foreground without rolling back already-moved items.
    pub async fn transfer_all(&self) -> Result<BackgroundTransferOutcome, TransferError> {
        if !self.can_background_bash() {
            return Err(TransferError::Other(
                "background bash is disabled for this role".into(),
            ));
        }
        let _transfer_guard = self.transfer_lock.lock().await;
        let target_call_ids: Vec<String> = {
            let entries = self.entries.lock().expect("bash registry");
            let ids: Vec<String> = entries
                .iter()
                .filter_map(|entry| match entry {
                    ForegroundBashEntry::Spawned { call_id, .. } => Some(call_id.clone()),
                    _ => None,
                })
                .collect();
            if ids.is_empty() {
                return Err(no_spawned_error(&entries));
            }
            ids
        };

        let mut task_ids = Vec::new();
        let mut remaining_foreground = 0usize;
        let mut failure_reason: Option<String> = None;
        let mut last_non_foreground_err: Option<TransferError> = None;

        for target_call_id in target_call_ids {
            let rx = {
                let mut entries = self.entries.lock().expect("bash registry");
                match entries
                    .iter()
                    .position(|entry| entry.call_id() == target_call_id)
                {
                    Some(idx) if matches!(entries[idx], ForegroundBashEntry::Spawned { .. }) => {
                        match begin_transfer_at(&mut entries, idx) {
                            Ok(rx) => rx,
                            Err(err) => {
                                last_non_foreground_err = Some(err);
                                continue;
                            }
                        }
                    }
                    Some(idx)
                        if matches!(
                            entries[idx],
                            ForegroundBashEntry::Transferring { .. }
                                | ForegroundBashEntry::Transferred { .. }
                        ) =>
                    {
                        last_non_foreground_err = Some(TransferError::AlreadyTransferred);
                        continue;
                    }
                    _ => {
                        last_non_foreground_err = Some(TransferError::AlreadyFinishing);
                        continue;
                    }
                }
            };

            match rx.await {
                Ok(Ok(task_id)) => task_ids.push(task_id),
                Ok(Err(
                    err @ (TransferError::AlreadyFinishing
                    | TransferError::AlreadyTransferred
                    | TransferError::NoActiveSpawnedBash),
                )) => {
                    last_non_foreground_err = Some(err);
                }
                Err(_) => {
                    last_non_foreground_err = Some(TransferError::AlreadyFinishing);
                }
                Ok(Err(err)) => {
                    remaining_foreground += 1;
                    if failure_reason.is_none() {
                        failure_reason = Some(err.to_string());
                    }
                }
            }
        }

        if task_ids.is_empty() && remaining_foreground == 0 {
            return Err(last_non_foreground_err.unwrap_or(TransferError::AlreadyFinishing));
        }

        Ok(BackgroundTransferOutcome {
            task_ids,
            remaining_foreground,
            failure_reason,
        })
    }
}

fn no_spawned_error(entries: &[ForegroundBashEntry]) -> TransferError {
    if entries.iter().any(|entry| {
        matches!(
            entry,
            ForegroundBashEntry::Transferring { .. } | ForegroundBashEntry::Transferred { .. }
        )
    }) {
        return TransferError::AlreadyTransferred;
    }
    if entries
        .iter()
        .any(|entry| matches!(entry, ForegroundBashEntry::Finishing { .. }))
    {
        return TransferError::AlreadyFinishing;
    }
    TransferError::NoActiveSpawnedBash
}

fn begin_transfer_at(
    entries: &mut [ForegroundBashEntry],
    idx: usize,
) -> Result<tokio::sync::oneshot::Receiver<Result<String, TransferError>>, TransferError> {
    let placeholder = ForegroundBashEntry::Finishing {
        call_id: String::new(),
        pgid: 0,
    };
    let ForegroundBashEntry::Spawned {
        call_id,
        pgid,
        transfer_tx,
    } = std::mem::replace(&mut entries[idx], placeholder)
    else {
        unreachable!("position matched Spawned");
    };
    entries[idx] = ForegroundBashEntry::Transferring {
        call_id: call_id.clone(),
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let req = TransferRequest { reply_to: tx };
    if transfer_tx.send(req).is_err() {
        entries[idx] = ForegroundBashEntry::Finishing { call_id, pgid };
        return Err(TransferError::AlreadyFinishing);
    }
    Ok(rx)
}

/// Whether the committed session evidence can seed another tool batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileReadInitialization {
    Ready,
    Pending,
    UnconfirmedRewind,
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
    can_background_bash: bool,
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
            can_background_bash: true,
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
        self.can_background_bash
    }

    pub fn with_can_background_bash(mut self, enabled: bool) -> Self {
        self.can_background_bash = enabled;
        self.bash.set_can_background_bash(enabled);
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
