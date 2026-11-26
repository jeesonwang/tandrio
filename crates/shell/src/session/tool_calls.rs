use std::sync::Arc;

use protocol::{
    repaired_tool_arguments, ConversationItem, ImageRef, InvocationOutcome, InvocationPhase,
    ToolCall, ToolResultItem,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    format_agents_md_discovery_reminder, grant_for_registered, history_summary, is_auto_allow,
    is_edit_tool, mcp_display_from_origin, mcp_header_summary, mcp_status_label, normalize_path,
    parse_agents_md_discovery_reminder, permission_preview_for, resolve_path, skill_header_summary,
    skill_status_label, started_display, started_display_for, truncate_head_tail,
    within_write_boundary, ApprovedAccessSet, FileOpLockReleaser, LoadSkillTool,
    McpResultPreview, PendingFileOpLock, PermissionDecision,
    PolicyEvaluation, PolicyVerdict, PreparedInvocation, ReadGuardPhase, ReadPathGuard,
    RegisteredTool, SessionPolicy, TaskRegistry, ToolAccess, ToolContext, ToolDisplayData,
    ToolOrigin, ToolOutputDelta, ToolRunResult, WritePathGuard, MAX_DISPLAY_BYTES,
    MCP_STATUS_RUNNING,
};

use super::turn::persistence_outcome;
use super::{SessionEvent, TurnCtx, TurnOutcome};

// Slow UI consumers may lose preview deltas; the capped final ToolResult remains available.
const TOOL_OUTPUT_CHANNEL_CAPACITY: usize = 64;
const TOOL_RESULT_PREVIEW_BYTES: usize = 16 * 1024;

fn tool_result_preview<'a>(name: &str, content: &'a str) -> (&'a str, bool) {
    if name == "read_file" {
        return ("", false);
    }
    if content.len() <= TOOL_RESULT_PREVIEW_BYTES {
        return (content, false);
    }
    let mut start = content.len() - TOOL_RESULT_PREVIEW_BYTES;
    while !content.is_char_boundary(start) {
        start += 1;
    }
    (&content[start..], true)
}

#[derive(Debug)]
pub enum ToolBatch {
    Continue,
    Stop(TurnOutcome),
}

#[derive(Debug, PartialEq, Eq)]
enum MutationLockKey {
    None,
    SharedPath(String),
    WritePath(String),
    Exclusive,
}

impl MutationLockKey {
    fn is_mutating(&self) -> bool {
        matches!(self, Self::WritePath(_) | Self::Exclusive)
    }
}

fn is_mutating_slot(tool_name: &str, lock_key: &MutationLockKey) -> bool {
    tool_name == "todo_write" || lock_key.is_mutating()
}

struct PreparedCall {
    call: ToolCall,
    args: serde_json::Value,
    accesses: Vec<ToolAccess>,
    summary: String,
    evaluated: PolicyEvaluation,
    lock_key: MutationLockKey,
    origin: ToolOrigin,
    invocation: PreparedInvocation,
}

struct ExecutedCall {
    ok: bool,
    outcome: InvocationOutcome,
    content: String,
    content_truncated: bool,
    summary: String,
    preview: String,
    preview_truncated: bool,
    display: Option<ToolDisplayData>,
    discovery_targets: Vec<std::path::PathBuf>,
    todo_list: Option<tools::TodoListSnapshot>,
    images: Vec<ImageRef>,
}

impl ExecutedCall {
    fn terminal(name: &str, outcome: InvocationOutcome, content: impl Into<String>) -> Self {
        let content = content.into();
        let (preview, preview_truncated) = tool_result_preview(name, &content);
        let preview = preview.to_string();
        Self {
            ok: outcome == InvocationOutcome::Succeeded,
            outcome,
            summary: content.clone(),
            content,
            content_truncated: false,
            preview,
            preview_truncated,
            display: None,
            discovery_targets: Vec::new(),
            todo_list: None,
            images: Vec::new(),
        }
    }

    fn with_mcp_identity(
        mut self,
        origin: &ToolOrigin,
        args: &serde_json::Value,
        unknown: bool,
    ) -> Self {
        if let Some(display) = mcp_display_from_origin(
            origin,
            args,
            Some(McpResultPreview {
                preview: self.preview.clone(),
                truncated: self.preview_truncated,
                unknown,
            }),
        ) {
            if let ToolDisplayData::Mcp(mcp) = &display {
                self.summary =
                    mcp_header_summary(&mcp.server, &mcp.tool, mcp_status_label(self.outcome));
            }
            self.display = Some(display);
        }
        self
    }

    fn from_result(
        name: &str,
        result: ToolRunResult,
        origin: &ToolOrigin,
        args: &serde_json::Value,
    ) -> Self {
        debug_assert_eq!(result.ok, result.outcome == InvocationOutcome::Succeeded);
        let (preview, preview_truncated) = tool_result_preview(name, &result.prompt_text);
        let preview = preview.to_string();
        // Head/tail truncation drops middle todo lines, so the model text and
        // the pane snapshot would describe different lists.
        let content = if name == "todo_write" {
            result.prompt_text.clone()
        } else {
            truncate_head_tail(&result.prompt_text, MAX_DISPLAY_BYTES)
        };
        let mut executed = Self {
            ok: result.ok,
            outcome: result.outcome,
            content,
            content_truncated: name != "todo_write" && result.prompt_text.len() > MAX_DISPLAY_BYTES,
            summary: result.summary,
            preview,
            preview_truncated,
            display: result.display,
            discovery_targets: Vec::new(),
            todo_list: result.todo_list,
            images: result.images,
        };
        if executed.display.is_none() {
            executed = executed.with_mcp_identity(origin, args, false);
        } else if let Some(ToolDisplayData::Mcp(mcp)) = &executed.display {
            executed.summary =
                mcp_header_summary(&mcp.server, &mcp.tool, mcp_status_label(executed.outcome));
        } else if let Some(ToolDisplayData::Skill(skill)) = &executed.display {
            executed.summary =
                skill_header_summary(&skill.name, skill_status_label(executed.outcome));
        }
        executed
    }
}

#[allow(clippy::large_enum_variant)]
enum Preflight {
    Ready(ExecutedCall),
    Run(Box<PreparedCall>),
    Cancelled,
    Rejected { tool_name: String },
}

struct Slot {
    id: String,
    name: String,
    origin: Option<ToolOrigin>,
    args: serde_json::Value,
    outcome: Option<ExecutedCall>,
    handle: Option<JoinHandle<()>>,
    lock_releaser: Option<FileOpLockReleaser>,
    mutating: bool,
    finished: bool,
}

impl Slot {
    fn pending(call: &ToolCall, tools: &tools::ToolSnapshot) -> Self {
        Self {
            id: call.id.clone(),
            name: call.name.clone(),
            origin: tools
                .get(&call.name)
                .map(|registered| registered.origin.clone()),
            args: serde_json::from_str(&call.arguments).unwrap_or_else(|_| serde_json::json!({})),
            outcome: None,
            handle: None,
            lock_releaser: None,
            mutating: false,
            finished: false,
        }
    }

    fn mcp_terminal(&self, outcome: InvocationOutcome, content: impl Into<String>) -> ExecutedCall {
        let executed = ExecutedCall::terminal(&self.name, outcome, content);
        match &self.origin {
            Some(origin) => executed.with_mcp_identity(origin, &self.args, false),
            None => executed,
        }
    }
}

enum TaskOutcome {
    Finished(Box<ExecutedCall>),
    Panic,
}

struct Completion {
    call_id: String,
    result: TaskOutcome,
}

struct PanicNotify {
    call_id: String,
    done_tx: mpsc::UnboundedSender<Completion>,
    disarmed: bool,
}

impl Drop for PanicNotify {
    fn drop(&mut self) {
        if !self.disarmed && std::thread::panicking() {
            let _ = self.done_tx.send(Completion {
                call_id: self.call_id.clone(),
                result: TaskOutcome::Panic,
            });
        }
    }
}

struct UnattachedPump {
    slot: Arc<std::sync::Mutex<Option<JoinHandle<()>>>>,
}

impl Drop for UnattachedPump {
    fn drop(&mut self) {
        if let Ok(mut lock) = self.slot.lock() {
            if let Some(handle) = lock.take() {
                handle.abort();
            }
        }
    }
}

impl UnattachedPump {
    fn take(&mut self) -> Option<JoinHandle<()>> {
        self.slot.lock().ok().and_then(|mut lock| lock.take())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
        if let Some(releaser) = self.lock_releaser.take() {
            releaser.release_if_active();
        }
    }
}

fn mutation_lock_key(
    tool: &RegisteredTool,
    cwd: &std::path::Path,
    args: &serde_json::Value,
) -> MutationLockKey {
    match &tool.origin {
        ToolOrigin::Mcp { .. } => MutationLockKey::Exclusive,
        ToolOrigin::Builtin | ToolOrigin::SkillLoader => match tool.tool.id() {
            "read_file" => lock_shared_path_key(cwd, args, &["target_file"]),
            "list_dir" => lock_shared_path_key(cwd, args, &["target_directory"]),
            "grep" => {
                let path = match args.get("path").and_then(serde_json::Value::as_str) {
                    Some(raw) if !raw.is_empty() => resolve_path(cwd, raw),
                    _ => cwd.to_path_buf(),
                };
                MutationLockKey::SharedPath(normalize_path(path).to_string_lossy().into_owned())
            }
            "write_file" => lock_write_path_key(cwd, args, &["path"]),
            "search_replace" => lock_write_path_key(cwd, args, &["file_path", "path"]),
            "todo_write"
            | "load_skill"
            | "get_task_output"
            | "kill_task"
            | "spawn_agent"
            | "send_agent_message"
            | "wait_agent"
            | "interrupt_agent"
            | "list_agents" => MutationLockKey::None,
            "bash" | _ => MutationLockKey::Exclusive,
        },
    }
}

fn lock_shared_path_key(
    cwd: &std::path::Path,
    args: &serde_json::Value,
    keys: &[&str],
) -> MutationLockKey {
    for key in keys {
        if let Some(raw) = args.get(*key).and_then(serde_json::Value::as_str) {
            if !raw.is_empty() {
                return MutationLockKey::SharedPath(
                    normalize_path(resolve_path(cwd, raw))
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    MutationLockKey::None
}

fn lock_write_path_key(
    cwd: &std::path::Path,
    args: &serde_json::Value,
    keys: &[&str],
) -> MutationLockKey {
    for key in keys {
        if let Some(raw) = args.get(*key).and_then(serde_json::Value::as_str) {
            if !raw.is_empty() {
                return MutationLockKey::WritePath(
                    normalize_path(resolve_path(cwd, raw))
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    MutationLockKey::Exclusive
}

fn reserve_mutation_lock(
    lock: &tools::FileOpLock,
    key: &MutationLockKey,
) -> Option<PendingFileOpLock> {
    match key {
        MutationLockKey::None => None,
        MutationLockKey::SharedPath(path) => Some(lock.reserve_shared_path(path)),
        MutationLockKey::WritePath(path) => Some(lock.reserve_write_path(path)),
        MutationLockKey::Exclusive => Some(lock.reserve_exclusive()),
    }
}

pub async fn fail_truncated_tool_calls(
    calls: Vec<ToolCall>,
    ctx: &TurnCtx,
    tools: &tools::ToolSnapshot,
) -> ToolBatch {
    fail_truncated_tool_calls_with_prepared(calls, ctx, tools, &std::collections::HashSet::new())
        .await
}

pub async fn fail_truncated_tool_calls_with_prepared(
    calls: Vec<ToolCall>,
    ctx: &TurnCtx,
    tools: &tools::ToolSnapshot,
    already_prepared: &std::collections::HashSet<String>,
) -> ToolBatch {
    for call in &calls {
        if !already_prepared.contains(&call.id) {
            emit_prepared(ctx, call, tools);
        }
        let content = format!(
            "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
            call.name
        );
        let executed = ExecutedCall::terminal(&call.name, InvocationOutcome::Failed, content);
        let _ = ctx.events.send(SessionEvent::tool_finished(
            call.id.clone(),
            call.name.clone(),
            executed.outcome,
            executed.summary.clone(),
            executed.preview.clone(),
            executed.preview_truncated,
            executed.display.clone(),
        ));
        if let Err(error) = push_tool_result(
            ctx,
            &call.id,
            executed.content,
            Vec::new(),
            executed.display.as_ref(),
            false,
            InvocationOutcome::Failed,
        )
        .await
        {
            return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
        }
    }
    ToolBatch::Continue
}

enum EarlyState {
    Ready(ExecutedCall),
    Running {
        handle: JoinHandle<()>,
        lock_releaser: Option<FileOpLockReleaser>,
    },
    Rejected { tool_name: String },
    Cancelled,
    NotPreflighted,
}

struct EarlyDispatched {
    call: ToolCall,
    state: EarlyState,
}

fn is_early_eligible(name: &str, tools: &tools::ToolSnapshot) -> bool {
    match tools.get(name) {
        Some(registered) => {
            registered.origin == ToolOrigin::Builtin
                && matches!(name, "read_file" | "grep" | "list_dir")
        }
        None => false,
    }
}

fn spawn_prepared_call(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    tools: &tools::ToolSnapshot,
    done_tx: &mpsc::UnboundedSender<Completion>,
    running_handles: &Arc<std::sync::Mutex<Vec<(tokio::task::AbortHandle, Option<FileOpLockReleaser>)>>>,
    prepared: Box<PreparedCall>,
) -> (JoinHandle<()>, Option<FileOpLockReleaser>, bool) {
    let mutating = is_mutating_slot(&prepared.call.name, &prepared.lock_key);
    let pending_lock = reserve_mutation_lock(ctx.bridge.file_op_lock(), &prepared.lock_key);
    let lock_releaser = (!mutating)
        .then(|| pending_lock.as_ref().map(PendingFileOpLock::releaser))
        .flatten();

    let ctx_task = ctx.clone();
    let cancel_task = cancel.clone();
    let done_tx = done_tx.clone();
    let tools = tools.clone();
    let call_id = prepared.call.id.clone();
    let handle = tokio::spawn(async move {
        let mut panic_notify = PanicNotify {
            call_id: call_id.clone(),
            done_tx: done_tx.clone(),
            disarmed: false,
        };
        let executed =
            execute_prepared(ctx_task, *prepared, pending_lock, cancel_task, tools).await;
        panic_notify.disarmed = true;
        let _ = done_tx.send(Completion {
            call_id,
            result: TaskOutcome::Finished(Box::new(executed)),
        });
    });
    if let Ok(mut handles) = running_handles.lock() {
        handles.push((handle.abort_handle(), lock_releaser.clone()));
    }
    (handle, lock_releaser, mutating)
}

pub struct StreamToolDispatcher {
    ctx: TurnCtx,
    parent_cancel: CancellationToken,
    batch_cancel: CancellationToken,
    tools: tools::ToolSnapshot,
    hold_remaining: bool,
    pushed_ids: std::collections::HashSet<String>,
    prepared_ids: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    early_tx: Option<mpsc::UnboundedSender<ToolCall>>,
    worker_handle: Option<JoinHandle<Vec<EarlyDispatched>>>,
    done_tx: mpsc::UnboundedSender<Completion>,
    done_rx: Option<mpsc::UnboundedReceiver<Completion>>,
    running_handles: Arc<std::sync::Mutex<Vec<(tokio::task::AbortHandle, Option<FileOpLockReleaser>)>>>,
}

impl StreamToolDispatcher {
    pub fn new(
        ctx: &TurnCtx,
        cancel: &CancellationToken,
        tools: &tools::ToolSnapshot,
    ) -> Self {
        let batch_cancel = cancel.child_token();
        let (early_tx, mut early_rx) = mpsc::unbounded_channel::<ToolCall>();
        let (done_tx, done_rx) = mpsc::unbounded_channel::<Completion>();
        let prepared_ids = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let running_handles = Arc::new(std::sync::Mutex::new(Vec::new()));

        let worker_ctx = ctx.clone();
        let worker_cancel = batch_cancel.clone();
        let worker_tools = tools.clone();
        let worker_done_tx = done_tx.clone();
        let worker_prepared = Arc::clone(&prepared_ids);
        let worker_handles = Arc::clone(&running_handles);

        let worker_handle = tokio::spawn(async move {
            let mut dispatched = Vec::new();
            let mut halted = false;

            while let Some(call) = early_rx.recv().await {
                if halted || worker_cancel.is_cancelled() {
                    dispatched.push(EarlyDispatched {
                        call,
                        state: EarlyState::NotPreflighted,
                    });
                    continue;
                }

                ensure_prepared(&worker_ctx, &call, &worker_tools, &worker_prepared);

                let outcome = {
                    let preflight =
                        preflight_one(&call, &worker_ctx, &worker_cancel, &worker_tools);
                    tokio::pin!(preflight);
                    tokio::select! {
                        biased;
                        result = &mut preflight => result,
                        _ = worker_cancel.cancelled() => Preflight::Cancelled,
                    }
                };

                match outcome {
                    Preflight::Ready(executed) => {
                        dispatched.push(EarlyDispatched {
                            call,
                            state: EarlyState::Ready(executed),
                        });
                    }
                    Preflight::Cancelled => {
                        halted = true;
                        dispatched.push(EarlyDispatched {
                            call,
                            state: EarlyState::Cancelled,
                        });
                    }
                    Preflight::Rejected { tool_name } => {
                        halted = true;
                        dispatched.push(EarlyDispatched {
                            call,
                            state: EarlyState::Rejected { tool_name },
                        });
                    }
                    Preflight::Run(prepared) => {
                        let (handle, lock_releaser, _mutating) = spawn_prepared_call(
                            &worker_ctx,
                            &worker_cancel,
                            &worker_tools,
                            &worker_done_tx,
                            &worker_handles,
                            prepared,
                        );
                        dispatched.push(EarlyDispatched {
                            call,
                            state: EarlyState::Running {
                                handle,
                                lock_releaser,
                            },
                        });
                    }
                }
            }
            dispatched
        });

        Self {
            ctx: ctx.clone(),
            parent_cancel: cancel.clone(),
            batch_cancel,
            tools: tools.clone(),
            hold_remaining: false,
            pushed_ids: std::collections::HashSet::new(),
            prepared_ids,
            early_tx: Some(early_tx),
            worker_handle: Some(worker_handle),
            done_tx,
            done_rx: Some(done_rx),
            running_handles,
        }
    }

    pub fn push(&mut self, call: ToolCall) {
        let repaired = repaired_tool_arguments(&call.arguments)
            .unwrap_or_else(|| call.arguments.clone());
        let call = ToolCall {
            id: call.id,
            name: call.name,
            arguments: repaired,
        };
        if !self.pushed_ids.insert(call.id.clone()) {
            return;
        }
        if !self.hold_remaining && is_early_eligible(&call.name, &self.tools) {
            if let Some(tx) = &self.early_tx {
                if tx.send(call.clone()).is_ok() {
                    return;
                }
            }
        }
        self.hold_remaining = true;
    }

    pub fn was_prepared(&self, call_id: &str) -> bool {
        self.prepared_ids
            .lock()
            .map(|set| set.contains(call_id))
            .unwrap_or(false)
    }

    pub fn prepared_call_ids(&self) -> std::collections::HashSet<String> {
        self.prepared_ids
            .lock()
            .map(|set| set.clone())
            .unwrap_or_default()
    }

    pub async fn abort_discard(mut self) -> std::collections::HashSet<String> {
        self.batch_cancel.cancel();
        drop(self.early_tx.take());
        if let Some(handle) = self.worker_handle.take() {
            handle.abort();
            let _ = handle.await;
        }
        if let Ok(mut handles) = self.running_handles.lock() {
            for (abort_handle, releaser) in handles.drain(..) {
                abort_handle.abort();
                if let Some(r) = releaser {
                    r.release_if_active();
                }
            }
        }
        self.prepared_call_ids()
    }

    pub async fn finish_batch(mut self, final_calls: Vec<ToolCall>) -> ToolBatch {
        drop(self.early_tx.take());
        let early_slots = if let Some(handle) = self.worker_handle.take() {
            handle.await.unwrap_or_default()
        } else {
            Vec::new()
        };

        restore_agents_md_history(&self.ctx).await;

        let mut early_map: std::collections::HashMap<String, EarlyDispatched> =
            std::collections::HashMap::new();
        for slot in early_slots {
            early_map.insert(slot.call.id.clone(), slot);
        }

        let final_ids: std::collections::HashSet<&str> =
            final_calls.iter().map(|c| c.id.as_str()).collect();
        for (id, slot) in &mut early_map {
            if !final_ids.contains(id.as_str()) {
                if let EarlyState::Running { handle, ref mut lock_releaser } = &mut slot.state {
                    handle.abort();
                    if let Some(releaser) = lock_releaser.take() {
                        releaser.release_if_active();
                    }
                }
            }
        }

        struct ReconciledItem {
            call: ToolCall,
            early_state: Option<EarlyState>,
        }

        let mut reconciled = Vec::with_capacity(final_calls.len());
        for call in final_calls {
            if let Some(early) = early_map.remove(&call.id) {
                let final_args = repaired_tool_arguments(&call.arguments)
                    .unwrap_or_else(|| call.arguments.clone());
                if final_args != early.call.arguments {
                    let _ = self.ctx.events.send(SessionEvent::Notice {
                        text: format!(
                            "Tool call \"{}\" (id: {}) argument mismatch between stream and final response; keeping streamed version",
                            call.name, call.id
                        ),
                    });
                }
                reconciled.push(ReconciledItem {
                    call: early.call,
                    early_state: Some(early.state),
                });
            } else {
                let repaired = repaired_tool_arguments(&call.arguments)
                    .unwrap_or_else(|| call.arguments.clone());
                reconciled.push(ReconciledItem {
                    call: ToolCall {
                        id: call.id,
                        name: call.name,
                        arguments: repaired,
                    },
                    early_state: None,
                });
            }
        }

        let calls_len = reconciled.len();
        let reconciled_names: Vec<String> =
            reconciled.iter().map(|item| item.call.name.clone()).collect();
        let done_rx = self
            .done_rx
            .take()
            .expect("done_rx must be present on finish_batch");
        let mut coord = Coordinator {
            slots: reconciled
                .iter()
                .map(|item| Slot::pending(&item.call, &self.tools))
                .collect(),
            ctx: &self.ctx,
            done_rx,
        };
        for item in &reconciled {
            ensure_prepared(&self.ctx, &item.call, &self.tools, &self.prepared_ids);
        }

        let mut force_cancel = false;
        let mut stop = false;

        for (index, mut item) in reconciled.into_iter().enumerate() {
            match item.early_state.take() {
                Some(EarlyState::Ready(executed)) => {
                    coord.finish_once(index, executed);
                }
                Some(EarlyState::Running { handle, lock_releaser }) => {
                    coord.slots[index].mutating = false;
                    coord.slots[index].lock_releaser = lock_releaser;
                    coord.slots[index].handle = Some(handle);
                }
                Some(EarlyState::Rejected { tool_name }) => {
                    stop = true;
                    let denied = coord.slots[index]
                        .mcp_terminal(InvocationOutcome::Denied, user_rejected_message(&tool_name));
                    coord.finish_once(index, denied);
                    for rest in index + 1..calls_len {
                        let skipped = coord.slots[rest].mcp_terminal(
                            InvocationOutcome::Skipped,
                            skipped_after_rejection_message(&reconciled_names[rest]),
                        );
                        coord.finish_once(rest, skipped);
                    }
                    break;
                }
                Some(EarlyState::Cancelled) => {
                    force_cancel = true;
                    let executed =
                        coord.slots[index].mcp_terminal(InvocationOutcome::Cancelled, "cancelled");
                    coord.finish_once(index, executed);
                    finish_unstarted(
                        &mut coord,
                        index + 1,
                        InvocationOutcome::Cancelled,
                        "cancelled",
                    );
                    break;
                }
                None | Some(EarlyState::NotPreflighted) => {
                    if self.batch_cancel.is_cancelled() || self.parent_cancel.is_cancelled() {
                        force_cancel = true;
                        finish_unstarted(
                            &mut coord,
                            index,
                            InvocationOutcome::Cancelled,
                            "cancelled",
                        );
                        break;
                    }
                    let preflight =
                        preflight_one(&item.call, &self.ctx, &self.batch_cancel, &self.tools);
                    tokio::pin!(preflight);
                    let outcome = loop {
                        tokio::select! {
                            biased;
                            result = &mut preflight => break result,
                            Some(completion) = coord.done_rx.recv() => {
                                coord.apply_completion(completion);
                            }
                        }
                    };

                    match outcome {
                        Preflight::Ready(executed) => coord.finish_once(index, executed),
                        Preflight::Cancelled => {
                            force_cancel = true;
                            let executed = coord.slots[index]
                                .mcp_terminal(InvocationOutcome::Cancelled, "cancelled");
                            coord.finish_once(index, executed);
                            finish_unstarted(
                                &mut coord,
                                index + 1,
                                InvocationOutcome::Cancelled,
                                "cancelled",
                            );
                            break;
                        }
                        Preflight::Rejected { tool_name } => {
                            stop = true;
                            let denied = coord.slots[index]
                                .mcp_terminal(InvocationOutcome::Denied, user_rejected_message(&tool_name));
                            coord.finish_once(index, denied);
                            for rest in index + 1..calls_len {
                                let skipped = coord.slots[rest].mcp_terminal(
                                    InvocationOutcome::Skipped,
                                    skipped_after_rejection_message(&reconciled_names[rest]),
                                );
                                coord.finish_once(rest, skipped);
                            }
                            break;
                        }
                        Preflight::Run(prepared) => {
                            let ordered_todo = prepared.call.name == "todo_write";
                            let (handle, lock_releaser, mutating) = spawn_prepared_call(
                                &self.ctx,
                                &self.batch_cancel,
                                &self.tools,
                                &self.done_tx,
                                &self.running_handles,
                                prepared,
                            );
                            coord.slots[index].mutating = mutating;
                            coord.slots[index].lock_releaser = lock_releaser;
                            coord.slots[index].handle = Some(handle);
                            if ordered_todo {
                                coord.wait_for_slot(index).await;
                            }
                        }
                    }
                }
            }
        }

        drop(self.done_tx);
        coord.wait_remaining(&self.batch_cancel, force_cancel).await;
        persist_slots(
            coord.slots,
            &self.ctx,
            force_cancel
                || stop
                || self.batch_cancel.is_cancelled()
                || self.parent_cancel.is_cancelled(),
        )
        .await
    }
}

pub async fn execute_tool_calls(
    calls: Vec<ToolCall>,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    tools: &tools::ToolSnapshot,
) -> ToolBatch {
    let mut dispatcher = StreamToolDispatcher::new(ctx, cancel, tools);
    for call in &calls {
        dispatcher.push(call.clone());
    }
    dispatcher.finish_batch(calls).await
}

fn ensure_prepared(
    ctx: &TurnCtx,
    call: &ToolCall,
    tools: &tools::ToolSnapshot,
    prepared_ids: &std::sync::Mutex<std::collections::HashSet<String>>,
) {
    let should_emit = prepared_ids
        .lock()
        .map(|mut set| set.insert(call.id.clone()))
        .unwrap_or(true);
    if should_emit {
        emit_prepared(ctx, call, tools);
    }
}

fn emit_prepared(ctx: &TurnCtx, call: &ToolCall, tools: &tools::ToolSnapshot) {
    let parsed = serde_json::from_str::<serde_json::Value>(&call.arguments).ok();
    let registered = tools.get(&call.name);
    let display = match (registered.as_ref(), parsed.as_ref()) {
        (Some(registered), Some(args)) => started_display_for(&registered.origin, &call.name, args),
        (_, Some(args)) => started_display(&call.name, args),
        _ => None,
    };
    let summary = if let Some(ToolDisplayData::Mcp(mcp)) = &display {
        mcp_header_summary(&mcp.server, &mcp.tool, MCP_STATUS_RUNNING)
    } else if let Some(ToolDisplayData::Skill(skill)) = &display {
        skill_header_summary(&skill.name, tools::SKILL_STATUS_LOADING)
    } else {
        match &parsed {
            Some(args) => {
                history_summary(&ctx.cwd, &call.name, args).unwrap_or_else(|| call.name.clone())
            }
            None => call.name.clone(),
        }
    };
    let _ = ctx.events.send(SessionEvent::ToolCallPrepared {
        call_id: call.id.clone(),
        name: call.name.clone(),
        summary,
        display,
    });
}

fn finish_unstarted(
    coord: &mut Coordinator<'_>,
    from: usize,
    outcome: InvocationOutcome,
    content: &str,
) {
    for index in from..coord.slots.len() {
        if coord.slots[index].handle.is_none() && !coord.slots[index].finished {
            let executed = coord.slots[index].mcp_terminal(outcome, content);
            coord.finish_once(index, executed);
        }
    }
}

struct Coordinator<'a> {
    slots: Vec<Slot>,
    ctx: &'a TurnCtx,
    done_rx: mpsc::UnboundedReceiver<Completion>,
}

impl Coordinator<'_> {
    async fn wait_for_slot(&mut self, index: usize) {
        while !self.slots[index].finished {
            let completion = self
                .done_rx
                .recv()
                .await
                .expect("tool completion channel is held by the coordinator");
            self.apply_completion(completion);
        }
    }

    fn finish_once(&mut self, index: usize, executed: ExecutedCall) {
        let slot = &mut self.slots[index];
        if slot.finished {
            return;
        }
        slot.finished = true;
        debug_assert_eq!(
            executed.ok,
            executed.outcome == InvocationOutcome::Succeeded
        );
        if slot.name == "todo_write" && executed.ok {
            if let Some(snapshot) = &executed.todo_list {
                let _ = self.ctx.events.send(SessionEvent::TodosUpdated {
                    items: snapshot.items.clone(),
                    prompt_text: executed.content.clone(),
                    generation: snapshot.generation,
                });
            }
        }
        let _ = self.ctx.events.send(SessionEvent::tool_finished(
            slot.id.clone(),
            slot.name.clone(),
            executed.outcome,
            executed.summary.clone(),
            executed.preview.clone(),
            executed.preview_truncated,
            executed.display.clone(),
        ));
        slot.outcome = Some(executed);
    }

    fn apply_completion(&mut self, completion: Completion) {
        let Some(index) = self.slots.iter().position(|s| s.id == completion.call_id) else {
            return;
        };
        match completion.result {
            TaskOutcome::Finished(executed) => self.finish_once(index, *executed),
            TaskOutcome::Panic => {
                let executed = self.slots[index]
                    .mcp_terminal(InvocationOutcome::Failed, "tool task panicked");
                self.finish_once(index, executed);
            }
        }
    }

    async fn wait_remaining(&mut self, cancel: &CancellationToken, force_cancel: bool) {
        if force_cancel || cancel.is_cancelled() {
            self.harvest_all().await;
            self.finish_leftovers_cancelled();
            self.join_leftover_handles().await;
            return;
        }
        while self.slots.iter().any(|slot| !slot.finished) {
            tokio::select! {
                _ = cancel.cancelled() => {
                    self.harvest_all().await;
                    self.finish_leftovers_cancelled();
                    break;
                }
                completion = self.done_rx.recv() => {
                    match completion {
                        Some(completion) => self.apply_completion(completion),
                        None => break,
                    }
                }
            }
        }
        self.join_leftover_handles().await;
        self.finish_leftovers_cancelled();
    }

    async fn harvest_all(&mut self) {
        for index in 0..self.slots.len() {
            self.harvest_or_cancel(index).await;
        }
    }

    fn finish_leftovers_cancelled(&mut self) {
        for index in 0..self.slots.len() {
            if !self.slots[index].finished {
                let executed =
                    self.slots[index].mcp_terminal(InvocationOutcome::Cancelled, "cancelled");
                self.finish_once(index, executed);
            }
        }
    }

    async fn join_leftover_handles(&mut self) {
        for index in 0..self.slots.len() {
            if let Some(handle) = self.slots[index].handle.take() {
                let joined = handle.await;
                if !self.slots[index].finished {
                    self.ingest_join(index, joined);
                }
            }
        }
    }

    async fn harvest_or_cancel(&mut self, index: usize) {
        let Some(mut handle) = self.slots[index].handle.take() else {
            return;
        };
        if self.slots[index].finished {
            let _ = handle.await;
            return;
        }
        if self.slots[index].mutating {
            let joined = handle.await;
            self.ingest_join(index, joined);
            return;
        }
        handle.abort();
        tokio::select! {
            biased;
            joined = &mut handle => self.ingest_join(index, joined),
            _ = std::future::ready(()) => {
                if !self.slots[index].finished {
                    let executed = self.slots[index]
                        .mcp_terminal(InvocationOutcome::Cancelled, "cancelled");
                    self.finish_once(index, executed);
                }
                if let Some(r) = self.slots[index].lock_releaser.take() {
                    r.release_if_active();
                }
            }
        }
    }

    fn ingest_join(&mut self, index: usize, joined: Result<(), tokio::task::JoinError>) {
        while let Ok(completion) = self.done_rx.try_recv() {
            self.apply_completion(completion);
        }
        if self.slots[index].finished {
            return;
        }
        match joined {
            Ok(()) => {
                let executed =
                    self.slots[index].mcp_terminal(InvocationOutcome::Cancelled, "cancelled");
                self.finish_once(index, executed);
            }
            Err(error) => {
                if error.is_panic() {
                    self.apply_completion(Completion {
                        call_id: self.slots[index].id.clone(),
                        result: TaskOutcome::Panic,
                    });
                } else if !self.slots[index].finished {
                    let executed =
                        self.slots[index].mcp_terminal(InvocationOutcome::Cancelled, "cancelled");
                    self.finish_once(index, executed);
                }
            }
        }
    }
}

fn user_rejected_message(tool_name: &str) -> String {
    format!("User rejected the execution for tool `{tool_name}`")
}

fn skipped_after_rejection_message(tool_name: &str) -> String {
    format!("Tool execution cancelled due to earlier permission rejection for tool `{tool_name}`")
}

fn parse_tool_arguments(arguments: &str) -> Result<serde_json::Value, String> {
    if let Some(text) = repaired_tool_arguments(arguments) {
        return serde_json::from_str(&text)
            .map_err(|error| format!("invalid tool arguments: {error}"));
    }
    match serde_json::from_str(arguments) {
        Ok(args) => Ok(args),
        Err(error) => Err(format!("invalid tool arguments: {error}")),
    }
}

pub(crate) fn evaluate_effective_policy(
    policy: &SessionPolicy,
    tool_name: &str,
    accesses: &[ToolAccess],
    cwd: &std::path::Path,
) -> (PolicyEvaluation, Option<String>) {
    let enforceability = (tool_name == "bash")
        .then(|| policy.bash_verdict())
        .flatten();
    let evaluated = policy.policy.evaluate_all(accesses, cwd);
    let verdict = enforceability.or(evaluated.verdict.clone());
    let outside_boundary = is_edit_tool(tool_name)
        && policy.enforce_workspace_boundary
        && accesses.iter().any(|a| {
            matches!(a, ToolAccess::Edit(p) if !within_write_boundary(p, cwd, &policy.writable_roots))
        });
    if let Some(PolicyVerdict::Deny(reason)) = &verdict {
        return (evaluated, Some(format!("permission denied: {reason}")));
    }
    if outside_boundary {
        return (
            evaluated,
            Some("permission denied: path is outside configured writable roots".into()),
        );
    }
    (evaluated, None)
}

async fn preflight_one(
    call: &ToolCall,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    tools: &tools::ToolSnapshot,
) -> Preflight {
    let args: serde_json::Value = match parse_tool_arguments(&call.arguments) {
        Ok(args) => args,
        Err(message) => {
            return Preflight::Ready(ExecutedCall::terminal(
                &call.name,
                InvocationOutcome::Failed,
                message,
            ));
        }
    };

    let Some(registered) = tools.get(&call.name) else {
        return Preflight::Ready(ExecutedCall::terminal(
            &call.name,
            InvocationOutcome::Failed,
            format!("unknown tool: {}", call.name),
        ));
    };
    let prepared = match registered.prepare_access(&ctx.cwd, args.clone()) {
        Ok(prepared) => prepared,
        Err(error) => {
            return Preflight::Ready(
                ExecutedCall::terminal(&call.name, InvocationOutcome::Failed, error.to_string())
                    .with_mcp_identity(&registered.origin, &args, false),
            );
        }
    };
    let invocation = prepared.invocation;
    let args = match &invocation {
        PreparedInvocation::ToolArgs(value) => value.clone(),
        PreparedInvocation::Skill(_) => args,
    };
    let accesses = prepared.accesses;
    let effective_policy = ctx.effective_policy();
    let (evaluated, denied) =
        evaluate_effective_policy(&effective_policy, &call.name, &accesses, &ctx.cwd);
    if let Some(reason) = denied {
        return Preflight::Ready(
            ExecutedCall::terminal(&call.name, InvocationOutcome::Denied, reason)
                .with_mcp_identity(&registered.origin, &args, false),
        );
    }
    let verdict = evaluated.verdict.clone();

    let tool_ctx = guarded_context(
        ctx,
        &effective_policy,
        cancel,
        None,
        ReadGuardPhase::Preview,
    );
    let preview = permission_preview_for(&tool_ctx, &call.id, &registered, &args).await;
    let summary = preview.summary.clone();
    let grant = grant_for_registered(&ctx.cwd, &registered, &args);

    let forced_ask = matches!(verdict, Some(PolicyVerdict::Ask(_))) && !ctx.permission.bypass();
    let decision = match &verdict {
        Some(PolicyVerdict::Allow) => PermissionDecision::Allow,
        _ => {
            let auto = !forced_ask
                && (is_auto_allow(&call.name)
                    || ctx.permission.bypass()
                    || (ctx.permission.accept_edits() && is_edit_tool(&call.name))
                    || grant.as_ref().is_some_and(|g| ctx.permission.is_granted(g)));
            if auto {
                PermissionDecision::Allow
            } else {
                let _ = ctx.events.send(SessionEvent::ToolPhaseChanged {
                    call_id: call.id.clone(),
                    phase: InvocationPhase::AwaitingPermission,
                });
                tokio::select! {
                    _ = cancel.cancelled() => PermissionDecision::Cancelled,
                    decision = ctx.permission.request_preview(&call.name, &preview, grant.clone()) => decision,
                }
            }
        }
    };

    match decision {
        PermissionDecision::Allow => Preflight::Run(Box::new(PreparedCall {
            lock_key: mutation_lock_key(&registered, &ctx.cwd, &args),
            call: call.clone(),
            args,
            accesses,
            summary,
            evaluated,
            origin: registered.origin.clone(),
            invocation,
        })),
        PermissionDecision::AllowSession => {
            if let Some(g) = grant {
                ctx.permission.grant(g);
            }
            Preflight::Run(Box::new(PreparedCall {
                lock_key: mutation_lock_key(&registered, &ctx.cwd, &args),
                call: call.clone(),
                args,
                accesses,
                summary,
                evaluated,
                origin: registered.origin.clone(),
                invocation,
            }))
        }
        PermissionDecision::Deny => Preflight::Rejected {
            tool_name: call.name.clone(),
        },
        PermissionDecision::Cancelled => Preflight::Cancelled,
    }
}

fn cancelled_execution(name: &str, origin: &ToolOrigin, args: &serde_json::Value) -> ExecutedCall {
    ExecutedCall::terminal(name, InvocationOutcome::Cancelled, "cancelled")
        .with_mcp_identity(origin, args, false)
}

async fn execute_prepared(
    ctx: TurnCtx,
    prepared: PreparedCall,
    pending_lock: Option<PendingFileOpLock>,
    cancel: CancellationToken,
    tools: tools::ToolSnapshot,
) -> ExecutedCall {
    let name = prepared.call.name.clone();
    let call_id = prepared.call.id.clone();
    let _ = ctx.events.send(SessionEvent::ToolPhaseChanged {
        call_id: call_id.clone(),
        phase: InvocationPhase::WaitingForExecution,
    });
    let _lock = match pending_lock {
        Some(pending) => tokio::select! {
            _ = cancel.cancelled() => return cancelled_execution(&name, &prepared.origin, &prepared.args),
            guard = pending.wait() => Some(guard),
        },
        None => None,
    };
    if cancel.is_cancelled() {
        return cancelled_execution(&name, &prepared.origin, &prepared.args);
    }

    let effective_policy = ctx.effective_policy();
    let (_, denied) =
        evaluate_effective_policy(&effective_policy, &name, &prepared.accesses, &ctx.cwd);
    if let Some(reason) = denied {
        return ExecutedCall::terminal(&name, InvocationOutcome::Denied, reason)
            .with_mcp_identity(&prepared.origin, &prepared.args, false);
    }

    let approved = ApprovedAccessSet::for_call(
        &prepared.call.id,
        &prepared.call.name,
        &prepared.evaluated.ask_matches,
    );
    let started = started_display_for(&prepared.origin, &name, &prepared.args);
    let started_summary = if let Some(ToolDisplayData::Mcp(mcp)) = &started {
        mcp_header_summary(&mcp.server, &mcp.tool, MCP_STATUS_RUNNING)
    } else if let Some(ToolDisplayData::Skill(skill)) = &started {
        skill_header_summary(&skill.name, tools::SKILL_STATUS_LOADING)
    } else {
        prepared.summary
    };
    let _ = ctx.events.send(SessionEvent::ToolPhaseChanged {
        call_id: call_id.clone(),
        phase: InvocationPhase::Running,
    });
    let _ = ctx.events.send(SessionEvent::ToolStarted {
        call_id: call_id.clone(),
        name: name.clone(),
        summary: started_summary,
        display: started,
    });
    let (out_tx, mut out_rx) = mpsc::channel::<ToolOutputDelta>(TOOL_OUTPUT_CHANNEL_CAPACITY);
    let events = ctx.events.clone();
    let pump_call_id = call_id.clone();
    let pump_name = name.clone();
    let pump_handle = tokio::spawn(async move {
        while let Some(delta) = out_rx.recv().await {
            let _ = events.send(SessionEvent::ToolOutputDelta {
                call_id: pump_call_id.clone(),
                name: pump_name.clone(),
                text: delta.text,
            });
        }
    });
    let pump_slot = Arc::new(std::sync::Mutex::new(Some(pump_handle)));
    let mut pump = UnattachedPump {
        slot: pump_slot.clone(),
    };
    let change_turn_id = ctx
        .change_turn
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    let current_turn_id = ctx
        .current_turn_id
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .or_else(|| (!change_turn_id.is_empty()).then(|| change_turn_id.clone()));
    struct CallOriginGuard {
        taint: Arc<crate::subagents::CallerTaintSession>,
        turn_id: Option<String>,
        call_id: String,
    }
    impl Drop for CallOriginGuard {
        fn drop(&mut self) {
            let _ = self
                .taint
                .take_call_origin(self.turn_id.as_deref(), &self.call_id);
        }
    }
    let is_agent_coord_call = matches!(
        prepared.call.name.as_str(),
        "spawn_agent" | "send_agent_message" | "interrupt_agent"
    );
    let _call_origin_guard = if is_agent_coord_call {
        ctx.caller_taint.as_ref().map(|taint| {
            let _ = taint.bind_dispatch_origin(
                current_turn_id.as_deref(),
                &call_id,
                !change_turn_id.is_empty(),
            );
            CallOriginGuard {
                taint: Arc::clone(taint),
                turn_id: current_turn_id.clone(),
                call_id: call_id.clone(),
            }
        })
    } else {
        None
    };
    let tool_ctx = guarded_context(
        &ctx,
        &effective_policy,
        &cancel,
        Some(out_tx),
        ReadGuardPhase::Execute(approved),
    )
    .with_call_id(call_id.clone())
    .with_turn_id(current_turn_id)
    .with_output_pump_slot(Some(pump_slot.clone()))
    .with_change_call(tools::FileChangeCall {
        executor_session_id: ctx.executor_session_id.clone(),
        turn_id: change_turn_id,
        call_id: call_id.clone(),
    });
    let result = match prepared.invocation {
        PreparedInvocation::ToolArgs(args) => tools.call(tool_ctx, &prepared.call.name, args).await,
        PreparedInvocation::Skill(skill) => {
            let result = LoadSkillTool::run_prepared(&tool_ctx, skill).await;
            drop(tool_ctx);
            result
        }
    };
    let took_background_pump = match pump.take() {
        Some(handle) => {
            let _ = handle.await;
            false
        }
        None => true,
    };
    if (prepared.call.name == "bash" && took_background_pump)
        || pump_task_id(&prepared.call.name, &result, &ctx.bridge.tasks).is_some()
    {
        ctx.rewind.mark_taint(chat::rewind::CheckpointTaint::BackgroundTask);
    }
    let mut executed = ExecutedCall::from_result(&name, result, &prepared.origin, &prepared.args);
    executed.discovery_targets = discovery_targets(&ctx, &name, &prepared.accesses);
    executed
}

async fn persist_slots(mut slots: Vec<Slot>, ctx: &TurnCtx, cancelled: bool) -> ToolBatch {
    let mut discovered = Vec::new();
    for slot in &mut slots {
        if let Some(handle) = slot.handle.take() {
            let _ = handle.await;
        }
        if let Some(outcome) = &mut slot.outcome {
            for target in &outcome.discovery_targets {
                discovered.extend(ctx.bridge.discover_agents_md(target));
            }
        }
    }
    for slot in &slots {
        let executed = slot.outcome.as_ref();
        let content = executed
            .map(|outcome| outcome.content.as_str())
            .unwrap_or("cancelled");
        let display = executed.and_then(|outcome| outcome.display.as_ref());
        let ok = executed.is_some_and(|outcome| outcome.ok);
        let outcome = executed
            .map(|executed| executed.outcome)
            .unwrap_or(InvocationOutcome::Cancelled);
        let images = match executed {
            Some(executed) => executed.images.clone(),
            None => Vec::new(),
        };
        if let Err(error) = push_tool_result(
            ctx,
            &slot.id,
            content.to_string(),
            images,
            display,
            ok,
            outcome,
        )
        .await
        {
            if cancelled {
                let message = format!("failed to persist cancellation: {error}");
                let _ = ctx.events.send(SessionEvent::Error {
                    message: message.clone(),
                });
                return ToolBatch::Stop(TurnOutcome::Error { message });
            }
            return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
        }
        let terminal_ids = terminal_task_ids_from_slot(slot);
        if !terminal_ids.is_empty() {
            let prompt_index = ctx
                .change_turn
                .lock()
                .ok()
                .and_then(|t| t.parse::<u64>().ok());
            ctx.tasks_coordinator
                .lock()
                .unwrap()
                .on_terminal_tool_result_persisted(
                    &terminal_ids,
                    &slot.id,
                    prompt_index,
                    &ctx.bridge.tasks,
                );
        }
    }
    if let Err(error) = persist_agents_md_reminder(ctx, &discovered).await {
        return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
    }
    if cancelled {
        ToolBatch::Stop(TurnOutcome::Cancelled)
    } else {
        ToolBatch::Continue
    }
}

fn guarded_context(
    ctx: &TurnCtx,
    effective_policy: &tools::SessionPolicy,
    cancel: &CancellationToken,
    output: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    phase: ReadGuardPhase,
) -> ToolContext {
    let mut context = ToolContext::new(ctx.cwd.clone(), cancel.clone())
        .with_output(output)
        .with_read_phase(phase)
        .with_guards(
            Some(ReadPathGuard::from_policy(effective_policy, ctx.cwd.clone())),
            Some(WritePathGuard::from_policy(effective_policy, ctx.cwd.clone())),
        );
    if let Some(ledger) = &ctx.changes {
        context = context.with_changes(Arc::clone(ledger) as Arc<dyn tools::FileChangeObserver>);
    }
    match ctx.chat.image_store() {
        Some(store) => context.with_image_store(store),
        None => context,
    }
}

async fn persist_agents_md_reminder(
    ctx: &TurnCtx,
    discovered: &[std::path::PathBuf],
) -> chat::ChatResult<()> {
    if discovered.is_empty() {
        return Ok(());
    }
    ctx.chat
        .push_system_reminder(format_agents_md_discovery_reminder(discovered))
        .await
}

fn pump_task_id(name: &str, result: &ToolRunResult, tasks: &TaskRegistry) -> Option<String> {
    if let Some(ToolDisplayData::Execute(display)) = &result.display {
        if let Some(id) = display.task_id.as_deref() {
            if tasks.snapshot(id).is_some() {
                return Some(id.to_string());
            }
        }
    }
    background_task_id(name, &result.prompt_text, tasks)
}

fn background_task_id(name: &str, prompt_text: &str, tasks: &TaskRegistry) -> Option<String> {
    if name != "bash" {
        return None;
    }
    let id = prompt_text
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("task_id: "))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)?;
    if tasks.snapshot(&id).is_some() {
        Some(id)
    } else {
        None
    }
}

async fn restore_agents_md_history(ctx: &TurnCtx) {
    if !ctx.bridge.agents_md_needs_history_restore() {
        return;
    }
    match ctx.chat.items().await {
        Ok(items) => {
            let mut paths = Vec::new();
            for item in items {
                let ConversationItem::SystemReminder(reminder) = item else {
                    continue;
                };
                let Some(found) = parse_agents_md_discovery_reminder(&reminder.content) else {
                    continue;
                };
                paths.extend(found);
            }
            if paths.is_empty() {
                ctx.bridge.mark_agents_md_history_restored();
            } else {
                ctx.bridge.restore_agents_md_reminded(paths);
            }
        }
        Err(_) => ctx.bridge.mark_agents_md_history_restored(),
    }
}

fn discovery_targets(
    ctx: &TurnCtx,
    name: &str,
    accesses: &[ToolAccess],
) -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();
    for access in accesses {
        match access {
            ToolAccess::Read(Some(path)) | ToolAccess::Edit(path) => paths.push(path.clone()),
            ToolAccess::Read(None) => paths.push(ctx.cwd.clone()),
            ToolAccess::Bash(_) | ToolAccess::Mcp { .. } => {}
        }
    }
    if name == "bash" {
        let shell_cwd = ctx
            .bridge
            .shell_state()
            .lock()
            .ok()
            .map(|state| state.cwd.clone())
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| ctx.cwd.clone());
        paths.push(shell_cwd);
    }
    paths
}

async fn push_tool_result(
    ctx: &TurnCtx,
    tool_call_id: &str,
    content: String,
    images: Vec<ImageRef>,
    display: Option<&ToolDisplayData>,
    ok: bool,
    outcome: InvocationOutcome,
) -> chat::ChatResult<()> {
    debug_assert_eq!(ok, outcome == InvocationOutcome::Succeeded);
    let display = display.map(serde_json::to_value).transpose()?;
    ctx.chat
        .push_tool_result(ToolResultItem {
            ok: Some(ok),
            tool_call_id: tool_call_id.to_string(),
            content,
            images,
            display,
            outcome: Some(outcome),
        })
        .await
}

fn terminal_task_ids_from_slot(slot: &Slot) -> Vec<String> {
    let mut terminal_ids = Vec::new();
    if slot.name == "get_task_output" || slot.name == "kill_task" {
        if let Some(executed) = slot.outcome.as_ref() {
            if executed.ok {
                if let Some(tools::ToolDisplayData::Task(display)) = &executed.display {
                    if executed.content_truncated && display.tasks.len() > 1 {
                        // No proof that every displayed task survived the model
                        // text truncation; leave all of them pending.
                        return terminal_ids;
                    }
                    for item in &display.tasks {
                        if !matches!(
                            item.status,
                            tools::ToolDisplayStatus::Running | tools::ToolDisplayStatus::NotFound
                        ) {
                            terminal_ids.push(item.id.clone());
                        }
                    }
                }
            }
        }
    }
    terminal_ids
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use chat::ChatStateHandle;
    use sampler::scripted_handle;
    use std::time::{Duration, Instant};

    use protocol::{ApiBackend, ConversationItem, ProviderScope, ToolCall};
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;
    use tools::{
        AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle, PermissionPolicy,
        PermissionRule, RuleAction, RuleTool, SessionPolicy, ToolBridge, ToolOrigin, ToolRunResult,
        MAX_DISPLAY_BYTES,
    };

    use super::{
        execute_tool_calls, tool_result_preview, StreamToolDispatcher, ToolBatch,
        TOOL_RESULT_PREVIEW_BYTES,
    };
    use crate::session::{
        session_event_channel, SessionEvent, SessionEventReceiver, TurnCtx, TurnOutcome,
    };

    async fn run_tool_calls(
        calls: Vec<ToolCall>,
        ctx: &TurnCtx,
        cancel: &CancellationToken,
    ) -> ToolBatch {
        let tools = ctx.bridge.snapshot();
        execute_tool_calls(calls, ctx, cancel, &tools).await
    }

    #[test]
    fn repaired_newline_arguments_parse_and_truncated_arguments_fail() {
        let mut arguments = r#"{"command":"echo hello"#.to_string();
        arguments.push('\n');
        arguments.push_str(r#"world"}"#);
        let args = super::parse_tool_arguments(&arguments).unwrap();
        assert_eq!(args["command"], "echo hello\nworld");
        let error = super::parse_tool_arguments(r#"{"command":"echo hello"#).unwrap_err();
        assert!(error.starts_with("invalid tool arguments:"));
        let array = super::parse_tool_arguments("[]").unwrap();
        assert!(array.is_array());
    }

    #[test]
    fn final_tool_preview_keeps_a_bounded_utf8_tail() {
        let content = format!("{}终", "x".repeat(TOOL_RESULT_PREVIEW_BYTES));
        let (preview, truncated) = tool_result_preview("list_dir", &content);
        assert!(truncated);
        assert!(preview.len() <= TOOL_RESULT_PREVIEW_BYTES);
        assert!(preview.ends_with('终'));
        assert_eq!(tool_result_preview("read_file", "secret body"), ("", false));
    }

    #[test]
    fn tool_result_prompt_text_clamped() {
        let prompt_text = "a".repeat(20 * 1024);
        let result = super::ExecutedCall::from_result(
            "grep",
            ToolRunResult::new(true, prompt_text, "summary"),
            &ToolOrigin::Builtin,
            &serde_json::json!({}),
        );
        assert!(result.content.len() <= MAX_DISPLAY_BYTES + 64);
        assert!(result.content.contains("truncated") || result.content.contains("…"));
    }

    #[test]
    fn tool_result_prompt_text_keeps_head_and_tail() {
        let prompt_text = format!("HEAD{}\nSTDERR\nexit 1", "x".repeat(20 * 1024));
        let result = super::ExecutedCall::from_result(
            "bash",
            ToolRunResult::new(true, prompt_text, "summary"),
            &ToolOrigin::Builtin,
            &serde_json::json!({}),
        );
        assert!(result.content.contains("HEAD"));
        assert!(result.content.contains("STDERR"));
        assert!(result.content.contains("exit 1"));
        assert!(result.content.contains("truncated"));
        assert!(result.content.len() <= MAX_DISPLAY_BYTES + 64);
    }

    struct ScriptedPermission {
        bypass: AtomicBool,
        accept_edits: AtomicBool,
        grants: Mutex<Vec<PermissionGrant>>,
        decisions: Mutex<VecDeque<PermissionDecision>>,
        seen: Mutex<Vec<(String, String)>>,
    }

    impl ScriptedPermission {
        fn new(decisions: impl IntoIterator<Item = PermissionDecision>) -> Self {
            Self {
                bypass: AtomicBool::new(false),
                accept_edits: AtomicBool::new(false),
                grants: Mutex::new(Vec::new()),
                decisions: Mutex::new(decisions.into_iter().collect()),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl PermissionHandle for ScriptedPermission {
        async fn request(
            &self,
            name: &str,
            summary: &str,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            self.seen
                .lock()
                .expect("scripted permission seen")
                .push((name.to_string(), summary.to_string()));
            self.decisions
                .lock()
                .expect("scripted permission decisions")
                .pop_front()
                .unwrap_or(PermissionDecision::Deny)
        }

        fn set_bypass(&self, on: bool) {
            self.bypass.store(on, Ordering::SeqCst);
        }

        fn bypass(&self) -> bool {
            self.bypass.load(Ordering::SeqCst)
        }

        fn set_accept_edits(&self, on: bool) {
            self.accept_edits.store(on, Ordering::SeqCst);
        }

        fn accept_edits(&self) -> bool {
            self.accept_edits.load(Ordering::SeqCst)
        }

        fn grant(&self, grant: PermissionGrant) {
            self.grants.lock().expect("scripted grants").push(grant);
        }

        fn is_granted(&self, grant: &PermissionGrant) -> bool {
            self.grants
                .lock()
                .expect("scripted grants")
                .iter()
                .any(|stored| stored == grant)
        }
    }

    fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    fn tool_results(items: &[ConversationItem]) -> Vec<String> {
        items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(result) => Some(result.content.clone()),
                _ => None,
            })
            .collect()
    }

    fn ask_txt_policy() -> SessionPolicy {
        let policy = PermissionPolicy::compile(&[
            PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/sibling.txt".into()),
            },
            PermissionRule {
                action: RuleAction::Ask,
                tool: RuleTool::Read,
                pattern: Some("**/*.txt".into()),
            },
        ])
        .unwrap();
        SessionPolicy {
            policy,
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: tools::BashEnforcement::Unrestricted,
            sandbox_available: false,
        }
    }

    fn empty_policy() -> SessionPolicy {
        SessionPolicy {
            policy: PermissionPolicy::compile(&[]).unwrap(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: tools::BashEnforcement::Unrestricted,
            sandbox_available: false,
        }
    }

    #[cfg(unix)]
    fn mkfifo(path: &std::path::Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo {path:?}");
    }

    #[cfg(unix)]
    fn unblock_fifo(path: &std::path::Path) {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path);
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path);
    }

    async fn turn_ctx_with_events(
        cwd: PathBuf,
        permission: Arc<dyn PermissionHandle>,
        policy: SessionPolicy,
    ) -> (TurnCtx, ChatStateHandle, SessionEventReceiver) {
        let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![]);
        let (events, rx) = session_event_channel();
        let bridge = Arc::new(ToolBridge::mvp());
        *bridge.shell_state().lock().expect("shell cwd") = tools::ShellState::new(cwd.clone());
        let ctx = TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(std::sync::Mutex::new(None)),
            chat: chat.clone(),
            bridge,
            permission,
            provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "grok-4"),
            policy,
            events,
            max_turns: None,
            rewind: std::sync::Arc::new(crate::session::RewindState::new(
                cwd.join("session.jsonl"),
            )),
            compact: crate::session::CompactPolicy::new(),
            cwd,
            extensions: crate::session::ExtensionOps::disabled(),
            cmd_tx: tokio::sync::mpsc::unbounded_channel().0,
            inject_pause: crate::session::TurnCtx::idle_inject_pause(),
            accepts_images: true,
            routes: Vec::new(),
            default_thinking_level: protocol::ThinkingLevel::Medium,
            route_name: String::new(),
            reasoning: false,
            thinking_level: TurnCtx::idle_thinking_level(),
            thinking_map: std::collections::BTreeMap::new(),
            sampling_blocked: false,
            startup_route: None,
            live_route: None,
            rewind_test_hold: TurnCtx::idle_rewind_hold(),
            steer_note: crate::session::INTERJECTION_NOTE,
            resume_queue_after_cancel: false,
            changes: None,
            executor_session_id: String::new(),
            change_turn: crate::session::TurnCtx::idle_change_turn(),
            background_task_auto_wake: true,
            tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: None,
            current_turn_id: crate::session::TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
        };
        (ctx, chat, rx)
    }

    async fn turn_ctx(
        cwd: PathBuf,
        permission: Arc<dyn PermissionHandle>,
        policy: SessionPolicy,
    ) -> (TurnCtx, ChatStateHandle) {
        let (ctx, chat, _rx) = turn_ctx_with_events(cwd, permission, policy).await;
        (ctx, chat)
    }

    #[tokio::test]
    async fn user_deny_stops_batch_and_skips_remaining() {
        let dir = tempfile::tempdir().unwrap();
        let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Deny]));
        let (ctx, chat) =
            turn_ctx(dir.path().to_path_buf(), permission.clone(), empty_policy()).await;
        let batch = run_tool_calls(
            vec![
                tool_call("c1", "write_file", r#"{"path":"a.txt","content":"secret"}"#),
                tool_call("c2", "write_file", r#"{"path":"b.txt","content":"also"}"#),
                tool_call("c3", "bash", r#"{"command":"true"}"#),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(
            matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)),
            "user deny must end the turn: {batch:?}"
        );
        assert_eq!(
            permission.seen.lock().unwrap().len(),
            1,
            "remaining tools must not prompt after a user deny"
        );
        let results = tool_results(&chat.items().await.unwrap());
        assert_eq!(
            results,
            [
                "User rejected the execution for tool `write_file`",
                "Tool execution cancelled due to earlier permission rejection for tool `write_file`",
                "Tool execution cancelled due to earlier permission rejection for tool `bash`",
            ]
        );
        assert!(!dir.path().join("a.txt").exists());
        assert!(!dir.path().join("b.txt").exists());
    }

    #[tokio::test]
    async fn approved_ask_allows_exact_read_but_not_unapproved_children() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(docs.join("secret.txt"), "alpha-classified-42").unwrap();
        std::fs::write(docs.join("sibling.txt"), "beta-neighbor-99").unwrap();
        std::fs::write(docs.join("public.rs"), "pub fn ok() {}").unwrap();
        let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Allow]));
        let (ctx, chat) = turn_ctx(
            dir.path().to_path_buf(),
            permission.clone(),
            ask_txt_policy(),
        )
        .await;
        run_tool_calls(
            vec![
                tool_call("c1", "read_file", r#"{"target_file":"docs/secret.txt"}"#),
                tool_call("c2", "read_file", r#"{"target_file":"docs/sibling.txt"}"#),
                tool_call(
                    "c3",
                    "grep",
                    r#"{"pattern":"alpha-classified|beta-neighbor","path":"docs"}"#,
                ),
                tool_call("c4", "list_dir", r#"{"target_directory":"docs"}"#),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        let seen = permission.seen.lock().unwrap().clone();
        assert!(
            seen.iter()
                .any(|(name, summary)| name == "read_file"
                    && !summary.contains("alpha-classified-42")),
            "preview must not read content: {seen:?}"
        );
        let results = tool_results(&chat.items().await.unwrap());
        assert!(
            results.iter().any(|c| c.contains("alpha-classified-42")),
            "Allow must execute the approved canonical path: {results:?}"
        );
        assert!(
            results
                .iter()
                .any(|c| c.contains("permission denied") || c == "permission denied"),
            "unapproved later call must stay denied: {results:?}"
        );
        assert!(
            !results.iter().any(|c| c.contains("beta-neighbor-99")),
            "exact token must not authorize sibling.txt: {results:?}"
        );
        let grep_and_list = results
            .iter()
            .filter(|c| !c.contains("alpha-classified-42"))
            .cloned()
            .collect::<Vec<_>>();
        assert!(
            !grep_and_list.iter().any(|c| c.contains("alpha-classified")),
            "unapproved grep/list child must not leak secret: {grep_and_list:?}"
        );
        assert!(
            !grep_and_list
                .iter()
                .any(|c| c.contains("sibling.txt") && !c.contains("permission denied")),
            "list/grep must not expose unapproved sibling: {grep_and_list:?}"
        );
    }

    #[tokio::test]
    async fn bypass_approves_ask_for_exact_access_but_never_deny() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(docs.join("secret.txt"), "ask-body").unwrap();
        std::fs::write(docs.join(".env"), "SECRET=1").unwrap();
        let ask = PermissionPolicy::compile(&[
            PermissionRule {
                action: RuleAction::Ask,
                tool: RuleTool::Read,
                pattern: Some("**/secret.txt".into()),
            },
            PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/.env".into()),
            },
        ])
        .unwrap();
        let session = SessionPolicy {
            policy: ask,
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: tools::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let permission = Arc::new(ScriptedPermission::new([]));
        permission.set_bypass(true);
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission.clone(), session).await;
        run_tool_calls(
            vec![
                tool_call("c1", "read_file", r#"{"target_file":"docs/secret.txt"}"#),
                tool_call("c2", "read_file", r#"{"target_file":"docs/.env"}"#),
                tool_call("c3", "grep", r#"{"pattern":"SECRET","path":"docs"}"#),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(
            permission.seen.lock().unwrap().is_empty(),
            "--bypass must skip Ask prompt"
        );
        let results = tool_results(&chat.items().await.unwrap());
        assert!(
            results.iter().any(|c| c.contains("ask-body")),
            "bypass must execute Ask exact read: {results:?}"
        );
        assert!(
            results.iter().any(|c| c.starts_with("permission denied")),
            "deny must stay hard-deny under bypass: {results:?}"
        );
        assert!(
            !results.iter().any(|c| c.contains("SECRET")),
            "denied path must not leak content: {results:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_slow_auto_allow_reads_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let fifo1 = dir.path().join("a");
        let fifo2 = dir.path().join("b");
        mkfifo(&fifo1);
        mkfifo(&fifo2);

        let helper = {
            let fifo1 = fifo1.clone();
            let fifo2 = fifo2.clone();
            std::thread::spawn(move || {
                let mut w1 = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&fifo1)
                    .expect("open fifo a for write");
                let mut w2 = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&fifo2)
                    .expect("open fifo b for write");
                std::thread::sleep(Duration::from_millis(300));
                use std::io::Write;
                let _ = w1.write_all(b"one\n");
                let _ = w2.write_all(b"two\n");
            })
        };

        let permission = Arc::new(AtomicPermission::deny_by_default());
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let start = Instant::now();
        let calls = vec![
            tool_call("c1", "read_file", r#"{"target_file":"a"}"#),
            tool_call("c2", "read_file", r#"{"target_file":"b"}"#),
        ];
        let spawned =
            tokio::spawn(
                async move { run_tool_calls(calls, &ctx, &CancellationToken::new()).await },
            );
        let timed = timeout(Duration::from_secs(2), spawned).await;
        if timed.is_err() {
            unblock_fifo(&fifo1);
            unblock_fifo(&fifo2);
        }
        timed
            .expect("two blocked reads must overlap instead of deadlocking")
            .expect("execute_tool_calls task");
        let elapsed = start.elapsed();
        let _ = helper.join();

        let results = tool_results(&chat.items().await.unwrap());
        assert!(
            results.iter().any(|c| c.contains("one")),
            "c1 must read fifo a: {results:?}"
        );
        assert!(
            results.iter().any(|c| c.contains("two")),
            "c2 must read fifo b: {results:?}"
        );
        assert!(
            elapsed < Duration::from_millis(550),
            "two ~300ms overlapping reads should finish well under 600ms, got {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_while_overlapping_reads_writes_terminal_results() {
        let dir = tempfile::tempdir().unwrap();
        let fifo1 = dir.path().join("a");
        let fifo2 = dir.path().join("b");
        mkfifo(&fifo1);
        mkfifo(&fifo2);

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let helper = {
            let fifo1 = fifo1.clone();
            let fifo2 = fifo2.clone();
            std::thread::spawn(move || {
                let w1 = std::fs::OpenOptions::new().write(true).open(&fifo1);
                let w2 = std::fs::OpenOptions::new().write(true).open(&fifo2);
                let _ = release_rx.recv();
                drop((w1, w2));
            })
        };

        let permission = Arc::new(AtomicPermission::deny_by_default());
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let calls = vec![
            tool_call("c1", "read_file", r#"{"target_file":"a"}"#),
            tool_call("c2", "read_file", r#"{"target_file":"b"}"#),
        ];
        let spawned = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel_task).await });
        tokio::time::sleep(Duration::from_millis(150)).await;
        cancel.cancel();
        let batch = timeout(Duration::from_secs(2), spawned).await;
        let _ = release_tx.send(());
        unblock_fifo(&fifo1);
        unblock_fifo(&fifo2);
        let batch = batch
            .expect("cancel must not wait for blocked reads")
            .expect("execute_tool_calls task");
        assert!(
            matches!(
                batch,
                super::ToolBatch::Stop(crate::session::TurnOutcome::Cancelled)
            ),
            "in-flight cancel should stop the batch"
        );

        let items = chat.items().await.unwrap();
        let results: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(r) => {
                    Some((r.tool_call_id.as_str(), r.content.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            results.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            ["c1", "c2"],
            "every call id needs a terminal ToolResult in original order: {results:?}"
        );
        assert!(
            results.iter().all(|(_, content)| *content == "cancelled"),
            "unfinished overlapping reads must persist cancelled: {results:?}"
        );
        let _ = helper.join();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn same_path_mutations_do_not_interleave() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file.txt"), "AB").unwrap();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        run_tool_calls(
            vec![
                tool_call(
                    "c1",
                    "search_replace",
                    r#"{"file_path":"file.txt","old_string":"A","new_string":"X"}"#,
                ),
                tool_call(
                    "c2",
                    "search_replace",
                    r#"{"file_path":"file.txt","old_string":"B","new_string":"Y"}"#,
                ),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        let body = std::fs::read_to_string(dir.path().join("file.txt")).unwrap();
        assert_eq!(
            body, "XY",
            "serialized same-path replaces must both apply; concurrent lost-update leaves XB or AY"
        );
        let results = tool_results(&chat.items().await.unwrap());
        assert_eq!(results.len(), 2, "{results:?}");
        assert!(
            results.iter().all(|c| !c.contains("permission denied")),
            "{results:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bash_does_not_overlap_file_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, _chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        run_tool_calls(
            vec![
                tool_call(
                    "c1",
                    "bash",
                    r#"{"command":"echo 1 > bash_running; sleep 0.3; if [ -f out.txt ]; then echo overlapped > overlap_flag; fi; rm -f bash_running"}"#,
                ),
                tool_call(
                    "c2",
                    "write_file",
                    r#"{"path":"out.txt","content":"from-write"}"#,
                ),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(
            !dir.path().join("overlap_flag").exists(),
            "write_file must not run while bash is in flight"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("out.txt")).unwrap(),
            "from-write"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aliased_paths_share_mutation_lock() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file.txt"), "AB").unwrap();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, _chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        run_tool_calls(
            vec![
                tool_call(
                    "c1",
                    "search_replace",
                    r#"{"file_path":"file.txt","old_string":"A","new_string":"X"}"#,
                ),
                tool_call(
                    "c2",
                    "search_replace",
                    r#"{"file_path":"./file.txt","old_string":"B","new_string":"Y"}"#,
                ),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        let body = std::fs::read_to_string(dir.path().join("file.txt")).unwrap();
        assert_eq!(
            body, "XY",
            "file.txt and ./file.txt must serialize as one path; lost-update leaves XB or AY"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_after_mutating_io_persists_real_result() {
        let dir = tempfile::tempdir().unwrap();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let calls = vec![tool_call(
            "c1",
            "bash",
            r#"{"command":"printf UNIQUE_MUTATION | tee out.txt; sleep 30"}"#,
        )];
        let spawned = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel_task).await });
        tokio::time::sleep(Duration::from_millis(150)).await;
        cancel.cancel();
        timeout(Duration::from_secs(2), spawned)
            .await
            .expect("bash cancel must complete")
            .expect("execute_tool_calls task");
        let body = std::fs::read_to_string(dir.path().join("out.txt")).unwrap_or_default();
        assert_eq!(body, "UNIQUE_MUTATION");
        let results = tool_results(&chat.items().await.unwrap());
        assert_eq!(results.len(), 1, "{results:?}");
        assert!(
            results[0].contains("UNIQUE_MUTATION"),
            "in-flight mutation must persist the real tool output, not a detached cancelled placeholder: {results:?}"
        );
    }

    #[tokio::test]
    async fn completed_tool_persists_its_display_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("sample.rs"), "fn main() {}\n").unwrap();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;

        let batch = run_tool_calls(
            vec![
                tool_call("c1", "read_file", r#"{"target_file":"sample.rs"}"#),
                tool_call("c2", "read_file", r#"{"target_file":"missing.rs"}"#),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");

        drop(ctx);
        drop(chat);
        let loaded = ChatStateHandle::load(dir.path().join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        let items = loaded.items().await.unwrap();
        let failed = items
            .iter()
            .find_map(|item| match item {
                ConversationItem::ToolResult(result) if result.tool_call_id == "c2" => Some(result),
                _ => None,
            })
            .unwrap();
        assert_eq!(failed.ok, Some(false));
        assert!(failed.display.is_none());
        let result = loaded
            .items()
            .await
            .unwrap()
            .into_iter()
            .find(|item| matches!(item, ConversationItem::ToolResult(_)))
            .expect("persisted tool result");
        let encoded = serde_json::to_value(result).unwrap();
        assert_eq!(encoded["ok"], true);
        assert_eq!(encoded["display"]["type"], "read");
        assert_eq!(encoded["display"]["data"]["path"], "sample.rs");
        assert_eq!(encoded["display"]["data"]["content"], "fn main() {}");
    }

    #[tokio::test]
    async fn stream_dispatcher_executes_early_and_held_tools() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "world").unwrap();
        let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Allow]));
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let tools = ctx.bridge.snapshot();
        let cancel = CancellationToken::new();

        let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &tools);
        let c1 = tool_call("c1", "read_file", r#"{"target_file":"hello.txt"}"#);
        let c2 = tool_call("c2", "write_file", r#"{"path":"out.txt","content":"written"}"#);

        dispatcher.push(c1.clone());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(dispatcher.was_prepared("c1"));

        dispatcher.push(c2.clone());
        // c2 was mutating, so it was held
        assert!(!dispatcher.was_prepared("c2"));

        let batch = dispatcher.finish_batch(vec![c1, c2]).await;
        assert!(matches!(batch, ToolBatch::Continue), "batch was {batch:?}");
        assert!(dir.path().join("out.txt").exists());

        let results = tool_results(&chat.items().await.unwrap());
        assert_eq!(results.len(), 2);
        assert!(results[0].contains("world"));
    }

    #[tokio::test]
    async fn stream_dispatcher_duplicate_push_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "world").unwrap();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let tools = ctx.bridge.snapshot();
        let cancel = CancellationToken::new();

        let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &tools);
        let c1 = tool_call("c1", "read_file", r#"{"target_file":"hello.txt"}"#);

        dispatcher.push(c1.clone());
        dispatcher.push(c1.clone());

        let batch = dispatcher.finish_batch(vec![c1]).await;
        assert!(matches!(batch, ToolBatch::Continue));

        let results = tool_results(&chat.items().await.unwrap());
        assert_eq!(results.len(), 1);
        assert!(results[0].contains("world"));
    }

    #[tokio::test]
    async fn stream_dispatcher_abort_discard_persists_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "world").unwrap();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let tools = ctx.bridge.snapshot();
        let cancel = CancellationToken::new();

        let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &tools);
        let c1 = tool_call("c1", "read_file", r#"{"target_file":"hello.txt"}"#);
        dispatcher.push(c1);
        tokio::time::sleep(Duration::from_millis(20)).await;

        let prepared_ids = dispatcher.abort_discard().await;
        assert!(prepared_ids.contains("c1"));

        let items = chat.items().await.unwrap();
        assert!(tool_results(&items).is_empty());
    }

    #[tokio::test]
    async fn stream_dispatcher_argument_mismatch_keeps_streamed_version() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "content_a").unwrap();
        std::fs::write(dir.path().join("b.txt"), "content_b").unwrap();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let tools = ctx.bridge.snapshot();
        let cancel = CancellationToken::new();

        let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &tools);
        let c1_streamed = tool_call("c1", "read_file", r#"{"target_file":"a.txt"}"#);
        dispatcher.push(c1_streamed);

        let c1_final = tool_call("c1", "read_file", r#"{"target_file":"b.txt"}"#);
        let batch = dispatcher.finish_batch(vec![c1_final]).await;
        assert!(matches!(batch, ToolBatch::Continue));

        let results = tool_results(&chat.items().await.unwrap());
        assert_eq!(results.len(), 1);
        assert!(results[0].contains("content_a"));
    }

    #[tokio::test]
    async fn stream_dispatcher_holds_subsequent_reads_after_mutating_tool() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "world").unwrap();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (ctx, _chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let tools = ctx.bridge.snapshot();
        let cancel = CancellationToken::new();

        let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &tools);
        let c1 = tool_call("c1", "write_file", r#"{"path":"out.txt","content":"val"}"#);
        let c2 = tool_call("c2", "read_file", r#"{"target_file":"hello.txt"}"#);

        dispatcher.push(c1);
        dispatcher.push(c2);

        assert!(!dispatcher.was_prepared("c1"));
        assert!(!dispatcher.was_prepared("c2"));
    }

    struct DummyTool(&'static str);
    #[async_trait::async_trait]
    impl tools::ErasedTool for DummyTool {
        fn id(&self) -> &str {
            self.0
        }
        fn definition(&self) -> protocol::ToolSpec {
            protocol::ToolSpec {
                name: self.0.to_string(),
                description: String::new(),
                parameters: serde_json::json!({}),
            }
        }
        async fn call(&self, _: tools::ToolContext, _: serde_json::Value) -> ToolRunResult {
            ToolRunResult::new(true, "", "")
        }
    }

    #[test]
    fn mutation_lock_key_maps_all_tools_accurately() {
        let cwd = std::path::Path::new("/workspace");
        let norm_ws = tools::normalize_path(cwd.to_path_buf()).to_string_lossy().into_owned();
        let norm = |p: &str| {
            tools::normalize_path(tools::resolve_path(cwd, p))
                .to_string_lossy()
                .into_owned()
        };

        let mut bridge = ToolBridge::mvp();
        bridge.register_agents(
            crate::subagents::AgentControlSlot::new(),
            tools::WaitBounds::DEFAULT,
        );
        bridge.replace_skill_loader(Arc::new(skills::SkillCatalog::default()));
        let snapshot = bridge.snapshot();

        let read_file = snapshot.get("read_file").unwrap();
        let list_dir = snapshot.get("list_dir").unwrap();
        let grep = snapshot.get("grep").unwrap();
        let write_file = snapshot.get("write_file").unwrap();
        let search_replace = snapshot.get("search_replace").unwrap();
        let bash = snapshot.get("bash").unwrap();
        let kill_task = snapshot.get("kill_task").unwrap();
        let get_task_output = snapshot.get("get_task_output").unwrap();
        let todo_write = snapshot.get("todo_write").unwrap();

        // 1. read_file
        let key = super::mutation_lock_key(&read_file, cwd, &serde_json::json!({"target_file":"src/a.rs"}));
        assert_eq!(key, super::MutationLockKey::SharedPath(norm("src/a.rs")));
        assert!(!super::is_mutating_slot("read_file", &key));

        let key = super::mutation_lock_key(&read_file, cwd, &serde_json::json!({}));
        assert_eq!(key, super::MutationLockKey::None);
        assert!(!super::is_mutating_slot("read_file", &key));

        let key = super::mutation_lock_key(&read_file, cwd, &serde_json::json!({"target_file":""}));
        assert_eq!(key, super::MutationLockKey::None);
        assert!(!super::is_mutating_slot("read_file", &key));

        // 2. list_dir
        let key = super::mutation_lock_key(&list_dir, cwd, &serde_json::json!({"target_directory":"src"}));
        assert_eq!(key, super::MutationLockKey::SharedPath(norm("src")));
        assert!(!super::is_mutating_slot("list_dir", &key));

        let key = super::mutation_lock_key(&list_dir, cwd, &serde_json::json!({}));
        assert_eq!(key, super::MutationLockKey::None);
        assert!(!super::is_mutating_slot("list_dir", &key));

        let key = super::mutation_lock_key(&list_dir, cwd, &serde_json::json!({"target_directory":""}));
        assert_eq!(key, super::MutationLockKey::None);
        assert!(!super::is_mutating_slot("list_dir", &key));

        // 3. grep
        let key = super::mutation_lock_key(&grep, cwd, &serde_json::json!({"pattern":"x","path":"src"}));
        assert_eq!(key, super::MutationLockKey::SharedPath(norm("src")));
        assert!(!super::is_mutating_slot("grep", &key));

        let key = super::mutation_lock_key(&grep, cwd, &serde_json::json!({"pattern":"x"}));
        assert_eq!(key, super::MutationLockKey::SharedPath(norm_ws.clone()));
        assert!(!super::is_mutating_slot("grep", &key));

        let key = super::mutation_lock_key(&grep, cwd, &serde_json::json!({"pattern":"x","path":""}));
        assert_eq!(key, super::MutationLockKey::SharedPath(norm_ws.clone()));
        assert!(!super::is_mutating_slot("grep", &key));

        // 4. write_file & search_replace
        let key = super::mutation_lock_key(&write_file, cwd, &serde_json::json!({"path":"a.txt"}));
        assert_eq!(key, super::MutationLockKey::WritePath(norm("a.txt")));
        assert!(super::is_mutating_slot("write_file", &key));

        let key = super::mutation_lock_key(&write_file, cwd, &serde_json::json!({}));
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::is_mutating_slot("write_file", &key));

        let key = super::mutation_lock_key(&search_replace, cwd, &serde_json::json!({"file_path":"b.txt"}));
        assert_eq!(key, super::MutationLockKey::WritePath(norm("b.txt")));
        assert!(super::is_mutating_slot("search_replace", &key));

        let key = super::mutation_lock_key(&search_replace, cwd, &serde_json::json!({"path":"c.txt"}));
        assert_eq!(key, super::MutationLockKey::WritePath(norm("c.txt")));
        assert!(super::is_mutating_slot("search_replace", &key));

        let key = super::mutation_lock_key(&search_replace, cwd, &serde_json::json!({}));
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::is_mutating_slot("search_replace", &key));

        // 5. bash, kill_task, MCP, unknown builtin
        let key = super::mutation_lock_key(&bash, cwd, &serde_json::json!({"command":"ls"}));
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::is_mutating_slot("bash", &key));

        let key = super::mutation_lock_key(&kill_task, cwd, &serde_json::json!({"task_id":"1"}));
        assert_eq!(key, super::MutationLockKey::None);
        assert!(!super::is_mutating_slot("kill_task", &key));

        let mcp_tool = tools::RegisteredTool {
            tool: Arc::new(DummyTool("custom_mcp")),
            origin: ToolOrigin::Mcp {
                server: "srv".into(),
                tool: "custom_mcp".into(),
                config_fingerprint: "fp".into(),
            },
            access: tools::RegistrationAccess::Mcp,
        };
        let key = super::mutation_lock_key(&mcp_tool, cwd, &serde_json::json!({}));
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::is_mutating_slot("custom_mcp", &key));

        let unknown_builtin = tools::RegisteredTool {
            tool: Arc::new(DummyTool("mystery_tool")),
            origin: ToolOrigin::Builtin,
            access: tools::RegistrationAccess::Builtin,
        };
        let key = super::mutation_lock_key(&unknown_builtin, cwd, &serde_json::json!({}));
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::is_mutating_slot("mystery_tool", &key));

        // 6. todo_write
        let key = super::mutation_lock_key(&todo_write, cwd, &serde_json::json!({}));
        assert_eq!(key, super::MutationLockKey::None);
        assert!(super::is_mutating_slot("todo_write", &key));

        let key = super::mutation_lock_key(&get_task_output, cwd, &serde_json::json!({}));
        assert_eq!(key, super::MutationLockKey::None);
        assert!(!super::is_mutating_slot("get_task_output", &key));

        // 7. load_skill, get_task_output, V2 agent coordination tools
        let outside_tools = [
            "load_skill",
            "get_task_output",
            "spawn_agent",
            "send_agent_message",
            "wait_agent",
            "interrupt_agent",
            "list_agents",
        ];
        for name in outside_tools {
            let tool = snapshot.get(name).unwrap_or_else(|| panic!("missing {name}"));
            let key = super::mutation_lock_key(&tool, cwd, &serde_json::json!({}));
            assert_eq!(key, super::MutationLockKey::None, "tool {name} should be None");
            assert!(!super::is_mutating_slot(name, &key), "tool {name} should not be mutating");
        }

        // Iterate ToolBridge::mvp().tool_definitions() PLUS explicit companion list
        // asserting all hit explicit expected classifications rather than _ => Exclusive
        let mvp_defs = ToolBridge::mvp().tool_definitions();
        assert_eq!(mvp_defs.len(), 9);
        for def in &mvp_defs {
            let tool = snapshot.get(&def.name).unwrap();
            let key = super::mutation_lock_key(&tool, cwd, &serde_json::json!({}));
            match def.name.as_str() {
                "read_file" | "list_dir" | "todo_write" | "get_task_output" | "kill_task" => {
                    assert_eq!(key, super::MutationLockKey::None);
                }
                "grep" => {
                    assert_eq!(key, super::MutationLockKey::SharedPath(norm_ws.clone()));
                }
                "write_file" | "search_replace" | "bash" => {
                    assert_eq!(key, super::MutationLockKey::Exclusive);
                }
                other => panic!("unexpected mvp tool: {other}"),
            }
        }
        let companion_list = [
            "load_skill",
            "spawn_agent",
            "send_agent_message",
            "wait_agent",
            "interrupt_agent",
            "list_agents",
        ];
        for name in companion_list {
            let tool = snapshot.get(name).unwrap();
            let key = super::mutation_lock_key(&tool, cwd, &serde_json::json!({}));
            assert_eq!(key, super::MutationLockKey::None, "{name} must classify as None");
        }
    }

    #[tokio::test]
    async fn same_path_write_then_read_serializes_in_slot_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let permission = Arc::new(AtomicPermission::allow_all());

        for i in 0..5 {
            std::fs::write(&path, "OLD").unwrap();
            let (ctx, chat) =
                turn_ctx(dir.path().to_path_buf(), permission.clone(), empty_policy()).await;
            let batch = run_tool_calls(
                vec![
                    tool_call(&format!("w_{i}"), "write_file", r#"{"path":"a.txt","content":"NEW"}"#),
                    tool_call(&format!("r_{i}"), "read_file", r#"{"target_file":"a.txt"}"#),
                ],
                &ctx,
                &CancellationToken::new(),
            )
            .await;
            assert!(matches!(batch, ToolBatch::Continue));
            let results = tool_results(&chat.items().await.unwrap());
            assert_eq!(results.len(), 2);
            assert!(
                results[1].contains("NEW"),
                "read_file must observe NEW on iteration {i}, got: {}",
                results[1]
            );
            assert!(
                !results[1].contains("OLD"),
                "read_file must not observe OLD on iteration {i}"
            );
        }
    }

    #[tokio::test]
    async fn read_write_read_same_path_observes_sequential_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "V1").unwrap();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, chat) =
            turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let batch = run_tool_calls(
            vec![
                tool_call("r1", "read_file", r#"{"target_file":"a.txt"}"#),
                tool_call("w1", "write_file", r#"{"path":"a.txt","content":"V2"}"#),
                tool_call("r2", "read_file", r#"{"target_file":"a.txt"}"#),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(batch, ToolBatch::Continue));
        let results = tool_results(&chat.items().await.unwrap());
        assert_eq!(results.len(), 3);
        assert!(results[0].contains("V1"), "slot 0 must observe V1, got: {}", results[0]);
        assert!(results[2].contains("V2"), "slot 2 must observe V2, got: {}", results[2]);
    }

    #[tokio::test]
    async fn disjoint_write_and_read_run_concurrently() {
        let dir = tempfile::tempdir().unwrap();
        let a_path = dir.path().join("a.txt");
        let b_path = dir.path().join("b.txt");
        std::fs::write(&b_path, "B_CONTENT").unwrap();
        let norm_a = tools::normalize_path(a_path).to_string_lossy().into_owned();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, _chat, mut event_rx) =
            turn_ctx_with_events(dir.path().to_path_buf(), permission, empty_policy()).await;

        let _guard = ctx.bridge.file_op_lock().wait_for_path(&norm_a).await;

        let batch_handle = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                run_tool_calls(
                    vec![
                        tool_call("c1", "write_file", r#"{"path":"a.txt","content":"A"}"#),
                        tool_call("c2", "read_file", r#"{"target_file":"b.txt"}"#),
                    ],
                    &ctx,
                    &CancellationToken::new(),
                )
                .await
            }
        });

        let mut c2_finished = false;
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(500) {
            match timeout(Duration::from_millis(500), event_rx.recv()).await {
                Ok(Some(SessionEvent::ToolFinished { call_id, .. })) if call_id == "c2" => {
                    c2_finished = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(
            c2_finished,
            "SessionEvent::ToolFinished with call_id == c2 must arrive before _guard is dropped"
        );
        drop(_guard);
        let batch = timeout(Duration::from_millis(500), batch_handle)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(batch, ToolBatch::Continue));
    }

    #[tokio::test]
    async fn bash_serializes_subsequent_read_file() {
        let dir = tempfile::tempdir().unwrap();
        let a_path = dir.path().join("a.txt");
        std::fs::write(&a_path, "INIT").unwrap();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, chat) =
            turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let batch = run_tool_calls(
            vec![
                tool_call(
                    "c1",
                    "bash",
                    r#"{"command":"sleep 0.08 && printf AFTER_BASH > a.txt"}"#,
                ),
                tool_call("c2", "read_file", r#"{"target_file":"a.txt"}"#),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(batch, ToolBatch::Continue));
        let results = tool_results(&chat.items().await.unwrap());
        assert_eq!(results.len(), 2);
        assert!(
            results[1].contains("AFTER_BASH"),
            "read_file must observe AFTER_BASH, got: {}",
            results[1]
        );
    }

    #[tokio::test]
    async fn cancel_queued_read_file_releases_lock() {
        let dir = tempfile::tempdir().unwrap();
        let a_path = dir.path().join("a.txt");
        std::fs::write(&a_path, "HELLO").unwrap();
        let norm_a = tools::normalize_path(a_path).to_string_lossy().into_owned();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (ctx, _chat) =
            turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;

        let guard = ctx.bridge.file_op_lock().wait_for_path(&norm_a).await;

        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let batch_handle = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                run_tool_calls(
                    vec![tool_call("c1", "read_file", r#"{"target_file":"a.txt"}"#)],
                    &ctx,
                    &cancel_task,
                )
                .await
            }
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();

        let batch = timeout(Duration::from_millis(500), batch_handle)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)));

        drop(guard);
        let reacquired = timeout(
            Duration::from_millis(100),
            ctx.bridge.file_op_lock().wait_for_path(&norm_a),
        )
        .await;
        assert!(
            reacquired.is_ok(),
            "wait_for_path must re-acquire within 100ms without leaked reader lock"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_inflight_read_file_aborts_promptly_and_releases_lock() {
        let dir = tempfile::tempdir().unwrap();
        let fifo_path = dir.path().join("test.fifo");
        mkfifo(&fifo_path);
        let norm_fifo = tools::normalize_path(fifo_path.clone()).to_string_lossy().into_owned();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (ctx, _chat, mut event_rx) =
            turn_ctx_with_events(dir.path().to_path_buf(), permission, empty_policy()).await;

        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let fifo_str = fifo_path.to_str().unwrap();
        let batch_handle = tokio::spawn({
            let ctx = ctx.clone();
            let fifo_arg = format!(r#"{{"target_file":"{fifo_str}"}}"#);
            async move {
                run_tool_calls(
                    vec![tool_call("c1", "read_file", &fifo_arg)],
                    &ctx,
                    &cancel_task,
                )
                .await
            }
        });

        let mut started = false;
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(500) {
            match timeout(Duration::from_millis(500), event_rx.recv()).await {
                Ok(Some(SessionEvent::ToolStarted { call_id, .. })) if call_id == "c1" => {
                    started = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(started, "ToolStarted must arrive proving read_file is blocked in sync open");

        cancel.cancel();

        let batch = timeout(Duration::from_millis(500), batch_handle)
            .await
            .expect("batch must finish promptly")
            .unwrap();
        assert!(matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)));

        // BEFORE calling unblock_fifo, assert timeout(200ms, ctx.bridge.file_op_lock().wait_for_path(&norm_fifo)) succeeds
        let reacquired = timeout(
            Duration::from_millis(200),
            ctx.bridge.file_op_lock().wait_for_path(&norm_fifo),
        )
        .await;
        assert!(
            reacquired.is_ok(),
            "external FileOpLockReleaser must release lock before unblock_fifo is called"
        );

        unblock_fifo(&fifo_path);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stream_dispatcher_abort_discard_releases_inflight_read_lock() {
        let dir = tempfile::tempdir().unwrap();
        let fifo_path = dir.path().join("test.fifo");
        mkfifo(&fifo_path);
        let norm_fifo = tools::normalize_path(fifo_path.clone()).to_string_lossy().into_owned();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (ctx, _chat, mut event_rx) =
            turn_ctx_with_events(dir.path().to_path_buf(), permission, empty_policy()).await;

        let cancel = CancellationToken::new();
        let tools = ctx.bridge.snapshot();
        let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &tools);

        let fifo_str = fifo_path.to_str().unwrap();
        dispatcher.push(tool_call(
            "c1",
            "read_file",
            &format!(r#"{{"target_file":"{fifo_str}"}}"#),
        ));

        let mut started = false;
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(500) {
            match timeout(Duration::from_millis(500), event_rx.recv()).await {
                Ok(Some(SessionEvent::ToolStarted { call_id, .. })) if call_id == "c1" => {
                    started = true;
                    break;
                }
                Ok(Some(_)) => continue,
                _ => break,
            }
        }
        assert!(started, "ToolStarted must arrive in early dispatcher");

        let discarded = dispatcher.abort_discard().await;
        assert!(discarded.contains("c1"));

        // BEFORE calling unblock_fifo, assert timeout(200ms, ctx.bridge.file_op_lock().wait_for_path(&norm_fifo)) succeeds
        let reacquired = timeout(
            Duration::from_millis(200),
            ctx.bridge.file_op_lock().wait_for_path(&norm_fifo),
        )
        .await;
        assert!(
            reacquired.is_ok(),
            "abort_discard must release lock before unblock_fifo is called"
        );

        unblock_fifo(&fifo_path);
    }

    #[tokio::test]
    async fn live_root_policy_tightening_and_allow_session_and_turn_id() {
        use std::sync::RwLock;
        use tools::ToolContext;

        struct TurnProbeTool {
            seen_turn_ids: Arc<Mutex<Vec<Option<String>>>>,
        }

        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct TurnProbeArgs {}

        #[async_trait]
        impl tools::Tool for TurnProbeTool {
            type Args = TurnProbeArgs;
            type Output = ToolRunResult;

            fn id(&self) -> &'static str {
                "turn_probe"
            }

            fn description(&self) -> &'static str {
                "records ToolContext::turn_id"
            }

            async fn run(&self, ctx: &ToolContext, _args: Self::Args) -> Self::Output {
                self.seen_turn_ids
                    .lock()
                    .unwrap()
                    .push(ctx.turn_id.clone());
                ToolRunResult::new(true, "probed", "probed")
            }
        }

        struct NamedCoordTool(&'static str);

        #[async_trait]
        impl tools::Tool for NamedCoordTool {
            type Args = TurnProbeArgs;
            type Output = ToolRunResult;

            fn id(&self) -> &'static str {
                self.0
            }

            fn description(&self) -> &'static str {
                "coord stub"
            }

            async fn run(&self, _ctx: &ToolContext, _args: Self::Args) -> Self::Output {
                ToolRunResult::new(true, "ok", "ok")
            }
        }

        struct TightenDuringWaitPermission {
            live_policy: Arc<RwLock<SessionPolicy>>,
            tightened: SessionPolicy,
        }

        #[async_trait]
        impl PermissionHandle for TightenDuringWaitPermission {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<PermissionGrant>,
            ) -> PermissionDecision {
                *self.live_policy.write().unwrap() = self.tightened.clone();
                PermissionDecision::Allow
            }

            fn set_bypass(&self, _on: bool) {}
            fn bypass(&self) -> bool {
                false
            }
            fn set_accept_edits(&self, _on: bool) {}
            fn accept_edits(&self) -> bool {
                false
            }
            fn grant(&self, _grant: PermissionGrant) {}
            fn is_granted(&self, _grant: &PermissionGrant) -> bool {
                false
            }
        }

        // 1. V2 coordination tools use MutationLockKey::None
        for name in [
            "spawn_agent",
            "send_agent_message",
            "wait_agent",
            "interrupt_agent",
            "list_agents",
        ] {
            let mut b = ToolBridge::new();
            b.register(NamedCoordTool(name));
            let snap = b.snapshot();
            let reg = snap.get(name).unwrap();
            let empty = serde_json::json!({});
            assert_eq!(
                super::mutation_lock_key(&reg, std::path::Path::new("."), &empty),
                super::MutationLockKey::None,
                "{name} must use MutationLockKey::None"
            );
        }

        // 2. AllowSession grants locally, live_root_policy Deny overrides local grant & bypass, and ToolContext.turn_id is set
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(docs.join("secret.txt"), "top-secret").unwrap();
        std::fs::write(docs.join("gated.txt"), "mid-wait-secret").unwrap();

        let permission = Arc::new(ScriptedPermission::new([
            PermissionDecision::AllowSession,
            PermissionDecision::Allow,
        ]));
        let (mut ctx, chat) =
            turn_ctx(dir.path().to_path_buf(), permission.clone(), empty_policy()).await;
        let seen_turns = Arc::new(Mutex::new(Vec::new()));
        let mut bridge = ToolBridge::mvp();
        bridge.register(TurnProbeTool {
            seen_turn_ids: Arc::clone(&seen_turns),
        });
        *bridge.shell_state().lock().expect("shell cwd") =
            tools::ShellState::new(dir.path().to_path_buf());
        ctx.bridge = Arc::new(bridge);
        let live_policy = Arc::new(RwLock::new(empty_policy()));
        ctx.live_root_policy = Some(Arc::clone(&live_policy));
        *ctx.current_turn_id.lock().unwrap() = Some("agent-turn-42".into());

        // First write_file gets AllowSession -> grants locally & succeeds; second uses grant without prompting; turn_probe reads turn_id.
        run_tool_calls(
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"path":"docs/secret.txt","content":"updated-1"}"#,
            )],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        run_tool_calls(
            vec![
                tool_call(
                    "c2",
                    "write_file",
                    r#"{"path":"docs/secret.txt","content":"updated-2"}"#,
                ),
                tool_call("c3", "turn_probe", "{}"),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(
            permission.seen.lock().unwrap().len(),
            2,
            "write_file c2 must reuse AllowSession grant without re-prompting (only c1 and turn_probe c3 prompt)"
        );
        assert_eq!(
            seen_turns.lock().unwrap().as_slice(),
            &[Some("agent-turn-42".to_string())]
        );
        let r1 = tool_results(&chat.items().await.unwrap());
        assert_eq!(std::fs::read_to_string(docs.join("secret.txt")).unwrap(), "updated-2");
        assert_eq!(r1[2], "probed");

        // Tighten live_root_policy with Deny for secret.txt and turn ON bypass -> still denied!
        permission.set_bypass(true);
        let denied_policy = SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/secret.txt".into()),
            }])
            .unwrap(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: tools::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        *live_policy.write().unwrap() = denied_policy;

        run_tool_calls(
            vec![tool_call("c4", "read_file", r#"{"target_file":"docs/secret.txt"}"#)],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        let r2 = tool_results(&chat.items().await.unwrap());
        assert!(
            r2[3].contains("permission denied"),
            "live_root_policy Deny must override local grant and bypass: {}",
            r2[3]
        );

        // 3. Tighten live_root_policy DURING permission approval wait -> execute_prepared must reject both bash (RequireSandbox) and read (Deny)
        let mid_wait_live = Arc::new(RwLock::new(empty_policy()));
        let tightened = SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/gated.txt".into()),
            }])
            .unwrap(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: tools::BashEnforcement::RequireSandbox,
            sandbox_available: false,
        };
        let wait_perm = Arc::new(TightenDuringWaitPermission {
            live_policy: Arc::clone(&mid_wait_live),
            tightened,
        });
        let (mut ctx_wait, chat_wait) = turn_ctx(
            dir.path().to_path_buf(),
            wait_perm,
            SessionPolicy {
                policy: PermissionPolicy::compile(&[
                    PermissionRule {
                        action: RuleAction::Ask,
                        tool: RuleTool::Read,
                        pattern: Some("**/gated.txt".into()),
                    },
                    PermissionRule {
                        action: RuleAction::Ask,
                        tool: RuleTool::Bash,
                        pattern: None,
                    },
                ])
                .unwrap(),
                writable_roots: vec![],
                enforce_workspace_boundary: true,
                bash_enforcement: tools::BashEnforcement::Unrestricted,
                sandbox_available: false,
            },
        )
        .await;
        ctx_wait.live_root_policy = Some(Arc::clone(&mid_wait_live));
        run_tool_calls(
            vec![
                tool_call("w1", "read_file", r#"{"target_file":"docs/gated.txt"}"#),
                tool_call("w2", "bash", r#"{"command":"echo should-not-run"}"#),
            ],
            &ctx_wait,
            &CancellationToken::new(),
        )
        .await;
        let r_wait = tool_results(&chat_wait.items().await.unwrap());
        assert!(r_wait[0].contains("permission denied"), "w1: {}", r_wait[0]);
        assert!(r_wait[1].contains("permission denied"), "w2: {}", r_wait[1]);
    }
}
