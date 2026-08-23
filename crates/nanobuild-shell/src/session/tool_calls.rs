use nanobuild_chat::rewind::CheckpointTaint;
use nanobuild_tools::{
    accesses_for, format_agents_md_discovery_reminder, grant_for, is_auto_allow, is_edit_tool,
    mutation_intent_for, parse_agents_md_discovery_reminder, preview_summary,
    within_write_boundary, ApprovedAccessSet, CaptureStatus, MutationIntent, PermissionDecision,
    PolicyVerdict, ReadGuardPhase, ReadPathGuard, SnapshotObserver, TaskRegistry, ToolAccess,
    ToolContext, ToolOutputDelta, WritePathGuard,
};
use nanobuild_types::{ConversationItem, ToolCall, ToolResultItem};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::turn::persistence_outcome;
use super::{SessionEvent, TurnCtx, TurnOutcome};

// Slow UI consumers may lose preview deltas; the capped final ToolResult remains available.
const TOOL_OUTPUT_CHANNEL_CAPACITY: usize = 64;

pub(crate) enum ToolBatch {
    Continue,
    Stop(TurnOutcome),
}

pub(crate) async fn execute_tool_calls(
    calls: Vec<ToolCall>,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
) -> ToolBatch {
    restore_agents_md_history(ctx).await;
    let mut discovered = Vec::new();
    for (index, call) in calls.iter().enumerate() {
        if cancel.is_cancelled() {
            return finish_cancelled(&calls[index..], ctx, &discovered).await;
        }

        let args = match serde_json::from_str(&call.arguments) {
            Ok(args) => args,
            Err(error) => {
                if let Err(error) =
                    push_tool_result(ctx, &call.id, format!("invalid tool arguments: {error}"))
                        .await
                {
                    return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
                }
                continue;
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
            if let Err(error) =
                push_tool_result(ctx, &call.id, format!("permission denied: {reason}")).await
            {
                return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
            }
            continue;
        }
        if outside_boundary {
            if let Err(error) = push_tool_result(
                ctx,
                &call.id,
                "permission denied: path is outside configured writable roots".into(),
            )
            .await
            {
                return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
            }
            continue;
        }

        let tool_ctx = guarded_context(ctx, cancel, None, ReadGuardPhase::Preview);
        let summary = preview_summary(&tool_ctx, &call.name, &args).await;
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
                        decision = ctx.permission.request(&call.name, &summary, grant) => decision,
                    }
                }
            }
        };

        match decision {
            PermissionDecision::Allow => {
                if call.name == "bash" {
                    ctx.rewind.mark_taint(CheckpointTaint::BashExecuted);
                }
                if let Some(intent) = mutation_intent_for(&ctx.cwd, &call.name, &args) {
                    let captured = ctx.rewind.capture_before(&ctx.cwd, intent.raw_path());
                    if matches!(intent, MutationIntent::Delete { .. })
                        && !matches!(
                            captured,
                            CaptureStatus::Captured { existed: true }
                                | CaptureStatus::AlreadyCaptured { existed: true }
                        )
                    {
                        if let Err(error) = push_tool_result(
                            ctx,
                            &call.id,
                            "delete refused: a restorable before snapshot could not be captured"
                                .into(),
                        )
                        .await
                        {
                            return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
                        }
                        continue;
                    }
                }
                let approved =
                    ApprovedAccessSet::for_call(&call.id, &call.name, &evaluated.ask_matches);
                let name = call.name.clone();
                let _ = ctx.events.send(SessionEvent::ToolStarted {
                    name: name.clone(),
                    summary,
                });
                let (out_tx, mut out_rx) =
                    mpsc::channel::<ToolOutputDelta>(TOOL_OUTPUT_CHANNEL_CAPACITY);
                let events = ctx.events.clone();
                let pump_name = name.clone();
                let pump = tokio::spawn(async move {
                    while let Some(delta) = out_rx.recv().await {
                        let _ = events.send(SessionEvent::ToolOutputDelta {
                            name: pump_name.clone(),
                            text: delta.text,
                        });
                    }
                });
                let tool_ctx = guarded_context(
                    ctx,
                    cancel,
                    Some(out_tx.clone()),
                    ReadGuardPhase::Execute(approved),
                );
                let result = ctx.bridge.call(tool_ctx, &call.name, args, &call.id).await;
                drop(out_tx);
                match background_task_id(&call.name, &result.prompt_text, &ctx.bridge.tasks) {
                    Some(id) => {
                        ctx.rewind.mark_taint(CheckpointTaint::BackgroundTask);
                        ctx.bridge.tasks.attach_pump(&id, pump);
                    }
                    None => {
                        let _ = pump.await;
                    }
                }
                let _ = ctx.events.send(SessionEvent::ToolFinished {
                    name,
                    ok: result.ok,
                });
                if let Err(error) = push_tool_result(ctx, &call.id, result.prompt_text).await {
                    return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
                }
                for path in discovery_targets(ctx, &call.name, &accesses) {
                    discovered.extend(ctx.bridge.discover_agents_md(&path));
                }
            }
            PermissionDecision::Deny => {
                if let Err(error) =
                    push_tool_result(ctx, &call.id, "permission denied".to_string()).await
                {
                    return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
                }
            }
            PermissionDecision::Cancelled => {
                return finish_cancelled(&calls[index..], ctx, &discovered).await;
            }
        }
    }

    if cancel.is_cancelled() {
        return finish_cancelled(&[], ctx, &discovered).await;
    }
    if let Err(error) = persist_agents_md_reminder(ctx, &discovered).await {
        return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
    }
    ToolBatch::Continue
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
        .with_snapshot(Some(
            std::sync::Arc::clone(&ctx.rewind) as std::sync::Arc<dyn SnapshotObserver>
        ))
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

async fn finish_cancelled(
    remaining: &[ToolCall],
    ctx: &TurnCtx,
    discovered: &[std::path::PathBuf],
) -> ToolBatch {
    if let ToolBatch::Stop(TurnOutcome::Error { message }) = write_cancelled(remaining, ctx).await {
        return ToolBatch::Stop(TurnOutcome::Error { message });
    }
    if let Err(error) = persist_agents_md_reminder(ctx, discovered).await {
        return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
    }
    ToolBatch::Stop(TurnOutcome::Cancelled)
}

async fn write_cancelled(calls: &[ToolCall], ctx: &TurnCtx) -> ToolBatch {
    for call in calls {
        if let Err(error) = push_tool_result(ctx, &call.id, "cancelled".to_string()).await {
            let message = format!("failed to persist cancellation: {error}");
            let _ = ctx.events.send(SessionEvent::Error {
                message: message.clone(),
            });
            return ToolBatch::Stop(TurnOutcome::Error { message });
        }
    }
    ToolBatch::Stop(TurnOutcome::Cancelled)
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
) -> nanobuild_chat::ChatResult<()> {
    ctx.chat
        .push_tool_result(ToolResultItem {
            tool_call_id: tool_call_id.to_string(),
            content,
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
    use nanobuild_tools::{
        PermissionDecision, PermissionGrant, PermissionHandle, PermissionPolicy, PermissionRule,
        RuleAction, RuleTool, SessionPolicy, ToolBridge,
    };
    use nanobuild_types::{ApiBackend, ConversationItem, ProviderScope, ToolCall};
    use tokio_util::sync::CancellationToken;

    use super::execute_tool_calls;
    use crate::session::{session_event_channel, TurnCtx};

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
        let policy = PermissionPolicy::compile(&[PermissionRule {
            action: RuleAction::Ask,
            tool: RuleTool::Read,
            pattern: Some("**/*.txt".into()),
        }])
        .unwrap();
        SessionPolicy {
            policy,
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: nanobuild_tools::BashEnforcement::Unrestricted,
            sandbox_available: false,
        }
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
        let ctx = TurnCtx {
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(std::sync::Mutex::new(None)),
            chat: chat.clone(),
            bridge: Arc::new(ToolBridge::mvp()),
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
    async fn approved_ask_allows_exact_read_but_not_unapproved_children() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        std::fs::create_dir(&docs).unwrap();
        std::fs::write(docs.join("secret.txt"), "alpha-classified-42").unwrap();
        std::fs::write(docs.join("sibling.txt"), "beta-neighbor-99").unwrap();
        std::fs::write(docs.join("public.rs"), "pub fn ok() {}").unwrap();
        let permission = Arc::new(ScriptedPermission::new([
            PermissionDecision::Allow,
            PermissionDecision::Deny,
            PermissionDecision::Deny,
            PermissionDecision::Deny,
        ]));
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
}
