use std::collections::HashSet;
use std::sync::Arc;

use protocol::{
    repaired_tool_arguments, ConversationItem, ImageRef, InvocationOutcome, InvocationPhase,
    ToolCall, ToolResultItem, WaitingUserControl,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    format_agents_md_discovery_reminder, grant_for_registered_mode, history_summary, is_auto_allow,
    is_edit_tool, mcp_display_from_origin, mcp_header_summary, mcp_status_label, normalize_path,
    parse_agents_md_discovery_reminder, permission::approval_scope, permission_preview_for,
    resolve_path, skill_header_summary, skill_status_label, started_display, started_display_for,
    truncate_head_tail, ApprovedAccessSet, ExecutionOwner, LoadSkillTool, McpResultPreview,
    PermissionDecision, PolicyEvaluation, PolicyVerdict, PreparedInvocation, ReadGuardPhase,
    ReadPathGuard, RegisteredTool, SandboxRequirement, TaskRegistry, ToolAccess, ToolContext,
    ToolDisplayData, ToolOrigin, ToolOutputDelta, ToolRunResult, WritePathGuard, MAX_DISPLAY_BYTES,
    MCP_STATUS_RUNNING,
};

use super::events::SessionSendError;
use super::turn::{fail_content_budget, persistence_outcome};
use super::{SessionEvent, TurnCtx, TurnOutcome};

struct ReliableToolOutput {
    events: super::events::SessionEventSender,
    cancel: CancellationToken,
    call_id: String,
    name: String,
    _hold: Option<protocol::ContentReservation>,
    stop_on_unfit: bool,
}

#[async_trait::async_trait]
impl tools::ToolOutputObserver for ReliableToolOutput {
    async fn send(&self, delta: ToolOutputDelta) -> bool {
        if delta
            .bytes
            .as_ref()
            .is_some_and(|bytes| bytes.len() > tools::RELIABLE_OUTPUT_BLOCK_BYTES)
            || delta.text.len() > 3 * tools::RELIABLE_OUTPUT_BLOCK_BYTES + 4
        {
            self.events.note_budget_failure();
            self.cancel.cancel();
            return false;
        }
        let mut event = match delta.bytes {
            Some(bytes) => SessionEvent::ToolOutputBytes {
                call_id: self.call_id.clone(),
                name: self.name.clone(),
                text: delta.text,
                bytes,
            },
            None => SessionEvent::ToolOutputDelta {
                call_id: self.call_id.clone(),
                name: self.name.clone(),
                text: delta.text,
            },
        };
        loop {
            let pinned = self.stop_on_unfit.then_some(self._hold.as_ref()).flatten();
            let (result, cannot_fit) = self.events.send_reliable_output(event, pinned);
            match result {
                Ok(()) => return true,
                Err(SessionSendError::Budget(returned)) => {
                    if cannot_fit {
                        self.events.note_budget_failure();
                        self.cancel.cancel();
                        return false;
                    }
                    // Keep this exact, prepaid block while the consumer frees
                    // capacity. The backend can cancel this future separately.
                    event = returned;
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                Err(SessionSendError::Closed(_)) => {
                    self.cancel.cancel();
                    return false;
                }
            }
        }
    }
}

struct TerminalEventObserver {
    events: super::events::SessionEventSender,
    call_id: String,
    _hold: Option<protocol::ContentReservation>,
}

impl tools::TerminalObserver for TerminalEventObserver {
    fn created(
        &self,
        terminal_id: &str,
    ) -> Result<tools::TerminalPresentation, Box<tools::BackendError>> {
        // The receipt and watch state outlive both the tool future and a
        // temporarily blocked consumer, so reserve their metadata up front.
        let bytes = tools::diagnostic_raw_watch_metadata_bytes::<
            Option<tools::TerminalPresentationStatus>,
        >()
        .saturating_add(std::mem::size_of::<protocol::ContentReservation>())
        .saturating_add(2 * std::mem::size_of::<usize>());
        let hold = self
            .events
            .budget()
            .map(|budget| budget.try_reserve(0, bytes))
            .transpose()
            .map_err(|_| tools::BackendError::io("terminal receipt budget exhausted"))?;
        let (written, receipt) = tools::TerminalPresentation::channel(hold);
        self.events
            .send(SessionEvent::ToolTerminalAvailable {
                call_id: self.call_id.clone(),
                terminal_id: terminal_id.to_owned(),
                written,
            })
            .map_err(|_| tools::BackendError::io("terminal reference was not admitted"))?;
        Ok(receipt)
    }
}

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

enum MutationLockKey {
    None,
    Path(String),
    Exclusive,
}

struct PreparedCall {
    display_id: String,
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
    summary: String,
    preview: String,
    preview_truncated: bool,
    display: Option<ToolDisplayData>,
    discovered: Vec<std::path::PathBuf>,
    todo_list: Option<tools::TodoListSnapshot>,
    images: Vec<ImageRef>,
    control: Option<tools::ToolControl>,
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
            preview,
            preview_truncated,
            display: None,
            discovered: Vec::new(),
            todo_list: None,
            images: Vec::new(),
            control: None,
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
            summary: result.summary,
            preview,
            preview_truncated,
            display: result.display,
            discovered: Vec::new(),
            todo_list: result.todo_list,
            images: result.images,
            control: result.control,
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
    display_id: String,
    name: String,
    origin: Option<ToolOrigin>,
    args: serde_json::Value,
    outcome: Option<ExecutedCall>,
    handle: Option<JoinHandle<()>>,
    mutating: bool,
    finished: bool,
}

impl Slot {
    fn pending(call: &ToolCall, tools: &tools::ToolSnapshot, display_id: String) -> Self {
        Self {
            id: call.id.clone(),
            display_id,
            name: call.name.clone(),
            origin: tools
                .get(&call.name)
                .map(|registered| registered.origin.clone()),
            args: serde_json::from_str(&call.arguments).unwrap_or_else(|_| serde_json::json!({})),
            outcome: None,
            handle: None,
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
    index: usize,
    result: TaskOutcome,
}

struct PanicNotify {
    index: usize,
    done_tx: mpsc::UnboundedSender<Completion>,
    disarmed: bool,
}

impl Drop for PanicNotify {
    fn drop(&mut self) {
        if !self.disarmed && std::thread::panicking() {
            let _ = self.done_tx.send(Completion {
                index: self.index,
                result: TaskOutcome::Panic,
            });
        }
    }
}

struct UnattachedPump {
    handle: Option<JoinHandle<()>>,
}

impl Drop for UnattachedPump {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

impl UnattachedPump {
    fn disarm(&mut self) -> JoinHandle<()> {
        self.handle.take().expect("pump already disarmed")
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

fn mutation_lock_key(
    tool: &RegisteredTool,
    cwd: &std::path::Path,
    args: &serde_json::Value,
    remote: bool,
) -> MutationLockKey {
    match &tool.origin {
        ToolOrigin::Mcp { .. } => MutationLockKey::Exclusive,
        ToolOrigin::Builtin | ToolOrigin::SkillLoader => match tool.tool.id() {
            "bash" | "kill_task" => MutationLockKey::Exclusive,
            "write_file" => lock_path_key(cwd, args, &["path"], remote),
            "search_replace" => lock_path_key(cwd, args, &["file_path", "path"], remote),
            _ => MutationLockKey::None,
        },
    }
}

fn lock_path_key(
    cwd: &std::path::Path,
    args: &serde_json::Value,
    keys: &[&str],
    remote: bool,
) -> MutationLockKey {
    for key in keys {
        if let Some(raw) = args.get(*key).and_then(serde_json::Value::as_str) {
            let path = resolve_path(cwd, raw);
            let path = if remote {
                protocol::workspace::normalize_lexically(&path)
            } else {
                normalize_path(path)
            };
            return MutationLockKey::Path(path.to_string_lossy().into_owned());
        }
    }
    MutationLockKey::Exclusive
}

pub async fn fail_truncated_tool_calls(
    calls: Vec<ToolCall>,
    ctx: &TurnCtx,
    tools: &tools::ToolSnapshot,
    cancel: &CancellationToken,
) -> ToolBatch {
    for call in &calls {
        let display_id = ctx
            .events
            .alloc_tool_display_id(&call.id)
            .unwrap_or_else(|_| call.id.clone());
        if !emit_prepared(ctx, call, tools, &display_id) {
            fail_content_budget(ctx, cancel);
            return ToolBatch::Stop(TurnOutcome::Error {
                message: "content budget exceeded".into(),
            });
        }
        let content = format!(
            "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
            call.name
        );
        let executed = ExecutedCall::terminal(&call.name, InvocationOutcome::Failed, content);
        if matches!(
            ctx.events.send(SessionEvent::tool_finished(
                display_id,
                call.name.clone(),
                executed.outcome,
                executed.summary.clone(),
                executed.preview.clone(),
                executed.preview_truncated,
                executed.display.clone(),
            )),
            Err(SessionSendError::Budget(_))
        ) {
            fail_content_budget(ctx, cancel);
            return ToolBatch::Stop(TurnOutcome::Error {
                message: "content budget exceeded".into(),
            });
        }
        if let Err(error) = push_tool_result(
            ctx,
            &call.id,
            executed.content,
            Vec::new(),
            executed.display.as_ref(),
            ToolResultStatus {
                ok: false,
                outcome: InvocationOutcome::Failed,
            },
            None,
        )
        .await
        {
            return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
        }
    }
    ToolBatch::Continue
}

pub async fn execute_tool_calls(
    calls: Vec<ToolCall>,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    tools: &tools::ToolSnapshot,
) -> ToolBatch {
    let mut seen_ids = HashSet::new();
    let calls: Vec<ToolCall> = calls
        .into_iter()
        .filter(|call| call.id.is_empty() || seen_ids.insert(call.id.clone()))
        .collect();
    restore_agents_md_history(ctx).await;
    let (done_tx, done_rx) = mpsc::unbounded_channel();
    let mut coord = Coordinator {
        slots: calls
            .iter()
            .map(|call| {
                let display_id = ctx
                    .events
                    .alloc_tool_display_id(&call.id)
                    .unwrap_or_else(|_| call.id.clone());
                Slot::pending(call, tools, display_id)
            })
            .collect(),
        ctx,
        cancel,
        done_rx,
    };
    for (index, call) in calls.iter().enumerate() {
        if !emit_prepared(ctx, call, tools, &coord.slots[index].display_id) {
            fail_content_budget(ctx, cancel);
            return ToolBatch::Stop(TurnOutcome::Error {
                message: "content budget exceeded".into(),
            });
        }
    }

    let mut force_cancel = false;
    let mut stop = false;
    for (index, call) in calls.iter().enumerate() {
        if cancel.is_cancelled() {
            force_cancel = true;
            finish_unstarted(&mut coord, index, InvocationOutcome::Cancelled, "cancelled");
            break;
        }

        let display_id = coord.slots[index].display_id.clone();
        let preflight = preflight_one(call, &display_id, ctx, cancel, tools);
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
            Preflight::Rejected { tool_name } => {
                stop = true;
                let denied = coord.slots[index]
                    .mcp_terminal(InvocationOutcome::Denied, user_rejected_message(&tool_name));
                coord.finish_once(index, denied);
                #[allow(clippy::needless_range_loop)]
                for rest in index + 1..calls.len() {
                    let skipped = coord.slots[rest].mcp_terminal(
                        InvocationOutcome::Skipped,
                        skipped_after_rejection_message(&calls[rest].name),
                    );
                    coord.finish_once(rest, skipped);
                }
                break;
            }
            Preflight::Run(prepared) => {
                let ordered_todo = prepared.call.name == "todo_write";
                let ask_user = prepared.call.name == "ask_user";
                // A todo write changes shared session state even though it does
                // not need the file mutation lock. Once started, cancellation
                // must retain its actual result instead of aborting the task.
                let mutating = ordered_todo || !matches!(prepared.lock_key, MutationLockKey::None);
                coord.slots[index].mutating = mutating;
                let ctx_task = ctx.clone();
                let cancel_task = cancel.clone();
                let done_tx = done_tx.clone();
                let tools = tools.clone();
                coord.slots[index].handle = Some(tokio::spawn(async move {
                    let mut panic_notify = PanicNotify {
                        index,
                        done_tx: done_tx.clone(),
                        disarmed: false,
                    };
                    let executed = execute_prepared(ctx_task, *prepared, cancel_task, tools).await;
                    panic_notify.disarmed = true;
                    let _ = done_tx.send(Completion {
                        index,
                        result: TaskOutcome::Finished(Box::new(executed)),
                    });
                }));
                if ordered_todo || ask_user {
                    // The model sees tool results in slot order. Finish each
                    // todo write before starting a later call in this batch so
                    // result order matches shared-list update order. A question
                    // is a barrier: later calls must not start until it settles.
                    coord.wait_for_slot(index).await;
                }
                if ask_user && slot_pauses(&coord.slots[index]) {
                    finish_unstarted(
                        &mut coord,
                        index + 1,
                        InvocationOutcome::Skipped,
                        "skipped until the user answers",
                    );
                    break;
                }
            }
        }
    }
    drop(done_tx);
    coord.wait_remaining(cancel, force_cancel).await;
    persist_slots(coord.slots, ctx, cancel, force_cancel, stop).await
}

fn emit_prepared(
    ctx: &TurnCtx,
    call: &ToolCall,
    tools: &tools::ToolSnapshot,
    display_id: &str,
) -> bool {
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
    !matches!(
        ctx.events.send(SessionEvent::ToolCallPrepared {
            call_id: display_id.to_string(),
            name: call.name.clone(),
            summary,
            display,
        }),
        Err(SessionSendError::Budget(_))
    )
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
    cancel: &'a CancellationToken,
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
                if matches!(
                    self.ctx.events.send(SessionEvent::TodosUpdated {
                        items: snapshot.items.clone(),
                        prompt_text: executed.content.clone(),
                        generation: snapshot.generation,
                    }),
                    Err(SessionSendError::Budget(_))
                ) {
                    fail_content_budget(self.ctx, self.cancel);
                }
            }
        }
        if matches!(
            self.ctx.events.send(SessionEvent::tool_finished(
                slot.display_id.clone(),
                slot.name.clone(),
                executed.outcome,
                executed.summary.clone(),
                executed.preview.clone(),
                executed.preview_truncated,
                executed.display.clone(),
            )),
            Err(SessionSendError::Budget(_))
        ) {
            fail_content_budget(self.ctx, self.cancel);
        }
        slot.outcome = Some(executed);
    }

    fn apply_completion(&mut self, completion: Completion) {
        match completion.result {
            TaskOutcome::Finished(executed) => self.finish_once(completion.index, *executed),
            TaskOutcome::Panic => {
                let executed = self.slots[completion.index]
                    .mcp_terminal(InvocationOutcome::Failed, "tool task panicked");
                self.finish_once(completion.index, executed);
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
                        index,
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

async fn preflight_one(
    call: &ToolCall,
    display_id: &str,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    tools: &tools::ToolSnapshot,
) -> Preflight {
    let published = tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        published = ctx.permission.wait_child_publication() => published,
    };
    if !published {
        return Preflight::Cancelled;
    }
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
    let enforceability = (call.name == "bash")
        .then(|| ctx.policy.bash_verdict())
        .flatten();
    let evaluated = ctx.policy.policy.evaluate_all(&accesses, &ctx.cwd);
    let verdict = enforceability.or(evaluated.verdict.clone());
    let outside_boundary = is_edit_tool(&call.name)
        && ctx.policy.enforce_workspace_boundary
        && accesses.iter().any(|a| {
            matches!(a, ToolAccess::Edit(p) if !ctx.policy.policy.contains_write_path(p, &ctx.cwd, &ctx.policy.writable_roots))
        });
    if let Some(PolicyVerdict::Deny(reason)) = &verdict {
        return Preflight::Ready(
            ExecutedCall::terminal(
                &call.name,
                InvocationOutcome::Denied,
                format!("permission denied: {reason}"),
            )
            .with_mcp_identity(&registered.origin, &args, false),
        );
    }
    if outside_boundary {
        return Preflight::Ready(
            ExecutedCall::terminal(
                &call.name,
                InvocationOutcome::Denied,
                "permission denied: path is outside configured writable roots",
            )
            .with_mcp_identity(&registered.origin, &args, false),
        );
    }

    let standalone_read =
        call.name == "read_file" && matches!(registered.origin, ToolOrigin::Builtin);
    let tool_ctx = guarded_context(ctx, cancel, None, ReadGuardPhase::Preview, standalone_read);
    let preview = permission_preview_for(&tool_ctx, display_id, &registered, &args).await;
    let summary = preview.summary.clone();
    let grant = grant_for_registered_mode(
        &ctx.cwd,
        &registered,
        &args,
        ctx.policy.policy.uses_remote_paths(),
    );
    let remembered = grant.as_ref().map(|grant| {
        let scope = approval_scope(
            &ctx.executor_session_id,
            &ctx.cwd,
            Some(ctx.executor_session_id.as_str()),
            &call.name,
            grant.clone(),
        );
        ctx.permission.remembered_decision(&scope)
    });
    if matches!(remembered, Some(Some(PermissionDecision::Deny))) {
        return Preflight::Ready(
            ExecutedCall::terminal(
                &call.name,
                InvocationOutcome::Denied,
                "permission denied: remembered rejection",
            )
            .with_mcp_identity(&registered.origin, &args, false),
        );
    }

    let forced_ask = matches!(verdict, Some(PolicyVerdict::Ask(_))) && !ctx.permission.bypass();
    let decision = match &verdict {
        Some(PolicyVerdict::Allow) => PermissionDecision::Allow,
        _ => {
            let remembered_allow = matches!(remembered, Some(Some(PermissionDecision::Allow)));
            let auto = remembered_allow
                || (!forced_ask
                    && (is_auto_allow(&call.name)
                        || ctx.permission.bypass()
                        || (ctx.permission.accept_edits() && is_edit_tool(&call.name))
                        || grant.as_ref().is_some_and(|g| ctx.permission.is_granted(g))));
            if auto {
                PermissionDecision::Allow
            } else {
                let _ = ctx.events.send(SessionEvent::ToolPhaseChanged {
                    call_id: display_id.to_string(),
                    phase: InvocationPhase::AwaitingPermission,
                });
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => PermissionDecision::Cancelled,
                    decision = ctx.permission.request_preview(&call.name, &preview, grant.clone()) => {
                        if cancel.is_cancelled() {
                            PermissionDecision::Cancelled
                        } else {
                            decision
                        }
                    }
                }
            }
        }
    };

    match decision {
        PermissionDecision::Allow => Preflight::Run(Box::new(PreparedCall {
            display_id: display_id.to_string(),
            lock_key: mutation_lock_key(
                &registered,
                &ctx.cwd,
                &args,
                ctx.policy.policy.uses_remote_paths(),
            ),
            call: call.clone(),
            args,
            accesses,
            summary,
            evaluated,
            origin: registered.origin.clone(),
            invocation,
        })),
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
    cancel: CancellationToken,
    tools: tools::ToolSnapshot,
) -> ExecutedCall {
    let name = prepared.call.name.clone();
    let call_id = prepared.display_id.clone();
    let _ = ctx.events.send(SessionEvent::ToolPhaseChanged {
        call_id: call_id.clone(),
        phase: InvocationPhase::WaitingForExecution,
    });
    let _lock = match &prepared.lock_key {
        MutationLockKey::Path(path) => {
            tokio::select! {
                _ = cancel.cancelled() => return cancelled_execution(&name, &prepared.origin, &prepared.args),
                guard = ctx.bridge.file_op_lock().wait_for_path(path) => Some(guard),
            }
        }
        MutationLockKey::Exclusive => {
            tokio::select! {
                _ = cancel.cancelled() => return cancelled_execution(&name, &prepared.origin, &prepared.args),
                guard = ctx.bridge.file_op_lock().wait_for_exclusive() => Some(guard),
            }
        }
        MutationLockKey::None => None,
    };
    if cancel.is_cancelled() {
        return cancelled_execution(&name, &prepared.origin, &prepared.args);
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
    if let Err(SessionSendError::Budget(_)) = ctx.events.send(SessionEvent::ToolStarted {
        call_id: call_id.clone(),
        name: name.clone(),
        summary: started_summary,
        display: started,
    }) {
        fail_content_budget(&ctx, &cancel);
        return cancelled_execution(&name, &prepared.origin, &prepared.args);
    }
    let (out_tx, mut out_rx) = mpsc::channel::<ToolOutputDelta>(TOOL_OUTPUT_CHANNEL_CAPACITY);
    let events = ctx.events.clone();
    let pump_ctx = ctx.clone();
    let pump_cancel = cancel.clone();
    let pump_call_id = call_id.clone();
    let pump_name = name.clone();
    let mut pump = UnattachedPump {
        handle: Some(tokio::spawn(async move {
            while let Some(delta) = out_rx.recv().await {
                let event = match delta.bytes {
                    Some(bytes) => SessionEvent::ToolOutputBytes {
                        call_id: pump_call_id.clone(),
                        name: pump_name.clone(),
                        text: delta.text,
                        bytes,
                    },
                    None => SessionEvent::ToolOutputDelta {
                        call_id: pump_call_id.clone(),
                        name: pump_name.clone(),
                        text: delta.text,
                    },
                };
                if let Err(SessionSendError::Budget(_)) = events.send(event) {
                    fail_content_budget(&pump_ctx, &pump_cancel);
                    break;
                }
            }
        })),
    };
    let turn_id = ctx
        .change_turn
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    let tool_ctx = guarded_context(
        &ctx,
        &cancel,
        Some(out_tx.clone()),
        ReadGuardPhase::Execute(approved),
        prepared.call.name == "read_file" && matches!(prepared.origin, ToolOrigin::Builtin),
    )
    .with_change_call(tools::FileChangeCall {
        executor_session_id: ctx.executor_session_id.clone(),
        turn_id,
        call_id: call_id.clone(),
    });
    let tool_ctx = if ctx.events.is_reliable() && name == "bash" {
        // The command backend retains two stream callbacks until its actual
        // readers finish, including after a command enters the background.
        let output_bytes = std::mem::size_of::<ReliableToolOutput>()
            .saturating_add(2 * std::mem::size_of::<usize>())
            // Each physical reader can own one blocked raw block, its decoded
            // text and the future that retries admission. The helper bounds a
            // raw block at 64 KiB; reserve the simultaneous scratch owners.
            .saturating_add(2 * (8 * tools::RELIABLE_OUTPUT_BLOCK_BYTES + 4096))
            .saturating_add(call_id.len())
            .saturating_add(name.len());
        let output_hold = match ctx
            .events
            .budget()
            .map(|budget| budget.try_reserve(0, output_bytes))
            .transpose()
        {
            Ok(hold) => hold,
            Err(_) => {
                fail_content_budget(&ctx, &cancel);
                return cancelled_execution(&name, &prepared.origin, &prepared.args);
            }
        };
        let output = ReliableToolOutput {
            events: ctx.events.clone(),
            cancel: cancel.clone(),
            call_id: call_id.clone(),
            name: name.clone(),
            _hold: output_hold,
            // A detached command's output outlives this turn. Its failure
            // needs task-specific attribution, not the current turn's flag.
            stop_on_unfit: matches!(prepared.origin, ToolOrigin::Builtin)
                && prepared
                    .args
                    .get("background")
                    .and_then(serde_json::Value::as_bool)
                    != Some(true)
                && prepared
                    .args
                    .get("block_until_ms")
                    .is_none_or(serde_json::Value::is_null),
        };
        let tool_ctx = tool_ctx.with_output_observer(Arc::new(output));
        let bytes = std::mem::size_of::<TerminalEventObserver>()
            .saturating_add(2 * std::mem::size_of::<usize>())
            .saturating_add(call_id.len());
        let hold = match ctx
            .events
            .budget()
            .map(|budget| budget.try_reserve(0, bytes))
            .transpose()
        {
            Ok(hold) => hold,
            Err(_) => {
                fail_content_budget(&ctx, &cancel);
                return cancelled_execution(&name, &prepared.origin, &prepared.args);
            }
        };
        tool_ctx.with_terminal_observer(Arc::new(TerminalEventObserver {
            events: ctx.events.clone(),
            call_id: call_id.clone(),
            _hold: hold,
        }))
    } else {
        tool_ctx
    };
    let result = match prepared.invocation {
        PreparedInvocation::ToolArgs(args) => tools.call(tool_ctx, &prepared.call.name, args).await,
        PreparedInvocation::Skill(skill) => {
            let result = LoadSkillTool::run_prepared(&tool_ctx, skill).await;
            drop(tool_ctx);
            result
        }
    };
    drop(out_tx);
    match pump_task_id(&prepared.call.name, &result, &ctx.bridge.tasks) {
        Some(id) => {
            ctx.bridge.tasks.attach_pump(&id, pump.disarm());
        }
        None => {
            let _ = pump.disarm().await;
        }
    }
    let mut executed = ExecutedCall::from_result(&name, result, &prepared.origin, &prepared.args);
    for path in discovery_targets(&ctx, &name, &prepared.accesses) {
        executed
            .discovered
            .extend(ctx.bridge.discover_agents_md(&path));
    }
    executed
}

async fn persist_slots(
    mut slots: Vec<Slot>,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    force_cancel: bool,
    rejected: bool,
) -> ToolBatch {
    let mut discovered = Vec::new();
    for slot in &mut slots {
        if let Some(handle) = slot.handle.take() {
            let _ = handle.await;
        }
        if let Some(outcome) = &mut slot.outcome {
            discovered.append(&mut outcome.discovered);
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
        let control = executed.and_then(|outcome| match &outcome.control {
            Some(tools::ToolControl::WaitingUser {
                question_id,
                message,
            }) => Some(WaitingUserControl {
                version: 1,
                question_id: question_id.clone(),
                call_id: slot.id.clone(),
                message: message.clone(),
                consumed: false,
            }),
            _ => None,
        });
        if let Err(error) = push_tool_result(
            ctx,
            &slot.id,
            content.to_string(),
            images,
            display,
            ToolResultStatus { ok, outcome },
            control,
        )
        .await
        {
            if force_cancel || cancel.is_cancelled() {
                let message = format!("failed to persist cancellation: {error}");
                let _ = ctx.events.send(SessionEvent::Error {
                    message: message.clone(),
                });
                return ToolBatch::Stop(TurnOutcome::Error { message });
            }
            return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
        }
    }
    if let Err(error) = persist_agents_md_reminder(ctx, &discovered).await {
        return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
    }
    if ctx.events.budget_failed() {
        return ToolBatch::Stop(TurnOutcome::Error {
            message: "content budget exceeded".into(),
        });
    }
    // Recheck after asynchronous persistence: a real cancellation may arrive
    // while a denied or skipped result is being committed.
    if force_cancel || cancel.is_cancelled() {
        return ToolBatch::Stop(TurnOutcome::Cancelled);
    }
    if rejected {
        return ToolBatch::Stop(TurnOutcome::PermissionDenied);
    }
    for slot in &slots {
        let Some(control) = slot
            .outcome
            .as_ref()
            .and_then(|outcome| outcome.control.clone())
        else {
            continue;
        };
        match control {
            tools::ToolControl::WaitingUser {
                question_id,
                message,
            } => {
                if ctx
                    .chat
                    .push_item(ConversationItem::assistant(message.clone(), Vec::new()))
                    .await
                    .is_err()
                {
                    return ToolBatch::Stop(TurnOutcome::Error {
                        message: "failed to persist the question".into(),
                    });
                }
                let _ = ctx.events.send(SessionEvent::TextDelta {
                    text: message.clone(),
                });
                return ToolBatch::Stop(TurnOutcome::WaitingUser {
                    question_id,
                    message,
                });
            }
            tools::ToolControl::Rejected { code, message } => {
                return ToolBatch::Stop(TurnOutcome::RejectedInteraction { code, message });
            }
        }
    }
    ToolBatch::Continue
}

fn slot_pauses(slot: &Slot) -> bool {
    slot.outcome.as_ref().is_some_and(|outcome| {
        matches!(
            outcome.control,
            Some(tools::ToolControl::WaitingUser { .. } | tools::ToolControl::Rejected { .. })
        )
    })
}

fn guarded_context(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    output: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    phase: ReadGuardPhase,
    standalone_read: bool,
) -> ToolContext {
    let turn_id = ctx.change_turn.lock().expect("change turn").clone();
    let mut context = ToolContext::new(ctx.cwd.clone(), cancel.clone())
        .with_output(output)
        .with_read_phase(phase)
        .with_execution(ExecutionOwner {
            session_id: ctx.executor_session_id.clone(),
            executor_id: Some(ctx.executor_session_id.clone()),
            turn_id: Some(turn_id),
        })
        .with_sandbox(SandboxRequirement::from_enforcement(
            ctx.policy.bash_enforcement,
        ))
        .with_guards(
            Some(ReadPathGuard::from_policy(&ctx.policy, ctx.cwd.clone())),
            Some(WritePathGuard::from_policy(&ctx.policy, ctx.cwd.clone())),
        );
    if let Some(workspace) = &ctx.workspace {
        context = context.with_workspace(workspace.clone());
    }
    if let Some(ledger) = &ctx.changes {
        context = context.with_changes(Arc::clone(ledger) as Arc<dyn tools::FileChangeObserver>);
    }
    if let Some(files) = ctx.bridge.files() {
        let files = if standalone_read {
            files.standalone_reader().unwrap_or(files)
        } else {
            files
        };
        context = context.with_files(files);
    }
    if let Some(discovery) = ctx.extensions.discovery_source() {
        context = context.with_discovery(discovery);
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
            for item in &items {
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

struct ToolResultStatus {
    ok: bool,
    outcome: InvocationOutcome,
}

async fn push_tool_result(
    ctx: &TurnCtx,
    tool_call_id: &str,
    content: String,
    images: Vec<ImageRef>,
    display: Option<&ToolDisplayData>,
    status: ToolResultStatus,
    control: Option<WaitingUserControl>,
) -> chat::ChatResult<()> {
    let ToolResultStatus { ok, outcome } = status;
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
            control,
        })
        .await
}

#[cfg(test)]
mod tests {
    #[tokio::test(start_paused = true)]
    async fn reliable_output_retries_the_exact_block_and_holds_credit_until_written() {
        use std::task::Poll;
        use tools::ToolOutputObserver;

        let budget = protocol::ContentBudget::new(100, 32768);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = crate::session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let observer = super::ReliableToolOutput {
            events: sender.clone(),
            call_id: "retry-call".into(),
            name: "bash".into(),
            cancel: CancellationToken::new(),
            _hold: Some(budget.try_reserve(0, 128).unwrap()),
            stop_on_unfit: false,
        };
        let text = String::from("retry block");
        let bytes = b"retry block".to_vec();
        let text_identity = text.as_ptr();
        let bytes_identity = bytes.as_ptr();
        let current = budget.snapshot();
        let pressure = budget
            .try_reserve(0, current.max_bytes - current.bytes)
            .unwrap();
        let full = budget.snapshot();
        let mut send = observer.send(tools::ToolOutputDelta {
            text,
            bytes: Some(bytes),
        });
        let started = tokio::time::Instant::now();
        std::future::poll_fn(|cx| {
            assert!(send.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(budget.snapshot(), full);
        assert!(!observer.cancel.is_cancelled());
        assert!(!sender.budget_failed());
        assert!(receiver.try_recv().is_err());
        drop(pressure);
        // The current implementation sleeps for five milliseconds even when
        // capacity is returned immediately after the failed attempt.  Poll
        // explicitly so the runtime cannot auto-advance to the timer.
        std::future::poll_fn(|cx| {
            assert!(send.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        tokio::time::advance(std::time::Duration::from_millis(4)).await;
        std::future::poll_fn(|cx| {
            assert!(send.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert!(receiver.try_recv().is_err());
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(5));
        // Poll exactly once at the fifth millisecond. Awaiting `send` here
        // would allow a paused runtime to auto-advance to a later deadline.
        std::future::poll_fn(|cx| {
            assert!(matches!(send.as_mut().poll(cx), Poll::Ready(true)));
            Poll::Ready(())
        })
        .await;
        drop(send);
        let held = budget.snapshot();
        let crate::SessionEvent::ToolOutputBytes {
            call_id,
            name,
            text,
            bytes,
        } = receiver.recv().await.unwrap()
        else {
            panic!("exact retry block");
        };
        assert_eq!(call_id, "retry-call");
        assert_eq!(name, "bash");
        assert_eq!(text.as_ptr(), text_identity);
        assert_eq!(bytes.as_ptr(), bytes_identity);
        assert_eq!(text, "retry block");
        assert_eq!(bytes, b"retry block");
        assert_eq!(budget.snapshot(), held, "dequeue is not Written");
        drop((call_id, name, text, bytes));
        assert_eq!(budget.snapshot(), held, "payload Drop is not Written");
        let token = receiver.last_write_token().unwrap();
        receiver.finish_write_token(token);
        let released = budget.snapshot();
        assert!(released.bytes < held.bytes);
        receiver.finish_write_token(token);
        assert_eq!(budget.snapshot(), released, "refund exactly once");
        drop((receiver, sender, observer, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_output_retry_can_be_cancelled_by_its_caller() {
        use std::task::Poll;
        use tools::ToolOutputObserver;

        let budget = protocol::ContentBudget::new(100, 32768);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = crate::session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let cancel = CancellationToken::new();
        let observer = super::ReliableToolOutput {
            events: sender.clone(),
            call_id: "retry-cancel".into(),
            name: "bash".into(),
            cancel: cancel.clone(),
            _hold: Some(budget.try_reserve(0, 128).unwrap()),
            stop_on_unfit: false,
        };
        let current = budget.snapshot();
        let pressure = budget
            .try_reserve(0, current.max_bytes - current.bytes)
            .unwrap();
        let mut send = observer.send(tools::ToolOutputDelta {
            text: "pending".into(),
            bytes: Some(b"pending".to_vec()),
        });
        std::future::poll_fn(|cx| {
            assert!(send.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        // The backend, not ReliableToolOutput itself, selects cancellation
        // against this future and drops it on cancellation.
        cancel.cancel();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = &mut send => panic!("pending output completed before cancellation"),
        }
        drop(send);
        drop(pressure);
        tokio::time::advance(std::time::Duration::from_millis(5)).await;
        assert!(receiver.try_recv().is_err());
        assert!(!sender.budget_failed());
        drop((receiver, sender, observer, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_output_unfit_block_fails_without_retry() {
        use tools::ToolOutputObserver;

        let budget = protocol::ContentBudget::new(100, 32768);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 32768,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = crate::session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let observer = super::ReliableToolOutput {
            events: sender.clone(),
            call_id: "unfit".into(),
            name: "bash".into(),
            cancel: CancellationToken::new(),
            _hold: Some(budget.try_reserve(0, 128).unwrap()),
            stop_on_unfit: true,
        };
        let started = tokio::time::Instant::now();
        assert!(
            !observer
                .send(tools::ToolOutputDelta {
                    text: "unfit".into(),
                    bytes: None,
                })
                .await
        );
        assert_eq!(tokio::time::Instant::now(), started);
        assert!(observer.cancel.is_cancelled());
        assert!(sender.budget_failed());
        assert!(receiver.try_recv().is_err());
        drop((receiver, sender, observer, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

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

    use super::{execute_tool_calls, tool_result_preview, ToolBatch, TOOL_RESULT_PREVIEW_BYTES};
    use crate::session::{session_event_channel, TurnCtx, TurnOutcome};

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

    async fn turn_ctx(
        cwd: PathBuf,
        permission: Arc<dyn PermissionHandle>,
        policy: SessionPolicy,
    ) -> (TurnCtx, ChatStateHandle) {
        let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        let (sampler, _) = scripted_handle(vec![]);
        let (events, _rx) = session_event_channel();
        let bridge = Arc::new(ToolBridge::mvp());
        *bridge.shell_state().lock().expect("shell cwd") = tools::ShellState::new(cwd.clone());
        let ctx = TurnCtx {
            workspace: None,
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
        };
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
            matches!(batch, ToolBatch::Stop(TurnOutcome::PermissionDenied)),
            "user deny must end the turn without reporting cancellation: {batch:?}"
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
        chat.shutdown_history().await.unwrap();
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
        let result_items = loaded.items().await.unwrap();
        let result = result_items
            .iter()
            .find(|item| matches!(item, ConversationItem::ToolResult(_)))
            .expect("persisted tool result");
        let encoded = serde_json::to_value(result).unwrap();
        assert_eq!(encoded["ok"], true);
        assert_eq!(encoded["display"]["type"], "read");
        assert_eq!(encoded["display"]["data"]["path"], "sample.rs");
        assert_eq!(encoded["display"]["data"]["content"], "fn main() {}");
    }
}
