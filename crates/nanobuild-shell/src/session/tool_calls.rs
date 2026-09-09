use nanobuild_tools::{
    accesses_for, format_agents_md_discovery_reminder, grant_for, is_auto_allow, is_edit_tool,
    normalize_path, parse_agents_md_discovery_reminder, permission_preview, resolve_path,
    within_write_boundary, ApprovedAccessSet, PermissionDecision, PolicyEvaluation, PolicyVerdict,
    ReadGuardPhase, ReadPathGuard, TaskRegistry, ToolAccess, ToolContext, ToolDisplayData,
    ToolOutputDelta, ToolRunResult, WritePathGuard,
};
use nanobuild_types::{ConversationItem, ToolCall, ToolResultItem};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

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
pub(crate) enum ToolBatch {
    Continue,
    Stop(TurnOutcome),
}

enum MutationLockKey {
    None,
    Path(String),
    Exclusive,
}

struct PreparedCall {
    call: ToolCall,
    args: serde_json::Value,
    accesses: Vec<ToolAccess>,
    summary: String,
    evaluated: PolicyEvaluation,
    lock_key: MutationLockKey,
}

struct ExecutedCall {
    ok: bool,
    content: String,
    display: Option<ToolDisplayData>,
    discovered: Vec<std::path::PathBuf>,
}

enum Preflight {
    Ready(String),
    Run(Box<PreparedCall>),
    Cancelled,
    Rejected { tool_name: String },
}

struct Slot {
    id: String,
    outcome: Option<ExecutedCall>,
    handle: Option<tokio::task::JoinHandle<ExecutedCall>>,
    mutating: bool,
}

impl Slot {
    fn ready(id: String, content: String) -> Self {
        Self {
            id,
            outcome: Some(ExecutedCall {
                ok: false,
                content,
                display: None,
                discovered: Vec::new(),
            }),
            handle: None,
            mutating: false,
        }
    }

    fn running(id: String, handle: tokio::task::JoinHandle<ExecutedCall>, mutating: bool) -> Self {
        Self {
            id,
            outcome: None,
            handle: Some(handle),
            mutating,
        }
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
    cwd: &std::path::Path,
    name: &str,
    args: &serde_json::Value,
) -> MutationLockKey {
    match name {
        "bash" | "kill_task" => MutationLockKey::Exclusive,
        "write_file" => lock_path_key(cwd, args, &["path"]),
        "search_replace" => lock_path_key(cwd, args, &["file_path", "path"]),
        _ => MutationLockKey::None,
    }
}

fn lock_path_key(
    cwd: &std::path::Path,
    args: &serde_json::Value,
    keys: &[&str],
) -> MutationLockKey {
    for key in keys {
        if let Some(raw) = args.get(*key).and_then(serde_json::Value::as_str) {
            return MutationLockKey::Path(
                normalize_path(resolve_path(cwd, raw))
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    MutationLockKey::Exclusive
}

pub(crate) async fn execute_tool_calls(
    calls: Vec<ToolCall>,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
) -> ToolBatch {
    restore_agents_md_history(ctx).await;
    let mut slots: Vec<Slot> = Vec::with_capacity(calls.len());
    for (index, call) in calls.iter().enumerate() {
        if cancel.is_cancelled() {
            for rest in &calls[index..] {
                slots.push(Slot::ready(rest.id.clone(), "cancelled".into()));
            }
            return persist_slots(slots, ctx, true).await;
        }

        match preflight_one(call, ctx, cancel).await {
            Preflight::Ready(content) => slots.push(Slot::ready(call.id.clone(), content)),
            Preflight::Cancelled => {
                slots.push(Slot::ready(call.id.clone(), "cancelled".into()));
                for rest in &calls[index + 1..] {
                    slots.push(Slot::ready(rest.id.clone(), "cancelled".into()));
                }
                return persist_slots(slots, ctx, true).await;
            }
            Preflight::Rejected { tool_name } => {
                slots.push(Slot::ready(
                    call.id.clone(),
                    user_rejected_message(&tool_name),
                ));
                for rest in &calls[index + 1..] {
                    slots.push(Slot::ready(
                        rest.id.clone(),
                        skipped_after_rejection_message(&rest.name),
                    ));
                }
                return join_slots(slots, ctx, cancel, true).await;
            }
            Preflight::Run(prepared) => {
                let mutating = !matches!(prepared.lock_key, MutationLockKey::None);
                let ctx_task = ctx.clone();
                let cancel_task = cancel.clone();
                let handle = tokio::spawn(execute_prepared(ctx_task, *prepared, cancel_task));
                slots.push(Slot::running(call.id.clone(), handle, mutating));
            }
        }
    }

    join_slots(slots, ctx, cancel, false).await
}

fn user_rejected_message(tool_name: &str) -> String {
    format!("User rejected the execution for tool `{tool_name}`")
}

fn skipped_after_rejection_message(tool_name: &str) -> String {
    format!("Tool execution cancelled due to earlier permission rejection for tool `{tool_name}`")
}

async fn preflight_one(call: &ToolCall, ctx: &TurnCtx, cancel: &CancellationToken) -> Preflight {
    let args = match serde_json::from_str(&call.arguments) {
        Ok(args) => args,
        Err(error) => {
            return Preflight::Ready(format!("invalid tool arguments: {error}"));
        }
    };

    let accesses = accesses_for(&ctx.cwd, &call.name, &args);
    let enforceability = (call.name == "bash")
        .then(|| ctx.policy.bash_verdict())
        .flatten();
    let evaluated = ctx.policy.policy.evaluate_all(&accesses, &ctx.cwd);
    let verdict = enforceability.or(evaluated.verdict.clone());
    let outside_boundary = is_edit_tool(&call.name)
        && ctx.policy.enforce_workspace_boundary
        && accesses.iter().any(|a| {
            matches!(a, ToolAccess::Edit(p) if !within_write_boundary(p, &ctx.cwd, &ctx.policy.writable_roots))
        });
    if let Some(PolicyVerdict::Deny(reason)) = &verdict {
        return Preflight::Ready(format!("permission denied: {reason}"));
    }
    if outside_boundary {
        return Preflight::Ready(
            "permission denied: path is outside configured writable roots".into(),
        );
    }

    let tool_ctx = guarded_context(ctx, cancel, None, ReadGuardPhase::Preview);
    let preview = permission_preview(&tool_ctx, &call.id, &call.name, &args).await;
    let summary = preview.summary.clone();
    let grant = grant_for(&ctx.cwd, &call.name, &args);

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
                tokio::select! {
                    _ = cancel.cancelled() => PermissionDecision::Cancelled,
                    decision = ctx.permission.request_preview(&call.name, &preview, grant) => decision,
                }
            }
        }
    };

    match decision {
        PermissionDecision::Allow => Preflight::Run(Box::new(PreparedCall {
            lock_key: mutation_lock_key(&ctx.cwd, &call.name, &args),
            call: call.clone(),
            args,
            accesses,
            summary,
            evaluated,
        })),
        PermissionDecision::Deny => Preflight::Rejected {
            tool_name: call.name.clone(),
        },
        PermissionDecision::Cancelled => Preflight::Cancelled,
    }
}

fn cancelled_execution() -> ExecutedCall {
    ExecutedCall {
        ok: false,
        content: "cancelled".into(),
        display: None,
        discovered: Vec::new(),
    }
}

async fn execute_prepared(
    ctx: TurnCtx,
    prepared: PreparedCall,
    cancel: CancellationToken,
) -> ExecutedCall {
    let _lock = match &prepared.lock_key {
        MutationLockKey::Path(path) => {
            tokio::select! {
                _ = cancel.cancelled() => return cancelled_execution(),
                guard = ctx.bridge.file_op_lock().wait_for_path(path) => Some(guard),
            }
        }
        MutationLockKey::Exclusive => {
            tokio::select! {
                _ = cancel.cancelled() => return cancelled_execution(),
                guard = ctx.bridge.file_op_lock().wait_for_exclusive() => Some(guard),
            }
        }
        MutationLockKey::None => None,
    };
    if cancel.is_cancelled() {
        return cancelled_execution();
    }

    let approved = ApprovedAccessSet::for_call(
        &prepared.call.id,
        &prepared.call.name,
        &prepared.evaluated.ask_matches,
    );
    let name = prepared.call.name.clone();
    let call_id = prepared.call.id.clone();
    let started = nanobuild_tools::started_display(&name, &prepared.args);
    let _ = ctx.events.send(SessionEvent::ToolStarted {
        call_id: call_id.clone(),
        name: name.clone(),
        summary: prepared.summary,
        display: started,
    });
    let (out_tx, mut out_rx) = mpsc::channel::<ToolOutputDelta>(TOOL_OUTPUT_CHANNEL_CAPACITY);
    let events = ctx.events.clone();
    let pump_call_id = call_id.clone();
    let pump_name = name.clone();
    let pump = tokio::spawn(async move {
        while let Some(delta) = out_rx.recv().await {
            let _ = events.send(SessionEvent::ToolOutputDelta {
                call_id: pump_call_id.clone(),
                name: pump_name.clone(),
                text: delta.text,
            });
        }
    });
    let tool_ctx = guarded_context(
        &ctx,
        &cancel,
        Some(out_tx.clone()),
        ReadGuardPhase::Execute(approved),
    );
    let result = ctx
        .bridge
        .call(
            tool_ctx,
            &prepared.call.name,
            prepared.args,
            &prepared.call.id,
        )
        .await;
    drop(out_tx);
    match pump_task_id(&prepared.call.name, &result, &ctx.bridge.tasks) {
        Some(id) => {
            ctx.bridge.tasks.attach_pump(&id, pump);
        }
        None => {
            let _ = pump.await;
        }
    }
    let (preview, preview_truncated) =
        tool_result_preview(&prepared.call.name, &result.prompt_text);
    let display = result.display;
    let _ = ctx.events.send(SessionEvent::ToolFinished {
        call_id,
        name,
        ok: result.ok,
        summary: result.summary.clone(),
        preview: preview.to_string(),
        preview_truncated,
        display: display.clone(),
    });
    let mut discovered = Vec::new();
    for path in discovery_targets(&ctx, &prepared.call.name, &prepared.accesses) {
        discovered.extend(ctx.bridge.discover_agents_md(&path));
    }
    ExecutedCall {
        content: result.prompt_text,
        ok: result.ok,
        display,
        discovered,
    }
}

async fn join_slots(
    mut slots: Vec<Slot>,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    stop: bool,
) -> ToolBatch {
    while let Some(i) = slots.iter().position(|slot| slot.handle.is_some()) {
        let mut handle = slots[i].handle.take().expect("position is Some");
        tokio::select! {
            _ = cancel.cancelled() => {
                slots[i].handle = Some(handle);
                return persist_slots(slots, ctx, true).await;
            }
            result = &mut handle => {
                slots[i].outcome = Some(match result {
                    Ok(executed) => executed,
                    Err(_) => ExecutedCall {
                        ok: false,
                        content: "cancelled".into(),
                        display: None,
                        discovered: Vec::new(),
                    },
                });
            }
        }
    }
    persist_slots(slots, ctx, stop || cancel.is_cancelled()).await
}

async fn persist_slots(mut slots: Vec<Slot>, ctx: &TurnCtx, cancelled: bool) -> ToolBatch {
    let mut discovered = Vec::new();
    for slot in &mut slots {
        if slot.handle.is_some() {
            harvest_or_cancel(slot).await;
        }
        if let Some(outcome) = &mut slot.outcome {
            discovered.append(&mut outcome.discovered);
        }
    }
    for slot in &slots {
        let content = slot
            .outcome
            .as_ref()
            .map(|outcome| outcome.content.as_str())
            .unwrap_or("cancelled");
        let display = slot
            .outcome
            .as_ref()
            .and_then(|outcome| outcome.display.as_ref());
        let ok = slot.outcome.as_ref().is_some_and(|outcome| outcome.ok);
        if let Err(error) = push_tool_result(ctx, &slot.id, content.to_string(), display, ok).await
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

async fn harvest_or_cancel(slot: &mut Slot) {
    let Some(mut handle) = slot.handle.take() else {
        return;
    };
    if slot.mutating {
        slot.outcome = Some(match handle.await {
            Ok(executed) => executed,
            Err(_) => cancelled_execution(),
        });
        return;
    }
    handle.abort();
    tokio::select! {
        biased;
        result = &mut handle => {
            slot.outcome = Some(match result {
                Ok(executed) => executed,
                Err(_) => cancelled_execution(),
            });
        }
        _ = std::future::ready(()) => {
            slot.outcome = Some(cancelled_execution());
        }
    }
}

fn guarded_context(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    output: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    phase: ReadGuardPhase,
) -> ToolContext {
    ToolContext::new(ctx.cwd.clone(), cancel.clone())
        .with_output(output)
        .with_read_phase(phase)
        .with_guards(
            Some(ReadPathGuard::from_policy(&ctx.policy, ctx.cwd.clone())),
            Some(WritePathGuard::from_policy(&ctx.policy, ctx.cwd.clone())),
        )
}

async fn persist_agents_md_reminder(
    ctx: &TurnCtx,
    discovered: &[std::path::PathBuf],
) -> nanobuild_chat::ChatResult<()> {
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
            ToolAccess::Bash(_) => {}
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
    display: Option<&ToolDisplayData>,
    ok: bool,
) -> nanobuild_chat::ChatResult<()> {
    let display = display.map(serde_json::to_value).transpose()?;
    ctx.chat
        .push_tool_result(ToolResultItem {
            ok: Some(ok),
            tool_call_id: tool_call_id.to_string(),
            content,
            display,
            outcome: None,
        })
        .await
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use nanobuild_chat::ChatStateHandle;
    use nanobuild_sampler::scripted_handle;
    use std::time::{Duration, Instant};

    use nanobuild_tools::{
        AtomicPermission, PermissionDecision, PermissionGrant, PermissionHandle, PermissionPolicy,
        PermissionRule, RuleAction, RuleTool, SessionPolicy, ToolBridge,
    };
    use nanobuild_types::{ApiBackend, ConversationItem, ProviderScope, ToolCall};
    use tokio::time::timeout;
    use tokio_util::sync::CancellationToken;

    use super::{execute_tool_calls, tool_result_preview, ToolBatch, TOOL_RESULT_PREVIEW_BYTES};
    use crate::session::{session_event_channel, TurnCtx, TurnOutcome};

    #[test]
    fn final_tool_preview_keeps_a_bounded_utf8_tail() {
        let content = format!("{}终", "x".repeat(TOOL_RESULT_PREVIEW_BYTES));
        let (preview, truncated) = tool_result_preview("list_dir", &content);
        assert!(truncated);
        assert!(preview.len() <= TOOL_RESULT_PREVIEW_BYTES);
        assert!(preview.ends_with('终'));
        assert_eq!(tool_result_preview("read_file", "secret body"), ("", false));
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
            bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
            sandbox_available: false,
        }
    }

    fn empty_policy() -> SessionPolicy {
        SessionPolicy {
            policy: PermissionPolicy::compile(&[]).unwrap(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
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
        *bridge.shell_state().lock().expect("shell cwd") =
            nanobuild_tools::ShellState::new(cwd.clone());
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
            cwd,
        };
        (ctx, chat)
    }

    #[tokio::test]
    async fn user_deny_stops_batch_and_skips_remaining() {
        let dir = tempfile::tempdir().unwrap();
        let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Deny]));
        let (ctx, chat) =
            turn_ctx(dir.path().to_path_buf(), permission.clone(), empty_policy()).await;
        let batch = execute_tool_calls(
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
        execute_tool_calls(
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
            bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
            sandbox_available: false,
        };
        let permission = Arc::new(ScriptedPermission::new([]));
        permission.set_bypass(true);
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission.clone(), session).await;
        execute_tool_calls(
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
        let spawned = tokio::spawn(async move {
            execute_tool_calls(calls, &ctx, &CancellationToken::new()).await
        });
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
        let spawned =
            tokio::spawn(async move { execute_tool_calls(calls, &ctx, &cancel_task).await });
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
        execute_tool_calls(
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
        execute_tool_calls(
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
        execute_tool_calls(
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
        let spawned =
            tokio::spawn(async move { execute_tool_calls(calls, &ctx, &cancel_task).await });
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

        let batch = execute_tool_calls(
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
}
