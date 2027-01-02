use std::collections::HashMap;
use std::sync::Arc;

use protocol::{
    repaired_tool_arguments, unpack_responses_tool_id, ApiBackend, ConversationItem, ImageRef,
    InvocationOutcome, InvocationPhase, ToolCall, ToolResultItem, WaitingUserControl,
};
use sha2::{Digest as _, Sha256};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tools::{
    format_agents_md_discovery_reminder, grant_for_registered_mode_with_home,
    history_summary_with_home_and_mode, is_auto_allow, is_edit_tool, mcp_display_from_origin,
    mcp_header_summary, mcp_status_label, normalize_path, permission::approval_scope,
    permission_preview_for_checked_target, resolve_session_path, skill_header_summary,
    skill_status_label, started_display_for_with_home_and_mode, started_display_with_home_and_mode,
    truncate_head_tail, ApprovedAccessSet, BackendOperationContext, EditOpKind, ExecutionOwner,
    FileIntent, FileOpLockReleaser, FileReadEvidence, FileReadPathMode, FileReadState,
    LoadSkillTool, McpResultPreview, OnceApprovalBinding, OnceApprovalReceipt, OnceApprovalReply,
    OnceApprovalRequest, PendingFileOpLock, PermissionDecision, PolicyEvaluation, PolicyVerdict,
    PreparedInvocation, ReadGuardPhase, ReadPathGuard, RegisteredTool, SandboxRequirement,
    SessionPolicy, TaskRegistry, ToolAccess, ToolBridge, ToolContext, ToolDisplayData, ToolOrigin,
    ToolOutputDelta, ToolRunResult, WritePathGuard, MAX_DISPLAY_BYTES, MCP_STATUS_RUNNING,
};

use super::events::SessionSendError;
use super::shell_approval::{
    prepare_current_shell_approval, prepare_shell_approval, ShellApprovalEvidence,
    ShellApprovalFailure, ShellPermissionMode, ShellReviewRequirement,
};
use super::turn::{fail_content_budget, persistence_outcome};
use super::{SessionEvent, TurnCtx, TurnOutcome};

const RELIABLE_OUTPUT_STALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

struct ReliableToolOutput {
    events: super::events::SessionEventSender,
    cancel: CancellationToken,
    call_id: String,
    name: String,
    _hold: Option<protocol::ContentReservation>,
    stop_on_unfit: bool,
    wake_slots: std::sync::atomic::AtomicUsize,
    sent_text_bytes: std::sync::atomic::AtomicUsize,
    stall_timeout: std::time::Duration,
}

fn delta_text_bytes(event: &SessionEvent) -> usize {
    match event {
        SessionEvent::ToolOutputDelta { text, .. } | SessionEvent::ToolOutputBytes { text, .. } => {
            text.len()
        }
        _ => 0,
    }
}

#[allow(clippy::large_enum_variant)]
enum OutputSendAttempt {
    Sent,
    Retry(SessionEvent),
    Failed,
}

struct WakeFutureSlot<'a>(&'a std::sync::atomic::AtomicUsize);
impl Drop for WakeFutureSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

struct FundedWakeFuture<'a, F> {
    inner: std::pin::Pin<Box<F>>,
    _slot: WakeFutureSlot<'a>,
}

impl<F: std::future::Future> std::future::Future for FundedWakeFuture<'_, F> {
    type Output = F::Output;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        self.get_mut().inner.as_mut().poll(cx)
    }
}

fn wake_future_bytes<F: std::future::Future>(future: &F) -> usize {
    std::mem::size_of_val(future)
        .saturating_add(std::mem::size_of::<FundedWakeFuture<'_, F>>())
        .saturating_add(4 * std::mem::size_of::<usize>())
}

impl ReliableToolOutput {
    fn reservation_bytes(call_id: &str, name: &str) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(2 * std::mem::size_of::<usize>())
            .saturating_add(2 * (8 * tools::RELIABLE_OUTPUT_BLOCK_BYTES + 4096))
            .saturating_add(call_id.len())
            .saturating_add(name.len())
    }

    fn output_event(&self, delta: ToolOutputDelta) -> Option<SessionEvent> {
        if delta
            .bytes
            .as_ref()
            .is_some_and(|bytes| bytes.len() > tools::RELIABLE_OUTPUT_BLOCK_BYTES)
            || delta.text.len() > 3 * tools::RELIABLE_OUTPUT_BLOCK_BYTES + 4
        {
            self.events.note_budget_failure();
            self.cancel.cancel();
            return None;
        }
        Some(match delta.bytes {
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
        })
    }

    fn try_send_output(
        &self,
        event: SessionEvent,
        text_len: usize,
        wait_deadline: tokio::time::Instant,
    ) -> OutputSendAttempt {
        use std::sync::atomic::Ordering;
        let pinned = self.stop_on_unfit.then_some(self._hold.as_ref()).flatten();
        let (result, cannot_fit) = self.events.send_reliable_output(
            event,
            pinned,
            self.sent_text_bytes.load(Ordering::Acquire),
        );
        match result {
            Ok(()) => {
                self.sent_text_bytes.fetch_add(text_len, Ordering::AcqRel);
                OutputSendAttempt::Sent
            }
            Err(SessionSendError::Budget(returned)) => {
                if cannot_fit || tokio::time::Instant::now() >= wait_deadline {
                    self.events.note_budget_failure();
                    self.cancel.cancel();
                    OutputSendAttempt::Failed
                } else {
                    OutputSendAttempt::Retry(returned)
                }
            }
            Err(SessionSendError::Closed(_)) => {
                self.cancel.cancel();
                OutputSendAttempt::Failed
            }
        }
    }

    async fn send_timer(&self, delta: ToolOutputDelta) -> bool {
        let Some(mut event) = self.output_event(delta) else {
            return false;
        };
        let wait_deadline = tokio::time::Instant::now() + self.stall_timeout;
        let text_len = delta_text_bytes(&event);
        loop {
            match self.try_send_output(event, text_len, wait_deadline) {
                OutputSendAttempt::Sent => return true,
                OutputSendAttempt::Failed => return false,
                OutputSendAttempt::Retry(returned) => {
                    event = returned;
                    let until = (tokio::time::Instant::now() + std::time::Duration::from_millis(5))
                        .min(wait_deadline);
                    tokio::time::sleep_until(until).await;
                }
            }
        }
    }

    async fn send_notified(
        &self,
        delta: ToolOutputDelta,
        admission: Arc<super::EventProcessingAdmission>,
    ) -> bool {
        let Some(mut event) = self.output_event(delta) else {
            return false;
        };
        let wait_deadline = tokio::time::Instant::now() + self.stall_timeout;
        let text_len = delta_text_bytes(&event);
        loop {
            let notified = admission.output_capacity().notified();
            tokio::pin!(notified);
            // Register before checking budget so a receipt between the
            // failed attempt and awaiting the notification cannot be lost.
            notified.as_mut().enable();
            match self.try_send_output(event, text_len, wait_deadline) {
                OutputSendAttempt::Sent => return true,
                OutputSendAttempt::Failed => return false,
                OutputSendAttempt::Retry(returned) => {
                    // Keep this exact, prepaid block while the consumer frees
                    // capacity. The backend can cancel this future separately.
                    event = returned;
                    let until = (tokio::time::Instant::now() + std::time::Duration::from_millis(5))
                        .min(wait_deadline);
                    tokio::select! {
                        _ = &mut notified => {},
                        _ = tokio::time::sleep_until(until) => {},
                    }
                }
            }
        }
    }
}

impl tools::ToolOutputObserver for ReliableToolOutput {
    fn send<'life0, 'async_trait>(
        &'life0 self,
        delta: ToolOutputDelta,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        use std::sync::atomic::Ordering;
        let Some(admission) = self.events.processing_admission() else {
            return Box::pin(self.send_timer(delta));
        };
        if self
            ._hold
            .as_ref()
            .is_some_and(|hold| hold.bytes() >= Self::reservation_bytes(&self.call_id, &self.name))
            && self
                .wake_slots
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < 2).then_some(n + 1)
                })
                .is_ok()
        {
            let slot = WakeFutureSlot(&self.wake_slots);
            // Future layout is fixed by its concrete async fn type. Measure
            // it before allocating to stay inside each existing prepaid 4KiB
            // future slot, including the Box allocator bookkeeping allowance.
            let probe = self.send_notified(
                ToolOutputDelta {
                    text: String::new(),
                    bytes: None,
                },
                admission.clone(),
            );
            let bytes = wake_future_bytes(&probe);
            drop(probe);
            if bytes <= 4096 {
                return Box::pin(FundedWakeFuture {
                    inner: Box::pin(self.send_notified(delta, admission)),
                    _slot: slot,
                });
            }
            drop(slot);
        }
        Box::pin(self.send_timer(delta))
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
        let bytes = tools::terminal_presentation_metadata_bytes();
        let hold = self
            .events
            .budget()
            .map(|budget| budget.try_reserve(0, bytes))
            .transpose()
            .map_err(|_| tools::BackendError::io("terminal receipt budget exhausted"))?;
        let (written, receipt) = match hold {
            Some(hold) => tools::TerminalPresentation::gated_channel(hold)
                .map_err(|_| tools::BackendError::io("terminal receipt budget exhausted"))?,
            None => tools::TerminalPresentation::channel(None),
        };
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

fn tool_result_preview<'a>(
    name: &str,
    outcome: InvocationOutcome,
    content: &'a str,
) -> (&'a str, bool) {
    if name == "read_file" && outcome == InvocationOutcome::Succeeded {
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

#[derive(Debug)]
pub(crate) struct ToolBatchExecution {
    pub(crate) stalls: Vec<super::tasks::StallCandidate>,
    pub(crate) task_observations: Vec<tools::TaskObservation>,
    pub(crate) batch: ToolBatch,
    pub(crate) any_succeeded: bool,
    pub(crate) succeeded_call_ids: std::collections::HashSet<String>,
}

impl ToolBatchExecution {
    pub(crate) fn from_batch(batch: ToolBatch, any_succeeded: bool) -> Self {
        Self {
            batch,
            any_succeeded,
            stalls: Vec::new(),
            task_observations: Vec::new(),
            succeeded_call_ids: Default::default(),
        }
    }

    pub(crate) fn continue_with_succeeded(
        stalls: Vec<super::tasks::StallCandidate>,
        task_observations: Vec<tools::TaskObservation>,
        any_succeeded: bool,
        succeeded_call_ids: std::collections::HashSet<String>,
    ) -> Self {
        Self {
            task_observations,
            stalls,
            batch: ToolBatch::Continue,
            any_succeeded,
            succeeded_call_ids,
        }
    }

    fn stop(outcome: TurnOutcome) -> Self {
        Self {
            batch: ToolBatch::Stop(outcome),
            any_succeeded: false,
            stalls: Vec::new(),
            task_observations: Vec::new(),
            succeeded_call_ids: Default::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MutationLockKey {
    None,
    SharedRead,
    SharedPath(String),
    WritePath(String),
    Exclusive,
}

impl MutationLockKey {
    fn conflicts_with_edit(&self, edit: &Self) -> bool {
        match (self, edit) {
            (Self::None, _) | (_, Self::None) => false,
            (Self::Exclusive, _) | (_, Self::Exclusive) => true,
            (Self::SharedRead, Self::WritePath(_)) | (Self::WritePath(_), Self::SharedRead) => true,
            (Self::SharedPath(a) | Self::WritePath(a), Self::WritePath(b)) => {
                tools::file_paths_overlap(a.as_ref(), b.as_ref())
            }
            _ => false,
        }
    }

    fn is_mutating(&self) -> bool {
        matches!(self, Self::WritePath(_) | Self::Exclusive)
    }
}

fn must_join_on_cancel(tool_name: &str, lock_key: &MutationLockKey) -> bool {
    // Cancellation is cooperative once a side effect may have started. These
    // tools can run concurrently without file locks, but still owe a receipt.
    lock_key.is_mutating()
        || matches!(
            tool_name,
            "todo_write"
                | "bash"
                | "spawn_agent"
                | "send_agent_message"
                | "interrupt_agent"
                | "kill_task"
        )
}

#[derive(Clone)]
pub(crate) struct BatchFileReads {
    // Cloned with the batch through streaming, bridge dispatch and approval.
    pub(super) sample: Option<(u64, String, Arc<tools::StallView>)>,
    mode: FileReadPathMode,
    state: FileReadState,
}

impl BatchFileReads {
    pub(crate) fn new(ctx: &TurnCtx, state: FileReadState) -> Self {
        let mode =
            FileReadPathMode::for_workspace(ctx.workspace.as_ref(), ctx.bridge.files().as_deref());
        Self {
            mode,
            state,
            sample: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum AheadMutation {
    None,
    FileWriteOnly,
    Exclusive,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BashReadOnlyProof {
    lock_epoch: u64,
    shell_cwd: std::path::PathBuf,
    shell_exports: String,
    env_policy: tools::ReadonlyEnvPolicy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApprovalOrigin {
    ExplicitOrStatic,
    ExplicitPrompt,
    AutoFastPath,
    AutoClassifier,
    TrustedOnce,
}

impl ApprovalOrigin {
    fn requires_post_lock_recheck(self) -> bool {
        matches!(
            self,
            Self::AutoFastPath | Self::AutoClassifier | Self::TrustedOnce
        )
    }
}

#[derive(Clone)]
enum PhaseTrust<'a> {
    Cached(&'a PhaseTrustCache),
    Fresh,
}

impl<'a> PhaseTrust<'a> {
    async fn resolve(&self, ctx: &TurnCtx) -> crate::host::WorkspaceTrust {
        match self {
            Self::Cached(cache) => cache.resolve(ctx).await,
            Self::Fresh => ctx.effective_workspace_trust().await,
        }
    }
}

#[derive(Clone)]
struct PhaseTrustCache {
    session_id: String,
    workspace: Option<protocol::WorkspaceIdentity>,
    resolved: Arc<tokio::sync::OnceCell<crate::host::WorkspaceTrust>>,
}

impl PhaseTrustCache {
    fn new(ctx: &TurnCtx) -> Self {
        Self {
            session_id: ctx.executor_session_id.clone(),
            workspace: ctx.workspace.clone(),
            resolved: Arc::new(tokio::sync::OnceCell::new()),
        }
    }

    async fn resolve(&self, ctx: &TurnCtx) -> crate::host::WorkspaceTrust {
        if self.session_id == ctx.executor_session_id && self.workspace == ctx.workspace {
            *self
                .resolved
                .get_or_init(|| ctx.effective_workspace_trust())
                .await
        } else {
            ctx.effective_workspace_trust().await
        }
    }
}

fn is_native_untrusted_allowed(
    origin: &ToolOrigin,
    tool_id: &str,
    effective_name: &str,
    evaluated: &PolicyEvaluation,
) -> bool {
    !matches!(evaluated.verdict, Some(PolicyVerdict::Ask(_)))
        && matches!(origin, ToolOrigin::Builtin | ToolOrigin::SkillLoader)
        && is_auto_allow(tool_id)
        && tools::is_auto_safe_tool(tool_id)
        && tools::is_auto_safe_tool(effective_name)
}

pub(super) fn execution_owner_for_ctx(ctx: &TurnCtx) -> ExecutionOwner {
    let turn_id = ctx
        .current_turn_id
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .filter(|id| !id.trim().is_empty())
        .or_else(|| {
            ctx.change_turn
                .lock()
                .ok()
                .map(|guard| guard.clone())
                .filter(|id| !id.trim().is_empty())
        });
    ExecutionOwner {
        session_id: ctx.executor_session_id.clone(),
        executor_id: Some(ctx.executor_session_id.clone()),
        turn_id,
    }
}

fn active_preview_owner(
    ctx: &TurnCtx,
    preview: &tools::PermissionPreview,
    display_id: &str,
    initial_owner: &ExecutionOwner,
) -> Option<ExecutionOwner> {
    if preview.call_id != display_id {
        return None;
    }
    let live_owner = execution_owner_for_ctx(ctx);
    if &live_owner != initial_owner
        || preview.execution_owner.as_ref() != Some(&live_owner)
        || !ctx.pending_approval_guidance.is_active_owner(&live_owner)
    {
        return None;
    }
    Some(live_owner)
}

fn can_commit_session_grant(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    display_id: &str,
    preview: &tools::PermissionPreview,
    grant: Option<&tools::PermissionGrant>,
    once_active: bool,
) -> bool {
    let live_owner = execution_owner_for_ctx(ctx);
    !cancel.is_cancelled()
        && !once_active
        && grant.is_some()
        && preview.requirement.allows_reusable()
        && (!ctx.pending_approval_guidance.is_actor_managed()
            || (preview.call_id == display_id
                && preview.execution_owner.as_ref() == Some(&live_owner)
                && ctx.pending_approval_guidance.is_active_owner(&live_owner)))
}

#[allow(clippy::too_many_arguments)]
fn non_bash_execution_fingerprint(
    owner: &ExecutionOwner,
    workspace: Option<&protocol::WorkspaceIdentity>,
    cwd: &std::path::Path,
    effective_name: &str,
    tool_id: &str,
    origin: &ToolOrigin,
    approved_target: Option<&std::path::Path>,
    create_only: bool,
    args: &serde_json::Value,
    grant: Option<&tools::PermissionGrant>,
    evaluated: &PolicyEvaluation,
) -> [u8; 32] {
    use std::fmt::Write as _;
    struct HashWrite(Sha256);
    impl std::fmt::Write for HashWrite {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.0.update(s.as_bytes());
            Ok(())
        }
    }
    let mut hasher = HashWrite(Sha256::new());
    hasher.0.update(b"tandrio-once-tool-v1");
    let _ = write!(
        hasher,
        "{:?}",
        (
            owner,
            workspace,
            cwd,
            effective_name,
            tool_id,
            origin,
            approved_target,
            create_only,
            args.to_string(),
            grant,
            &evaluated.verdict,
            &evaluated.ask_matches,
        )
    );
    hasher.0.finalize().into()
}

fn effective_shell_requirement(
    base: ShellReviewRequirement,
    trust: crate::host::WorkspaceTrust,
) -> ShellReviewRequirement {
    if trust.is_trusted() {
        base
    } else {
        match base {
            ShellReviewRequirement::HumanOnly(reason) => ShellReviewRequirement::HumanOnly(reason),
            ShellReviewRequirement::Classifier
            | ShellReviewRequirement::VerifiedInspection
            | ShellReviewRequirement::None => {
                ShellReviewRequirement::HumanOnly(tools::OnceApprovalReason::UntrustedWorkspace)
            }
        }
    }
}

struct CallApprovalState {
    mode: Option<ShellPermissionMode>,
    budget: crate::aux_model::ApprovalRequestBudget,
    origin: ApprovalOrigin,
    recheck_pause: Option<BatchPromptGuard>,
}

impl CallApprovalState {
    fn new() -> Self {
        Self {
            mode: None,
            budget: crate::aux_model::ApprovalRequestBudget::new(),
            origin: ApprovalOrigin::ExplicitOrStatic,
            recheck_pause: None,
        }
    }
}

struct PreparedCall {
    automatic_only: bool,
    approval_state: CallApprovalState,
    recheck_preview: Option<tools::PermissionPreview>,
    recheck_grant: Option<tools::PermissionGrant>,
    approved_target: Option<std::path::PathBuf>,
    approved_remote_target: Option<tools::PathIdentity>,
    create_only: bool,
    preview_digest: Option<[u8; 32]>,
    reads: BatchFileReads,
    reviewed: tools::ReviewedDeclarations,
    display_id: String,
    call: ToolCall,
    effective_name: String,
    tool_id: String,
    bridged_via_tool_call: bool,
    args: serde_json::Value,
    accesses: Vec<ToolAccess>,
    summary: String,
    evaluated: PolicyEvaluation,
    lock_key: MutationLockKey,
    bash_readonly_proof: Option<BashReadOnlyProof>,
    shell_approval: Option<Box<PreparedShellApproval>>,
    once: Option<(
        OnceApprovalReceipt,
        OnceApprovalBinding,
        crate::host::WorkspaceTrust,
    )>,
    once_grant: Option<tools::PermissionGrant>,
    origin: ToolOrigin,
    invocation: PreparedInvocation,
}

/// Identify an execution independently of its call id, rationale and other UI metadata.
fn review_action_key(
    name: &str,
    args: &serde_json::Value,
    shell: Option<&ShellApprovalEvidence>,
    can_background: bool,
) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(name.as_bytes());
    digest.update([0]);
    if let Some(shell) = shell {
        digest.update(shell.state.cwd.as_os_str().as_encoded_bytes());
        digest.update([0]);
        // Bash argument validation already succeeded during admission.
        if let Ok(command) =
            serde_json::from_value::<tools::implementations::bash::BashArgs>(args.clone())
        {
            digest.update(command.command.as_bytes());
            digest.update([
                0,
                u8::from(command.effective_block_ms(can_background).is_some()),
            ]);
            return digest.finalize().into();
        }
    }
    digest.update(args.to_string());
    digest.finalize().into()
}

struct PreparedShellApproval {
    evidence: ShellApprovalEvidence,
    once: Option<(OnceApprovalReceipt, OnceApprovalBinding)>,
    used_automatic_permission: bool,
    force_recheck: bool,
    trust: crate::host::WorkspaceTrust,
}

struct ApprovalRecheck {
    call: ToolCall,
    display_id: String,
    approval_state: CallApprovalState,
    reviewed: tools::ReviewedDeclarations,
    reads: BatchFileReads,
}

#[derive(Clone, Debug)]
enum DiscoveryTarget {
    Local(std::path::PathBuf),
    LogicalDir(std::path::PathBuf),
    LogicalParent(std::path::PathBuf),
    LogicalGrep(std::path::PathBuf),
}

struct ExecutedCall {
    stalls: Vec<(tools::StallEvidence, tools::StallDiagnostic)>,
    approval_persistence_failed: bool,
    task_observations: Vec<tools::TaskObservation>,
    evidence: Option<FileReadEvidence>,
    unverified_mutation: Option<tools::FileReadKey>,
    ok: bool,
    outcome: InvocationOutcome,
    content: String,
    #[cfg(test)]
    content_truncated: bool,
    summary: String,
    preview: String,
    preview_truncated: bool,
    display: Option<ToolDisplayData>,
    discovery_targets: Vec<DiscoveryTarget>,
    todo_list: Option<tools::TodoListSnapshot>,
    images: Vec<ImageRef>,
    control: Option<tools::ToolControl>,
}

impl ExecutedCall {
    fn approval_failure(name: &str, error: chat::ChatError) -> Self {
        tracing::error!(%error, "could not safely settle pending tool approval");
        let mut result = Self::terminal(
            name,
            InvocationOutcome::Failed,
            "Failed to persist the approval decision. The tool was not executed.",
        );
        result.approval_persistence_failed = true;
        result
    }

    fn terminal(name: &str, outcome: InvocationOutcome, content: impl Into<String>) -> Self {
        let content = content.into();
        let (preview, preview_truncated) = tool_result_preview(name, outcome, &content);
        let preview = preview.to_string();
        Self {
            evidence: None,
            unverified_mutation: None,
            approval_persistence_failed: false,
            ok: outcome == InvocationOutcome::Succeeded,
            outcome,
            summary: content.clone(),
            content,
            stalls: Vec::new(),
            task_observations: Vec::new(),
            #[cfg(test)]
            content_truncated: false,
            preview,
            preview_truncated,
            display: None,
            discovery_targets: Vec::new(),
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
        let (preview, preview_truncated) =
            tool_result_preview(name, result.outcome, &result.prompt_text);
        let preview = preview.to_string();
        const MAX_SKILL_PROMPT_BYTES: usize = 64 * 1024;
        // Head/tail truncation drops middle todo lines or tool_search <functions> blocks,
        // corrupting the pane snapshot and breaking reviewed declaration replay.
        let preserve_full_text = matches!(name, "todo_write" | "tool_search");
        let max_prompt_bytes = if matches!(origin, ToolOrigin::SkillLoader) && name == "load_skill"
        {
            MAX_SKILL_PROMPT_BYTES
        } else if matches!(origin, ToolOrigin::Builtin) && name == "list_agents" {
            tools::LIST_AGENTS_MAX_RESPONSE_BYTES
        } else {
            MAX_DISPLAY_BYTES
        };
        let mut stalls = result.stalls;
        if !result.ok
            || !matches!(origin, ToolOrigin::Builtin)
            || !matches!(name, "get_task_output" | "bash")
        {
            stalls.clear();
        }
        let mut task_observations = result.task_observations;
        task_observations.retain(|o| o.operation.matches_execution(name, origin));
        let content = if preserve_full_text {
            result.prompt_text.clone()
        } else {
            truncate_tool_output_with_hint(
                name,
                origin,
                &result.prompt_text,
                max_prompt_bytes,
                args,
                &mut task_observations,
                &mut stalls,
            )
        };
        let evidence = (result.ok
            && matches!(origin, ToolOrigin::Builtin)
            && matches!(name, "read_file" | "write_file" | "edit_file"))
        .then_some(result.file_read_evidence)
        .flatten()
        .filter(FileReadEvidence::fits_display_metadata);
        let mut executed = Self {
            stalls,
            evidence,
            unverified_mutation: None,
            approval_persistence_failed: false,
            ok: result.ok,
            outcome: result.outcome,
            content,
            task_observations,
            #[cfg(test)]
            content_truncated: !preserve_full_text && result.prompt_text.len() > max_prompt_bytes,
            summary: result.summary,
            preview,
            preview_truncated,
            display: result.display,
            discovery_targets: Vec::new(),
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

fn floor_char_boundary_str(s: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn ceil_char_boundary_str(s: &str, min_bytes: usize) -> usize {
    let mut start = min_bytes.min(s.len());
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    start
}

fn truncate_tool_output_with_hint(
    name: &str,
    origin: &ToolOrigin,
    text: &str,
    max: usize,
    args: &serde_json::Value,
    observations: &mut [tools::TaskObservation],
    stalls: &mut Vec<(tools::StallEvidence, tools::StallDiagnostic)>,
) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let hint = if matches!(origin, ToolOrigin::SkillLoader) && name == "load_skill" {
        "If available, use read_file(offset, limit) for the remaining sections of <base_directory>/SKILL.md"
    } else if name == "get_task_output" {
        "Use read_file(offset, limit) on the reported output_file if available (check log_availability)"
    } else if name == "bash"
        && (args.get("block_until_ms").is_some_and(|v| !v.is_null()) || text.contains("task_id: "))
    {
        "If available, inspect status with get_task_output and use read_file(offset, limit) on the reported output_file"
    } else if name == "bash" {
        "If available, inspect the Full output log with read_file(offset, limit). Only rerun with narrower output if safe to repeat"
    } else if name == "grep" {
        "Re-run with a narrower path, glob, or pattern"
    } else {
        let content = truncate_head_tail(text, max);
        let head = floor_char_boundary_str(text, max / 2);
        let tail = ceil_char_boundary_str(text, text.len() - max / 2);
        remap_task_proofs(observations, stalls, head, tail, text.len(), content.len());
        return content;
    };

    let worst_footer = format!("\n\n[truncated {} bytes; {hint}]\n\n", text.len());
    if worst_footer.len() >= max {
        let mut fallback = format!("\n\n[truncated {} bytes; {hint}]", text.len());
        if fallback.len() > max {
            let end = floor_char_boundary_str(&fallback, max);
            fallback.truncate(end);
        }
        stalls.clear();
        for o in observations {
            o.visible_proof = None;
        }
        return fallback;
    }
    let keep = max.saturating_sub(worst_footer.len()) / 2;
    let head = floor_char_boundary_str(text, keep);
    let tail_start = ceil_char_boundary_str(text, text.len().saturating_sub(keep)).max(head);
    let omitted = tail_start.saturating_sub(head);
    let footer = format!("\n\n[truncated {omitted} bytes; {hint}]\n\n");
    let content = format!("{}{}{}", &text[..head], footer, &text[tail_start..]);
    remap_task_proofs(
        observations,
        stalls,
        head,
        tail_start,
        text.len(),
        content.len(),
    );
    content
}

// Only bytes copied from a retained range can prove a status. Searching the
// resulting text would also accept an identical line printed by the process.
fn remap_task_proofs(
    observations: &mut [tools::TaskObservation],
    stalls: &mut Vec<(tools::StallEvidence, tools::StallDiagnostic)>,
    head: usize,
    tail: usize,
    old_len: usize,
    new_len: usize,
) {
    let retained = |proof: &mut tools::TaskVisibleProof| {
        if proof.offset >= tail && proof.offset <= old_len {
            proof.offset = new_len - (old_len - proof.offset);
            true
        } else {
            proof.offset.saturating_add(proof.line.len()) <= head
        }
    };
    let mut fragments = Vec::new();
    stalls.retain_mut(|(evidence, proof)| {
        if retained(&mut proof.alert) {
            // Losing the host ID makes the alert withdrawal-only, even if
            // stdout or a later usage example contains the same ID.
            for part in [&mut proof.task_id_line, &mut proof.material] {
                if part.as_mut().is_some_and(|range| !retained(range)) {
                    *part = None;
                }
            }
            return true;
        }
        // A cut through a status can leave bytes on both sides of the
        // truncation notice. Keep each copied intersection at its exact
        // projected offset for withdrawal only. Neither can prove delivery.
        let alert = &proof.alert;
        let end = alert.offset.saturating_add(alert.line.len());
        for range in [0..head, tail..old_len] {
            let start = alert.offset.max(range.start);
            let stop = end.min(range.end);
            if start >= stop {
                continue;
            }
            let Some(line) = alert.line.get(start - alert.offset..stop - alert.offset) else {
                continue;
            };
            let offset = if start >= tail {
                new_len - (old_len - start)
            } else {
                start
            };
            fragments.push((
                evidence.clone(),
                tools::StallDiagnostic {
                    task_id_line: None,
                    alert: tools::TaskVisibleProof {
                        offset,
                        line: line.into(),
                    },
                    material: None,
                },
            ));
        }
        false
    });
    stalls.extend(fragments);
    for observation in observations {
        if observation
            .visible_proof
            .as_mut()
            .is_some_and(|p| !retained(p))
        {
            observation.visible_proof = None;
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum Preflight {
    Ready(ExecutedCall),
    Run(Box<PreparedCall>),
    Cancelled,
    Rejected {
        tool_name: String,
        reason: Option<&'static str>,
    },
}

struct Slot {
    lock_key: MutationLockKey,
    applied: bool,
    selected_call_matches: bool,
    bridged: bool,
    batch_seq: Option<usize>,
    id: String,
    display_id: String,
    binding: Option<chat::ToolResultBinding>,
    name: String,
    origin: Option<ToolOrigin>,
    args: serde_json::Value,
    outcome: Option<ExecutedCall>,
    handle: Option<JoinHandle<()>>,
    lock_releaser: Option<FileOpLockReleaser>,
    join_on_cancel: bool,
    finished: bool,
}

fn peek_tool_call_target(
    call: &ToolCall,
    tools: &tools::ToolSnapshot,
    reviewed: &tools::ReviewedDeclarations,
) -> Option<(String, RegisteredTool, serde_json::Value)> {
    if call.name != "tool_call" {
        return None;
    }
    let envelope = parse_tool_arguments(&call.arguments).ok()?;
    let resolved = tools::resolve_deferred_tool_call(tools, reviewed, &envelope).ok()?;
    Some((
        resolved.target_name,
        resolved.registered,
        resolved.arguments,
    ))
}

// Bind at receipt, including calls held behind another slot. A final batch,
// wrapper or preflight retry can only reuse the first basis for this request.
pub(super) fn bind_stop_call<'a>(
    ctx: &TurnCtx,
    reads: &'a BatchFileReads,
    call: &ToolCall,
    tools: &tools::ToolSnapshot,
    reviewed: &tools::ReviewedDeclarations,
) -> Option<(&'a str, String)> {
    let (branch, request, _) = reads.sample.as_ref()?;
    let (registered, args) = match call.name.as_str() {
        "kill_task" => (
            tools.get("kill_task")?,
            parse_tool_arguments(&call.arguments).ok()?,
        ),
        "tool_call" => {
            let (_, registered, args) = peek_tool_call_target(call, tools, reviewed)?;
            (registered, args)
        }
        _ => return None,
    };
    if registered.origin != ToolOrigin::Builtin
        || registered.tool.id() != "kill_task"
        || ctx.tasks_coordinator.lock().unwrap().stall_branch() != *branch
    {
        return None;
    }
    let args: tools::implementations::kill_task::KillTaskArgs =
        serde_json::from_value(args).ok()?;
    ctx.bridge.tasks.bind_stop_call(request, &args.task_id);
    Some((request, args.task_id))
}

pub(super) enum DelegationCall {
    Spawn(String),
    Send,
}

pub(super) fn delegation_call(
    call: &ToolCall,
    tools: &tools::ToolSnapshot,
    reviewed: &tools::ReviewedDeclarations,
) -> Option<DelegationCall> {
    let args = if call.name == "send_agent_message" {
        return Some(DelegationCall::Send);
    } else if call.name == "spawn_agent" {
        parse_tool_arguments(&call.arguments).ok()?
    } else {
        let (target, _, args) = peek_tool_call_target(call, tools, reviewed)?;
        if target == "send_agent_message" {
            return Some(DelegationCall::Send);
        }
        if target != "spawn_agent" {
            return None;
        }
        args
    };
    Some(DelegationCall::Spawn(
        args.get("agent_type")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("default")
            .to_owned(),
    ))
}

impl Slot {
    #[cfg(test)]
    fn pending(call: &ToolCall, tools: &tools::ToolSnapshot, display_id: String) -> Self {
        let reviewed = tools::ReviewedDeclarations::new();
        Self::pending_with_binding(call, tools, &reviewed, display_id, None)
    }

    fn pending_with_binding(
        call: &ToolCall,
        tools: &tools::ToolSnapshot,
        reviewed: &tools::ReviewedDeclarations,
        display_id: String,
        binding: Option<chat::ToolResultBinding>,
    ) -> Self {
        let (bridged, name, origin, args) = if let Some((target_name, registered, inner_args)) =
            peek_tool_call_target(call, tools, reviewed)
        {
            (true, target_name, Some(registered.origin), inner_args)
        } else {
            (
                false,
                call.name.clone(),
                tools
                    .get(&call.name)
                    .map(|registered| registered.origin.clone()),
                serde_json::from_str(&call.arguments).unwrap_or_else(|_| serde_json::json!({})),
            )
        };
        Self {
            lock_key: MutationLockKey::None,
            applied: false,
            selected_call_matches: true,
            bridged,
            batch_seq: None,
            id: call.id.clone(),
            display_id,
            binding,
            name,
            origin,
            args,
            outcome: None,
            handle: None,
            lock_releaser: None,
            join_on_cancel: false,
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
    Rejected(Box<ExecutedCall>),
    Panic,
}

enum ExecuteOutcome {
    Finished(Box<ExecutedCall>),
    Rejected(Box<ExecutedCall>),
}

enum ExecutionAttempt {
    Complete(ExecuteOutcome),
    RecheckApproval(Box<ApprovalRecheck>, BatchPromptGuard),
}

impl ExecutionAttempt {
    fn finished(executed: ExecutedCall) -> Self {
        Self::Complete(ExecuteOutcome::Finished(Box::new(executed)))
    }

    fn rejected(executed: ExecutedCall) -> Self {
        Self::Complete(ExecuteOutcome::Rejected(Box::new(executed)))
    }
}

#[cfg(test)]
impl ExecuteOutcome {
    fn into_executed(self) -> ExecutedCall {
        match self {
            Self::Finished(executed) | Self::Rejected(executed) => *executed,
        }
    }
}

#[derive(Clone)]
enum CompletionTarget {
    // The speculative worker admits at most one call per provider ID.
    Streamed(String),
    // Finalized slots can have duplicate or empty provider IDs.
    Final(usize),
}

struct Completion {
    target: CompletionTarget,
    result: TaskOutcome,
}

struct PanicNotify {
    target: CompletionTarget,
    done_tx: mpsc::UnboundedSender<Completion>,
    disarmed: bool,
}

impl Drop for PanicNotify {
    fn drop(&mut self) {
        if !self.disarmed && std::thread::panicking() {
            let _ = self.done_tx.send(Completion {
                target: self.target.clone(),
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

async fn classify_builtin_bash_lock_key(
    ctx: &TurnCtx,
    args: &serde_json::Value,
    logical: bool,
    ahead_mutation: AheadMutation,
    cancel: &CancellationToken,
) -> Option<(MutationLockKey, Option<BashReadOnlyProof>)> {
    let Some(cmd) = args.get("command").and_then(serde_json::Value::as_str) else {
        return Some((MutationLockKey::Exclusive, None));
    };
    if ahead_mutation == AheadMutation::Exclusive {
        return Some((MutationLockKey::Exclusive, None));
    }
    let lock_epoch = ctx.bridge.file_op_lock().mutation_epoch();
    let (state_cwd, state_exports, parsed_exports) = {
        let state_lock = ctx.bridge.shell_state();
        let Ok(state) = state_lock.lock() else {
            return Some((MutationLockKey::Exclusive, None));
        };
        let Some(parsed) = state.parse_exports() else {
            return Some((MutationLockKey::Exclusive, None));
        };
        (state.cwd.clone(), state.exports.clone(), parsed)
    };
    let env_policy = ctx.bridge.commands().readonly_env_policy();
    let unsafe_env = match env_policy {
        tools::ReadonlyEnvPolicy::Untrusted => return Some((MutationLockKey::Exclusive, None)),
        tools::ReadonlyEnvPolicy::InheritsHostProcess => {
            tools::has_unsafe_shell_env_override(&parsed_exports, true)
        }
        tools::ReadonlyEnvPolicy::CleanIsolated => {
            tools::has_unsafe_shell_env_override(&parsed_exports, false)
        }
    };
    if unsafe_env {
        return Some((MutationLockKey::Exclusive, None));
    }
    let proof = BashReadOnlyProof {
        lock_epoch,
        shell_cwd: state_cwd.clone(),
        shell_exports: state_exports,
        env_policy,
    };
    if logical
        || !ctx.bridge.commands().is_native()
        || ahead_mutation == AheadMutation::FileWriteOnly
    {
        return Some(
            if tools::is_shell_command_read_only_ast(
                cmd,
                tools::GitConfigProbe::UnavailableFailClosed,
            ) {
                (MutationLockKey::SharedRead, Some(proof))
            } else {
                (MutationLockKey::Exclusive, None)
            },
        );
    }
    let cmd_owned = cmd.to_owned();
    let probe_cwd = if state_cwd.as_os_str().is_empty() {
        ctx.cwd.clone()
    } else {
        state_cwd
    };
    let mut probe_task = tokio::task::spawn_blocking(move || {
        tools::is_shell_command_read_only_ast(
            &cmd_owned,
            tools::GitConfigProbe::LocalDir {
                cwd: &probe_cwd,
                env: Some(parsed_exports),
            },
        )
    });
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        res = &mut probe_task => Some(if matches!(res, Ok(true)) {
            (MutationLockKey::SharedRead, Some(proof))
        } else {
            (MutationLockKey::Exclusive, None)
        }),
    }
}

#[cfg(test)]
fn mutation_lock_key(
    tool: &RegisteredTool,
    cwd: &std::path::Path,
    args: &serde_json::Value,
    remote: bool,
) -> MutationLockKey {
    mutation_lock_key_with_home(tool, cwd, None, args, remote)
}

fn mutation_lock_key_with_home(
    tool: &RegisteredTool,
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    args: &serde_json::Value,
    remote: bool,
) -> MutationLockKey {
    let bash_probe = Ok(if remote {
        tools::GitConfigProbe::UnavailableFailClosed
    } else {
        tools::GitConfigProbe::LocalDir {
            cwd,
            env: Some(Vec::new()),
        }
    });
    mutation_lock_key_with_probe(tool, cwd, session_home, args, remote, bash_probe)
}

fn mutation_lock_key_with_probe(
    tool: &RegisteredTool,
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    args: &serde_json::Value,
    remote: bool,
    bash_probe: Result<tools::GitConfigProbe<'_>, ()>,
) -> MutationLockKey {
    match &tool.origin {
        ToolOrigin::Mcp { .. } => MutationLockKey::Exclusive,
        ToolOrigin::Builtin | ToolOrigin::SkillLoader => match tool.tool.id() {
            "read_file" => {
                lock_shared_path_key(cwd, session_home, args, "file_path", remote, false, true)
            }
            "list_dir" => {
                lock_shared_path_key(cwd, session_home, args, "file_path", remote, true, false)
            }
            "grep" => {
                let path = match args.get("path").and_then(serde_json::Value::as_str) {
                    Some(raw) if !raw.is_empty() => resolve_session_path(cwd, session_home, raw),
                    _ => cwd.to_path_buf(),
                };
                let normalized = if remote {
                    protocol::workspace::normalize_lexically(&path)
                } else {
                    normalize_path(path)
                };
                MutationLockKey::SharedPath(normalized.to_string_lossy().into_owned())
            }
            "write_file" | "edit_file" => {
                lock_write_path_key(cwd, session_home, args, &["file_path"], remote)
            }
            "bash" if matches!(tool.origin, ToolOrigin::Builtin) => {
                let Ok(probe) = bash_probe else {
                    return MutationLockKey::Exclusive;
                };
                if args
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|cmd| tools::is_shell_command_read_only_ast(cmd, probe))
                {
                    MutationLockKey::SharedRead
                } else {
                    MutationLockKey::Exclusive
                }
            }
            "todo_write" | "load_skill" | "get_task_output" | "kill_task" | "ask_user"
            | "spawn_agent" | "send_agent_message" | "wait_agent" | "interrupt_agent"
            | "list_agents" | "tool_search" | "tool_call" => MutationLockKey::None,
            _ => MutationLockKey::Exclusive,
        },
    }
}

fn lock_shared_path_key(
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    args: &serde_json::Value,
    key: &str,
    remote: bool,
    allow_empty: bool,
    native_file_key: bool,
) -> MutationLockKey {
    if let Some(raw) = args.get(key).and_then(serde_json::Value::as_str) {
        if !raw.is_empty() || allow_empty {
            let path = resolve_session_path(cwd, session_home, raw);
            let normalized = if remote {
                protocol::workspace::normalize_lexically(&path)
            } else if native_file_key {
                tools::FileOpLock::native_path_key(&path)
            } else {
                normalize_path(path)
            };
            return MutationLockKey::SharedPath(normalized.to_string_lossy().into_owned());
        }
    }
    MutationLockKey::None
}

fn lock_write_path_key(
    cwd: &std::path::Path,
    session_home: Option<&std::path::Path>,
    args: &serde_json::Value,
    keys: &[&str],
    remote: bool,
) -> MutationLockKey {
    for key in keys {
        if let Some(raw) = args.get(*key).and_then(serde_json::Value::as_str) {
            if !raw.is_empty() {
                let path = resolve_session_path(cwd, session_home, raw);
                let normalized = if remote {
                    protocol::workspace::normalize_lexically(&path)
                } else {
                    tools::FileOpLock::native_path_key(&path)
                };
                return MutationLockKey::WritePath(normalized.to_string_lossy().into_owned());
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
        MutationLockKey::SharedRead => Some(lock.reserve_shared_read()),
        MutationLockKey::SharedPath(path) => Some(lock.reserve_shared_path(path)),
        MutationLockKey::WritePath(path) => Some(lock.reserve_write_path(path)),
        MutationLockKey::Exclusive => Some(lock.reserve_exclusive()),
    }
}

pub async fn fail_truncated_tool_calls(
    calls: Vec<ToolCall>,
    ctx: &TurnCtx,
    tools: &tools::ToolSnapshot,
    cancel: &CancellationToken,
) -> ToolBatch {
    fail_truncated_tool_calls_with_batch(calls, None, ctx, tools, cancel).await
}

pub async fn fail_truncated_tool_calls_with_prepared(
    calls: Vec<ToolCall>,
    ctx: &TurnCtx,
    tools: &tools::ToolSnapshot,
    cancel: &CancellationToken,
    already_prepared: &std::collections::HashMap<String, String>,
) -> ToolBatch {
    let empty_reviewed = tools::ReviewedDeclarations::new();
    for call in &calls {
        let display_id = if let Some(existing) = already_prepared.get(&call.id) {
            existing.clone()
        } else {
            let Ok(id) = ctx.events.alloc_tool_display_id(&call.id) else {
                return ToolBatch::Stop(TurnOutcome::Error {
                    message: "tool display identity allocation failed".into(),
                });
            };
            if !emit_prepared(ctx, call, tools, &empty_reviewed, &id) {
                fail_content_budget(ctx, cancel);
                return ToolBatch::Stop(TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                });
            }
            id
        };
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
        let unbridged_meta = (call.name == "tool_call").then(|| tools::ExecutedToolMetadata {
            version: tools::EXECUTED_TOOL_METADATA_VERSION,
            name: "tool_call".to_string(),
            origin: tools::ExecutedToolOrigin::Builtin,
            bridged: false,
        });
        if let Err(error) = push_tool_result(
            ctx,
            &call.id,
            executed.content,
            Vec::new(),
            executed.display.as_ref(),
            unbridged_meta.as_ref(),
            None,
            &[],
            &[],
            None,
            ToolResultStatus {
                exclude_file_proof: false,
                ok: false,
                outcome: InvocationOutcome::Failed,
            },
            None,
            None,
        )
        .await
        {
            return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
        }
    }
    ToolBatch::Continue
}

pub async fn fail_truncated_tool_calls_with_batch(
    calls: Vec<ToolCall>,
    batch: Option<&chat::ToolBatchRecord>,
    ctx: &TurnCtx,
    tools: &tools::ToolSnapshot,
    cancel: &CancellationToken,
) -> ToolBatch {
    if let Some(batch) = batch {
        if batch.entries.len() != calls.len()
            || batch.entries.iter().zip(calls.iter()).any(|(entry, call)| {
                !entry.selected || entry.provider_call_id != call.id || entry.display_id.is_none()
            })
        {
            return ToolBatch::Stop(TurnOutcome::Error {
                message: "tool batch metadata mismatch".into(),
            });
        }
    }
    let empty_reviewed = tools::ReviewedDeclarations::new();
    for (idx, call) in calls.iter().enumerate() {
        let (display_id, binding) = match batch {
            Some(batch) => {
                let entry = &batch.entries[idx];
                let reserved = entry
                    .display_id
                    .as_deref()
                    .expect("validated entry display_id");
                let finalized = match ctx.events.finalize_reserved_tool_display_id(
                    reserved,
                    &call.id,
                    &batch.batch_id,
                    entry.raw_index,
                ) {
                    Ok(id) => id,
                    Err(_) => {
                        return ToolBatch::Stop(TurnOutcome::Error {
                            message: "tool display identity allocation failed".into(),
                        });
                    }
                };
                let binding = chat::ToolResultBinding {
                    version: chat::TOOL_RESULT_BINDING_VERSION,
                    batch_id: batch.batch_id.clone(),
                    assistant_offset: entry.assistant_offset,
                    raw_index: entry.raw_index,
                    display_id: finalized.clone(),
                    provider_call_id: call.id.clone(),
                    source: chat::ToolResultSource::Observed,
                };
                (finalized, Some(binding))
            }
            None => match ctx.events.alloc_tool_display_id(&call.id) {
                Ok(id) => (id, None),
                Err(_) => {
                    return ToolBatch::Stop(TurnOutcome::Error {
                        message: "tool display identity allocation failed".into(),
                    });
                }
            },
        };
        if !emit_prepared(ctx, call, tools, &empty_reviewed, &display_id) {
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
        let unbridged_meta = (call.name == "tool_call").then(|| tools::ExecutedToolMetadata {
            version: tools::EXECUTED_TOOL_METADATA_VERSION,
            name: "tool_call".to_string(),
            origin: tools::ExecutedToolOrigin::Builtin,
            bridged: false,
        });
        if let Err(error) = push_tool_result(
            ctx,
            &call.id,
            executed.content,
            Vec::new(),
            executed.display.as_ref(),
            unbridged_meta.as_ref(),
            None,
            &[],
            &[],
            None,
            ToolResultStatus {
                exclude_file_proof: false,
                ok: false,
                outcome: InvocationOutcome::Failed,
            },
            None,
            binding,
        )
        .await
        {
            return ToolBatch::Stop(persistence_outcome(&ctx.events, error));
        }
    }
    ToolBatch::Continue
}

#[allow(clippy::large_enum_variant)]
enum EarlyState {
    Ready {
        result: ExecutedCall,
        seq: usize,
    },
    Running {
        lock_key: MutationLockKey,
        handle: JoinHandle<()>,
        lock_releaser: Option<FileOpLockReleaser>,
        seq: usize,
    },
    Rejected {
        tool_name: String,
        reason: Option<&'static str>,
        seq: usize,
    },
    Cancelled,
    NotPreflighted,
}

fn streamed_call_matches(early: &ToolCall, final_call: &ToolCall) -> bool {
    early.name == final_call.name
        && (early.arguments == final_call.arguments
            || parse_tool_arguments(&final_call.arguments)
                .is_ok_and(|args| parse_tool_arguments(&early.arguments) == Ok(args)))
}

fn responses_stream_aliases<'a>(
    streamed: impl Iterator<Item = &'a ToolCall>,
    final_calls: &[ToolCall],
) -> HashMap<String, String> {
    fn unique_by_wire_id<'a>(
        calls: impl Iterator<Item = &'a ToolCall>,
    ) -> HashMap<&'a str, Option<&'a ToolCall>> {
        let mut unique = HashMap::new();
        for call in calls {
            let wire_id = unpack_responses_tool_id(&call.id).call_id;
            if !wire_id.is_empty() {
                unique
                    .entry(wire_id)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some(call));
            }
        }
        unique
    }

    // The fc_ item ID is replay metadata. Pair differing encodings only
    // when the wire call ID and the executed request identify a single call.
    let streamed = unique_by_wire_id(streamed);
    unique_by_wire_id(final_calls.iter())
        .into_iter()
        .filter_map(|(wire_id, final_call)| {
            let final_call = final_call?;
            let early = streamed.get(wire_id).copied().flatten()?;
            (early.id != final_call.id && streamed_call_matches(early, final_call))
                .then(|| (final_call.id.clone(), early.id.clone()))
        })
        .collect()
}

struct EarlyDispatched {
    call: Arc<ToolCall>,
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

type RunningHandles =
    Arc<std::sync::Mutex<Vec<(tokio::task::AbortHandle, Option<FileOpLockReleaser>)>>>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct BatchRejectionState {
    min_rejected_seq: Option<usize>,
    active_prompts: std::collections::BTreeMap<usize, usize>,
}

#[derive(Clone)]
struct BatchRejection {
    state: tokio::sync::watch::Sender<BatchRejectionState>,
    next_seq: Arc<std::sync::atomic::AtomicUsize>,
}

struct BatchPromptGuard {
    state: tokio::sync::watch::Sender<BatchRejectionState>,
    seq: usize,
}

impl Drop for BatchPromptGuard {
    fn drop(&mut self) {
        let seq = self.seq;
        self.state.send_modify(|s| {
            if let std::collections::btree_map::Entry::Occupied(mut entry) =
                s.active_prompts.entry(seq)
            {
                if *entry.get() == 1 {
                    entry.remove();
                } else {
                    *entry.get_mut() -= 1;
                }
            }
        });
    }
}

impl BatchRejection {
    fn new(_parent_cancel: &CancellationToken) -> Self {
        let (state, _) = tokio::sync::watch::channel(BatchRejectionState::default());
        Self {
            state,
            next_seq: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn alloc_seq(&self) -> usize {
        self.next_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn mark_rejected(&self, seq: usize) {
        self.state.send_modify(|s| {
            s.min_rejected_seq = Some(s.min_rejected_seq.map_or(seq, |prev| prev.min(seq)));
        });
    }

    fn is_rejected_for(&self, seq: usize) -> bool {
        self.state
            .borrow()
            .min_rejected_seq
            .is_some_and(|rejected_seq| rejected_seq < seq)
    }

    fn is_paused_for(&self, seq: usize) -> bool {
        let state = self.state.borrow();
        state
            .min_rejected_seq
            .is_none_or(|rejected_seq| rejected_seq >= seq)
            && state.active_prompts.range(..seq).next().is_some()
    }

    fn begin_prompt(&self, seq: usize) -> BatchPromptGuard {
        self.state.send_modify(|s| {
            *s.active_prompts.entry(seq).or_default() += 1;
        });
        BatchPromptGuard {
            state: self.state.clone(),
            seq,
        }
    }

    fn try_begin_prompt(&self, seq: usize) -> Option<BatchPromptGuard> {
        self.state
            .send_if_modified(|state| {
                if state.min_rejected_seq.is_some_and(|earlier| earlier < seq)
                    || state.active_prompts.range(..seq).next().is_some()
                {
                    return false;
                }
                *state.active_prompts.entry(seq).or_default() += 1;
                true
            })
            .then(|| BatchPromptGuard {
                state: self.state.clone(),
                seq,
            })
    }

    async fn wait_unpaused_for(&self, seq: usize, cancel: &CancellationToken) -> bool {
        let mut rx = self.state.subscribe();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => false,
            res = rx.wait_for(|state| {
                state
                    .min_rejected_seq
                    .is_some_and(|rejected_seq| rejected_seq < seq)
                    || state.active_prompts.range(..seq).next().is_none()
            }) => res.is_ok(),
        }
    }

    async fn wait_rejected_for(&self, seq: usize) -> bool {
        let mut rx = self.state.subscribe();
        let res = rx
            .wait_for(|state| {
                state
                    .min_rejected_seq
                    .is_some_and(|rejected_seq| rejected_seq < seq)
            })
            .await
            .is_ok();
        res
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_prepared_call(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    batch_rejection: &BatchRejection,
    call_seq: usize,
    tools: &tools::ToolSnapshot,
    done_tx: &mpsc::UnboundedSender<Completion>,
    running_handles: &RunningHandles,
    target: CompletionTarget,
    prepared: Box<PreparedCall>,
) -> (JoinHandle<()>, Option<FileOpLockReleaser>, bool) {
    let join_on_cancel = must_join_on_cancel(&prepared.effective_name, &prepared.lock_key);
    let pending_lock = reserve_mutation_lock(ctx.bridge.file_op_lock(), &prepared.lock_key);
    let lock_releaser = (!join_on_cancel)
        .then(|| pending_lock.as_ref().map(PendingFileOpLock::releaser))
        .flatten();

    let ctx_task = ctx.clone();
    let cancel_task = cancel.clone();
    let rejection_task = batch_rejection.clone();
    let done_tx = done_tx.clone();
    let tools = tools.clone();
    let handle = tokio::spawn(async move {
        let mut panic_notify = PanicNotify {
            target: target.clone(),
            done_tx: done_tx.clone(),
            disarmed: false,
        };
        let result = match execute_prepared(
            ctx_task,
            *prepared,
            pending_lock,
            cancel_task,
            rejection_task,
            call_seq,
            tools,
        )
        .await
        {
            ExecuteOutcome::Finished(executed) => TaskOutcome::Finished(executed),
            ExecuteOutcome::Rejected(executed) => TaskOutcome::Rejected(executed),
        };
        panic_notify.disarmed = true;
        let _ = done_tx.send(Completion { target, result });
    });
    if let Ok(mut handles) = running_handles.lock() {
        handles.push((handle.abort_handle(), lock_releaser.clone()));
    }
    (handle, lock_releaser, join_on_cancel)
}

pub struct StreamToolDispatcher {
    reads: BatchFileReads,
    reviewed: tools::ReviewedDeclarations,
    ctx: TurnCtx,
    parent_cancel: CancellationToken,
    batch_cancel: CancellationToken,
    batch_rejection: BatchRejection,
    tools: tools::ToolSnapshot,
    hold_remaining: bool,
    prepared_calls: Arc<std::sync::Mutex<HashMap<String, PreparedStreamCall>>>,
    early_tx: Option<mpsc::UnboundedSender<Arc<ToolCall>>>,
    early_calls: HashMap<String, Arc<ToolCall>>,
    streamed_ids: chat::StreamedToolIds,
    worker_handle: Option<JoinHandle<Vec<EarlyDispatched>>>,
    done_tx: mpsc::UnboundedSender<Completion>,
    done_rx: Option<mpsc::UnboundedReceiver<Completion>>,
    running_handles: RunningHandles,
    initial_trust: PhaseTrustCache,
}

#[derive(Clone)]
struct PreparedStreamCall {
    display_id: String,
    name: String,
}

impl PreparedStreamCall {
    fn discarded(&self, events: &super::SessionEventSender, outcome: InvocationOutcome) {
        let preview = if outcome == InvocationOutcome::Cancelled {
            "cancelled"
        } else {
            "not selected by the final model response"
        };
        let _ = events.send(SessionEvent::tool_finished(
            self.display_id.clone(),
            self.name.clone(),
            outcome,
            "",
            preview,
            false,
            None,
        ));
    }
}

impl StreamToolDispatcher {
    pub fn new(ctx: &TurnCtx, cancel: &CancellationToken, tools: &tools::ToolSnapshot) -> Self {
        Self::with_reads(ctx, cancel, tools, committed_reads(ctx))
    }

    pub(crate) fn with_reads(
        ctx: &TurnCtx,
        cancel: &CancellationToken,
        tools: &tools::ToolSnapshot,
        reads: BatchFileReads,
    ) -> Self {
        let batch_cancel = cancel.child_token();
        let batch_rejection = BatchRejection::new(&batch_cancel);
        let reviewed = ctx.bridge.reviewed_declarations().snapshot_clone();
        let (early_tx, mut early_rx) = mpsc::unbounded_channel::<Arc<ToolCall>>();
        let (done_tx, done_rx) = mpsc::unbounded_channel::<Completion>();
        let prepared_calls = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let running_handles = Arc::new(std::sync::Mutex::new(Vec::new()));

        let initial_trust = PhaseTrustCache::new(ctx);
        let worker_trust = initial_trust.clone();
        let mut worker_ctx = ctx.clone();
        let streamed_ids = chat::StreamedToolIds::default();
        worker_ctx.chat.track_streamed_tools(streamed_ids.clone());
        let worker_reads = reads.clone();
        let worker_reviewed = reviewed.clone();
        let worker_cancel = batch_cancel.clone();
        let worker_rejection = batch_rejection.clone();
        let worker_tools = tools.clone();
        let worker_done_tx = done_tx.clone();
        let worker_prepared = Arc::clone(&prepared_calls);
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

                let display_id = match ensure_prepared(
                    &worker_ctx,
                    &call,
                    &worker_tools,
                    &worker_reviewed,
                    &worker_prepared,
                ) {
                    Ok(id) => id,
                    Err(_) => {
                        if worker_ctx.events.budget_failed() || worker_cancel.is_cancelled() {
                            halted = true;
                            dispatched.push(EarlyDispatched {
                                call,
                                state: EarlyState::Cancelled,
                            });
                        } else {
                            dispatched.push(EarlyDispatched {
                                call,
                                state: EarlyState::NotPreflighted,
                            });
                        }
                        continue;
                    }
                };

                let ahead_mutation = dispatched.iter().fold(AheadMutation::None, |acc, item| {
                    let next = match &item.state {
                        EarlyState::NotPreflighted => AheadMutation::Exclusive,
                        EarlyState::Running {
                            lock_key: MutationLockKey::Exclusive,
                            handle,
                            ..
                        } if !handle.is_finished() => AheadMutation::Exclusive,
                        EarlyState::Running {
                            lock_key: MutationLockKey::WritePath(_),
                            handle,
                            ..
                        } if !handle.is_finished() => AheadMutation::FileWriteOnly,
                        _ => AheadMutation::None,
                    };
                    acc.max(next)
                });
                let call_seq = worker_rejection.alloc_seq();
                let outcome = {
                    let preflight = preflight_one_with_trust(
                        CallApprovalState::new(),
                        &call,
                        &display_id,
                        &worker_ctx,
                        &worker_cancel,
                        &worker_tools,
                        &worker_reads,
                        &worker_reviewed,
                        false,
                        ahead_mutation,
                        Some((&worker_rejection, call_seq)),
                        PhaseTrust::Cached(&worker_trust),
                    );
                    tokio::pin!(preflight);
                    tokio::select! {
                        biased;
                        result = &mut preflight => result,
                        _ = worker_cancel.cancelled() => Preflight::Cancelled,
                    }
                };

                match outcome {
                    Preflight::Ready(executed) => {
                        if executed.approval_persistence_failed {
                            halted = true;
                            worker_rejection.mark_rejected(call_seq);
                        }
                        dispatched.push(EarlyDispatched {
                            call,
                            state: EarlyState::Ready {
                                result: executed,
                                seq: call_seq,
                            },
                        });
                    }
                    Preflight::Cancelled => {
                        halted = true;
                        dispatched.push(EarlyDispatched {
                            call,
                            state: EarlyState::Cancelled,
                        });
                    }
                    Preflight::Rejected { tool_name, reason } => {
                        halted = true;
                        worker_rejection.mark_rejected(call_seq);
                        dispatched.push(EarlyDispatched {
                            call,
                            state: EarlyState::Rejected {
                                tool_name,
                                reason,
                                seq: call_seq,
                            },
                        });
                    }
                    Preflight::Run(prepared) => {
                        let lock_key = prepared.lock_key.clone();
                        let (handle, lock_releaser, _join_on_cancel) = spawn_prepared_call(
                            &worker_ctx,
                            &worker_cancel,
                            &worker_rejection,
                            call_seq,
                            &worker_tools,
                            &worker_done_tx,
                            &worker_handles,
                            CompletionTarget::Streamed(display_id),
                            prepared,
                        );
                        dispatched.push(EarlyDispatched {
                            call,
                            state: EarlyState::Running {
                                lock_key,
                                handle,
                                lock_releaser,
                                seq: call_seq,
                            },
                        });
                    }
                }
            }
            dispatched
        });

        Self {
            reads,
            reviewed,
            ctx: ctx.clone(),
            parent_cancel: cancel.clone(),
            batch_cancel,
            batch_rejection,
            tools: tools.clone(),
            hold_remaining: false,
            prepared_calls,
            early_tx: Some(early_tx),
            early_calls: HashMap::new(),
            streamed_ids,
            worker_handle: Some(worker_handle),
            done_tx,
            done_rx: Some(done_rx),
            running_handles,
            initial_trust,
        }
    }

    pub fn push(&mut self, call: ToolCall) {
        bind_stop_call(&self.ctx, &self.reads, &call, &self.tools, &self.reviewed);
        let repaired =
            repaired_tool_arguments(&call.arguments).unwrap_or_else(|| call.arguments.clone());
        let call = ToolCall {
            id: call.id,
            name: call.name,
            arguments: repaired,
        };
        if self.early_calls.contains_key(&call.id) {
            return;
        }
        if !self.hold_remaining && is_early_eligible(&call.name, &self.tools) {
            if let Some(tx) = &self.early_tx {
                let call = Arc::new(call);
                if tx.send(call.clone()).is_ok() {
                    self.early_calls.insert(call.id.clone(), call);
                    return;
                }
            }
        }
        self.hold_remaining = true;
    }

    // An approval can already be waiting when the final response arrives,
    // or begin while the sample is being persisted. Share the same mapping
    // with the worker and writer before either can observe the final sample.
    pub(super) fn resolve_approval_ids(&self, final_calls: &[ToolCall]) {
        let aliases = self.responses_aliases(final_calls);
        let mut ids = HashMap::new();
        for call in final_calls {
            bind_stop_call(&self.ctx, &self.reads, call, &self.tools, &self.reviewed);
            let early_id = aliases.get(&call.id).unwrap_or(&call.id);
            if self
                .early_calls
                .get(early_id)
                .is_some_and(|early| streamed_call_matches(early, call))
            {
                ids.insert(early_id.clone(), call.id.clone());
            }
        }
        self.streamed_ids.resolve(ids);
    }

    fn responses_aliases(&self, final_calls: &[ToolCall]) -> HashMap<String, String> {
        if !self.ctx.events.is_reliable()
            && self.ctx.provider_scope.backend == ApiBackend::Responses
        {
            responses_stream_aliases(self.early_calls.values().map(Arc::as_ref), final_calls)
        } else {
            HashMap::new()
        }
    }

    pub fn was_prepared(&self, call_id: &str) -> bool {
        self.prepared_calls
            .lock()
            .map(|map| map.contains_key(call_id))
            .unwrap_or(false)
    }

    pub fn prepared_call_ids(&self) -> std::collections::HashMap<String, String> {
        self.prepared_calls
            .lock()
            .map(|map| {
                map.iter()
                    .map(|(id, call)| (id.clone(), call.display_id.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn abort_discard(self) -> HashMap<String, String> {
        self.abort_except(&[]).await
    }

    /// Truncated calls in the final response get their terminal event when
    /// that response is handled. Every other preview ends here.
    pub(crate) async fn abort_truncated(self, final_calls: &[ToolCall]) -> HashMap<String, String> {
        self.abort_except(final_calls).await
    }

    async fn abort_except(mut self, final_calls: &[ToolCall]) -> HashMap<String, String> {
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
        let prepared = self
            .prepared_calls
            .lock()
            .map(|mut calls| std::mem::take(&mut *calls))
            .unwrap_or_default();
        let final_ids: std::collections::HashSet<_> =
            final_calls.iter().map(|call| call.id.as_str()).collect();
        prepared
            .into_iter()
            .map(|(id, call)| {
                if !final_ids.contains(id.as_str()) {
                    call.discarded(&self.ctx.events, InvocationOutcome::Cancelled);
                }
                (id, call.display_id)
            })
            .collect()
    }

    pub async fn finish_batch(self, final_calls: Vec<ToolCall>) -> ToolBatch {
        self.finish_native_batch(final_calls, None).await.batch
    }

    pub(crate) async fn finish_native_batch(
        mut self,
        final_calls: Vec<ToolCall>,
        batch: Option<&chat::ToolBatchRecord>,
    ) -> ToolBatchExecution {
        for call in &final_calls {
            bind_stop_call(&self.ctx, &self.reads, call, &self.tools, &self.reviewed);
        }
        if batch.is_some_and(|b| {
            b.mode != chat::ToolBatchMode::Normal
                || b.entries.len() != final_calls.len()
                || b.entries.iter().zip(&final_calls).any(|(entry, call)| {
                    entry.provider_call_id != call.id
                        || (entry.selected && entry.display_id.is_none())
                })
        }) {
            self.abort_discard().await;
            return ToolBatchExecution::stop(TurnOutcome::Error {
                message: "tool batch metadata mismatch".into(),
            });
        }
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

        let aliases = self.responses_aliases(&final_calls);
        self.early_calls.clear();
        // The provider can reuse an ID within a batch. Identical streamed and
        // final arguments identify a slot only when one raw call matches them.
        let mut matched_slots = std::collections::HashMap::new();
        for (raw, call) in final_calls.iter().enumerate() {
            if early_map
                .get(aliases.get(&call.id).unwrap_or(&call.id))
                .is_some_and(|early| streamed_call_matches(&early.call, call))
            {
                matched_slots
                    .entry(call.id.clone())
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(raw));
            }
        }
        struct ReconciledItem {
            raw: usize,
            selected_call_matches: bool,
            call: ToolCall,
            early_state: Option<EarlyState>,
            early_display_id: Option<String>,
        }

        let mut unused_prepared = self
            .prepared_calls
            .lock()
            .map(|calls| calls.clone())
            .unwrap_or_default();
        let mut reconciled = Vec::with_capacity(final_calls.len());
        for (raw, call) in final_calls.into_iter().enumerate() {
            if batch.is_some_and(|b| !b.entries[raw].selected) {
                continue;
            }
            if let Some(early) = early_map.remove(aliases.get(&call.id).unwrap_or(&call.id)) {
                let early_display_id = unused_prepared
                    .remove(&early.call.id)
                    .map(|call| call.display_id);
                let final_args = repaired_tool_arguments(&call.arguments)
                    .unwrap_or_else(|| call.arguments.clone());
                if final_args != early.call.arguments && !aliases.contains_key(&call.id) {
                    let _ = self.ctx.events.send(SessionEvent::Notice {
                        text: format!(
                            "Tool call \"{}\" (id: {}) argument mismatch between stream and final response; keeping streamed version",
                            call.name, call.id
                        ),
                    });
                }
                let selected_call_matches = matched_slots.get(&call.id) == Some(&Some(raw));
                let mut early_call = Arc::unwrap_or_clone(early.call);
                early_call.id = call.id;
                reconciled.push(ReconciledItem {
                    raw,
                    selected_call_matches,
                    call: early_call,
                    early_state: Some(early.state),
                    early_display_id,
                });
            } else {
                let repaired = repaired_tool_arguments(&call.arguments)
                    .unwrap_or_else(|| call.arguments.clone());
                let early_display_id = unused_prepared.remove(&call.id).map(|call| call.display_id);
                reconciled.push(ReconciledItem {
                    raw,
                    selected_call_matches: true,
                    call: ToolCall {
                        id: call.id,
                        name: call.name,
                        arguments: repaired,
                    },
                    early_state: None,
                    early_display_id,
                });
            }
        }

        for early in early_map.into_values() {
            if let EarlyState::Running {
                handle,
                lock_releaser,
                ..
            } = early.state
            {
                handle.abort();
                if let Some(releaser) = lock_releaser {
                    releaser.release_if_active();
                }
            }
        }
        for call in unused_prepared.into_values() {
            call.discarded(&self.ctx.events, InvocationOutcome::Skipped);
        }

        let mut slots = Vec::with_capacity(reconciled.len());
        for item in &reconciled {
            let display_id = match item.early_display_id.clone().map_or_else(
                || {
                    ensure_prepared(
                        &self.ctx,
                        &item.call,
                        &self.tools,
                        &self.reviewed,
                        &self.prepared_calls,
                    )
                },
                Ok,
            ) {
                Ok(id) => id,
                Err(message) => {
                    if message == "content budget exceeded" {
                        fail_content_budget(&self.ctx, &self.batch_cancel);
                    }
                    return ToolBatchExecution::stop(TurnOutcome::Error {
                        message: message.into(),
                    });
                }
            };
            if aliases.contains_key(&item.call.id) && display_id != item.call.id {
                let _ = self.ctx.events.send(SessionEvent::ToolCallReconciled {
                    call_id: display_id.clone(),
                    provider_call_id: item.call.id.clone(),
                });
            }
            let binding = batch.map(|batch| {
                let entry = &batch.entries[item.raw];
                chat::ToolResultBinding {
                    version: chat::TOOL_RESULT_BINDING_VERSION,
                    batch_id: batch.batch_id.clone(),
                    assistant_offset: entry.assistant_offset,
                    raw_index: entry.raw_index,
                    display_id: entry.display_id.clone().expect("validated selected slot"),
                    provider_call_id: entry.provider_call_id.clone(),
                    // A real streamed result can close a final call that was
                    // never executed as declared. It cannot attest that call.
                    source: if item.selected_call_matches {
                        chat::ToolResultSource::Observed
                    } else {
                        chat::ToolResultSource::Synthetic
                    },
                }
            });
            let mut slot = Slot::pending_with_binding(
                &item.call,
                &self.tools,
                &self.reviewed,
                display_id,
                binding,
            );
            slot.selected_call_matches = item.selected_call_matches;
            slots.push(slot);
        }

        let mut selected: Vec<_> = reconciled
            .into_iter()
            .map(|item| SelectedCall {
                call: item.call,
                early: item.early_state,
                automatic_only: false,
            })
            .collect();
        let done_rx = self
            .done_rx
            .take()
            .expect("done_rx must be present on finish_batch");
        let mut coord = Coordinator {
            slots,
            ctx: &self.ctx,
            cancel: &self.batch_cancel,
            done_rx,
            reviewed: &self.reviewed,
            rejected: false,
            batch_rejection: self.batch_rejection.clone(),
            initial_trust: self.initial_trust.clone(),
        };

        let end = coord
            .dispatch_selected(
                &mut selected,
                &self.tools,
                &self.reads,
                &self.done_tx,
                &self.running_handles,
            )
            .await;
        let force_cancel = end == DispatchEnd::Cancelled;
        drop(self.done_tx);
        coord.wait_remaining(&self.batch_cancel, force_cancel).await;
        let stop = end == DispatchEnd::Rejected || coord.rejected;
        persist_slots_with_stats(
            coord.slots,
            &self.ctx,
            &self.parent_cancel,
            force_cancel || self.batch_cancel.is_cancelled() || self.parent_cancel.is_cancelled(),
            stop,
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
    execute_tool_calls_with_batch(calls, None, ctx, cancel, tools).await
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn call_is_automatic_for_test(
    call: &ToolCall,
    ctx: &TurnCtx,
    tools: &tools::ToolSnapshot,
) -> Result<bool, String> {
    let reviewed = tools::ReviewedDeclarations::default();
    let admission = classify_call(call, ctx, tools, &reviewed, None)
        .map_err(|err| format!("{:?}: {}", err.outcome, err.content))?;
    Ok(admission.automatic(
        ctx,
        &admission.effective_name,
        crate::host::WorkspaceTrust::Trusted,
    ))
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub async fn preflight_automatic_only_for_test(
    call: &ToolCall,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    tools: &tools::ToolSnapshot,
) -> Result<(), (InvocationOutcome, String)> {
    let reads = committed_reads(ctx);
    let reviewed = tools::ReviewedDeclarations::default();
    match preflight_one(
        CallApprovalState::new(),
        call,
        &call.id,
        ctx,
        cancel,
        tools,
        &reads,
        &reviewed,
        true,
        AheadMutation::None,
        None,
    )
    .await
    {
        Preflight::Run(_) => Ok(()),
        Preflight::Ready(executed) => Err((executed.outcome, executed.content)),
        Preflight::Cancelled => Err((InvocationOutcome::Cancelled, "cancelled".into())),
        Preflight::Rejected { tool_name, reason } => Err((
            InvocationOutcome::Denied,
            permission_rejection_message(&tool_name, reason),
        )),
    }
}

pub async fn execute_tool_calls_with_batch(
    calls: Vec<ToolCall>,
    batch: Option<&chat::ToolBatchRecord>,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    tools: &tools::ToolSnapshot,
) -> ToolBatch {
    if let Err(outcome) = super::file_read_history::ensure_file_reads_restored(ctx, cancel).await {
        return ToolBatch::Stop(outcome);
    }
    execute_batch_with_reads(calls, batch, ctx, cancel, tools, committed_reads(ctx))
        .await
        .batch
}

pub(crate) fn committed_reads(ctx: &TurnCtx) -> BatchFileReads {
    let reads = FileReadState::default();
    reads.replace(ctx.bridge.file_reads().snapshot());
    BatchFileReads::new(ctx, reads)
}

pub(crate) async fn execute_batch_with_reads(
    calls: Vec<ToolCall>,
    batch: Option<&chat::ToolBatchRecord>,
    ctx: &TurnCtx,
    parent: &CancellationToken,
    tools: &tools::ToolSnapshot,
    reads: BatchFileReads,
) -> ToolBatchExecution {
    let cancel = &parent.child_token();
    let reviewed = ctx.bridge.reviewed_declarations().snapshot_clone();
    if let Some(batch) = batch {
        for call in &calls {
            bind_stop_call(ctx, &reads, call, tools, &reviewed);
        }
        let (calls, slots) = if true {
            if batch.entries.len() != calls.len()
                || batch
                    .entries
                    .iter()
                    .zip(calls.iter())
                    .any(|(entry, call)| entry.provider_call_id != call.id)
            {
                return ToolBatchExecution::stop(TurnOutcome::Error {
                    message: "tool batch metadata mismatch".into(),
                });
            }
            let mut selected_calls = Vec::new();
            let mut slots = Vec::new();
            for (call, entry) in calls.into_iter().zip(batch.entries.iter()) {
                if !entry.selected {
                    continue;
                }
                let Some(reserved) = entry.display_id.as_deref() else {
                    return ToolBatchExecution::stop(TurnOutcome::Error {
                        message: "tool display identity allocation failed".into(),
                    });
                };
                let display_id = match ctx.events.finalize_reserved_tool_display_id(
                    reserved,
                    &call.id,
                    &batch.batch_id,
                    entry.raw_index,
                ) {
                    Ok(id) => id,
                    Err(_) => {
                        return ToolBatchExecution::stop(TurnOutcome::Error {
                            message: "tool display identity allocation failed".into(),
                        });
                    }
                };
                let binding = chat::ToolResultBinding {
                    version: chat::TOOL_RESULT_BINDING_VERSION,
                    batch_id: batch.batch_id.clone(),
                    assistant_offset: entry.assistant_offset,
                    raw_index: entry.raw_index,
                    display_id: display_id.clone(),
                    provider_call_id: call.id.clone(),
                    source: chat::ToolResultSource::Observed,
                };
                slots.push(Slot::pending_with_binding(
                    &call,
                    tools,
                    &reviewed,
                    display_id,
                    Some(binding),
                ));
                selected_calls.push(call);
            }
            restore_agents_md_history(ctx).await;
            (selected_calls, slots)
        } else {
            unreachable!()
        };
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        let running_handles = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut coord = Coordinator {
            slots,
            ctx,
            cancel,
            done_rx,
            reviewed: &reviewed,
            rejected: false,
            batch_rejection: BatchRejection::new(cancel),
            initial_trust: PhaseTrustCache::new(ctx),
        };
        for (index, call) in calls.iter().enumerate() {
            if !emit_prepared(ctx, call, tools, &reviewed, &coord.slots[index].display_id) {
                fail_content_budget(ctx, cancel);
                return ToolBatchExecution::stop(TurnOutcome::Error {
                    message: "content budget exceeded".into(),
                });
            }
        }

        let mut selected: Vec<_> = calls
            .into_iter()
            .map(|call| SelectedCall {
                call,
                early: None,
                automatic_only: false,
            })
            .collect();
        let end = coord
            .dispatch_selected(&mut selected, tools, &reads, &done_tx, &running_handles)
            .await;
        let force_cancel = end == DispatchEnd::Cancelled;
        drop(done_tx);
        coord.wait_remaining(cancel, force_cancel).await;
        let stop = end == DispatchEnd::Rejected || coord.rejected;
        return persist_slots_with_stats(coord.slots, ctx, cancel, force_cancel, stop).await;
    }

    let mut dispatcher = StreamToolDispatcher::with_reads(ctx, cancel, tools, reads);
    for call in &calls {
        dispatcher.push(call.clone());
    }
    dispatcher.finish_native_batch(calls, None).await
}

fn ensure_prepared(
    ctx: &TurnCtx,
    call: &ToolCall,
    tools: &tools::ToolSnapshot,
    reviewed: &tools::ReviewedDeclarations,
    prepared_calls: &std::sync::Mutex<HashMap<String, PreparedStreamCall>>,
) -> Result<String, &'static str> {
    let existing = prepared_calls
        .lock()
        .ok()
        .and_then(|map| map.get(&call.id).map(|call| call.display_id.clone()));
    if let Some(display_id) = existing {
        return Ok(display_id);
    }
    let Ok(display_id) = ctx.events.alloc_tool_display_id(&call.id) else {
        return Err("tool display identity allocation failed");
    };
    let inserted = prepared_calls
        .lock()
        .map(|mut map| {
            if let Some(prev) = map.get(&call.id) {
                (false, prev.display_id.clone())
            } else {
                map.insert(
                    call.id.clone(),
                    PreparedStreamCall {
                        display_id: display_id.clone(),
                        name: call.name.clone(),
                    },
                );
                (true, display_id.clone())
            }
        })
        .unwrap_or_else(|_| (true, display_id.clone()));
    if inserted.0 && !emit_prepared(ctx, call, tools, reviewed, &inserted.1) {
        if let Ok(mut map) = prepared_calls.lock() {
            map.remove(&call.id);
        }
        return Err("content budget exceeded");
    }
    Ok(inserted.1)
}

fn emit_prepared(
    ctx: &TurnCtx,
    call: &ToolCall,
    tools: &tools::ToolSnapshot,
    reviewed: &tools::ReviewedDeclarations,
    display_id: &str,
) -> bool {
    let peeked = peek_tool_call_target(call, tools, reviewed);
    let parsed_raw = if peeked.is_none() {
        serde_json::from_str::<serde_json::Value>(&call.arguments).ok()
    } else {
        None
    };
    let (prepared_name, registered, parsed) = match peeked {
        Some((target_name, registered, inner_args)) => {
            (target_name, Some(registered), Some(inner_args))
        }
        None => (call.name.clone(), tools.get(&call.name), parsed_raw),
    };
    let session_home = ctx.extensions.discovery_roots().home;
    let allow_canonicalize = !super::compact::uses_remote_agents_paths(ctx);
    let display = match (registered.as_ref(), parsed.as_ref()) {
        (Some(registered), Some(args)) => started_display_for_with_home_and_mode(
            &registered.origin,
            &ctx.cwd,
            session_home.as_deref(),
            allow_canonicalize,
            &prepared_name,
            args,
        ),
        (_, Some(args)) => started_display_with_home_and_mode(
            &ctx.cwd,
            session_home.as_deref(),
            allow_canonicalize,
            &prepared_name,
            args,
        ),
        _ => None,
    };
    let summary = if let Some(ToolDisplayData::Mcp(mcp)) = &display {
        mcp_header_summary(&mcp.server, &mcp.tool, MCP_STATUS_RUNNING)
    } else if let Some(ToolDisplayData::Skill(skill)) = &display {
        skill_header_summary(&skill.name, tools::SKILL_STATUS_LOADING)
    } else {
        match &parsed {
            Some(args) => history_summary_with_home_and_mode(
                &ctx.cwd,
                session_home.as_deref(),
                allow_canonicalize,
                &prepared_name,
                args,
            )
            .unwrap_or_else(|| prepared_name.clone()),
            None => prepared_name.clone(),
        }
    };
    !matches!(
        ctx.events.send(SessionEvent::ToolCallPrepared {
            call_id: display_id.to_string(),
            name: prepared_name,
            summary,
            display,
        }),
        Err(SessionSendError::Budget(_))
    )
}

async fn finish_unstarted(
    coord: &mut Coordinator<'_>,
    from: usize,
    outcome: InvocationOutcome,
    content: &str,
) {
    for index in from..coord.slots.len() {
        if coord.slots[index].handle.is_none() && !coord.slots[index].finished {
            let executed = coord.slots[index].mcp_terminal(outcome, content);
            coord.finish_once(index, executed).await;
        }
    }
}

struct Coordinator<'a> {
    slots: Vec<Slot>,
    ctx: &'a TurnCtx,
    cancel: &'a CancellationToken,
    done_rx: mpsc::UnboundedReceiver<Completion>,
    reviewed: &'a tools::ReviewedDeclarations,
    rejected: bool,
    batch_rejection: BatchRejection,
    initial_trust: PhaseTrustCache,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DispatchEnd {
    Complete,
    Cancelled,
    Rejected,
}

struct SelectedCall {
    call: ToolCall,
    early: Option<EarlyState>,
    automatic_only: bool,
}

impl SelectedCall {
    fn edit_keys(
        &self,
        ctx: &TurnCtx,
        tools: &tools::ToolSnapshot,
        reads: &BatchFileReads,
        reviewed: &tools::ReviewedDeclarations,
    ) -> Option<(MutationLockKey, Option<MutationLockKey>)> {
        if !matches!(self.early, None | Some(EarlyState::NotPreflighted)) {
            return None;
        }
        let (tool, args) = if is_edit_tool(&self.call.name) {
            let tool = tools.get(&self.call.name)?;
            let args = parse_tool_arguments(&self.call.arguments).ok()?;
            (tool, args)
        } else if let Some((target_name, tool, args)) =
            peek_tool_call_target(&self.call, tools, reviewed)
        {
            if !is_edit_tool(&target_name) {
                return None;
            }
            (tool, args)
        } else {
            return None;
        };
        if tool.origin != ToolOrigin::Builtin || !is_edit_tool(tool.tool.id()) {
            return None;
        }
        let logical = logical_operation(ctx, false);
        // Scheduling runs before preflight. A denied or blind edit cannot
        // inspect the leaf to prove it is disjoint from an earlier operation.
        if !logical {
            let Ok(admission) = classify_call(&self.call, ctx, tools, reviewed, None) else {
                return Some((MutationLockKey::Exclusive, None));
            };
            let guard = ReadPathGuard::from_policy(&admission.effective_policy, ctx.cwd.clone());
            if !admission.accesses.iter().any(|access| {
                matches!(access, ToolAccess::Edit(path) if !guard.blocks_read(path, &ReadGuardPhase::Preview))
            }) {
                return Some((MutationLockKey::Exclusive, None));
            }
        }
        let session_home = ctx.extensions.discovery_roots().home;
        let key =
            mutation_lock_key_with_home(&tool, &ctx.cwd, session_home.as_deref(), &args, logical);
        // A split editor reads lexical aliases while disk writes lock canonical paths.
        let editor = (!logical
            && reads.mode == FileReadPathMode::Logical
            && logical_operation(ctx, true))
        .then(|| {
            mutation_lock_key_with_home(&tool, &ctx.cwd, session_home.as_deref(), &args, true)
        });
        Some((key, editor))
    }
}

impl Coordinator<'_> {
    fn edit_ready(
        &mut self,
        index: usize,
        key: &MutationLockKey,
        editor: Option<&MutationLockKey>,
        reads: &BatchFileReads,
    ) -> bool {
        for slot in &mut self.slots[..index] {
            let same_editor_path = slot.name == "read_file"
                && editor.is_some_and(|key| slot.lock_key.conflicts_with_edit(key));
            if !slot.lock_key.conflicts_with_edit(key) && !same_editor_path {
                continue;
            }
            if !slot.finished {
                return false;
            }
            if !slot.applied {
                if let Some(proof) = slot
                    .outcome
                    .as_ref()
                    .and_then(|result| result.evidence.as_ref())
                {
                    if let FileReadEvidence::Read { key, digest, .. } = proof {
                        reads.state.note_pending_read(key, *digest);
                        slot.applied = true;
                        continue;
                    }
                    reads.state.apply(proof);
                } else if let Some(key) = slot
                    .outcome
                    .as_ref()
                    .and_then(|r| r.unverified_mutation.as_ref())
                {
                    reads.state.invalidate(key);
                }
                slot.applied = true;
            }
        }
        true
    }

    /// Admit edits in sample order. Only individually auto-authorized edits
    /// may pass a waiting edit, and only across disjoint active and queued paths.
    async fn next_selected(
        &mut self,
        pending: &mut std::collections::VecDeque<usize>,
        selected: &mut [SelectedCall],
        tools: &tools::ToolSnapshot,
        reads: &BatchFileReads,
    ) -> Option<usize> {
        let first = *pending.front()?;
        loop {
            if self.rejected {
                return None;
            }
            // Early worker handles are reattached even on cancellation so the
            // coordinator harvests and releases them through the normal path.
            let Some((key, editor)) =
                selected[first].edit_keys(self.ctx, tools, reads, self.reviewed)
            else {
                return pending.pop_front();
            };
            if self.cancel.is_cancelled() {
                return None;
            }
            if self.edit_ready(first, &key, editor.as_ref(), reads) {
                return pending.pop_front();
            }
            if !tokio::select! {
                biased;
                _ = self.cancel.cancelled() => false,
                published = self.ctx.permission.wait_child_publication() => published,
            } {
                return None;
            }
            let mut phase_trust: Option<crate::host::WorkspaceTrust> = None;
            for (pos, &index) in pending.iter().enumerate() {
                let current = &mut selected[index];
                let Some((key, editor)) = current.edit_keys(self.ctx, tools, reads, self.reviewed)
                else {
                    break;
                };
                let Ok(admission) =
                    classify_call(&current.call, self.ctx, tools, self.reviewed, None)
                else {
                    break;
                };
                let trust = match phase_trust {
                    Some(trust) => trust,
                    None => {
                        let resolved = self.initial_trust.resolve(self.ctx).await;
                        phase_trust = Some(resolved);
                        resolved
                    }
                };
                if !admission.automatic(self.ctx, &admission.effective_name, trust) {
                    break;
                }
                self.slots[index].lock_key = key.clone();
                if pos > 0 && self.edit_ready(index, &key, editor.as_ref(), reads) {
                    for &crossed in pending.iter().take(pos + 1) {
                        selected[crossed].automatic_only = true;
                    }
                    return pending.remove(pos);
                }
            }
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return None,
                Some(done) = self.done_rx.recv() => {
                    self.apply_completion(done).await;
                    if self.rejected {
                        return None;
                    }
                }
            }
        }
    }

    async fn dispatch_selected(
        &mut self,
        selected: &mut [SelectedCall],
        tools: &tools::ToolSnapshot,
        reads: &BatchFileReads,
        done_tx: &mpsc::UnboundedSender<Completion>,
        running_handles: &RunningHandles,
    ) -> DispatchEnd {
        let mut pending = (0..selected.len()).collect();
        while let Some(index) = self
            .next_selected(&mut pending, selected, tools, reads)
            .await
        {
            if self.rejected {
                let slot = &self.slots[index];
                let skipped = slot.mcp_terminal(
                    InvocationOutcome::Skipped,
                    skipped_after_rejection_message(&slot.name),
                );
                self.finish_once(index, skipped).await;
                for rest in pending {
                    let slot = &self.slots[rest];
                    let skipped = slot.mcp_terminal(
                        InvocationOutcome::Skipped,
                        skipped_after_rejection_message(&slot.name),
                    );
                    self.finish_once(rest, skipped).await;
                }
                return DispatchEnd::Rejected;
            }
            let current = &mut selected[index];
            let outcome = match current.early.take() {
                Some(EarlyState::Ready { result, seq }) => {
                    self.slots[index].batch_seq = Some(seq);
                    Preflight::Ready(result)
                }
                Some(EarlyState::Running {
                    lock_key,
                    handle,
                    lock_releaser,
                    seq,
                }) => {
                    let slot = &mut self.slots[index];
                    slot.batch_seq = Some(seq);
                    slot.lock_key = lock_key;
                    slot.lock_releaser = lock_releaser;
                    slot.handle = Some(handle);
                    continue;
                }
                Some(EarlyState::Rejected {
                    tool_name,
                    reason,
                    seq,
                }) => {
                    self.slots[index].batch_seq = Some(seq);
                    Preflight::Rejected { tool_name, reason }
                }
                Some(EarlyState::Cancelled) => Preflight::Cancelled,
                None | Some(EarlyState::NotPreflighted) => {
                    let seq = self.batch_rejection.alloc_seq();
                    self.slots[index].batch_seq = Some(seq);
                    while self.batch_rejection.is_paused_for(seq) {
                        tokio::select! {
                            biased;
                            _ = self.batch_rejection.wait_unpaused_for(seq, self.cancel) => {}
                            Some(done) = self.done_rx.recv() => {
                                self.apply_completion(done).await;
                                if self.rejected {
                                    break;
                                }
                            }
                        }
                        if self.rejected || self.cancel.is_cancelled() {
                            break;
                        }
                    }
                    if self.rejected || self.cancel.is_cancelled() {
                        Preflight::Cancelled
                    } else if self.batch_rejection.is_rejected_for(seq) {
                        let slot = &self.slots[index];
                        Preflight::Ready(slot.mcp_terminal(
                            InvocationOutcome::Skipped,
                            skipped_after_rejection_message(&slot.name),
                        ))
                    } else {
                        let display_id = self.slots[index].display_id.clone();
                        let ahead_mutation = (0..index).fold(AheadMutation::None, |acc, k| {
                            if self.slots[k].finished {
                                return acc;
                            }
                            let next = if pending.contains(&k)
                                || matches!(self.slots[k].lock_key, MutationLockKey::Exclusive)
                            {
                                AheadMutation::Exclusive
                            } else if matches!(
                                self.slots[k].lock_key,
                                MutationLockKey::WritePath(_)
                            ) {
                                AheadMutation::FileWriteOnly
                            } else {
                                AheadMutation::None
                            };
                            acc.max(next)
                        });
                        let batch_rejection = self.batch_rejection.clone();
                        let initial_trust = self.initial_trust.clone();
                        let preflight = preflight_one_with_trust(
                            CallApprovalState::new(),
                            &current.call,
                            &display_id,
                            self.ctx,
                            self.cancel,
                            tools,
                            reads,
                            self.reviewed,
                            current.automatic_only,
                            ahead_mutation,
                            Some((&batch_rejection, seq)),
                            PhaseTrust::Cached(&initial_trust),
                        );
                        tokio::pin!(preflight);
                        loop {
                            tokio::select! {
                                biased;
                                result = &mut preflight => break result,
                                Some(done) = self.done_rx.recv() => {
                                    self.apply_completion(done).await;
                                    if self.rejected {
                                        break Preflight::Cancelled;
                                    }
                                }
                            }
                        }
                    }
                }
            };
            if self.rejected {
                let slot = &self.slots[index];
                let skipped = slot.mcp_terminal(
                    InvocationOutcome::Skipped,
                    skipped_after_rejection_message(&slot.name),
                );
                self.finish_once(index, skipped).await;
                for rest in pending {
                    let slot = &self.slots[rest];
                    let skipped = slot.mcp_terminal(
                        InvocationOutcome::Skipped,
                        skipped_after_rejection_message(&slot.name),
                    );
                    self.finish_once(rest, skipped).await;
                }
                return DispatchEnd::Rejected;
            }
            match outcome {
                Preflight::Ready(result) => self.finish_once(index, result).await,
                Preflight::Cancelled => {
                    finish_unstarted(self, 0, InvocationOutcome::Cancelled, "cancelled").await;
                    return DispatchEnd::Cancelled;
                }
                Preflight::Rejected { tool_name, reason } => {
                    self.rejected = true;
                    let seq = self.slots[index]
                        .batch_seq
                        .unwrap_or_else(|| self.batch_rejection.alloc_seq());
                    self.slots[index].batch_seq = Some(seq);
                    self.batch_rejection.mark_rejected(seq);
                    let denied = self.slots[index].mcp_terminal(
                        InvocationOutcome::Denied,
                        permission_rejection_message(&tool_name, reason),
                    );
                    self.finish_once(index, denied).await;
                    for rest in pending {
                        let slot = &self.slots[rest];
                        let skipped = slot.mcp_terminal(
                            InvocationOutcome::Skipped,
                            skipped_after_rejection_message(&slot.name),
                        );
                        self.finish_once(rest, skipped).await;
                    }
                    return DispatchEnd::Rejected;
                }
                Preflight::Run(prepared) => {
                    let ordered_todo = prepared.effective_name == "todo_write";
                    let ask_user = prepared.effective_name == "ask_user";
                    let call_seq = self.slots[index]
                        .batch_seq
                        .unwrap_or_else(|| self.batch_rejection.alloc_seq());
                    let slot = &mut self.slots[index];
                    slot.batch_seq = Some(call_seq);
                    slot.bridged = prepared.bridged_via_tool_call;
                    slot.name = prepared.effective_name.clone();
                    slot.origin = Some(prepared.origin.clone());
                    slot.args = prepared.args.clone();
                    slot.lock_key = prepared.lock_key.clone();
                    let (handle, lock_releaser, join_on_cancel) = spawn_prepared_call(
                        self.ctx,
                        self.cancel,
                        &self.batch_rejection,
                        call_seq,
                        tools,
                        done_tx,
                        running_handles,
                        CompletionTarget::Final(index),
                        prepared,
                    );
                    slot.join_on_cancel = join_on_cancel;
                    slot.lock_releaser = lock_releaser;
                    slot.handle = Some(handle);
                    if ordered_todo || ask_user {
                        self.wait_for_slot(index).await;
                    }
                    if ask_user && slot_pauses(&self.slots[index]) {
                        finish_unstarted(
                            self,
                            index + 1,
                            InvocationOutcome::Skipped,
                            "skipped until the user answers",
                        )
                        .await;
                        return DispatchEnd::Complete;
                    }
                }
            }
        }
        if self.rejected {
            for rest in pending {
                let slot = &self.slots[rest];
                let skipped = slot.mcp_terminal(
                    InvocationOutcome::Skipped,
                    skipped_after_rejection_message(&slot.name),
                );
                self.finish_once(rest, skipped).await;
            }
            return DispatchEnd::Rejected;
        }
        if !pending.is_empty() {
            finish_unstarted(self, 0, InvocationOutcome::Cancelled, "cancelled").await;
            return DispatchEnd::Cancelled;
        }
        DispatchEnd::Complete
    }

    async fn wait_for_slot(&mut self, index: usize) {
        while !self.slots[index].finished {
            let completion = self
                .done_rx
                .recv()
                .await
                .expect("tool completion channel is held by the coordinator");
            self.apply_completion(completion).await;
        }
    }

    async fn send_finish_event(&self, mut event: SessionEvent) {
        if !self.cancel.is_cancelled() {
            if let Some(admission) = self.ctx.events.processing_admission() {
                let wait_deadline = tokio::time::Instant::now() + RELIABLE_OUTPUT_STALL_TIMEOUT;
                loop {
                    let notified = admission.output_capacity().notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let (result, cannot_fit) = self.ctx.events.send_reliable_tool_finished(event);
                    match result {
                        Ok(()) | Err(SessionSendError::Closed(_)) => return,
                        Err(SessionSendError::Budget(returned)) => {
                            if cannot_fit || tokio::time::Instant::now() >= wait_deadline {
                                fail_content_budget(self.ctx, self.cancel);
                                return;
                            }
                            event = returned;
                            let until = (tokio::time::Instant::now()
                                + std::time::Duration::from_millis(5))
                            .min(wait_deadline);
                            tokio::select! {
                                _ = self.cancel.cancelled() => break,
                                _ = &mut notified => {},
                                _ = tokio::time::sleep_until(until) => {},
                            }
                        }
                    }
                }
            }
        }
        if matches!(
            self.ctx.events.send(event),
            Err(SessionSendError::Budget(_))
        ) && !self.cancel.is_cancelled()
        {
            fail_content_budget(self.ctx, self.cancel);
        }
    }

    async fn finish_once(&mut self, index: usize, mut executed: ExecutedCall) {
        if self.slots[index].finished {
            return;
        }
        self.slots[index].finished = true;
        if executed.approval_persistence_failed {
            self.rejected = true;
            // Final slots may be reordered or omit earlier streamed calls.
            if let Some(seq) = self.slots[index].batch_seq {
                self.batch_rejection.mark_rejected(seq);
            }
        }
        if !self.slots[index].selected_call_matches {
            executed.evidence = None;
        }
        debug_assert_eq!(
            executed.ok,
            executed.outcome == InvocationOutcome::Succeeded
        );
        let display_id = self.slots[index].display_id.clone();
        let name = self.slots[index].name.clone();
        if name == "todo_write" && executed.ok {
            if let Some(snapshot) = &executed.todo_list {
                self.send_finish_event(SessionEvent::TodosUpdated {
                    items: snapshot.items.clone(),
                    prompt_text: executed.content.clone(),
                    generation: snapshot.generation,
                })
                .await;
            }
        }
        self.send_finish_event(SessionEvent::tool_finished(
            display_id,
            name,
            executed.outcome,
            executed.summary.clone(),
            executed.preview.clone(),
            executed.preview_truncated,
            executed.display.clone(),
        ))
        .await;
        self.slots[index].outcome = Some(executed);
    }

    async fn apply_completion(&mut self, completion: Completion) {
        let index = match completion.target {
            CompletionTarget::Final(index) => index,
            CompletionTarget::Streamed(id) => {
                let Some(index) = self.slots.iter().position(|s| s.display_id == id) else {
                    return;
                };
                index
            }
        };
        match completion.result {
            TaskOutcome::Finished(executed) => self.finish_once(index, *executed).await,
            TaskOutcome::Rejected(executed) => {
                self.rejected = true;
                if let Some(seq) = self.slots[index].batch_seq {
                    self.batch_rejection.mark_rejected(seq);
                }
                self.finish_once(index, *executed).await;
            }
            TaskOutcome::Panic => {
                let executed =
                    self.slots[index].mcp_terminal(InvocationOutcome::Failed, "tool task panicked");
                self.finish_once(index, executed).await;
            }
        }
    }

    async fn wait_remaining(&mut self, cancel: &CancellationToken, force_cancel: bool) {
        if force_cancel || cancel.is_cancelled() {
            self.harvest_all().await;
            self.finish_leftovers_cancelled().await;
            self.join_leftover_handles().await;
            return;
        }
        while self.slots.iter().any(|slot| !slot.finished) {
            tokio::select! {
                _ = cancel.cancelled() => {
                    self.harvest_all().await;
                    self.finish_leftovers_cancelled().await;
                    break;
                }
                completion = self.done_rx.recv() => {
                    match completion {
                        Some(completion) => self.apply_completion(completion).await,
                        None => break,
                    }
                }
            }
        }
        self.join_leftover_handles().await;
        self.finish_leftovers_cancelled().await;
    }

    async fn harvest_all(&mut self) {
        for index in 0..self.slots.len() {
            self.harvest_or_cancel(index).await;
        }
    }

    async fn finish_leftovers_cancelled(&mut self) {
        for index in 0..self.slots.len() {
            if !self.slots[index].finished {
                let executed =
                    self.slots[index].mcp_terminal(InvocationOutcome::Cancelled, "cancelled");
                self.finish_once(index, executed).await;
            }
        }
    }

    async fn join_leftover_handles(&mut self) {
        for index in 0..self.slots.len() {
            if let Some(handle) = self.slots[index].handle.take() {
                let joined = handle.await;
                if !self.slots[index].finished {
                    self.ingest_join(index, joined).await;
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
        if self.slots[index].join_on_cancel {
            let joined = handle.await;
            self.ingest_join(index, joined).await;
            return;
        }
        handle.abort();
        tokio::select! {
            biased;
            joined = &mut handle => self.ingest_join(index, joined).await,
            _ = std::future::ready(()) => {
                if !self.slots[index].finished {
                    let executed = self.slots[index]
                        .mcp_terminal(InvocationOutcome::Cancelled, "cancelled");
                    self.finish_once(index, executed).await;
                }
                if let Some(r) = self.slots[index].lock_releaser.take() {
                    r.release_if_active();
                }
            }
        }
    }

    async fn ingest_join(&mut self, index: usize, joined: Result<(), tokio::task::JoinError>) {
        while let Ok(completion) = self.done_rx.try_recv() {
            self.apply_completion(completion).await;
        }
        if self.slots[index].finished {
            return;
        }
        match joined {
            Ok(()) => {
                let executed =
                    self.slots[index].mcp_terminal(InvocationOutcome::Cancelled, "cancelled");
                self.finish_once(index, executed).await;
            }
            Err(error) => {
                if error.is_panic() {
                    self.apply_completion(Completion {
                        target: CompletionTarget::Final(index),
                        result: TaskOutcome::Panic,
                    })
                    .await;
                } else if !self.slots[index].finished {
                    let executed =
                        self.slots[index].mcp_terminal(InvocationOutcome::Cancelled, "cancelled");
                    self.finish_once(index, executed).await;
                }
            }
        }
    }
}

fn user_rejected_message(tool_name: &str) -> String {
    format!("User rejected the execution for tool `{tool_name}`")
}

pub(super) fn policy_denial_message(reason: &str) -> String {
    format!(
        "permission denied: {reason}\n\
         It did not run. Do not retry the same action or attempt it through another tool or script. \
         Continue with unrelated work or a genuinely safer alternative. If essential, report the blocker."
    )
}

pub(super) fn writable_root_denial_message() -> String {
    let mut message = policy_denial_message("path is outside configured writable roots");
    message.push_str(" If appropriate, choose a path within the configured writable roots.");
    message
}

fn permission_rejection_message(tool_name: &str, reason: Option<&'static str>) -> String {
    reason.map_or_else(|| user_rejected_message(tool_name), str::to_owned)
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
            matches!(a, ToolAccess::Edit(p) if !policy.policy.contains_write_path(p, cwd, &policy.writable_roots))
        });
    if let Some(PolicyVerdict::Deny(reason)) = &verdict {
        return (evaluated, Some(policy_denial_message(reason)));
    }
    if outside_boundary {
        return (evaluated, Some(writable_root_denial_message()));
    }
    (evaluated, None)
}

struct CallAdmission {
    effective_name: String,
    bridged_via_tool_call: bool,
    registered: RegisteredTool,
    invocation: PreparedInvocation,
    args: serde_json::Value,
    accesses: Vec<ToolAccess>,
    evaluated: PolicyEvaluation,
    grant: Option<tools::PermissionGrant>,
    remembered_allow: bool,
    effective_policy: SessionPolicy,
    approved_target: Option<std::path::PathBuf>,
}

// Both preflight and the post-lock check must use the exact snapshot bound
// to dispatch, including persisted exports and backend environment policy.
fn shell_grant(
    ctx: &TurnCtx,
    command: &str,
    evidence: &ShellApprovalEvidence,
) -> Result<(Option<tools::PermissionGrant>, bool), Box<ExecutedCall>> {
    let grant = tools::PermissionGrant::CommandInShell {
        command: command.to_owned(),
        cwd: evidence.state.cwd.clone(),
        environment: evidence.environment.session_fingerprint(),
    };
    let scope = approval_scope(
        &ctx.executor_session_id,
        &ctx.cwd,
        Some(&ctx.executor_session_id),
        "bash",
        grant.clone(),
    );
    let remembered = ctx.permission.remembered_decision(&scope);
    if remembered == Some(PermissionDecision::Deny) {
        return Err(Box::new(ExecutedCall::terminal(
            "bash",
            InvocationOutcome::Denied,
            policy_denial_message("remembered rejection"),
        )));
    }
    Ok((Some(grant), remembered == Some(PermissionDecision::Allow)))
}

impl CallAdmission {
    fn automatic(&self, ctx: &TurnCtx, name: &str, trust: crate::host::WorkspaceTrust) -> bool {
        // Ahead-of-order execution requires a synchronous permission proof.
        // Even a static Bash Allow needs the async shell evidence first.
        !(self.registered.origin == ToolOrigin::Builtin && self.registered.tool.id() == "bash")
            && self.automatic_origin(ctx, name, trust).is_some()
    }

    fn automatic_origin(
        &self,
        ctx: &TurnCtx,
        name: &str,
        trust: crate::host::WorkspaceTrust,
    ) -> Option<ApprovalOrigin> {
        if !trust.is_trusted() {
            return is_native_untrusted_allowed(
                &self.registered.origin,
                self.registered.tool.id(),
                name,
                &self.evaluated,
            )
            .then_some(ApprovalOrigin::ExplicitOrStatic);
        }
        let bypass = ctx.permission.bypass();
        if bypass {
            return Some(ApprovalOrigin::ExplicitOrStatic);
        }
        // Static `Ask` rules outrank remembered decisions, session grants, and AUTO fast paths.
        if matches!(self.evaluated.verdict, Some(PolicyVerdict::Ask(_))) {
            return None;
        }
        if matches!(self.evaluated.verdict, Some(PolicyVerdict::Allow))
            || self.remembered_allow
            || self
                .grant
                .as_ref()
                .is_some_and(|grant| ctx.permission.is_granted(grant))
        {
            return Some(ApprovalOrigin::ExplicitOrStatic);
        }
        if ctx.permission.auto_approve() {
            // AUTO mode replaces legacy `is_auto_allow` / `accept_edits` with Layer 1 & Layer 2.
            if self.registered.origin == ToolOrigin::Builtin
                && is_edit_tool(self.registered.tool.id())
            {
                if self.effective_policy.policy.uses_remote_paths() {
                    // Remote edits require async `PathIdentity` verification in `preflight_one`.
                    return None;
                }
                let verified = self
                    .approved_target
                    .as_deref()
                    .map(tools::VerifiedEditTarget::Local);
                return matches!(
                    tools::evaluate_workspace_edit_fast_path(
                        &self.registered.origin,
                        self.registered.tool.id(),
                        &self.accesses,
                        verified,
                        &ctx.cwd,
                        ctx.repo_root.as_deref(),
                        ctx.tandrio_home.as_deref(),
                        &ctx.protected_skill_roots,
                        ctx.workspace.as_ref(),
                        false,
                    ),
                    tools::FastPathOutcome::Allow
                )
                .then_some(ApprovalOrigin::AutoFastPath);
            }
            return (matches!(
                self.registered.origin,
                ToolOrigin::Builtin | ToolOrigin::SkillLoader
            ) && tools::is_auto_safe_tool(self.registered.tool.id())
                && tools::is_auto_safe_tool(name))
            .then(|| {
                if is_auto_allow(name) {
                    ApprovalOrigin::ExplicitOrStatic
                } else {
                    ApprovalOrigin::AutoFastPath
                }
            });
        }
        (is_auto_allow(name) || (ctx.permission.accept_edits() && is_edit_tool(name)))
            .then_some(ApprovalOrigin::ExplicitOrStatic)
    }
}

fn policy_path_for(tool_ctx: &ToolContext, path: &std::path::Path) -> std::path::PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        tool_ctx.cwd.join(path)
    }
}

async fn pending_approval<T>(
    ctx: &TurnCtx,
    display_id: &str,
    request: impl std::future::Future<Output = T>,
    authorizes: impl FnOnce(&T) -> bool,
) -> chat::ChatResult<T> {
    ctx.chat
        .during_tool_wait_if(
            display_id,
            ctx.events.is_reliable(),
            chat::ToolWait::Approval,
            async {
                let _ = ctx.events.send(SessionEvent::ToolPhaseChanged {
                    call_id: display_id.to_string(),
                    phase: InvocationPhase::AwaitingPermission,
                });
                request.await
            },
            authorizes,
        )
        .await
}

fn approval_failure(name: &str, error: chat::ChatError) -> Box<Preflight> {
    Box::new(Preflight::Ready(ExecutedCall::approval_failure(
        name, error,
    )))
}

async fn await_preview_permission(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    display_id: &str,
    effective_name: &str,
    preview: &tools::PermissionPreview,
    grant: Option<tools::PermissionGrant>,
) -> chat::ChatResult<PermissionDecision> {
    let initial_owner = execution_owner_for_ctx(ctx);
    Ok(tokio::select! {
        biased;
        _ = cancel.cancelled() => PermissionDecision::Cancelled,
        reply = pending_approval(ctx, display_id,
            ctx.permission.request_preview_reply(effective_name, preview, grant),
            |reply| matches!(reply,tools::ApprovalReply::Decision(PermissionDecision::Allow | PermissionDecision::AllowSession))) => {
            let reply = reply?;
            if cancel.is_cancelled() {
                return Ok(PermissionDecision::Cancelled);
            }
            match reply {
                tools::ApprovalReply::Decision(decision) => {
                    if ctx.pending_approval_guidance.is_actor_managed()
                        && active_preview_owner(ctx, preview, display_id, &initial_owner).is_none()
                    {
                        return Ok(PermissionDecision::Cancelled);
                    }
                    decision
                }
                tools::ApprovalReply::DenyWithGuidance(text) => {
                    if !text.trim().is_empty() {
                        if let Some(owner) =
                            active_preview_owner(ctx, preview, display_id, &initial_owner)
                        {
                            let _ = ctx.pending_approval_guidance.record(&owner, text);
                        }
                    }
                    PermissionDecision::Deny
                }
            }
        }
    })
}

enum RemoteFastPath {
    Allow {
        approved_identity: tools::PathIdentity,
    },
    Escalate {
        escalation: tools::FastPathEscalation,
        resolved_target: Option<std::path::PathBuf>,
        approved_identity: tools::PathIdentity,
    },
    Unverifiable {
        reason: String,
    },
    Terminate(Box<Preflight>),
}

#[derive(Debug, PartialEq, Eq)]
enum LiveAutoCheck {
    StillAllowed,
    ExplicitDenied(String),
    NeedsHumanPrompt,
}

async fn await_once_permission(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    display_id: &str,
    request: &OnceApprovalRequest,
) -> chat::ChatResult<OnceApprovalReply> {
    let initial_owner = execution_owner_for_ctx(ctx);
    Ok(tokio::select! {
        biased;
        _ = cancel.cancelled() => OnceApprovalReply::Cancelled,
        reply = pending_approval(ctx, display_id,
            ctx.permission.request_once_reply(request),
            |reply| matches!(reply,tools::ApprovalReply::Decision(OnceApprovalReply::Confirmed(_)))) => {
            let reply = reply?;
            if cancel.is_cancelled() {
                return Ok(OnceApprovalReply::Cancelled);
            }
            let valid_once = || -> Option<ExecutionOwner> {
                let host_preview = request.host_preview()?;
                if host_preview.call_id != display_id || request.binding.call_id != display_id {
                    return None;
                }
                let live_owner = execution_owner_for_ctx(ctx);
                if live_owner != initial_owner
                    || request.binding.owner != live_owner
                    || !ctx.pending_approval_guidance.is_active_owner(&live_owner)
                {
                    return None;
                }
                Some(live_owner)
            };
            match reply {
                tools::ApprovalReply::Decision(reply) => {
                    if ctx.pending_approval_guidance.is_actor_managed() && valid_once().is_none() {
                        return Ok(OnceApprovalReply::Cancelled);
                    }
                    reply
                }
                tools::ApprovalReply::DenyWithGuidance(text) => {
                    if !text.trim().is_empty() {
                        if let Some(owner) = valid_once() {
                            let _ = ctx.pending_approval_guidance.record(&owner, text);
                        }
                    }
                    OnceApprovalReply::Denied
                }
            }
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn request_non_bash_once_confirmation(
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    display_id: &str,
    effective_name: &str,
    tool_id: &str,
    origin: &ToolOrigin,
    approved_target: Option<&std::path::Path>,
    create_only: bool,
    args: &serde_json::Value,
    grant: Option<&tools::PermissionGrant>,
    evaluated: &PolicyEvaluation,
    owner: ExecutionOwner,
    preview: &tools::PermissionPreview,
    trust: crate::host::WorkspaceTrust,
) -> Result<
    (
        OnceApprovalReceipt,
        OnceApprovalBinding,
        crate::host::WorkspaceTrust,
    ),
    Box<Preflight>,
> {
    let fingerprint = non_bash_execution_fingerprint(
        &owner,
        ctx.workspace.as_ref(),
        &ctx.cwd,
        effective_name,
        tool_id,
        origin,
        approved_target,
        create_only,
        args,
        grant,
        evaluated,
    );
    let binding = OnceApprovalBinding::new(owner, display_id, fingerprint);
    let request = OnceApprovalRequest {
        tool_name: effective_name.to_owned(),
        binding: binding.clone(),
        preview: preview.clone(),
        reason: tools::OnceApprovalReason::UntrustedWorkspace,
    };
    match await_once_permission(ctx, cancel, display_id, &request)
        .await
        .map_err(|e| approval_failure(effective_name, e))?
    {
        OnceApprovalReply::Confirmed(receipt) => Ok((receipt, binding, trust)),
        OnceApprovalReply::Cancelled => Err(Box::new(Preflight::Cancelled)),
        OnceApprovalReply::Denied => Err(Box::new(Preflight::Rejected {
            tool_name: effective_name.to_owned(),
            reason: None,
        })),
        OnceApprovalReply::Unavailable => Err(Box::new(Preflight::Rejected {
            tool_name: effective_name.to_owned(),
            reason: Some("permission denied: one-time workspace confirmation is unavailable"),
        })),
    }
}

fn check_live_auto_or_explicit_permission(
    ctx: &TurnCtx,
    effective_name: &str,
    grant: Option<&tools::PermissionGrant>,
    evaluated: &PolicyEvaluation,
    trust: crate::host::WorkspaceTrust,
    native_origin: Option<(&ToolOrigin, &str)>,
) -> LiveAutoCheck {
    let remembered = grant.and_then(|grant| {
        let scope = approval_scope(
            &ctx.executor_session_id,
            &ctx.cwd,
            Some(ctx.executor_session_id.as_str()),
            effective_name,
            grant.clone(),
        );
        ctx.permission.remembered_decision(&scope)
    });
    if matches!(remembered, Some(PermissionDecision::Deny)) {
        return LiveAutoCheck::ExplicitDenied(policy_denial_message("remembered rejection"));
    }
    if let Some(PolicyVerdict::Deny(reason)) = &evaluated.verdict {
        return LiveAutoCheck::ExplicitDenied(policy_denial_message(reason));
    }
    if !trust.is_trusted() {
        if native_origin.is_some_and(|(origin, tool_id)| {
            is_native_untrusted_allowed(origin, tool_id, effective_name, evaluated)
        }) {
            return LiveAutoCheck::StillAllowed;
        }
        return LiveAutoCheck::NeedsHumanPrompt;
    }
    if ctx.permission.bypass() {
        return LiveAutoCheck::StillAllowed;
    }
    if matches!(evaluated.verdict, Some(PolicyVerdict::Ask(_))) {
        return LiveAutoCheck::NeedsHumanPrompt;
    }
    if matches!(remembered, Some(PermissionDecision::Allow))
        || ctx.permission.auto_approve()
        || matches!(evaluated.verdict, Some(PolicyVerdict::Allow))
        || grant.is_some_and(|g| ctx.permission.is_granted(g))
    {
        LiveAutoCheck::StillAllowed
    } else {
        LiveAutoCheck::NeedsHumanPrompt
    }
}

#[allow(clippy::too_many_arguments)]
fn check_live_post_lock_permission(
    ctx: &TurnCtx,
    effective_name: &str,
    grant: Option<&tools::PermissionGrant>,
    evaluated: &PolicyEvaluation,
    previously_approved: Option<&PolicyEvaluation>,
    approval_origin: ApprovalOrigin,
    trust: crate::host::WorkspaceTrust,
    origin: &ToolOrigin,
    tool_id: &str,
) -> LiveAutoCheck {
    let base = check_live_auto_or_explicit_permission(
        ctx,
        effective_name,
        grant,
        evaluated,
        trust,
        Some((origin, tool_id)),
    );
    if !trust.is_trusted() {
        return base;
    }
    let ask_unchanged = match (&evaluated.verdict, previously_approved) {
        (Some(PolicyVerdict::Ask(curr)), Some(prev)) => {
            matches!(&prev.verdict, Some(PolicyVerdict::Ask(old)) if old == curr)
                && prev.ask_matches == evaluated.ask_matches
        }
        (Some(PolicyVerdict::Ask(_)), None) => false,
        _ => true,
    };
    match base {
        LiveAutoCheck::NeedsHumanPrompt
            if approval_origin == ApprovalOrigin::AutoFastPath
                && !matches!(evaluated.verdict, Some(PolicyVerdict::Ask(_)))
                && (is_auto_allow(effective_name)
                    || (ctx.permission.accept_edits() && is_edit_tool(effective_name))) =>
        {
            LiveAutoCheck::StillAllowed
        }
        LiveAutoCheck::NeedsHumanPrompt
            if approval_origin == ApprovalOrigin::ExplicitOrStatic
                && !matches!(evaluated.verdict, Some(PolicyVerdict::Ask(_)))
                && (is_auto_allow(effective_name)
                    || (ctx.permission.accept_edits() && is_edit_tool(effective_name))) =>
        {
            LiveAutoCheck::StillAllowed
        }
        LiveAutoCheck::NeedsHumanPrompt
            if approval_origin == ApprovalOrigin::ExplicitPrompt && ask_unchanged =>
        {
            LiveAutoCheck::StillAllowed
        }
        other => other,
    }
}

struct SpawnApprovalTarget {
    fork_turns: String,
    provider: String,
    model: String,
    cross_provider: bool,
    fallback_notice: Option<String>,
}

fn resolve_spawn_approval_target(
    ctx: &TurnCtx,
    call_id: &str,
    args: &serde_json::Value,
) -> Result<SpawnApprovalTarget, tools::SubagentError> {
    let agent_type = args
        .get("agent_type")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_fork = args
        .get("fork_turns")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let active_turn_id = super::turn::active_turn_id(ctx);
    let captured = ctx
        .request_surfaces
        .lock()
        .ok()
        .and_then(|guard| guard.get(active_turn_id.as_deref(), call_id));
    use crate::subagents::fork::{resolve_child_route_with_fallback, resolve_role};
    let role = match captured.as_ref() {
        Some(context) => resolve_role(&context.role_catalog, agent_type),
        None => resolve_role(
            &ctx.role_catalog.read().unwrap_or_else(|p| p.into_inner()),
            agent_type,
        ),
    };
    let explicit_fork = match raw_fork {
        Some("all") => Some(tools::ForkTurns::All),
        Some("none") => Some(tools::ForkTurns::None),
        _ => None,
    };
    let models = captured
        .as_ref()
        .map(|c| Arc::clone(&c.spawn_models))
        .unwrap_or_else(|| Arc::new(crate::subagents::model::SpawnModels::for_session(ctx)));
    let grade = args.get("model").and_then(serde_json::Value::as_str);
    let selection = role
        .as_ref()
        .ok()
        .map(|role| models.select(role, explicit_fork, grade))
        .transpose()?;
    let explicit_model = selection.as_ref().and_then(|selected| selected.model);
    let fallback_model = selection
        .as_ref()
        .and_then(|selected| selected.fallback_model);
    let caller_model_requested = selection
        .as_ref()
        .is_some_and(|selected| selected.caller_model_requested);
    let mut fork_turns = selection
        .map(|selected| selected.fork_turns)
        .or(explicit_fork);
    let parent = super::route_bind::current_route_snapshot(ctx);
    let parent_provider = if !parent.route_name.is_empty() {
        parent.route_name.as_str()
    } else {
        ctx.provider_scope.provider_id.as_str()
    };
    let reasoning = args
        .get("reasoning_effort")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut resolved = role
        .as_ref()
        .ok()
        .zip(fork_turns)
        .and_then(|(role, turns)| {
            resolve_child_route_with_fallback(
                &parent,
                captured
                    .as_ref()
                    .map_or(parent.startup_thinking, |context| {
                        context.surface.effective_thinking_level
                    }),
                &ctx.routes,
                role,
                turns,
                explicit_model,
                fallback_model,
                reasoning,
                ctx.default_thinking_level,
            )
            .ok()
        });
    if let Some(fb) = resolved
        .as_mut()
        .and_then(|r| r.role_model_fallback.as_mut())
    {
        if fb.fell_back_to_parent
            && !caller_model_requested
            && explicit_fork.is_none()
            && role.as_ref().is_ok_and(|r| r.fork_turns.is_none())
        {
            fork_turns = Some(tools::ForkTurns::All);
            fb.inherited_parent_history = true;
        }
    }
    let fallback_notice = resolved
        .as_ref()
        .and_then(|r| r.role_model_fallback.as_ref())
        .map(crate::subagents::fork::RoleModelFallback::format_notice);
    let effective_fork_turns = match fork_turns {
        Some(tools::ForkTurns::All) => "all",
        Some(tools::ForkTurns::None) => "none",
        None => raw_fork.unwrap_or_default(),
    };
    let selected = resolved.map(|r| r.route);
    let (target_provider, target_model, cross_provider) = match selected.as_ref() {
        Some(route) => {
            let provider = if route.route_name.is_empty() {
                parent_provider
            } else {
                &route.route_name
            };
            (
                provider,
                route.model_id.as_str(),
                provider != parent_provider,
            )
        }
        None => {
            let unresolved_model = explicit_model
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .or_else(|| {
                    (fork_turns == Some(tools::ForkTurns::None))
                        .then_some(
                            role.as_ref()
                                .ok()
                                .and_then(|role| role.default_model.as_deref())
                                .map(str::trim)
                                .filter(|token| !token.is_empty()),
                        )
                        .flatten()
                })
                .unwrap_or_default();
            ("unresolved", unresolved_model, true)
        }
    };
    Ok(SpawnApprovalTarget {
        fork_turns: effective_fork_turns.into(),
        provider: target_provider.into(),
        model: target_model.into(),
        cross_provider,
        fallback_notice,
    })
}

impl SpawnApprovalTarget {
    fn enrich_projection(
        &self,
        mut projection: tools::ClassifierProjection,
    ) -> tools::ClassifierProjection {
        let Ok(serde_json::Value::Object(mut map)) = serde_json::from_str(&projection.text) else {
            return projection;
        };
        for (key, value) in [
            ("effective_fork_turns", &self.fork_turns),
            ("effective_target_provider", &self.provider),
            ("effective_target_model", &self.model),
        ] {
            let bounded = tools::classifier_input::redact_and_bound(
                value,
                tools::classifier_input::MAX_NAME_CHARS,
            );
            projection.truncated |= bounded.truncated;
            map.insert(key.into(), bounded.text.into());
        }
        map.insert("cross_provider".into(), self.cross_provider.into());
        projection.text = serde_json::Value::Object(map).to_string();
        projection
    }
}

fn sanitize_reason_or_default(raw: &str, fallback: &str) -> String {
    let clean = crate::aux_model::approval::sanitize_classifier_reason(raw);
    if clean.is_empty() {
        fallback.to_string()
    } else {
        clean
    }
}

fn append_approval_reason(preview: &mut tools::PermissionPreview, reason: &str) {
    match &mut preview.classifier_reason {
        Some(existing) => {
            existing.push('\n');
            existing.push_str(reason);
        }
        None => preview.classifier_reason = Some(reason.to_owned()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_remote_edit_fast_path_in_preflight(
    tool_ctx: &ToolContext,
    effective_name: &str,
    registered: &RegisteredTool,
    args: &serde_json::Value,
    accesses: &[ToolAccess],
    create_only: bool,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
) -> RemoteFastPath {
    let mut edit_paths = accesses.iter().filter_map(|access| match access {
        ToolAccess::Edit(path) => Some(path),
        _ => None,
    });
    let (Some(path), None) = (edit_paths.next(), edit_paths.next()) else {
        return RemoteFastPath::Unverifiable {
            reason: "edit path could not be verified".to_string(),
        };
    };
    if cancel.is_cancelled() {
        return RemoteFastPath::Terminate(Box::new(Preflight::Cancelled));
    }
    let policy_path = policy_path_for(tool_ctx, path);
    let op = tool_ctx.backend_operation();
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => return RemoteFastPath::Terminate(Box::new(Preflight::Cancelled)),
        res = async {
            if create_only {
                tool_ctx.file_backend().resolve_for_create(&policy_path, &op).await
            } else {
                tool_ctx
                    .file_backend()
                    .resolve(&policy_path, tools::FileIntent::Write, &op)
                    .await
            }
        } => res,
    };
    if cancel.is_cancelled() {
        return RemoteFastPath::Terminate(Box::new(Preflight::Cancelled));
    }
    let identity = match res {
        Ok(identity) => identity,
        Err(err) if err.kind() == tools::BackendErrorKind::Cancelled => {
            return RemoteFastPath::Terminate(Box::new(Preflight::Cancelled));
        }
        Err(err) if err.kind() == tools::BackendErrorKind::Denied => {
            return RemoteFastPath::Terminate(Box::new(Preflight::Ready(
                ExecutedCall::terminal(
                    effective_name,
                    InvocationOutcome::Denied,
                    err.user_message(),
                )
                .with_mcp_identity(&registered.origin, args, false),
            )));
        }
        Err(err) => {
            return RemoteFastPath::Unverifiable {
                reason: sanitize_reason_or_default(
                    &format!("remote target verification failed: {}", err.user_message()),
                    "remote target verification failed",
                ),
            };
        }
    };
    match tools::evaluate_workspace_edit_fast_path(
        &registered.origin,
        registered.tool.id(),
        accesses,
        Some(tools::VerifiedEditTarget::Remote(&identity)),
        &ctx.cwd,
        ctx.repo_root.as_deref(),
        ctx.tandrio_home.as_deref(),
        &ctx.protected_skill_roots,
        ctx.workspace.as_ref(),
        true,
    ) {
        tools::FastPathOutcome::Allow => RemoteFastPath::Allow {
            approved_identity: identity,
        },
        tools::FastPathOutcome::Escalate(tools::FastPathEscalation::UnverifiableTarget {
            reason,
            ..
        }) => RemoteFastPath::Unverifiable {
            reason: sanitize_reason_or_default(&reason, "remote target could not be verified"),
        },
        tools::FastPathOutcome::Escalate(
            ref esc @ (tools::FastPathEscalation::ProtectedPath { ref resolved, .. }
            | tools::FastPathEscalation::OutsideWorkspace { ref resolved, .. }),
        ) => {
            let resolved_target = Some(resolved.clone());
            RemoteFastPath::Escalate {
                escalation: esc.clone(),
                resolved_target,
                approved_identity: identity,
            }
        }
        tools::FastPathOutcome::NotApplicable => RemoteFastPath::Unverifiable {
            reason: "remote edit target could not be classified".to_string(),
        },
    }
}

fn classify_call(
    call: &ToolCall,
    ctx: &TurnCtx,
    tools: &tools::ToolSnapshot,
    reviewed: &tools::ReviewedDeclarations,
    execution_policy: Option<SessionPolicy>,
) -> Result<CallAdmission, Box<ExecutedCall>> {
    let raw_args = parse_tool_arguments(&call.arguments).map_err(|message| {
        Box::new(ExecutedCall::terminal(
            &call.name,
            InvocationOutcome::Failed,
            message,
        ))
    })?;
    if call.name != "tool_call" && tools.is_deferred_and_hidden(&call.name) {
        let prefix = "[direct deferred tool call refused]";
        let mut executed = ExecutedCall::terminal(
            &call.name,
            InvocationOutcome::Denied,
            if tools.is_bridge_available() {
                format!(
                    "{prefix} Tool \"{}\" is deferred. First call tool_search with \"select:{}\" to load its schema, then invoke it via tool_call.",
                    call.name, call.name
                )
            } else {
                format!(
                    "{prefix} Tool \"{}\" is unavailable in this session. The deferred-tool bridge is disabled.",
                    call.name
                )
            },
        );
        if let Some(registered) = tools.get(&call.name) {
            executed = executed.with_mcp_identity(&registered.origin, &raw_args, false);
        }
        return Err(Box::new(executed));
    }
    let (effective_name, registered, args, bridged_via_tool_call) = if call.name == "tool_call" {
        let resolved =
            tools::resolve_deferred_tool_call(tools, reviewed, &raw_args).map_err(|refusal| {
                Box::new(ExecutedCall::terminal(
                    &call.name,
                    refusal.outcome,
                    refusal.message,
                ))
            })?;
        (
            resolved.target_name,
            resolved.registered,
            resolved.arguments,
            true,
        )
    } else {
        let registered = tools.resolve_allowed(&call.name).map_err(|err| {
            let outcome = match err {
                tools::ToolLookupError::Disallowed { .. } => InvocationOutcome::Denied,
                tools::ToolLookupError::Unavailable { .. }
                | tools::ToolLookupError::Unknown { .. } => InvocationOutcome::Failed,
            };
            Box::new(ExecutedCall::terminal(
                &call.name,
                outcome,
                tools.format_lookup_error(&err),
            ))
        })?;
        (call.name.clone(), registered, raw_args, false)
    };
    let session_home = ctx.extensions.discovery_roots().home;
    let prepared = registered
        .prepare_access_with_home(&ctx.cwd, session_home.as_deref(), args.clone())
        .map_err(|error| {
            let raw_msg = error.to_string();
            let message = if bridged_via_tool_call
                && (matches!(error, tools::PrepareError::InvalidArguments { .. })
                    || raw_msg.starts_with("invalid arguments"))
            {
                tools::describe_bridged_argument_error(&effective_name, &raw_msg)
            } else {
                raw_msg
            };
            Box::new(
                ExecutedCall::terminal(&effective_name, InvocationOutcome::Failed, message)
                    .with_mcp_identity(&registered.origin, &args, false),
            )
        })?;
    let invocation = prepared.invocation;
    let args = match &invocation {
        PreparedInvocation::ToolArgs(value) => value.clone(),
        PreparedInvocation::Skill(_) => args,
    };
    let accesses = prepared.accesses;
    let standalone_read =
        effective_name == "read_file" && matches!(registered.origin, ToolOrigin::Builtin);
    let effective_policy =
        execution_policy.unwrap_or_else(|| operation_policy(ctx, standalone_read));
    let logical = effective_policy.policy.uses_remote_paths();
    let (evaluated, denied) =
        evaluate_effective_policy(&effective_policy, &effective_name, &accesses, &ctx.cwd);
    if let Some(reason) = denied {
        return Err(Box::new(
            ExecutedCall::terminal(&effective_name, InvocationOutcome::Denied, reason)
                .with_mcp_identity(&registered.origin, &args, false),
        ));
    }

    let approved_target = if registered.origin == ToolOrigin::Builtin
        && is_edit_tool(registered.tool.id())
        && !logical
    {
        accesses
            .iter()
            .find_map(|access| match access {
                ToolAccess::Edit(path) => Some(path),
                _ => None,
            })
            .map(|path| {
                WritePathGuard::from_policy(&effective_policy, ctx.cwd.clone())
                    .target_identity(path)
            })
            .transpose()
            .map_err(|reason| {
                Box::new(ExecutedCall::terminal(
                    &effective_name,
                    InvocationOutcome::Denied,
                    reason,
                ))
            })?
    } else {
        None
    };
    let grant = match &approved_target {
        Some(path) => Some(tools::PermissionGrant::Path {
            tool: registered.tool.id().to_owned(),
            path: path.to_string_lossy().into_owned(),
        }),
        None => grant_for_registered_mode_with_home(
            &ctx.cwd,
            session_home.as_deref(),
            &registered,
            &args,
            logical,
        ),
    };
    let remembered = grant.as_ref().map(|grant| {
        let scope = approval_scope(
            &ctx.executor_session_id,
            &ctx.cwd,
            Some(ctx.executor_session_id.as_str()),
            &effective_name,
            grant.clone(),
        );
        ctx.permission.remembered_decision(&scope)
    });
    if matches!(remembered, Some(Some(PermissionDecision::Deny))) {
        return Err(Box::new(
            ExecutedCall::terminal(
                &effective_name,
                InvocationOutcome::Denied,
                policy_denial_message("remembered rejection"),
            )
            .with_mcp_identity(&registered.origin, &args, false),
        ));
    }

    Ok(CallAdmission {
        effective_name,
        bridged_via_tool_call,
        effective_policy,
        registered,
        invocation,
        args,
        accesses,
        evaluated,
        grant,
        remembered_allow: matches!(remembered, Some(Some(PermissionDecision::Allow))),
        approved_target,
    })
}

enum PromptGate {
    Proceed { waited: bool },
    Cancelled,
    Rejected,
}

async fn wait_before_human_prompt(
    batch_pause: Option<(&BatchRejection, usize)>,
    cancel: &CancellationToken,
) -> PromptGate {
    let Some((batch_rejection, call_seq)) = batch_pause else {
        return PromptGate::Proceed { waited: false };
    };
    let waited = batch_rejection.is_paused_for(call_seq);
    if waited && !batch_rejection.wait_unpaused_for(call_seq, cancel).await {
        return PromptGate::Cancelled;
    }
    if cancel.is_cancelled() {
        return PromptGate::Cancelled;
    }
    if batch_rejection.is_rejected_for(call_seq) {
        return PromptGate::Rejected;
    }
    PromptGate::Proceed { waited }
}

fn shell_failure_preflight(name: &str, failure: ShellApprovalFailure) -> Preflight {
    match failure {
        ShellApprovalFailure::Cancelled => Preflight::Cancelled,
        ShellApprovalFailure::Denied(reason) => Preflight::Ready(ExecutedCall::terminal(
            name,
            InvocationOutcome::Denied,
            reason,
        )),
        ShellApprovalFailure::BackendFailure | ShellApprovalFailure::Stale => {
            Preflight::Ready(ExecutedCall::terminal(
                name,
                InvocationOutcome::Failed,
                "could not prepare shell execution evidence",
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn preflight_shell_approval(
    ctx: &TurnCtx,
    tool_ctx: &ToolContext,
    args: &serde_json::Value,
    preview: &tools::PermissionPreview,
    read_only: bool,
    batch_pause: Option<(&BatchRejection, usize)>,
    cancel: &CancellationToken,
    mut trust: crate::host::WorkspaceTrust,
) -> Result<PreparedShellApproval, Box<Preflight>> {
    let mut evidence = prepare_current_shell_approval(ctx, tool_ctx, args, read_only, cancel)
        .await
        .map_err(|failure| shell_failure_preflight("bash", failure))?;
    loop {
        let effective_req = effective_shell_requirement(evidence.requirement, trust);
        let ShellReviewRequirement::HumanOnly(reason) = effective_req else {
            return Ok(PreparedShellApproval {
                evidence,
                once: None,
                used_automatic_permission: false,
                force_recheck: false,
                trust,
            });
        };

        let was_paused = match wait_before_human_prompt(batch_pause, cancel).await {
            PromptGate::Cancelled => return Err(Box::new(Preflight::Cancelled)),
            PromptGate::Rejected => {
                return Err(Box::new(Preflight::Ready(skipped_execution(
                    "bash",
                    &ToolOrigin::Builtin,
                    args,
                ))));
            }
            PromptGate::Proceed { waited } => waited,
        };
        if was_paused {
            let refreshed_trust = ctx.effective_workspace_trust().await;
            if refreshed_trust != trust {
                trust = refreshed_trust;
                continue;
            }
        }
        if !evidence.inputs.still_current(ctx) {
            evidence = prepare_current_shell_approval(ctx, tool_ctx, args, read_only, cancel)
                .await
                .map_err(|failure| shell_failure_preflight("bash", failure))?;
            trust = ctx.effective_workspace_trust().await;
            continue;
        }
        let _prompt = if let Some((batch, seq)) = batch_pause {
            let Some(guard) = batch.try_begin_prompt(seq) else {
                continue;
            };
            Some(guard)
        } else {
            None
        };
        let once = {
            let binding = OnceApprovalBinding::new(
                tool_ctx.execution_owner.clone(),
                &preview.call_id,
                evidence.fingerprint,
            );
            let request = OnceApprovalRequest {
                tool_name: "bash".into(),
                binding,
                preview: preview.clone(),
                reason,
            };
            let reply = run_prompt_in_batch(
                cancel,
                batch_pause,
                "bash",
                &ToolOrigin::Builtin,
                args,
                |prompt_cancel| {
                    let request = &request;
                    async move {
                        await_once_permission(ctx, &prompt_cancel, &preview.call_id, request).await
                    }
                },
            )
            .await?
            .map_err(|e| approval_failure("bash", e))?;
            match reply {
                OnceApprovalReply::Confirmed(receipt) => Some((receipt, request.binding)),
                OnceApprovalReply::Cancelled => return Err(Box::new(Preflight::Cancelled)),
                OnceApprovalReply::Denied => {
                    return Err(Box::new(Preflight::Rejected {
                        tool_name: "bash".into(),
                        reason: None,
                    }))
                }
                OnceApprovalReply::Unavailable => {
                    return Err(Box::new(Preflight::Rejected {
                        tool_name: "bash".into(),
                        reason: Some(
                            if matches!(reason, tools::OnceApprovalReason::UntrustedWorkspace) {
                                "permission denied: one-time workspace confirmation is unavailable"
                            } else {
                                "permission denied: one-time shell confirmation is unavailable"
                            },
                        ),
                    }))
                }
            }
        };
        if !trust.is_trusted()
            || !matches!(evidence.evaluation.verdict, Some(PolicyVerdict::Ask(_)))
        {
            return Ok(PreparedShellApproval {
                evidence,
                once,
                used_automatic_permission: false,
                force_recheck: false,
                trust,
            });
        }
        let refreshed = prepare_current_shell_approval(ctx, tool_ctx, args, read_only, cancel)
            .await
            .map_err(|failure| shell_failure_preflight("bash", failure))?;
        let refreshed_trust = ctx.effective_workspace_trust().await;
        if refreshed.fingerprint != evidence.fingerprint || refreshed_trust != trust {
            evidence = refreshed;
            trust = refreshed_trust;
            continue;
        }

        // An ordinary Ask covers the exact rule matches in the evidence.
        // Neither approval writes a command-wide permission grant.
        let mut ordinary_preview = preview.clone();
        ordinary_preview.requirement = tools::PermissionRequirement::CallOnly;
        if let Some(PolicyVerdict::Ask(reason)) = &evidence.evaluation.verdict {
            ordinary_preview.classifier_reason = Some(reason.clone());
        }
        match run_prompt_in_batch(
            cancel,
            batch_pause,
            "bash",
            &ToolOrigin::Builtin,
            args,
            |prompt_cancel| {
                let ordinary_preview = &ordinary_preview;
                async move {
                    await_preview_permission(
                        ctx,
                        &prompt_cancel,
                        &preview.call_id,
                        "bash",
                        ordinary_preview,
                        None,
                    )
                    .await
                }
            },
        )
        .await?
        .map_err(|e| approval_failure("bash", e))?
        {
            PermissionDecision::Cancelled => return Err(Box::new(Preflight::Cancelled)),
            PermissionDecision::Deny => {
                return Err(Box::new(Preflight::Rejected {
                    tool_name: "bash".into(),
                    reason: None,
                }))
            }
            PermissionDecision::Allow | PermissionDecision::AllowSession => {}
        }
        let refreshed = prepare_current_shell_approval(ctx, tool_ctx, args, read_only, cancel)
            .await
            .map_err(|failure| shell_failure_preflight("bash", failure))?;
        let refreshed_trust = ctx.effective_workspace_trust().await;
        if refreshed.fingerprint == evidence.fingerprint && refreshed_trust == trust {
            return Ok(PreparedShellApproval {
                evidence: refreshed,
                once,
                used_automatic_permission: false,
                force_recheck: false,
                trust,
            });
        }
        evidence = refreshed;
        trust = refreshed_trust;
    }
}

async fn run_prompt_in_batch<T, Fut>(
    cancel: &CancellationToken,
    batch_pause: Option<(&BatchRejection, usize)>,
    effective_name: &str,
    origin: &ToolOrigin,
    args: &serde_json::Value,
    make_prompt: impl FnOnce(CancellationToken) -> Fut,
) -> Result<T, Box<Preflight>>
where
    Fut: std::future::Future<Output = T>,
{
    if cancel.is_cancelled() {
        return Err(Box::new(Preflight::Cancelled));
    }
    if batch_pause.is_some_and(|(batch, seq)| batch.is_rejected_for(seq)) {
        return Err(Box::new(Preflight::Ready(skipped_execution(
            effective_name,
            origin,
            args,
        ))));
    }
    let Some((batch, seq)) = batch_pause else {
        return Ok(make_prompt(cancel.clone()).await);
    };
    let prompt_cancel = cancel.child_token();
    let result = {
        let prompt = make_prompt(prompt_cancel.clone());
        tokio::pin!(prompt);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                prompt_cancel.cancel();
                let _ = prompt.await;
                return Err(Box::new(Preflight::Cancelled));
            }
            _ = batch.wait_rejected_for(seq) => {
                prompt_cancel.cancel();
                let _ = prompt.await;
                return Err(Box::new(Preflight::Ready(skipped_execution(
                    effective_name,
                    origin,
                    args,
                ))));
            }
            result = &mut prompt => result,
        }
    };
    if cancel.is_cancelled() {
        return Err(Box::new(Preflight::Cancelled));
    }
    if batch.is_rejected_for(seq) {
        return Err(Box::new(Preflight::Ready(skipped_execution(
            effective_name,
            origin,
            args,
        ))));
    }
    Ok(result)
}

async fn prompt_preview_or_once_in_batch(
    prompt: &PreflightPromptCtx<'_>,
    live_trust: crate::host::WorkspaceTrust,
) -> Result<
    (
        PermissionDecision,
        ApprovalOrigin,
        Option<Box<PreflightOnce>>,
    ),
    Box<Preflight>,
> {
    if !live_trust.is_trusted() {
        let confirmed = run_prompt_in_batch(
            prompt.cancel,
            prompt.batch_pause,
            prompt.effective_name,
            &prompt.registered.origin,
            prompt.args,
            |prompt_cancel| async move {
                request_non_bash_once_confirmation(
                    prompt.ctx,
                    &prompt_cancel,
                    prompt.display_id,
                    prompt.effective_name,
                    prompt.registered.tool.id(),
                    &prompt.registered.origin,
                    prompt.admission.approved_target.as_deref(),
                    prompt.create_only,
                    prompt.args,
                    prompt.admission.grant.as_ref(),
                    &prompt.admission.evaluated,
                    prompt.tool_ctx.execution_owner.clone(),
                    prompt.preview,
                    live_trust,
                )
                .await
            },
        )
        .await??;
        Ok((
            PermissionDecision::Allow,
            ApprovalOrigin::TrustedOnce,
            Some(Box::new(confirmed)),
        ))
    } else {
        let decision = run_prompt_in_batch(
            prompt.cancel,
            prompt.batch_pause,
            prompt.effective_name,
            &prompt.registered.origin,
            prompt.args,
            |prompt_cancel| async move {
                await_preview_permission(
                    prompt.ctx,
                    &prompt_cancel,
                    prompt.display_id,
                    prompt.effective_name,
                    prompt.preview,
                    prompt.admission.grant.clone(),
                )
                .await
            },
        )
        .await?
        .map_err(|e| approval_failure(prompt.effective_name, e))?;
        Ok((decision, ApprovalOrigin::ExplicitPrompt, None))
    }
}

struct PreflightPromptCtx<'a> {
    ctx: &'a TurnCtx,
    tool_ctx: &'a ToolContext,
    cancel: &'a CancellationToken,
    batch_pause: Option<(&'a BatchRejection, usize)>,
    display_id: &'a str,
    effective_name: &'a str,
    registered: &'a RegisteredTool,
    args: &'a serde_json::Value,
    admission: &'a CallAdmission,
    create_only: bool,
    preview: &'a tools::PermissionPreview,
    shell_lock: Option<&'a MutationLockKey>,
}

type PreflightOnce = (
    OnceApprovalReceipt,
    OnceApprovalBinding,
    crate::host::WorkspaceTrust,
);

async fn gate_and_prompt_preflight(
    prompt: &PreflightPromptCtx<'_>,
    shell_approval: &mut Option<Box<PreparedShellApproval>>,
    recheck_auto: bool,
    mut initial_live_trust: Option<crate::host::WorkspaceTrust>,
) -> Result<
    (
        PermissionDecision,
        ApprovalOrigin,
        Option<Box<PreflightOnce>>,
    ),
    Box<Preflight>,
> {
    loop {
        if prompt.cancel.is_cancelled() {
            return Err(Box::new(Preflight::Cancelled));
        }
        let was_paused = match wait_before_human_prompt(prompt.batch_pause, prompt.cancel).await {
            PromptGate::Cancelled => {
                return Err(Box::new(Preflight::Cancelled));
            }
            PromptGate::Rejected => {
                return Err(Box::new(Preflight::Ready(skipped_execution(
                    prompt.effective_name,
                    &prompt.registered.origin,
                    prompt.args,
                ))));
            }
            PromptGate::Proceed { waited } => waited,
        };
        let live_trust = match initial_live_trust.take() {
            Some(trust) if !was_paused => trust,
            _ => prompt.ctx.effective_workspace_trust().await,
        };
        if prompt.cancel.is_cancelled() {
            return Err(Box::new(Preflight::Cancelled));
        }
        if prompt
            .batch_pause
            .is_some_and(|(batch, seq)| batch.is_rejected_for(seq))
        {
            return Err(Box::new(Preflight::Ready(skipped_execution(
                prompt.effective_name,
                &prompt.registered.origin,
                prompt.args,
            ))));
        }
        if recheck_auto {
            match check_live_auto_or_explicit_permission(
                prompt.ctx,
                prompt.effective_name,
                prompt.admission.grant.as_ref(),
                &prompt.admission.evaluated,
                live_trust,
                Some((&prompt.registered.origin, prompt.registered.tool.id())),
            ) {
                LiveAutoCheck::StillAllowed
                    if shell_approval
                        .as_ref()
                        .is_none_or(|shell| shell.trust == live_trust) =>
                {
                    return Ok((
                        PermissionDecision::Allow,
                        ApprovalOrigin::AutoClassifier,
                        None,
                    ));
                }
                LiveAutoCheck::ExplicitDenied(reason) => {
                    return Err(Box::new(Preflight::Ready(
                        ExecutedCall::terminal(
                            prompt.effective_name,
                            InvocationOutcome::Denied,
                            reason,
                        )
                        .with_mcp_identity(
                            &prompt.registered.origin,
                            prompt.args,
                            false,
                        ),
                    )));
                }
                LiveAutoCheck::StillAllowed | LiveAutoCheck::NeedsHumanPrompt => {}
            }
        }
        let mut stale = shell_approval.as_ref().is_some_and(|shell| {
            !shell.evidence.inputs.still_current(prompt.ctx) || shell.trust != live_trust
        });
        if !stale {
            if let (Some(shell), Some(lock)) = (shell_approval.as_deref(), prompt.shell_lock) {
                let refreshed = match prepare_current_shell_approval(
                    prompt.ctx,
                    prompt.tool_ctx,
                    prompt.args,
                    *lock == MutationLockKey::SharedRead,
                    prompt.cancel,
                )
                .await
                {
                    Ok(refreshed) => refreshed,
                    Err(failure) => {
                        return Err(Box::new(shell_failure_preflight(
                            prompt.effective_name,
                            failure,
                        )));
                    }
                };
                let refreshed_trust = prompt.ctx.effective_workspace_trust().await;
                stale = refreshed.fingerprint != shell.evidence.fingerprint
                    || !refreshed.inputs.still_current(prompt.ctx)
                    || refreshed_trust != shell.trust;
            }
        }
        if prompt.cancel.is_cancelled() {
            return Err(Box::new(Preflight::Cancelled));
        }
        if prompt
            .batch_pause
            .is_some_and(|(batch, seq)| batch.is_rejected_for(seq))
        {
            return Err(Box::new(Preflight::Ready(skipped_execution(
                prompt.effective_name,
                &prompt.registered.origin,
                prompt.args,
            ))));
        }
        if stale {
            if let Some(shell) = shell_approval.as_mut() {
                shell.force_recheck = true;
            }
            return Ok((
                PermissionDecision::Allow,
                ApprovalOrigin::AutoClassifier,
                None,
            ));
        }
        let prompt_guard = if let Some((batch, seq)) = prompt.batch_pause {
            let Some(guard) = batch.try_begin_prompt(seq) else {
                // Trust checks or shell evidence refreshes can overlap an earlier prompt.
                // Recheck the batch and refresh state again after it resumes.
                continue;
            };
            Some(guard)
        } else {
            None
        };
        let outcome = prompt_preview_or_once_in_batch(prompt, live_trust).await;
        drop(prompt_guard);
        return outcome;
    }
}

#[allow(clippy::too_many_arguments)]
async fn preflight_one(
    approval_state: CallApprovalState,
    call: &ToolCall,
    display_id: &str,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    tools: &tools::ToolSnapshot,
    reads: &BatchFileReads,
    reviewed: &tools::ReviewedDeclarations,
    automatic_only: bool,
    ahead_mutation: AheadMutation,
    batch_pause: Option<(&BatchRejection, usize)>,
) -> Preflight {
    preflight_one_with_trust(
        approval_state,
        call,
        display_id,
        ctx,
        cancel,
        tools,
        reads,
        reviewed,
        automatic_only,
        ahead_mutation,
        batch_pause,
        PhaseTrust::Fresh,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn preflight_one_with_trust(
    mut approval_state: CallApprovalState,
    call: &ToolCall,
    display_id: &str,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    tools: &tools::ToolSnapshot,
    reads: &BatchFileReads,
    reviewed: &tools::ReviewedDeclarations,
    automatic_only: bool,
    ahead_mutation: AheadMutation,
    batch_pause: Option<(&BatchRejection, usize)>,
    phase_trust: PhaseTrust<'_>,
) -> Preflight {
    if let Some((request, id)) = bind_stop_call(ctx, reads, call, tools, reviewed) {
        ctx.bridge.tasks.prepare_stop_call(request, &id).await;
    }
    let published = tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        published = ctx.permission.wait_child_publication() => published,
    };
    if !published {
        return Preflight::Cancelled;
    }
    approval_state.mode = Some(ShellPermissionMode::current(ctx));
    let mut admission = match classify_call(call, ctx, tools, reviewed, None) {
        Ok(admission) => admission,
        Err(result) => return Preflight::Ready(*result),
    };
    let effective_name = admission.effective_name.clone();
    // A later edit may already have executed. If permissions changed, retry
    // this edit in a fresh batch where a human decision can fence later calls.
    let builtin_bash = admission.registered.origin == ToolOrigin::Builtin
        && admission.registered.tool.id() == "bash";
    let mut trust = phase_trust.resolve(ctx).await;
    if automatic_only && !admission.automatic(ctx, &effective_name, trust) {
        return Preflight::Ready(changed_automatic_permission(&effective_name));
    }
    let registered = &admission.registered;
    let args = &admission.args;
    let accesses = &admission.accesses;
    let standalone_read = effective_name == "read_file" && registered.origin == ToolOrigin::Builtin;
    let effective_policy = &admission.effective_policy;
    let logical = effective_policy.policy.uses_remote_paths();
    let tool_ctx = guarded_context(
        ctx,
        effective_policy,
        cancel,
        None,
        ReadGuardPhase::Preview,
        standalone_read,
        reads,
    );
    let checked = if registered.origin == ToolOrigin::Builtin && is_edit_tool(registered.tool.id())
    {
        let Some(path) = accesses.iter().find_map(|access| match access {
            ToolAccess::Edit(path) => Some(path),
            _ => None,
        }) else {
            return Preflight::Ready(ExecutedCall::terminal(
                &effective_name,
                InvocationOutcome::Failed,
                "missing edit path argument",
            ));
        };
        let op = if registered.tool.id() == "write_file" {
            EditOpKind::WriteFile
        } else {
            if args.get("old_string").and_then(serde_json::Value::as_str) == Some("") {
                return Preflight::Ready(ExecutedCall::terminal(
                    &effective_name,
                    InvocationOutcome::Failed,
                    "old_string must not be empty; use write_file to replace the whole file",
                ));
            }
            EditOpKind::EditFile
        };
        match tools::validate_edit_precondition(&tool_ctx, path, op).await {
            Ok(tools::EditPrecondition::Missing) if op == EditOpKind::EditFile => {
                let display_path = tool_ctx.format_display_path(path);
                return Preflight::Ready(ExecutedCall::terminal(
                    &effective_name,
                    InvocationOutcome::Failed,
                    format!("failed to read {display_path}: not found"),
                ));
            }
            Ok(checked) => Some(checked),
            Err(error) => {
                return Preflight::Ready(ExecutedCall::from_result(
                    &effective_name,
                    error.tool_result_for(&tool_ctx, path, &effective_name),
                    &registered.origin,
                    args,
                ))
            }
        }
    } else {
        None
    };
    let create_only = checked == Some(tools::EditPrecondition::Missing);
    let mut preview = permission_preview_for_checked_target(
        &tool_ctx,
        display_id,
        registered,
        args,
        checked.as_ref(),
        admission.approved_target.as_deref(),
    )
    .await;
    if matches!(admission.evaluated.verdict, Some(PolicyVerdict::Ask(_))) {
        preview.requirement = tools::PermissionRequirement::CallOnly;
        admission.grant = None;
    }
    let spawn_target =
        if registered.origin == ToolOrigin::Builtin && registered.tool.id() == "spawn_agent" {
            match resolve_spawn_approval_target(ctx, display_id, args) {
                Ok(target) => Some(target),
                Err(error) => {
                    return Preflight::Ready(ExecutedCall::terminal(
                        &effective_name,
                        InvocationOutcome::Failed,
                        format!("invalid_arguments: {error}"),
                    ))
                }
            }
        } else {
            None
        };
    if let (Some(target), Some(ToolDisplayData::PermissionDetails(details))) =
        (&spawn_target, &mut preview.display)
    {
        let note_line = target
            .fallback_notice
            .as_deref()
            .map(|notice| format!("Note: {}\n", tools::redact_sensitive_text(notice)))
            .unwrap_or_default();
        details.insert_str(
            0,
            &format!(
                "Fork history: {}\nProvider: {}\nModel: {}\n{}",
                tools::redact_sensitive_text(&target.fork_turns),
                tools::redact_sensitive_text(&target.provider),
                tools::redact_sensitive_text(&target.model),
                note_line,
            ),
        );
    }
    let summary = preview.summary.clone();
    let shell_lock = if builtin_bash {
        let Some(classified) =
            classify_builtin_bash_lock_key(ctx, args, logical, ahead_mutation, cancel).await
        else {
            return Preflight::Cancelled;
        };
        Some(classified)
    } else {
        None
    };
    let mut shell_approval = if let Some((lock_key, _)) = &shell_lock {
        let approve = |phase_trust| {
            preflight_shell_approval(
                ctx,
                &tool_ctx,
                args,
                &preview,
                *lock_key == MutationLockKey::SharedRead,
                batch_pause,
                cancel,
                phase_trust,
            )
        };
        let mut outcome = approve(trust).await;
        if ahead_mutation != AheadMutation::None
            && matches!(outcome.as_ref().map_err(Box::as_ref), Err(Preflight::Ready(result)) if result.outcome == InvocationOutcome::Denied)
        {
            // A queued writer can change a relative path or its identity. Confirm
            // a terminal path denial once it has finished, without holding a lock
            // while preparing or requesting approval.
            let earlier_writes = ctx.bridge.file_op_lock().reserve_shared_read();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Preflight::Cancelled,
                guard = earlier_writes.wait() => drop(guard),
            }
            trust = ctx.effective_workspace_trust().await;
            outcome = approve(trust).await;
        }
        let approval = match outcome {
            Ok(approval) => approval,
            Err(outcome) => return *outcome,
        };
        trust = approval.trust;
        (admission.grant, admission.remembered_allow) = match shell_grant(
            ctx,
            args["command"].as_str().expect("validated bash command"),
            &approval.evidence,
        ) {
            Ok(value) => value,
            Err(denied) => return Preflight::Ready(*denied),
        };
        admission.evaluated = approval.evidence.evaluation.clone();
        if matches!(admission.evaluated.verdict, Some(PolicyVerdict::Ask(_)))
            || !admission.evaluated.ask_matches.is_empty()
        {
            admission.grant = None;
            preview.requirement = tools::PermissionRequirement::CallOnly;
        }
        Some(Box::new(approval))
    } else {
        None
    };
    let trusted_once = shell_approval
        .as_ref()
        .is_some_and(|approval| approval.once.is_some());
    let force_classifier = trust.is_trusted()
        && shell_approval.as_ref().is_some_and(|approval| {
            matches!(
                approval.evidence.requirement,
                ShellReviewRequirement::Classifier
            )
        });
    let classifier_ask = match &admission.evaluated.verdict {
        Some(PolicyVerdict::Ask(reason)) if force_classifier => {
            preview.classifier_reason = Some(reason.clone());
            preview.requirement = tools::PermissionRequirement::CallOnly;
            admission.grant = None;
            true
        }
        _ => false,
    };
    let automatic_origin = (!force_classifier)
        .then(|| admission.automatic_origin(ctx, &effective_name, trust))
        .flatten();
    if let Some(shell) = &mut shell_approval {
        shell.used_automatic_permission = !trusted_once && automatic_origin.is_some();
    }
    let mut approved_remote_target: Option<tools::PathIdentity> = None;
    let mut preflight_once: Option<(
        OnceApprovalReceipt,
        OnceApprovalBinding,
        crate::host::WorkspaceTrust,
    )> = None;
    // Verified inspections carry no session grant. Their evidence (including
    // the current Git probe) is rebuilt under the execution lock.
    let verified_inspection = trust.is_trusted()
        && shell_approval.as_ref().is_some_and(|approval| {
            matches!(
                approval.evidence.requirement,
                ShellReviewRequirement::VerifiedInspection
            )
        })
        && !matches!(admission.evaluated.verdict, Some(PolicyVerdict::Ask(_)));
    let (decision, approval_origin) = if trusted_once {
        (PermissionDecision::Allow, ApprovalOrigin::TrustedOnce)
    } else if let Some(origin) = automatic_origin {
        (PermissionDecision::Allow, origin)
    } else if verified_inspection {
        (PermissionDecision::Allow, ApprovalOrigin::AutoFastPath)
    } else if automatic_only {
        return Preflight::Ready(changed_automatic_permission(&effective_name));
    } else if !trust.is_trusted() {
        loop {
            let was_paused = match wait_before_human_prompt(batch_pause, cancel).await {
                PromptGate::Cancelled => return Preflight::Cancelled,
                PromptGate::Rejected => {
                    return Preflight::Ready(skipped_execution(
                        &effective_name,
                        &registered.origin,
                        args,
                    ));
                }
                PromptGate::Proceed { waited } => waited,
            };
            if was_paused {
                trust = ctx.effective_workspace_trust().await;
            }
            if cancel.is_cancelled() {
                return Preflight::Cancelled;
            }
            if batch_pause.is_some_and(|(batch, seq)| batch.is_rejected_for(seq)) {
                return Preflight::Ready(skipped_execution(
                    &effective_name,
                    &registered.origin,
                    args,
                ));
            }
            if trust.is_trusted() {
                if let Some(origin) = (!force_classifier)
                    .then(|| admission.automatic_origin(ctx, &effective_name, trust))
                    .flatten()
                {
                    break (PermissionDecision::Allow, origin);
                }
            }
            let prompt_guard = if let Some((batch, seq)) = batch_pause {
                let Some(guard) = batch.try_begin_prompt(seq) else {
                    continue;
                };
                Some(guard)
            } else {
                None
            };
            let prompt_ctx = PreflightPromptCtx {
                ctx,
                tool_ctx: &tool_ctx,
                cancel,
                batch_pause,
                display_id,
                effective_name: &effective_name,
                registered,
                args,
                admission: &admission,
                create_only,
                preview: &preview,
                shell_lock: shell_lock.as_ref().map(|(lock, _)| lock),
            };
            let result = prompt_preview_or_once_in_batch(&prompt_ctx, trust).await;
            drop(prompt_guard);
            match result {
                Ok((decision, origin, once)) => {
                    if let Some(confirmed) = once {
                        preflight_once = Some(*confirmed);
                    }
                    break (decision, origin);
                }
                Err(early) => return *early,
            }
        }
    } else if force_classifier
        || (ctx.permission.auto_approve()
            && !ctx.permission.bypass()
            && !matches!(admission.evaluated.verdict, Some(PolicyVerdict::Ask(_))))
    {
        let mut fast_allow = false;
        let mut unverifiable_reason: Option<String> = None;
        let mut resolved_target: Option<std::path::PathBuf> = None;
        let mut fast_path_escalation: Option<tools::FastPathEscalation> = None;

        if registered.origin == ToolOrigin::Builtin && is_edit_tool(registered.tool.id()) {
            if logical {
                match evaluate_remote_edit_fast_path_in_preflight(
                    &tool_ctx,
                    &effective_name,
                    registered,
                    args,
                    accesses,
                    create_only,
                    ctx,
                    cancel,
                )
                .await
                {
                    RemoteFastPath::Allow { approved_identity } => {
                        fast_allow = true;
                        approved_remote_target = Some(approved_identity);
                    }
                    RemoteFastPath::Escalate {
                        escalation,
                        resolved_target: target,
                        approved_identity,
                    } => {
                        resolved_target = target;
                        fast_path_escalation = Some(escalation);
                        approved_remote_target = Some(approved_identity);
                    }
                    RemoteFastPath::Unverifiable { reason } => {
                        unverifiable_reason = Some(reason);
                    }
                    RemoteFastPath::Terminate(preflight) => return *preflight,
                }
            } else {
                let verified = admission
                    .approved_target
                    .as_deref()
                    .map(tools::VerifiedEditTarget::Local);
                match tools::evaluate_workspace_edit_fast_path(
                    &registered.origin,
                    registered.tool.id(),
                    accesses,
                    verified,
                    &ctx.cwd,
                    ctx.repo_root.as_deref(),
                    ctx.tandrio_home.as_deref(),
                    &ctx.protected_skill_roots,
                    ctx.workspace.as_ref(),
                    false,
                ) {
                    tools::FastPathOutcome::Allow => fast_allow = true,
                    tools::FastPathOutcome::Escalate(
                        tools::FastPathEscalation::UnverifiableTarget { reason, .. },
                    ) => {
                        unverifiable_reason = Some(sanitize_reason_or_default(
                            &reason,
                            "target path could not be verified",
                        ));
                    }
                    tools::FastPathOutcome::Escalate(
                        ref esc @ (tools::FastPathEscalation::ProtectedPath { ref resolved, .. }
                        | tools::FastPathEscalation::OutsideWorkspace {
                            ref resolved, ..
                        }),
                    ) => {
                        resolved_target = Some(resolved.clone());
                        fast_path_escalation = Some(esc.clone());
                    }
                    tools::FastPathOutcome::NotApplicable => {}
                }
            }
        }

        if matches!(
            fast_path_escalation,
            Some(tools::FastPathEscalation::OutsideWorkspace { .. })
        ) {
            unverifiable_reason =
                Some("Writing outside the workspace requires your approval.".into());
        }
        if fast_allow {
            (PermissionDecision::Allow, ApprovalOrigin::AutoFastPath)
        } else if let Some(reason) = unverifiable_reason {
            preview.classifier_reason = Some(reason);
            preview.requirement = tools::PermissionRequirement::CallOnly;
            admission.grant = None;
            let prompt_ctx = PreflightPromptCtx {
                ctx,
                tool_ctx: &tool_ctx,
                cancel,
                batch_pause,
                display_id,
                effective_name: &effective_name,
                registered,
                args,
                admission: &admission,
                create_only,
                preview: &preview,
                shell_lock: shell_lock.as_ref().map(|(lock, _)| lock),
            };
            match gate_and_prompt_preflight(&prompt_ctx, &mut shell_approval, false, None).await {
                Ok((decision, origin, once)) => {
                    if let Some(confirmed) = once {
                        preflight_once = Some(*confirmed);
                    }
                    (decision, origin)
                }
                Err(early) => return *early,
            }
        } else {
            let mut projection = registered.tool.classifier_projection(args);
            if let Some(target) = &spawn_target {
                projection = target.enrich_projection(projection);
            }
            if projection.truncated {
                append_approval_reason(
                    &mut preview,
                    "tool arguments truncated; manual review required",
                );
                let prompt_ctx = PreflightPromptCtx {
                    ctx,
                    tool_ctx: &tool_ctx,
                    cancel,
                    batch_pause,
                    display_id,
                    effective_name: &effective_name,
                    registered,
                    args,
                    admission: &admission,
                    create_only,
                    preview: &preview,
                    shell_lock: shell_lock.as_ref().map(|(lock, _)| lock),
                };
                match gate_and_prompt_preflight(&prompt_ctx, &mut shell_approval, false, None).await
                {
                    Ok((decision, origin, once)) => {
                        if let Some(confirmed) = once {
                            preflight_once = Some(*confirmed);
                        }
                        (decision, origin)
                    }
                    Err(early) => return *early,
                }
            } else {
                let recovery = ctx.permission.supports_auto_recovery() && !classifier_ask;
                let owner = &tool_ctx.execution_owner;
                let action = review_action_key(
                    &effective_name,
                    args,
                    shell_approval.as_ref().map(|s| &s.evidence),
                    ctx.bridge.can_background_bash(),
                );
                let history = &ctx.pending_approval_guidance;
                let fallback = recovery
                    .then(|| history.auto_fallback(owner, &action))
                    .flatten();
                let verdict = if let Some(reason) = fallback {
                    crate::aux_model::ApprovalVerdict::Block {
                        reason: reason.to_owned(),
                        unavailable: true,
                        stage: crate::aux_model::ApprovalStage::First,
                    }
                } else {
                    let _review = super::compact::SessionOperationGuard::start(
                        ctx.events.clone(),
                        if builtin_bash {
                            super::SessionOperation::ReviewingCommand
                        } else {
                            super::SessionOperation::ReviewingTool
                        },
                    );
                    let items = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Preflight::Cancelled,
                        res = ctx.chat.model_context_items() => res,
                    };
                    if cancel.is_cancelled() {
                        return Preflight::Cancelled;
                    }
                    let aux = ctx.aux_model.for_turn(ctx, Some(&call.id));
                    match items {
                        Ok(items) => {
                            let pending = crate::aux_model::PendingApprovalContext {
                                tool_name: &effective_name,
                                classifier_input: &projection.text,
                                truncated: projection.truncated,
                                resolved_target: resolved_target.as_deref(),
                                fast_path_escalation: fast_path_escalation.as_ref(),
                            };
                            crate::aux_model::classify_approval_for_session(
                                &aux,
                                &items,
                                tools,
                                pending,
                                Some(&ctx.chat.path()),
                                &mut approval_state.budget,
                                cancel,
                            )
                            .await
                        }
                        Err(_) => crate::aux_model::approval::local_approval_failure(
                            &aux,
                            "history_read",
                            "approval classifier could not read history",
                            crate::aux_model::ApprovalStage::First,
                        ),
                    }
                };
                if cancel.is_cancelled() {
                    return Preflight::Cancelled;
                }
                if approval_state.mode.as_ref() != Some(&ShellPermissionMode::current(ctx))
                    || shell_approval
                        .as_ref()
                        .is_some_and(|s| !s.evidence.inputs.still_current(ctx))
                {
                    // The classifier answered for a superseded mode. Re-evaluate the
                    // current rules and keep the original call's model request budget.
                    return Box::pin(preflight_one(
                        approval_state,
                        call,
                        display_id,
                        ctx,
                        cancel,
                        tools,
                        reads,
                        reviewed,
                        automatic_only,
                        ahead_mutation,
                        batch_pause,
                    ))
                    .await;
                }
                let recover = recovery
                    && fallback.is_none()
                    && ctx.permission.auto_approve()
                    && history.record_auto_review(owner, action, &verdict);
                if let crate::aux_model::ApprovalVerdict::Block { ref reason, .. } = verdict {
                    let clean =
                        sanitize_reason_or_default(reason, "Auto could not approve this action.");
                    if recover {
                        // A denied tool result keeps the refusal in the classifier
                        // history. Only a user rejection terminates the turn.
                        return Preflight::Ready(ExecutedCall::terminal(
                            &effective_name,
                            InvocationOutcome::Denied,
                            format!("Auto declined this action: {clean}\nIt did not run. Continue with unrelated work or a genuinely safer alternative. Do not perform the denied action through another tool or script. If essential, retry the unchanged call once to request manual approval."),
                        ).with_mcp_identity(&registered.origin, args, false));
                    }
                    if recovery {
                        preview.requirement = tools::PermissionRequirement::CallOnly;
                        admission.grant = None;
                    }
                    if !clean.is_empty() {
                        append_approval_reason(&mut preview, &clean);
                    }
                }
                let gate_request =
                    if !classifier_ask
                        && matches!(verdict, crate::aux_model::ApprovalVerdict::Allow)
                    {
                        if shell_approval
                            .as_ref()
                            .is_some_and(|shell| !shell.evidence.inputs.still_current(ctx))
                        {
                            if let Some(shell) = &mut shell_approval {
                                shell.force_recheck = true;
                            }
                            // Re-enter preflight with the same request budget before prompting or dispatch.
                            None
                        } else {
                            let initial_live_trust = ctx.effective_workspace_trust().await;
                            match check_live_auto_or_explicit_permission(
                                ctx,
                                &effective_name,
                                admission.grant.as_ref(),
                                &admission.evaluated,
                                initial_live_trust,
                                Some((&registered.origin, registered.tool.id())),
                            ) {
                                LiveAutoCheck::StillAllowed
                                    if shell_approval
                                        .as_ref()
                                        .is_none_or(|shell| shell.trust == initial_live_trust) =>
                                {
                                    None
                                }
                                LiveAutoCheck::ExplicitDenied(reason) => {
                                    return Preflight::Ready(
                                        ExecutedCall::terminal(
                                            &effective_name,
                                            InvocationOutcome::Denied,
                                            reason,
                                        )
                                        .with_mcp_identity(&registered.origin, args, false),
                                    );
                                }
                                LiveAutoCheck::StillAllowed | LiveAutoCheck::NeedsHumanPrompt => {
                                    Some((true, Some(initial_live_trust)))
                                }
                            }
                        }
                    } else {
                        Some((
                            classifier_ask
                                && matches!(verdict, crate::aux_model::ApprovalVerdict::Allow),
                            None,
                        ))
                    };
                if let Some((recheck_auto, initial_live_trust)) = gate_request {
                    let prompt_ctx = PreflightPromptCtx {
                        ctx,
                        tool_ctx: &tool_ctx,
                        cancel,
                        batch_pause,
                        display_id,
                        effective_name: &effective_name,
                        registered,
                        args,
                        admission: &admission,
                        create_only,
                        preview: &preview,
                        shell_lock: shell_lock.as_ref().map(|(lock, _)| lock),
                    };
                    match gate_and_prompt_preflight(
                        &prompt_ctx,
                        &mut shell_approval,
                        recheck_auto,
                        initial_live_trust,
                    )
                    .await
                    {
                        Ok((decision, origin, once)) => {
                            if let Some(confirmed) = once {
                                preflight_once = Some(*confirmed);
                            }
                            (decision, origin)
                        }
                        Err(early) => return *early,
                    }
                } else {
                    (PermissionDecision::Allow, ApprovalOrigin::AutoClassifier)
                }
            }
        }
    } else {
        let prompt_ctx = PreflightPromptCtx {
            ctx,
            tool_ctx: &tool_ctx,
            cancel,
            batch_pause,
            display_id,
            effective_name: &effective_name,
            registered,
            args,
            admission: &admission,
            create_only,
            preview: &preview,
            shell_lock: shell_lock.as_ref().map(|(lock, _)| lock),
        };
        match gate_and_prompt_preflight(&prompt_ctx, &mut shell_approval, false, Some(trust)).await
        {
            Ok((decision, origin, once)) => {
                if let Some(confirmed) = once {
                    preflight_once = Some(*confirmed);
                }
                (decision, origin)
            }
            Err(early) => return *early,
        }
    };

    let CallAdmission {
        effective_name,
        bridged_via_tool_call,
        registered,
        invocation,
        args,
        accesses,
        evaluated,
        grant,
        approved_target,
        ..
    } = admission;
    let tool_id = registered.tool.id().to_owned();
    match decision {
        PermissionDecision::Allow | PermissionDecision::AllowSession => {
            if cancel.is_cancelled() {
                return Preflight::Cancelled;
            }
            if batch_pause.is_some_and(|(batch, seq)| batch.is_rejected_for(seq)) {
                return Preflight::Ready(skipped_execution(
                    &effective_name,
                    &registered.origin,
                    &args,
                ));
            }
            if matches!(decision, PermissionDecision::AllowSession)
                && can_commit_session_grant(
                    ctx,
                    cancel,
                    display_id,
                    &preview,
                    grant.as_ref(),
                    approval_origin == ApprovalOrigin::TrustedOnce
                        || preflight_once.is_some()
                        || shell_approval.as_ref().is_some_and(|s| s.once.is_some()),
                )
            {
                if let Some(g) = grant.clone() {
                    ctx.permission.grant(g);
                }
            }
            let (lock_key, bash_readonly_proof) = shell_lock.unwrap_or_else(|| {
                if !logical
                    && checked.is_some()
                    && accesses.iter().any(|access| {
                        matches!(access, ToolAccess::Edit(path) if tool_ctx.read_guard.as_ref()
                        .is_some_and(|guard| guard.blocks_read(path, &ReadGuardPhase::Preview)))
                    })
                {
                    return (MutationLockKey::Exclusive, None);
                }
                (
                    mutation_lock_key_with_home(
                        &registered,
                        &ctx.cwd,
                        tool_ctx.home_dir.as_deref(),
                        &args,
                        logical,
                    ),
                    None,
                )
            });
            let needs_post_lock_preview = !builtin_bash
                && (approval_origin.requires_post_lock_recheck()
                    || ctx.has_workspace_trust_source()
                    || ctx.live_root_policy.is_some());
            let (recheck_preview, recheck_grant, once_grant) = if needs_post_lock_preview {
                if approval_origin == ApprovalOrigin::TrustedOnce {
                    (Some(preview), None, grant)
                } else {
                    (Some(preview), grant.clone(), grant)
                }
            } else {
                (None, None, None)
            };
            approval_state.origin = approval_origin;
            Preflight::Run(Box::new(PreparedCall {
                automatic_only,
                approval_state,
                recheck_preview,
                recheck_grant,
                approved_target,
                approved_remote_target,
                create_only,
                preview_digest: match &checked {
                    Some(tools::EditPrecondition::Verified { text, .. })
                        if effective_name == "edit_file" =>
                    {
                        Some(tools::file_read_digest(text))
                    }
                    _ => None,
                },
                reads: reads.clone(),
                reviewed: reviewed.clone(),
                display_id: display_id.to_string(),
                lock_key,
                bash_readonly_proof,
                shell_approval,
                once: preflight_once,
                once_grant,
                call: call.clone(),
                effective_name,
                tool_id,
                bridged_via_tool_call,
                args,
                accesses,
                summary,
                evaluated,
                origin: registered.origin.clone(),
                invocation,
            }))
        }
        PermissionDecision::Deny => Preflight::Rejected {
            tool_name: effective_name,
            reason: None,
        },
        PermissionDecision::Cancelled => Preflight::Cancelled,
    }
}

fn changed_automatic_permission(name: &str) -> ExecutedCall {
    ExecutedCall::terminal(
        name,
        InvocationOutcome::Denied,
        "permission changed while this edit was waiting; retry the edit",
    )
}

fn cancelled_execution(name: &str, origin: &ToolOrigin, args: &serde_json::Value) -> ExecutedCall {
    ExecutedCall::terminal(name, InvocationOutcome::Cancelled, "cancelled")
        .with_mcp_identity(origin, args, false)
}

fn skipped_execution(name: &str, origin: &ToolOrigin, args: &serde_json::Value) -> ExecutedCall {
    ExecutedCall::terminal(
        name,
        InvocationOutcome::Skipped,
        skipped_after_rejection_message(name),
    )
    .with_mcp_identity(origin, args, false)
}

async fn execute_prepared(
    ctx: TurnCtx,
    mut prepared: PreparedCall,
    mut pending_lock: Option<PendingFileOpLock>,
    cancel: CancellationToken,
    batch_rejection: BatchRejection,
    call_seq: usize,
    tools: tools::ToolSnapshot,
) -> ExecuteOutcome {
    loop {
        let (recheck, pause) = match execute_prepared_attempt(
            &ctx,
            prepared,
            pending_lock,
            &cancel,
            &batch_rejection,
            call_seq,
            &tools,
        )
        .await
        {
            ExecutionAttempt::Complete(outcome) => return outcome,
            ExecutionAttempt::RecheckApproval(recheck, pause) => (recheck, pause),
        };
        let retry_name = &recheck.call.name;
        let preflight = preflight_one(
            recheck.approval_state,
            &recheck.call,
            &recheck.display_id,
            &ctx,
            &cancel,
            &tools,
            &recheck.reads,
            &recheck.reviewed,
            false,
            AheadMutation::None,
            Some((&batch_rejection, call_seq)),
        );
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => Preflight::Cancelled,
            _ = batch_rejection.wait_rejected_for(call_seq) => {
                return ExecuteOutcome::Finished(Box::new(ExecutedCall::terminal(
                    retry_name, InvocationOutcome::Skipped, skipped_after_rejection_message(retry_name),
                )));
            }
            outcome = preflight => outcome,
        };
        prepared = match outcome {
            Preflight::Run(prepared) => *prepared,
            Preflight::Ready(result) => return ExecuteOutcome::Finished(Box::new(result)),
            Preflight::Cancelled => {
                return ExecuteOutcome::Finished(Box::new(ExecutedCall::terminal(
                    retry_name,
                    InvocationOutcome::Cancelled,
                    "cancelled",
                )))
            }
            Preflight::Rejected { tool_name, reason } => {
                batch_rejection.mark_rejected(call_seq);
                return ExecuteOutcome::Rejected(Box::new(ExecutedCall::terminal(
                    &tool_name,
                    InvocationOutcome::Denied,
                    permission_rejection_message(&tool_name, reason),
                )));
            }
        };
        // A later reader may already have a grant it hasn't polled yet.
        // Merely rejoining the lock queue cannot let that reader resume.
        prepared.approval_state.recheck_pause = Some(pause);
        pending_lock = reserve_mutation_lock(ctx.bridge.file_op_lock(), &prepared.lock_key);
    }
}

async fn execute_prepared_attempt(
    ctx: &TurnCtx,
    mut prepared: PreparedCall,
    pending_lock: Option<PendingFileOpLock>,
    cancel: &CancellationToken,
    batch_rejection: &BatchRejection,
    call_seq: usize,
    tools: &tools::ToolSnapshot,
) -> ExecutionAttempt {
    // Publish the pause before returning drops the current file lock and
    // wakes conflicting calls. The next attempt owns it through acquisition.
    let recheck_approval = |retry| {
        ExecutionAttempt::RecheckApproval(Box::new(retry), batch_rejection.begin_prompt(call_seq))
    };
    let mut retry = ApprovalRecheck {
        call: prepared.call,
        display_id: prepared.display_id,
        approval_state: prepared.approval_state,
        reviewed: prepared.reviewed,
        reads: prepared.reads,
    };
    let name = prepared.effective_name.clone();
    let call_id = retry.display_id.clone();
    let mut approval_origin = retry.approval_state.origin;
    let mut latest_evaluated = prepared.evaluated.clone();
    let mut pending_lock = pending_lock;
    let mut current_lock_key = prepared.lock_key.clone();
    let mut bound_shell = None;
    let mut effective_read_only_bash = name == "bash"
        && matches!(prepared.origin, ToolOrigin::Builtin)
        && matches!(current_lock_key, MutationLockKey::SharedRead);
    let mut prompt_guard: Option<BatchPromptGuard> = None;
    let mut lock_live_trust: Option<crate::host::WorkspaceTrust> = None;
    let blocked_create = |policy: &SessionPolicy| {
        if !prepared.create_only {
            return None;
        }
        let guard = ReadPathGuard::from_policy(policy, ctx.cwd.clone());
        // Reject before edit admission can report a boundary error for a
        // target that appeared while approval or the execution lock was pending.
        if prepared.accesses.iter().any(|access| {
            matches!(access, ToolAccess::Edit(path)
                if guard.is_create_read_denied(path, prepared.approved_target.as_deref()))
        }) {
            let session_home = ctx.extensions.discovery_roots().home;
            let allow_canonicalize = !super::compact::uses_remote_agents_paths(ctx);
            let summary = history_summary_with_home_and_mode(
                &ctx.cwd,
                session_home.as_deref(),
                allow_canonicalize,
                &name,
                &prepared.args,
            )
            .filter(|path| !path.is_empty())
            .map_or_else(
                || "permission denied".to_string(),
                |path| tools::path_failure_summary(&path, "permission denied"),
            );
            return Some(ExecutionAttempt::finished(ExecutedCall::from_result(
                &name,
                tools::EditGuardError::BlockedRead.tool_result(&summary),
                &prepared.origin,
                &prepared.args,
            )));
        }
        None
    };
    let lock_guard = loop {
        if cancel.is_cancelled() {
            return ExecutionAttempt::finished(cancelled_execution(
                &name,
                &prepared.origin,
                &prepared.args,
            ));
        }
        if batch_rejection.is_rejected_for(call_seq) {
            return ExecutionAttempt::finished(skipped_execution(
                &name,
                &prepared.origin,
                &prepared.args,
            ));
        }
        if batch_rejection.is_paused_for(call_seq) && prompt_guard.is_none() {
            drop(pending_lock.take());
            if !batch_rejection.wait_unpaused_for(call_seq, cancel).await {
                return ExecutionAttempt::finished(cancelled_execution(
                    &name,
                    &prepared.origin,
                    &prepared.args,
                ));
            }
            if batch_rejection.is_rejected_for(call_seq) {
                return ExecutionAttempt::finished(skipped_execution(
                    &name,
                    &prepared.origin,
                    &prepared.args,
                ));
            }
            pending_lock = reserve_mutation_lock(ctx.bridge.file_op_lock(), &current_lock_key);
            continue;
        }
        let _ = ctx.events.send(SessionEvent::ToolPhaseChanged {
            call_id: call_id.clone(),
            phase: InvocationPhase::WaitingForExecution,
        });
        let guard = match pending_lock.take() {
            Some(pending) => tokio::select! {
                biased;
                _ = cancel.cancelled() => return ExecutionAttempt::finished(cancelled_execution(&name, &prepared.origin, &prepared.args)),
                _ = batch_rejection.wait_rejected_for(call_seq) => {
                    return ExecutionAttempt::finished(skipped_execution(&name, &prepared.origin, &prepared.args));
                }
                guard = pending.wait() => Some(guard),
            },
            None => None,
        };
        if cancel.is_cancelled() {
            return ExecutionAttempt::finished(cancelled_execution(
                &name,
                &prepared.origin,
                &prepared.args,
            ));
        }
        if batch_rejection.is_rejected_for(call_seq) {
            drop(guard);
            return ExecutionAttempt::finished(skipped_execution(
                &name,
                &prepared.origin,
                &prepared.args,
            ));
        }
        if batch_rejection.is_paused_for(call_seq) && prompt_guard.is_none() {
            drop(guard);
            if !batch_rejection.wait_unpaused_for(call_seq, cancel).await {
                return ExecutionAttempt::finished(cancelled_execution(
                    &name,
                    &prepared.origin,
                    &prepared.args,
                ));
            }
            if batch_rejection.is_rejected_for(call_seq) {
                return ExecutionAttempt::finished(skipped_execution(
                    &name,
                    &prepared.origin,
                    &prepared.args,
                ));
            }
            pending_lock = reserve_mutation_lock(ctx.bridge.file_op_lock(), &current_lock_key);
            continue;
        }
        drop(retry.approval_state.recheck_pause.take());
        if effective_read_only_bash {
            let current_epoch = ctx.bridge.file_op_lock().mutation_epoch();
            let state_matches = prepared.bash_readonly_proof.as_ref().is_some_and(|proof| {
                if proof.lock_epoch != current_epoch
                    || proof.env_policy != ctx.bridge.commands().readonly_env_policy()
                {
                    return false;
                }
                let state_lock = ctx.bridge.shell_state();
                let Ok(state) = state_lock.lock() else {
                    return false;
                };
                state.cwd == proof.shell_cwd && state.exports == proof.shell_exports
            });
            if !state_matches {
                let logical = operation_policy(ctx, false).policy.uses_remote_paths();
                let reclassified = tokio::select! {
                    biased;
                    _ = batch_rejection.wait_rejected_for(call_seq) => {
                        drop(guard);
                        return ExecutionAttempt::finished(skipped_execution(&name, &prepared.origin, &prepared.args));
                    }
                    classified = classify_builtin_bash_lock_key(
                        ctx,
                        &prepared.args,
                        logical,
                        AheadMutation::None,
                        cancel,
                    ) => classified,
                };
                match reclassified {
                    None => {
                        drop(guard);
                        return ExecutionAttempt::finished(cancelled_execution(
                            &name,
                            &prepared.origin,
                            &prepared.args,
                        ));
                    }
                    Some((MutationLockKey::SharedRead, proof)) => {
                        prepared.bash_readonly_proof = proof;
                    }
                    Some(_) => {
                        effective_read_only_bash = false;
                        current_lock_key = MutationLockKey::Exclusive;
                        pending_lock = Some(match guard {
                            Some(guard) => guard.upgrade_to_exclusive(),
                            None => ctx.bridge.file_op_lock().reserve_exclusive(),
                        });
                        continue;
                    }
                }
            }
        }
        if let Some(shell) = prepared.shell_approval.as_mut() {
            let live_trust = ctx.effective_workspace_trust().await;
            lock_live_trust = Some(live_trust);
            let check_policy = operation_policy(ctx, false);
            let mut admission =
                match classify_call(&retry.call, ctx, tools, &retry.reviewed, Some(check_policy)) {
                    Ok(admission) => admission,
                    Err(outcome) => return ExecutionAttempt::finished(*outcome),
                };
            let tool_ctx = guarded_context(
                ctx,
                &admission.effective_policy,
                cancel,
                None,
                ReadGuardPhase::Preview,
                false,
                &retry.reads,
            );
            let evidence = match prepare_shell_approval(
                ctx,
                &tool_ctx,
                &admission.effective_policy,
                &admission.args,
                effective_read_only_bash,
                cancel,
            )
            .await
            {
                Ok(evidence) => evidence,
                Err(ShellApprovalFailure::Stale) => {
                    return recheck_approval(retry);
                }
                Err(ShellApprovalFailure::Cancelled) => {
                    return ExecutionAttempt::finished(cancelled_execution(
                        &name,
                        &prepared.origin,
                        &prepared.args,
                    ))
                }
                Err(ShellApprovalFailure::Denied(reason)) => {
                    return ExecutionAttempt::finished(ExecutedCall::terminal(
                        &name,
                        InvocationOutcome::Denied,
                        reason,
                    ))
                }
                Err(ShellApprovalFailure::BackendFailure) => {
                    return ExecutionAttempt::finished(ExecutedCall::terminal(
                        &name,
                        InvocationOutcome::Failed,
                        "could not prepare shell execution evidence",
                    ))
                }
            };
            if effective_read_only_bash
                && prepared.bash_readonly_proof.as_ref().is_none_or(|proof| {
                    proof.env_policy != evidence.environment.readonly_env_policy()
                })
            {
                effective_read_only_bash = false;
                current_lock_key = MutationLockKey::Exclusive;
                pending_lock = Some(match guard {
                    Some(guard) => guard.upgrade_to_exclusive(),
                    None => ctx.bridge.file_op_lock().reserve_exclusive(),
                });
                continue;
            }
            (admission.grant, admission.remembered_allow) = match shell_grant(
                ctx,
                admission.args["command"]
                    .as_str()
                    .expect("validated bash command"),
                &evidence,
            ) {
                Ok(value) => value,
                Err(denied) => return ExecutionAttempt::finished(*denied),
            };
            admission.evaluated = evidence.evaluation.clone();
            if batch_rejection.is_paused_for(call_seq) {
                drop(guard);
                if !batch_rejection.wait_unpaused_for(call_seq, cancel).await {
                    return ExecutionAttempt::finished(cancelled_execution(
                        &name,
                        &prepared.origin,
                        &prepared.args,
                    ));
                }
                pending_lock = reserve_mutation_lock(ctx.bridge.file_op_lock(), &current_lock_key);
                continue;
            }
            let still_automatic = shell.used_automatic_permission
                && admission.automatic_origin(ctx, &name, live_trust).is_some();
            // In ordinary mode a live static or bypass authorization can be
            // evaluated entirely under this lock, including an upgrade from a
            // shared proof. No model decision or receipt is carried across it.
            let renewed_without_prompt = !shell.evidence.auto && !evidence.auto && still_automatic;
            let trust_changed = shell.trust != live_trust;
            if shell.force_recheck
                || trust_changed
                || (evidence.fingerprint != shell.evidence.fingerprint && !renewed_without_prompt)
                || (shell.used_automatic_permission && !still_automatic)
            {
                return recheck_approval(retry);
            }
            let effective_req = effective_shell_requirement(evidence.requirement, live_trust);
            if let ShellReviewRequirement::HumanOnly(_) = effective_req {
                let confirmed = shell.once.take().is_some_and(|(receipt, binding)| {
                    binding.execution_fingerprint == evidence.fingerprint
                        && binding.owner == tool_ctx.execution_owner
                        && binding.call_id == call_id
                        && receipt.consume(&binding)
                });
                if !confirmed {
                    batch_rejection.mark_rejected(call_seq);
                    return ExecutionAttempt::rejected(ExecutedCall::terminal(
                        &name,
                        InvocationOutcome::Denied,
                        "permission denied: invalid one-time shell confirmation",
                    ));
                }
            }
            if cancel.is_cancelled() {
                return ExecutionAttempt::finished(cancelled_execution(
                    &name,
                    &prepared.origin,
                    &prepared.args,
                ));
            }
            if batch_rejection.is_rejected_for(call_seq) {
                return ExecutionAttempt::finished(skipped_execution(
                    &name,
                    &prepared.origin,
                    &prepared.args,
                ));
            }
            bound_shell = Some((admission.effective_policy, evidence));
            break guard;
        }
        let live_trust = if approval_origin.requires_post_lock_recheck()
            || ctx.has_workspace_trust_source()
            || ctx.live_root_policy.is_some()
        {
            Some(ctx.effective_workspace_trust().await)
        } else {
            None
        };
        // Trust refresh may suspend. Validate the mode *after* that await.
        // A bypass or default-mode exemption is valid only in the mode that
        // issued it. Never reinterpret that decision as an AI approval.
        if matches!(
            approval_origin,
            ApprovalOrigin::ExplicitOrStatic
                | ApprovalOrigin::AutoFastPath
                | ApprovalOrigin::AutoClassifier
        ) && retry
            .approval_state
            .mode
            .as_ref()
            .is_some_and(|mode| *mode != ShellPermissionMode::current(ctx))
        {
            if prepared.automatic_only {
                // Reordered calls must never start an interactive preflight.
                // The locked automatic-only path below reclassifies all access.
                lock_live_trust = live_trust;
                break guard;
            }
            return recheck_approval(retry);
        }
        let Some(live_trust) = live_trust else {
            drop(prompt_guard.take());
            break guard;
        };
        lock_live_trust = Some(live_trust);
        let standalone = name == "read_file" && matches!(prepared.origin, ToolOrigin::Builtin);
        let check_policy = operation_policy(ctx, standalone);
        if let Some(result) = blocked_create(&check_policy) {
            return result;
        }
        let (check_eval, denied) =
            evaluate_effective_policy(&check_policy, &name, &prepared.accesses, &ctx.cwd);
        if let Some(reason) = denied {
            return ExecutionAttempt::finished(
                ExecutedCall::terminal(&name, InvocationOutcome::Denied, reason).with_mcp_identity(
                    &prepared.origin,
                    &prepared.args,
                    false,
                ),
            );
        }
        let check = if approval_origin == ApprovalOrigin::TrustedOnce {
            let deny_check = check_live_auto_or_explicit_permission(
                ctx,
                &name,
                prepared
                    .recheck_grant
                    .as_ref()
                    .or(prepared.once_grant.as_ref()),
                &check_eval,
                live_trust,
                Some((&prepared.origin, &prepared.tool_id)),
            );
            if let LiveAutoCheck::ExplicitDenied(reason) = deny_check {
                LiveAutoCheck::ExplicitDenied(reason)
            } else {
                let live_owner = execution_owner_for_ctx(ctx);
                let live_fingerprint = non_bash_execution_fingerprint(
                    &live_owner,
                    ctx.workspace.as_ref(),
                    &ctx.cwd,
                    &name,
                    &prepared.tool_id,
                    &prepared.origin,
                    prepared.approved_target.as_deref(),
                    prepared.create_only,
                    &prepared.args,
                    prepared.once_grant.as_ref(),
                    &check_eval,
                );
                match prepared.once.take() {
                    Some((receipt, binding, prompt_trust)) => {
                        let binding_valid = binding.execution_fingerprint == live_fingerprint
                            && binding.owner == live_owner
                            && binding.call_id == call_id;
                        if binding_valid
                            && (prompt_trust == live_trust || live_trust.is_trusted())
                            && receipt.consume(&binding)
                        {
                            LiveAutoCheck::StillAllowed
                        } else if binding_valid
                            && prompt_trust != live_trust
                            && !live_trust.is_trusted()
                        {
                            LiveAutoCheck::NeedsHumanPrompt
                        } else {
                            batch_rejection.mark_rejected(call_seq);
                            drop(prompt_guard.take());
                            return ExecutionAttempt::rejected(
                                ExecutedCall::terminal(
                                    &name,
                                    InvocationOutcome::Denied,
                                    "permission denied: invalid one-time confirmation",
                                )
                                .with_mcp_identity(
                                    &prepared.origin,
                                    &prepared.args,
                                    false,
                                ),
                            );
                        }
                    }
                    None => {
                        batch_rejection.mark_rejected(call_seq);
                        drop(prompt_guard.take());
                        return ExecutionAttempt::rejected(
                            ExecutedCall::terminal(
                                &name,
                                InvocationOutcome::Denied,
                                "permission denied: missing one-time confirmation",
                            )
                            .with_mcp_identity(
                                &prepared.origin,
                                &prepared.args,
                                false,
                            ),
                        );
                    }
                }
            }
        } else {
            check_live_post_lock_permission(
                ctx,
                &name,
                prepared.recheck_grant.as_ref(),
                &check_eval,
                Some(&latest_evaluated),
                approval_origin,
                live_trust,
                &prepared.origin,
                &prepared.tool_id,
            )
        };
        match check {
            LiveAutoCheck::StillAllowed => {
                latest_evaluated = check_eval;
                drop(prompt_guard.take());
                break guard;
            }
            LiveAutoCheck::ExplicitDenied(reason) => {
                return ExecutionAttempt::finished(
                    ExecutedCall::terminal(&name, InvocationOutcome::Denied, reason)
                        .with_mcp_identity(&prepared.origin, &prepared.args, false),
                );
            }
            LiveAutoCheck::NeedsHumanPrompt => {
                if cancel.is_cancelled() {
                    drop(prompt_guard.take());
                    return ExecutionAttempt::finished(cancelled_execution(
                        &name,
                        &prepared.origin,
                        &prepared.args,
                    ));
                }
                if batch_rejection.is_rejected_for(call_seq) {
                    drop(prompt_guard.take());
                    return ExecutionAttempt::finished(skipped_execution(
                        &name,
                        &prepared.origin,
                        &prepared.args,
                    ));
                }
                if prepared.automatic_only {
                    drop(prompt_guard.take());
                    return ExecutionAttempt::finished(changed_automatic_permission(&name));
                }
                if prompt_guard.is_none() {
                    let Some(acquired) = batch_rejection.try_begin_prompt(call_seq) else {
                        drop(guard);
                        if !batch_rejection.wait_unpaused_for(call_seq, cancel).await {
                            return ExecutionAttempt::finished(cancelled_execution(
                                &name,
                                &prepared.origin,
                                &prepared.args,
                            ));
                        }
                        if batch_rejection.is_rejected_for(call_seq) {
                            return ExecutionAttempt::finished(skipped_execution(
                                &name,
                                &prepared.origin,
                                &prepared.args,
                            ));
                        }
                        pending_lock =
                            reserve_mutation_lock(ctx.bridge.file_op_lock(), &current_lock_key);
                        continue;
                    };
                    prompt_guard = Some(acquired);
                }
                drop(guard);
                if matches!(check_eval.verdict, Some(PolicyVerdict::Ask(_))) {
                    prepared.recheck_grant = None;
                    if let Some(preview) = prepared.recheck_preview.as_mut() {
                        preview.requirement = tools::PermissionRequirement::CallOnly;
                    }
                }
                let Some(ref preview) = prepared.recheck_preview else {
                    batch_rejection.mark_rejected(call_seq);
                    drop(prompt_guard.take());
                    return ExecutionAttempt::rejected(
                        ExecutedCall::terminal(
                            &name,
                            InvocationOutcome::Denied,
                            user_rejected_message(&name),
                        )
                        .with_mcp_identity(
                            &prepared.origin,
                            &prepared.args,
                            false,
                        ),
                    );
                };
                let prompt_cancel = cancel.child_token();
                if !live_trust.is_trusted() {
                    let live_owner = execution_owner_for_ctx(ctx);
                    let fingerprint = non_bash_execution_fingerprint(
                        &live_owner,
                        ctx.workspace.as_ref(),
                        &ctx.cwd,
                        &name,
                        &prepared.tool_id,
                        &prepared.origin,
                        prepared.approved_target.as_deref(),
                        prepared.create_only,
                        &prepared.args,
                        prepared.once_grant.as_ref(),
                        &check_eval,
                    );
                    let binding = OnceApprovalBinding::new(live_owner, &call_id, fingerprint);
                    let request = OnceApprovalRequest {
                        tool_name: name.clone(),
                        binding: binding.clone(),
                        preview: preview.clone(),
                        reason: tools::OnceApprovalReason::UntrustedWorkspace,
                    };
                    let reply = {
                        let prompt = await_once_permission(ctx, &prompt_cancel, &call_id, &request);
                        tokio::pin!(prompt);
                        tokio::select! {
                            biased;
                            _ = batch_rejection.wait_rejected_for(call_seq) => {
                                prompt_cancel.cancel();
                                prompt.await
                            }
                            reply = &mut prompt => reply,
                        }
                    };
                    if cancel.is_cancelled() {
                        drop(prompt_guard.take());
                        return ExecutionAttempt::finished(cancelled_execution(
                            &name,
                            &prepared.origin,
                            &prepared.args,
                        ));
                    }
                    if batch_rejection.is_rejected_for(call_seq) {
                        drop(prompt_guard.take());
                        return ExecutionAttempt::finished(skipped_execution(
                            &name,
                            &prepared.origin,
                            &prepared.args,
                        ));
                    }
                    let reply = match reply {
                        Ok(value) => value,
                        Err(error) => {
                            batch_rejection.mark_rejected(call_seq);
                            return ExecutionAttempt::rejected(ExecutedCall::approval_failure(
                                &name, error,
                            ));
                        }
                    };
                    match reply {
                        OnceApprovalReply::Confirmed(receipt) => {
                            prepared.once = Some((receipt, binding, live_trust));
                            if prepared.once_grant.is_none() {
                                prepared.once_grant = prepared.recheck_grant.take();
                            } else {
                                prepared.recheck_grant = None;
                            }
                            approval_origin = ApprovalOrigin::TrustedOnce;
                            latest_evaluated = check_eval;
                            pending_lock =
                                reserve_mutation_lock(ctx.bridge.file_op_lock(), &current_lock_key);
                        }
                        OnceApprovalReply::Denied => {
                            batch_rejection.mark_rejected(call_seq);
                            drop(prompt_guard.take());
                            return ExecutionAttempt::rejected(
                                ExecutedCall::terminal(
                                    &name,
                                    InvocationOutcome::Denied,
                                    user_rejected_message(&name),
                                )
                                .with_mcp_identity(
                                    &prepared.origin,
                                    &prepared.args,
                                    false,
                                ),
                            );
                        }
                        OnceApprovalReply::Unavailable => {
                            batch_rejection.mark_rejected(call_seq);
                            drop(prompt_guard.take());
                            return ExecutionAttempt::rejected(
                                ExecutedCall::terminal(
                                    &name,
                                    InvocationOutcome::Denied,
                                    "permission denied: one-time workspace confirmation is unavailable",
                                )
                                .with_mcp_identity(
                                    &prepared.origin,
                                    &prepared.args,
                                    false,
                                ),
                            );
                        }
                        OnceApprovalReply::Cancelled => {
                            drop(prompt_guard.take());
                            return ExecutionAttempt::finished(cancelled_execution(
                                &name,
                                &prepared.origin,
                                &prepared.args,
                            ));
                        }
                    }
                    continue;
                }
                let decision = {
                    let prompt = await_preview_permission(
                        ctx,
                        &prompt_cancel,
                        &call_id,
                        &name,
                        preview,
                        prepared.recheck_grant.clone(),
                    );
                    tokio::pin!(prompt);
                    tokio::select! {
                        biased;
                        _ = batch_rejection.wait_rejected_for(call_seq) => {
                            prompt_cancel.cancel();
                            prompt.await
                        }
                        decision = &mut prompt => decision,
                    }
                };
                if cancel.is_cancelled() {
                    drop(prompt_guard.take());
                    return ExecutionAttempt::finished(cancelled_execution(
                        &name,
                        &prepared.origin,
                        &prepared.args,
                    ));
                }
                if batch_rejection.is_rejected_for(call_seq) {
                    drop(prompt_guard.take());
                    return ExecutionAttempt::finished(skipped_execution(
                        &name,
                        &prepared.origin,
                        &prepared.args,
                    ));
                }
                let decision = match decision {
                    Ok(value) => value,
                    Err(error) => {
                        batch_rejection.mark_rejected(call_seq);
                        return ExecutionAttempt::rejected(ExecutedCall::approval_failure(
                            &name, error,
                        ));
                    }
                };
                match decision {
                    PermissionDecision::Allow => {
                        approval_origin = ApprovalOrigin::ExplicitPrompt;
                        latest_evaluated = check_eval;
                        pending_lock =
                            reserve_mutation_lock(ctx.bridge.file_op_lock(), &current_lock_key);
                    }
                    PermissionDecision::AllowSession => {
                        if !batch_rejection.is_rejected_for(call_seq)
                            && can_commit_session_grant(
                                ctx,
                                &prompt_cancel,
                                &call_id,
                                preview,
                                prepared.recheck_grant.as_ref(),
                                approval_origin == ApprovalOrigin::TrustedOnce
                                    || prepared.once.is_some()
                                    || prepared
                                        .shell_approval
                                        .as_ref()
                                        .is_some_and(|s| s.once.is_some()),
                            )
                        {
                            if let Some(g) = prepared.recheck_grant.clone() {
                                ctx.permission.grant(g);
                            }
                        }
                        approval_origin = ApprovalOrigin::ExplicitPrompt;
                        latest_evaluated = check_eval;
                        pending_lock =
                            reserve_mutation_lock(ctx.bridge.file_op_lock(), &current_lock_key);
                    }
                    PermissionDecision::Deny => {
                        batch_rejection.mark_rejected(call_seq);
                        drop(prompt_guard.take());
                        return ExecutionAttempt::rejected(
                            ExecutedCall::terminal(
                                &name,
                                InvocationOutcome::Denied,
                                user_rejected_message(&name),
                            )
                            .with_mcp_identity(
                                &prepared.origin,
                                &prepared.args,
                                false,
                            ),
                        );
                    }
                    PermissionDecision::Cancelled => {
                        drop(prompt_guard.take());
                        return ExecutionAttempt::finished(cancelled_execution(
                            &name,
                            &prepared.origin,
                            &prepared.args,
                        ));
                    }
                }
            }
        }
    };

    let rechecks_shell_dispatch = prepared.shell_approval.take().is_some();
    let standalone = name == "read_file" && matches!(prepared.origin, ToolOrigin::Builtin);
    let create_policy = prepared
        .create_only
        .then(|| operation_policy(ctx, standalone));
    if let Some(policy) = &create_policy {
        if let Some(result) = blocked_create(policy) {
            return result;
        }
    }
    let (shell_state, shell_environment, shell_inputs, bound_shell_policy) = match bound_shell {
        Some((policy, evidence)) => (
            Some(evidence.state),
            Some(evidence.environment),
            Some(evidence.inputs),
            Some((policy, evidence.evaluation)),
        ),
        None => (None, None, None, None),
    };
    let (effective_policy, evaluated) =
        if let Some(bound) = bound_shell_policy {
            bound
        } else if prepared.automatic_only {
            // Async preview and lock acquisition can outlive an automatic grant.
            // Use one fresh classification for authorization and exact read scopes.
            let live_trust = match lock_live_trust {
                Some(trust) => trust,
                None => ctx.effective_workspace_trust().await,
            };
            let admission =
                match classify_call(&retry.call, ctx, tools, &retry.reviewed, create_policy) {
                    Ok(admission) => admission,
                    Err(result) => return ExecutionAttempt::finished(*result),
                };
            if !admission.automatic(ctx, &name, live_trust) {
                return ExecutionAttempt::finished(changed_automatic_permission(&name));
            }
            (admission.effective_policy, admission.evaluated)
        } else {
            let effective_policy =
                create_policy.unwrap_or_else(|| operation_policy(ctx, standalone));
            let (_, denied) =
                evaluate_effective_policy(&effective_policy, &name, &prepared.accesses, &ctx.cwd);
            if let Some(reason) = denied {
                return ExecutionAttempt::finished(
                    ExecutedCall::terminal(&name, InvocationOutcome::Denied, reason)
                        .with_mcp_identity(&prepared.origin, &prepared.args, false),
                );
            }

            (effective_policy, latest_evaluated)
        };
    let approved = ApprovedAccessSet::for_call(&retry.call.id, &name, &evaluated.ask_matches);
    let session_home = ctx.extensions.discovery_roots().home;
    let allow_canonicalize = !super::compact::uses_remote_agents_paths(ctx);
    let started = started_display_for_with_home_and_mode(
        &prepared.origin,
        &ctx.cwd,
        session_home.as_deref(),
        allow_canonicalize,
        &name,
        &prepared.args,
    );
    let started_summary = if let Some(ToolDisplayData::Mcp(mcp)) = &started {
        mcp_header_summary(&mcp.server, &mcp.tool, MCP_STATUS_RUNNING)
    } else if let Some(ToolDisplayData::Skill(skill)) = &started {
        skill_header_summary(&skill.name, tools::SKILL_STATUS_LOADING)
    } else {
        prepared.summary
    };
    // Some safe built-ins (read_file, grep, list_dir) also have a static
    // grant. Count an automatic dispatch regardless of which grant won.
    // Preflight alone is insufficient: the call might be cancelled or rechecked.
    let automatic_owner = (ctx.permission.supports_auto_recovery()
        && ctx.permission.auto_approve()
        && matches!(
            approval_origin,
            ApprovalOrigin::AutoFastPath | ApprovalOrigin::ExplicitOrStatic
        ))
    .then(|| execution_owner_for_ctx(ctx));
    let emit_start = {
        let ctx = ctx.clone();
        let cancel = cancel.clone();
        let call_id = call_id.clone();
        let name = name.clone();
        move || {
            let _ = ctx.events.send(SessionEvent::ToolPhaseChanged {
                call_id: call_id.clone(),
                phase: InvocationPhase::Running,
            });
            if let Err(SessionSendError::Budget(_)) = ctx.events.send(SessionEvent::ToolStarted {
                call_id: call_id.clone(),
                name: name.clone(),
                summary: started_summary.clone(),
                display: started.clone(),
            }) {
                fail_content_budget(&ctx, &cancel);
                false
            } else {
                if let Some(owner) = &automatic_owner {
                    ctx.pending_approval_guidance.record_auto_fast_path(owner);
                }
                true
            }
        }
    };
    let shell_dispatch_check = if let Some(inputs) = shell_inputs {
        let ctx = ctx.clone();
        let cancel = cancel.clone();
        let batch = batch_rejection.clone();
        Some(Arc::new(move || {
            use tools::ShellDispatchCheck;
            if cancel.is_cancelled() {
                return ShellDispatchCheck::Cancelled;
            }
            if batch.is_rejected_for(call_seq)
                || batch.is_paused_for(call_seq)
                || !inputs.still_current(&ctx)
            {
                return ShellDispatchCheck::Recheck;
            }
            if emit_start() {
                ShellDispatchCheck::Proceed
            } else {
                ShellDispatchCheck::Cancelled
            }
        })
            as Arc<dyn Fn() -> tools::ShellDispatchCheck + Send + Sync>)
    } else {
        if !emit_start() {
            return ExecutionAttempt::finished(cancelled_execution(
                &name,
                &prepared.origin,
                &prepared.args,
            ));
        }
        None
    };
    let (out_tx, mut out_rx) = mpsc::channel::<ToolOutputDelta>(TOOL_OUTPUT_CHANNEL_CAPACITY);
    let events = ctx.events.clone();
    let pump_ctx = ctx.clone();
    let pump_cancel = cancel.clone();
    let pump_call_id = call_id.clone();
    let pump_name = name.clone();
    let pump_handle = tokio::spawn(async move {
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
        name.as_str(),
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
    let mut tool_ctx = guarded_context(
        ctx,
        &effective_policy,
        cancel,
        Some(out_tx),
        ReadGuardPhase::Execute(approved),
        standalone,
        &retry.reads,
    )
    .with_call_id(call_id.clone())
    .with_output_pump_slot(Some(pump_slot.clone()))
    .with_tool_snapshot(tools.clone())
    .with_change_call(tools::FileChangeCall {
        executor_session_id: ctx.executor_session_id.clone(),
        turn_id: change_turn_id,
        call_id: call_id.clone(),
    });
    tool_ctx.turn_id = tool_ctx.turn_id.or(current_turn_id);
    tool_ctx.approved_shell_state = shell_state;
    tool_ctx.approved_shell_environment = shell_environment;
    tool_ctx.shell_dispatch_check = shell_dispatch_check;
    tool_ctx.write_guard = tool_ctx.write_guard.map(|mut guard| {
        if let Some(target) = prepared.approved_target {
            guard = guard.with_approved_target(target);
        }
        if let Some(remote) = prepared.approved_remote_target {
            guard = guard.with_approved_remote_identity(remote);
        }
        if let Some(digest) = prepared.preview_digest {
            guard = guard.with_preview_digest(digest);
        }
        if prepared.create_only {
            guard = guard.with_create_only();
        }
        guard
    });
    let tool_ctx = if ctx.events.is_reliable() && name == "bash" {
        // The command backend retains two stream callbacks until its actual
        // readers finish, including after a command enters the background.
        // Each physical reader can own one blocked raw block, decoded text,
        // and its retry future; account for both readers before allocation.
        let output_bytes = ReliableToolOutput::reservation_bytes(&call_id, &name);
        let output_hold = match ctx
            .events
            .budget()
            .map(|budget| budget.try_reserve(0, output_bytes))
            .transpose()
        {
            Ok(hold) => hold,
            Err(_) => {
                fail_content_budget(ctx, cancel);
                return ExecutionAttempt::finished(cancelled_execution(
                    &name,
                    &prepared.origin,
                    &prepared.args,
                ));
            }
        };
        let output = ReliableToolOutput {
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: RELIABLE_OUTPUT_STALL_TIMEOUT,
            events: ctx.events.clone(),
            cancel: cancel.clone(),
            call_id: call_id.clone(),
            name: name.clone(),
            _hold: output_hold,
            // Only charge permanent failure to this turn if the readers
            // cannot follow a task into the background.
            stop_on_unfit: matches!(prepared.origin, ToolOrigin::Builtin)
                && tools::implementations::bash::BashArgs::parse_for_role(
                    &prepared.args,
                    ctx.bridge.can_background_bash(),
                )
                .is_ok_and(|args| args.guaranteed_foreground(ctx.bridge.can_background_bash())),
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
                fail_content_budget(ctx, cancel);
                return ExecutionAttempt::finished(cancelled_execution(
                    &name,
                    &prepared.origin,
                    &prepared.args,
                ));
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
    let tool_ctx = if effective_read_only_bash {
        tool_ctx.with_read_only_bash(true)
    } else {
        tool_ctx
    };
    // A backend can confirm a mutation without confirming the resulting
    // content. In that case neither the old proof nor first-edit status is safe.
    let mutation_key = if matches!(prepared.origin, ToolOrigin::Builtin) && is_edit_tool(&name) {
        prepared.accesses.iter().find_map(|access| match access {
            ToolAccess::Edit(path) => tool_ctx.file_read_key(path),
            _ => None,
        })
    } else {
        None
    };
    let mut result = match prepared.invocation {
        PreparedInvocation::ToolArgs(args)
            if name == "ask_user" && matches!(prepared.origin, ToolOrigin::Builtin) =>
        {
            match ctx
                .chat
                .during_tool_wait(
                    &call_id,
                    ctx.events.is_reliable(),
                    chat::ToolWait::Answer,
                    tools.call(tool_ctx, &name, args),
                )
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    return ExecutionAttempt::finished(ExecutedCall::terminal(
                        &name,
                        InvocationOutcome::Failed,
                        error.to_string(),
                    ))
                }
            }
        }
        PreparedInvocation::ToolArgs(args) => tools.call(tool_ctx, &name, args).await,
        PreparedInvocation::Skill(skill) => {
            let result = LoadSkillTool::run_prepared(&tool_ctx, skill).await;
            drop(tool_ctx);
            result
        }
    };
    if rechecks_shell_dispatch
        && matches!(&result.control, Some(tools::ToolControl::ShellStateChanged))
    {
        return recheck_approval(retry);
    }
    drop(lock_guard);
    if prepared.bridged_via_tool_call
        && !result.ok
        && result.prompt_text.starts_with("invalid arguments")
    {
        result.prompt_text = tools::describe_bridged_argument_error(&name, &result.prompt_text);
    }
    let took_background_pump = match pump.take() {
        Some(handle) => {
            let _ = handle.await;
            false
        }
        None => true,
    };
    if (name == "bash" && took_background_pump)
        || pump_task_id(&name, &result, &ctx.bridge.tasks).is_some()
    {
        ctx.rewind
            .mark_taint(chat::rewind::CheckpointTaint::BackgroundTask);
    }
    let mut executed = ExecutedCall::from_result(&name, result, &prepared.origin, &prepared.args);
    if executed.ok && executed.evidence.is_none() {
        executed.unverified_mutation = mutation_key;
    }
    if executed.ok && !matches!(executed.control, Some(tools::ToolControl::Rejected { .. })) {
        if matches!(name.as_str(), "write_file" | "edit_file") {
            mark_self_edit_dirty(ctx, &prepared.accesses);
        }
        if ctx.agents_md_enabled {
            let is_logical = super::compact::uses_remote_agents_paths(ctx);
            executed.discovery_targets =
                discovery_targets(ctx, &name, &prepared.accesses, is_logical);
        }
    }
    ExecutionAttempt::finished(executed)
}

fn mark_self_edit_dirty(ctx: &TurnCtx, accesses: &[ToolAccess]) {
    for access in accesses {
        let ToolAccess::Edit(path) = access else {
            continue;
        };
        if super::reload::path_in_startup_agents_scope(ctx, path) {
            ctx.agents_md_dirty_epoch
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            ctx.agents_md_dirty
                .store(true, std::sync::atomic::Ordering::Release);
        }
        if super::reload::path_in_skills_scope(ctx, path) {
            ctx.extensions.mark_skills_dirty();
        }
    }
}

struct InFlightLogicalDirsGuard<'a> {
    bridge: &'a ToolBridge,
    remaining: Vec<std::path::PathBuf>,
}

impl<'a> InFlightLogicalDirsGuard<'a> {
    fn new(bridge: &'a ToolBridge, dirs: Vec<std::path::PathBuf>) -> Self {
        Self {
            bridge,
            remaining: dirs,
        }
    }

    fn take(&mut self, dir: &std::path::Path) {
        self.remaining.retain(|d| d != dir);
    }
}

impl Drop for InFlightLogicalDirsGuard<'_> {
    fn drop(&mut self) {
        if !self.remaining.is_empty() {
            self.bridge.release_in_flight_logical_dirs(&self.remaining);
        }
    }
}

async fn resolve_logical_grep_start_dir(
    discovery: &Arc<dyn tools::FileBackend>,
    workspace: &protocol::WorkspaceIdentity,
    target: &std::path::Path,
    cancel: &CancellationToken,
) -> Option<std::path::PathBuf> {
    if cancel.is_cancelled() {
        return None;
    }
    let norm = protocol::workspace::normalize_lexically(target);
    let inside = workspace
        .roots()
        .iter()
        .any(|root| norm.starts_with(protocol::workspace::normalize_lexically(root)));
    if !inside {
        return None;
    }
    let parent_or_norm = || {
        norm.parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| norm.clone())
    };
    let op = BackendOperationContext {
        owner: crate::discovery_backend::startup_owner(),
        cancel: cancel.clone(),
        phase: ReadGuardPhase::Preview,
    };
    let identity = match tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            discovery.resolve(&norm, FileIntent::Read, &op),
        ) => res,
    } {
        Ok(Ok(identity)) => identity,
        Ok(Err(err))
            if matches!(
                err.kind(),
                tools::BackendErrorKind::NotFound | tools::BackendErrorKind::Denied
            ) =>
        {
            return Some(parent_or_norm());
        }
        Ok(Err(_)) | Err(_) => return None,
    };
    if identity.authority != discovery.authority() || identity.logical_path != norm {
        return Some(parent_or_norm());
    }
    match tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            discovery.list_dir(&identity, &op),
        ) => res,
    } {
        Ok(Ok(_)) => Some(norm),
        Ok(Err(err)) if err.kind() == tools::BackendErrorKind::Cancelled => None,
        Ok(Err(_)) => Some(parent_or_norm()),
        Err(_) => None,
    }
}

async fn probe_logical_dirs(
    ctx: &TurnCtx,
    discovery: &Arc<dyn tools::FileBackend>,
    workspace: &protocol::WorkspaceIdentity,
    git_root: Option<&std::path::Path>,
    probe_cancel: &CancellationToken,
    dirs: Vec<std::path::PathBuf>,
    discovered: &mut Vec<std::path::PathBuf>,
) {
    let mut guard = InFlightLogicalDirsGuard::new(&ctx.bridge, dirs.clone());
    for dir in dirs {
        if probe_cancel.is_cancelled() {
            break;
        }
        let probe = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            crate::discovery_backend::probe_allowed_agent_file(
                Arc::clone(discovery),
                Some(workspace),
                git_root,
                &dir,
                probe_cancel,
            ),
        )
        .await
        .unwrap_or(crate::discovery_backend::RemoteAgentProbe::TransientErr);
        match probe {
            crate::discovery_backend::RemoteAgentProbe::Present(path) => {
                guard.take(&dir);
                if let Some(key) = ctx.bridge.commit_checked_logical_dir(&dir, Some(path)) {
                    discovered.push(key);
                }
            }
            crate::discovery_backend::RemoteAgentProbe::Missing
            | crate::discovery_backend::RemoteAgentProbe::DisallowedOrRedirected => {
                guard.take(&dir);
                let _ = ctx.bridge.commit_checked_logical_dir(&dir, None);
            }
            crate::discovery_backend::RemoteAgentProbe::TransientErr => {
                // Leave in `guard.remaining` so Drop releases `in_flight_dirs`
                // WITHOUT marking `dir` in `checked_dirs`.
            }
        }
    }
}

#[cfg(test)]
async fn persist_slots(
    slots: Vec<Slot>,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    force_cancel: bool,
    rejected: bool,
) -> ToolBatch {
    persist_slots_with_stats(slots, ctx, cancel, force_cancel, rejected)
        .await
        .batch
}

async fn persist_slots_with_stats(
    mut slots: Vec<Slot>,
    ctx: &TurnCtx,
    cancel: &CancellationToken,
    force_cancel: bool,
    rejected: bool,
) -> ToolBatchExecution {
    let mut local_targets = Vec::new();
    let mut logical_targets = Vec::new();
    for slot in &mut slots {
        if let Some(handle) = slot.handle.take() {
            let _ = handle.await;
        }
        if let Some(outcome) = &mut slot.outcome {
            if ctx.agents_md_enabled
                && outcome.ok
                && !matches!(outcome.control, Some(tools::ToolControl::Rejected { .. }))
            {
                for target in &outcome.discovery_targets {
                    match target {
                        DiscoveryTarget::Local(path) => local_targets.push(path.clone()),
                        other => logical_targets.push(other.clone()),
                    }
                }
            }
        }
    }
    let mut discovered = Vec::new();
    for target in &local_targets {
        discovered.extend(ctx.bridge.discover_agents_md(target));
    }
    if ctx.agents_md_enabled
        && !logical_targets.is_empty()
        && !force_cancel
        && !cancel.is_cancelled()
    {
        if let (Some(discovery), Some(workspace)) = (&ctx.discovery_files, &ctx.workspace) {
            let lifetime = ctx.extensions.lifetime_token();
            let probe_cancel = cancel.child_token();
            let git_root = ctx
                .bridge
                .agents_md_git_root()
                .or_else(|| ctx.extensions.discovery_roots().git_root);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = lifetime.cancelled() => {}
                _ = async {
                    let mut start_dirs = Vec::new();
                    for target in &logical_targets {
                        let dir = match target {
                            DiscoveryTarget::LogicalDir(path) => {
                                protocol::workspace::normalize_lexically(path)
                            }
                            DiscoveryTarget::LogicalParent(path) => {
                                let norm = protocol::workspace::normalize_lexically(path);
                                norm.parent()
                                    .map(std::path::Path::to_path_buf)
                                    .unwrap_or(norm)
                            }
                            DiscoveryTarget::LogicalGrep(path) => {
                                let Some(dir) = resolve_logical_grep_start_dir(
                                    discovery,
                                    workspace,
                                    path,
                                    &probe_cancel,
                                )
                                .await
                                else {
                                    continue;
                                };
                                dir
                            }
                            DiscoveryTarget::Local(_) => continue,
                        };
                        if !start_dirs.contains(&dir) {
                            start_dirs.push(dir);
                        }
                    }

                    let mut initial_reserved = Vec::new();
                    for dir in &start_dirs {
                        for pending in ctx
                            .bridge
                            .pending_unchecked_logical_dirs(dir, workspace.roots())
                        {
                            if !initial_reserved.contains(&pending) {
                                initial_reserved.push(pending);
                            }
                        }
                    }
                    let attempted: std::collections::HashSet<std::path::PathBuf> =
                        initial_reserved.iter().cloned().collect();
                    if !initial_reserved.is_empty() {
                        probe_logical_dirs(
                            ctx,
                            discovery,
                            workspace,
                            git_root.as_deref(),
                            &probe_cancel,
                            initial_reserved,
                            &mut discovered,
                        )
                        .await;
                    }
                    // Re-check once for dirs that were in-flight in a concurrent branch and released
                    // via transient error without entering `checked_dirs`, skipping dirs this batch
                    // already attempted.
                    let mut followup_reserved = Vec::new();
                    let mut skipped_attempted = Vec::new();
                    for dir in &start_dirs {
                        for pending in ctx
                            .bridge
                            .pending_unchecked_logical_dirs(dir, workspace.roots())
                        {
                            if attempted.contains(&pending) {
                                if !skipped_attempted.contains(&pending) {
                                    skipped_attempted.push(pending);
                                }
                            } else if !followup_reserved.contains(&pending) {
                                followup_reserved.push(pending);
                            }
                        }
                    }
                    if !skipped_attempted.is_empty() {
                        ctx.bridge
                            .release_in_flight_logical_dirs(&skipped_attempted);
                    }
                    if !followup_reserved.is_empty() {
                        probe_logical_dirs(
                            ctx,
                            discovery,
                            workspace,
                            git_root.as_deref(),
                            &probe_cancel,
                            followup_reserved,
                            &mut discovered,
                        )
                        .await;
                    }
                } => {}
            }
        }
    }
    // A read that precedes a confirmed mutation in this response describes
    // text the model had not yet seen at the time of that mutation. Exclude
    // it at the durable boundary, too, so replay cannot upgrade a first edit.
    let mut last_mutation = HashMap::new();
    for (index, slot) in slots.iter().enumerate() {
        if let Some(proof) = slot
            .outcome
            .as_ref()
            .filter(|outcome| slot.selected_call_matches && outcome.ok)
            .and_then(|outcome| outcome.evidence.as_ref())
            .filter(|proof| !matches!(proof, FileReadEvidence::Read { .. }))
        {
            last_mutation.insert(proof.key().clone(), index);
        } else if let Some(key) = slot
            .outcome
            .as_ref()
            .filter(|_| slot.selected_call_matches)
            .and_then(|r| r.unverified_mutation.as_ref())
        {
            last_mutation.insert(key.clone(), index);
        }
    }
    let mut stalls = Vec::new();
    let mut task_observations = Vec::new();
    // Older unbound batches still have a unique execution and a selected slot.
    let execution_batch = uuid::Uuid::now_v7().to_string();
    let stop = |outcome, task_observations| ToolBatchExecution {
        task_observations,
        ..ToolBatchExecution::stop(outcome)
    };
    for (index, slot) in slots.iter_mut().enumerate() {
        let mut observations = slot
            .outcome
            .as_mut()
            .map(|r| std::mem::take(&mut r.task_observations))
            .unwrap_or_default();
        if !slot.selected_call_matches {
            observations.clear();
        }
        let executed = slot.outcome.as_ref();
        let evidence = executed.and_then(|outcome| outcome.evidence.as_ref());
        let superseded = matches!(evidence, Some(FileReadEvidence::Read { key, .. })
            if last_mutation.get(key).is_some_and(|last| *last > index));
        let content = executed
            .map(|outcome| outcome.content.as_str())
            .unwrap_or("cancelled");
        for o in &mut observations {
            o.tool_call_id = Some(slot.id.clone());
            o.display_id = Some(slot.display_id.clone());
            o.bridged = slot.bridged;
            if let Some(binding) = &slot.binding {
                o.batch_id = Some(binding.batch_id.clone());
                o.raw_index = Some(binding.raw_index);
                o.assistant_offset = Some(binding.assistant_offset);
            }
            if let Some(proof) = &o.visible_proof {
                let end = proof.offset.saturating_add(proof.line.len());
                if content.get(proof.offset..end) != Some(proof.line.as_str()) {
                    o.visible_proof = None;
                }
            }
        }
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
        let publication = ctx.bridge.file_read_initialization().lock().await;
        let executed_tool = if slot.name == "tool_call" && !slot.bridged {
            Some(tools::ExecutedToolMetadata {
                version: tools::EXECUTED_TOOL_METADATA_VERSION,
                name: "tool_call".to_string(),
                origin: tools::ExecutedToolOrigin::Builtin,
                bridged: false,
            })
        } else {
            slot.origin.as_ref().and_then(|origin| {
                (slot.bridged || ok || display.is_some()).then(|| tools::ExecutedToolMetadata {
                    version: tools::EXECUTED_TOOL_METADATA_VERSION,
                    name: slot.name.clone(),
                    origin: tools::ExecutedToolOrigin::from(origin),
                    bridged: slot.bridged,
                })
            })
        };
        // Persist only the opaque result identity. No stall authority is replayable.
        let execution_key = executed
            .filter(|r| slot.selected_call_matches && !r.stalls.is_empty())
            .map(|_| {
                let (batch, offset, raw) = slot
                    .binding
                    .as_ref()
                    .map(|b| (&b.batch_id, b.assistant_offset, b.raw_index))
                    .unwrap_or((&execution_batch, 0, index));
                serde_json::json!([batch, offset, raw, uuid::Uuid::now_v7().to_string()])
            });
        let (_delivery_guard, proofs) = if observations.is_empty() {
            (None, Vec::new())
        } else {
            let guard = ctx.chat.lock_task_delivery().await;
            // A cancelled notice writer can lose its reply after the chat actor
            // committed the row. Reconcile it before stamping another delivery.
            let uncertain = ctx
                .tasks_coordinator
                .lock()
                .unwrap()
                .uncertain_notices(&observations);
            let mut unresolved = std::collections::HashSet::new();
            for (delivery_id, ids) in uncertain {
                match ctx
                    .chat
                    .lookup_background_task_notice(&delivery_id, &ids)
                    .await
                {
                    Ok(Some(seq)) => ctx.tasks_coordinator.lock().unwrap().reconcile_retry(
                        &delivery_id,
                        &ids,
                        seq,
                        &ctx.bridge.tasks,
                    ),
                    Ok(None) => {}
                    Err(_) => unresolved.extend(ids),
                }
            }
            let prompt_index = ctx
                .change_turn
                .lock()
                .ok()
                .and_then(|t| t.parse::<u64>().ok());
            let mut proofs = ctx.tasks_coordinator.lock().unwrap().tool_deliveries(
                &ctx.bridge.tasks,
                &observations,
                prompt_index,
                &execution_batch,
                index,
            );
            proofs.retain(|receipt| !unresolved.contains(&receipt.task_id));
            (Some(guard), proofs)
        };
        let visible = match persist_with_output_capacity(&ctx.events, cancel, || {
            push_tool_result(
                ctx,
                &slot.id,
                content.to_string(),
                images.clone(),
                display,
                executed_tool.as_ref(),
                execution_key.as_ref(),
                &observations,
                &proofs,
                evidence,
                ToolResultStatus {
                    ok,
                    outcome,
                    exclude_file_proof: !slot.selected_call_matches || superseded,
                },
                control.clone(),
                slot.binding.clone(),
            )
        })
        .await
        {
            Ok(visible) => visible,
            Err(error) => {
                if force_cancel || cancel.is_cancelled() {
                    let message = format!("failed to persist cancellation: {error}");
                    let _ = ctx.events.send(SessionEvent::Error {
                        message: message.clone(),
                    });
                    return stop(TurnOutcome::Error { message }, task_observations);
                }
                return stop(persistence_outcome(&ctx.events, error), task_observations);
            }
        };
        if visible && !slot.bridged && slot.name == "tool_search" {
            if let Some(result) = executed.filter(|result| result.ok) {
                ctx.bridge
                    .reviewed_declarations()
                    .record_search_output(&result.content);
            }
        }
        if let Some(proof) = executed
            .and_then(|outcome| outcome.evidence.as_ref())
            // Reads count only when the submitted request contains
            // this exact row. Confirmed mutations already have known content.
            .filter(|proof| {
                visible
                    && slot.selected_call_matches
                    && !matches!(proof, FileReadEvidence::Read { .. })
            })
        {
            ctx.bridge.file_reads().apply(proof);
        } else if visible && slot.selected_call_matches {
            if let Some(key) = executed.and_then(|r| r.unverified_mutation.as_ref()) {
                ctx.bridge.file_reads().invalidate(key);
            }
        }
        drop(publication);
        if !visible {
            // Excluded turns retain display history, but cannot prove delivery
            // to the model. Preserve the actual wait and termination facts.
            for observation in &mut observations {
                observation.visible_proof = None;
            }
            task_observations.extend(observations);
            continue;
        }
        if let (Some(key), Some(meta), Some(result)) = (execution_key, executed_tool, executed) {
            for (e, proof) in &result.stalls {
                stalls.push(super::tasks::StallCandidate::builtin(
                    e.clone(),
                    proof.clone(),
                    &meta,
                    &slot.id,
                    key.clone(),
                ));
            }
        }
        if !proofs.is_empty() {
            let mut coordinator = ctx.tasks_coordinator.lock().unwrap();
            for receipt in proofs {
                coordinator.record_delivery(receipt, &ctx.bridge.tasks);
            }
            drop(coordinator);
            super::tasks::mirror_deliveries(&ctx.bridge.tasks);
        }
        task_observations.extend(observations);
    }
    if let Err(error) = persist_with_output_capacity(&ctx.events, cancel, || {
        persist_agents_md_reminder(ctx, &discovered)
    })
    .await
    {
        return stop(persistence_outcome(&ctx.events, error), task_observations);
    }
    if ctx.events.budget_failed() {
        return stop(
            TurnOutcome::Error {
                message: "content budget exceeded".into(),
            },
            task_observations,
        );
    }
    // Recheck after asynchronous persistence: a real cancellation may arrive
    // while a denied or skipped result is being committed.
    if force_cancel || cancel.is_cancelled() {
        return stop(TurnOutcome::Cancelled, task_observations);
    }
    if let Some(failure) = slots
        .iter()
        .filter_map(|s| s.outcome.as_ref())
        .find(|outcome| outcome.approval_persistence_failed)
    {
        return stop(
            TurnOutcome::Error {
                message: failure.content.clone(),
            },
            task_observations,
        );
    }
    if rejected {
        return stop(TurnOutcome::PermissionDenied, task_observations);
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
                    return stop(
                        TurnOutcome::Error {
                            message: "failed to persist the question".into(),
                        },
                        task_observations,
                    );
                }
                let _ = ctx.events.send(SessionEvent::TextDelta {
                    text: message.clone(),
                });
                return stop(
                    TurnOutcome::WaitingUser {
                        question_id,
                        message,
                    },
                    task_observations,
                );
            }
            tools::ToolControl::Rejected { code, message } => {
                return stop(
                    TurnOutcome::RejectedInteraction { code, message },
                    task_observations,
                );
            }
            tools::ToolControl::ShellStateChanged => {
                return stop(
                    TurnOutcome::Error {
                        message: "unhandled shell execution recheck".into(),
                    },
                    task_observations,
                );
            }
        }
    }
    let any_succeeded = slots
        .iter()
        .any(|slot| slot.outcome.as_ref().is_some_and(|outcome| outcome.ok));
    let reliable = ctx.events.is_reliable();
    let succeeded_call_ids: std::collections::HashSet<String> = slots
        .iter()
        .filter(|slot| slot.outcome.as_ref().is_some_and(|outcome| outcome.ok))
        .map(|slot| {
            if reliable {
                slot.display_id.clone()
            } else {
                slot.id.clone()
            }
        })
        .collect();
    ToolBatchExecution::continue_with_succeeded(
        stalls,
        task_observations,
        any_succeeded,
        succeeded_call_ids,
    )
}

fn slot_pauses(slot: &Slot) -> bool {
    slot.outcome.as_ref().is_some_and(|outcome| {
        matches!(
            outcome.control,
            Some(tools::ToolControl::WaitingUser { .. } | tools::ToolControl::Rejected { .. })
        )
    })
}

pub(crate) fn logical_operation(ctx: &TurnCtx, standalone: bool) -> bool {
    let files = ctx.bridge.files();
    let source = files.as_ref().and_then(|files| {
        standalone
            .then(|| files.standalone_source_reader())
            .flatten()
    });
    FileReadPathMode::for_operation(
        ctx.workspace.as_ref(),
        source.as_deref().or(files.as_deref()),
    ) == FileReadPathMode::Logical
}

pub(crate) fn operation_policy(ctx: &TurnCtx, standalone: bool) -> SessionPolicy {
    let logical = logical_operation(ctx, standalone);
    let select_mode = |mut policy: SessionPolicy| {
        policy.policy = policy.policy.with_workspace_path_mode(logical);
        policy
    };
    let policy = select_mode(ctx.policy.clone());
    if let Some(root) = &ctx.live_root_policy {
        let live = root.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        policy.tighten_with(&select_mode(live.clone()))
    } else {
        policy
    }
}

pub(crate) fn guarded_context(
    ctx: &TurnCtx,
    effective_policy: &tools::SessionPolicy,
    cancel: &CancellationToken,
    output: Option<tokio::sync::mpsc::Sender<ToolOutputDelta>>,
    phase: ReadGuardPhase,
    standalone_read: bool,
    reads: &BatchFileReads,
) -> ToolContext {
    let mut context = ToolContext::new(ctx.cwd.clone(), cancel.clone())
        .with_file_reads(reads.mode, reads.state.clone())
        .with_output(output)
        .with_read_phase(phase)
        .with_execution(execution_owner_for_ctx(ctx))
        .with_sandbox(SandboxRequirement::from_enforcement(
            effective_policy.bash_enforcement,
        ))
        .with_guards(
            Some(ReadPathGuard::from_policy(
                effective_policy,
                ctx.cwd.clone(),
            )),
            Some(WritePathGuard::from_policy(
                effective_policy,
                ctx.cwd.clone(),
            )),
        );
    if let Some((branch, request, view)) = &reads.sample {
        if ctx.tasks_coordinator.lock().unwrap().stall_branch() == *branch {
            context.sampling_request_id = Some(request.clone());
            context.stall_view = Arc::clone(view);
        }
    }
    if let (Some(key), Some(correlation)) = (&ctx.turn_key, &ctx.event_correlation) {
        context.turn_id = Some(key.prompt_id.clone());
        context.task_origin = Some(tools::TaskOriginRef {
            origin_session_id: ctx.executor_session_id.clone(),
            origin_agent_path: correlation.agent_path.clone(),
            started_turn_id: key.prompt_id.clone(),
            generation: key.generation,
        });
    }
    if let Some(workspace) = &ctx.workspace {
        context = context.with_workspace(workspace.clone());
    }
    if let Some(home) = ctx.extensions.discovery_roots().home {
        context = context.with_home_dir(Some(home));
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
            let (_startup_set, paths) =
                super::compact::collect_validated_agents_md_paths(ctx, &items, false).await;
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
    is_logical: bool,
) -> Vec<DiscoveryTarget> {
    let mut paths = Vec::new();
    let to_logical = |raw: &std::path::Path| {
        if raw.is_absolute() {
            protocol::workspace::normalize_lexically(raw)
        } else {
            protocol::workspace::normalize_lexically(&ctx.cwd.join(raw))
        }
    };
    let push_path = |out: &mut Vec<DiscoveryTarget>, path: std::path::PathBuf| {
        if is_logical {
            let logical = to_logical(&path);
            let target = match name {
                "list_dir" | "bash" => DiscoveryTarget::LogicalDir(logical),
                "grep" => DiscoveryTarget::LogicalGrep(logical),
                _ => DiscoveryTarget::LogicalParent(logical),
            };
            out.push(target);
        } else {
            out.push(DiscoveryTarget::Local(path));
        }
    };
    for access in accesses {
        match access {
            ToolAccess::Read(Some(path)) | ToolAccess::Edit(path) => {
                push_path(&mut paths, path.clone())
            }
            ToolAccess::Read(None) => {
                if is_logical {
                    paths.push(DiscoveryTarget::LogicalDir(to_logical(&ctx.cwd)));
                } else {
                    paths.push(DiscoveryTarget::Local(ctx.cwd.clone()));
                }
            }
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
        push_path(&mut paths, shell_cwd);
    }
    paths
}

struct ToolResultStatus {
    exclude_file_proof: bool,
    ok: bool,
    outcome: InvocationOutcome,
}

async fn persist_with_output_capacity<T, F, Fut>(
    events: &super::events::SessionEventSender,
    cancel: &CancellationToken,
    mut op: F,
) -> chat::ChatResult<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = chat::ChatResult<T>>,
{
    let Some(admission) = events.processing_admission() else {
        return op().await;
    };
    let wait_deadline = tokio::time::Instant::now() + RELIABLE_OUTPUT_STALL_TIMEOUT;
    loop {
        let notified = admission.output_capacity().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        match op().await {
            Err(chat::ChatError::ContentBudgetExceeded)
                if !cancel.is_cancelled()
                    && admission.has_pending_claims()
                    && tokio::time::Instant::now() < wait_deadline =>
            {
                let until = (tokio::time::Instant::now() + std::time::Duration::from_millis(5))
                    .min(wait_deadline);
                tokio::select! {
                    _ = cancel.cancelled() => return Err(chat::ChatError::ContentBudgetExceeded),
                    _ = &mut notified => {},
                    _ = tokio::time::sleep_until(until) => {},
                }
            }
            result => return result,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn push_tool_result(
    ctx: &TurnCtx,
    tool_call_id: &str,
    content: String,
    images: Vec<ImageRef>,
    display: Option<&ToolDisplayData>,
    executed_tool: Option<&tools::ExecutedToolMetadata>,
    execution_key: Option<&serde_json::Value>,
    observations: &[tools::TaskObservation],
    proofs: &[super::tasks::TerminalDelivery],
    evidence: Option<&FileReadEvidence>,
    status: ToolResultStatus,
    control: Option<WaitingUserControl>,
    binding: Option<chat::ToolResultBinding>,
) -> chat::ChatResult<bool> {
    let ToolResultStatus {
        ok,
        outcome,
        exclude_file_proof,
    } = status;
    debug_assert_eq!(ok, outcome == InvocationOutcome::Succeeded);
    let mut display = display.map(serde_json::to_value).transpose()?;
    if let Some(key) = execution_key {
        display.get_or_insert_with(|| serde_json::json!({}))["execution_key"] = key.clone();
    }
    if let Some(meta) = executed_tool {
        display.get_or_insert_with(|| serde_json::json!({}))[tools::EXECUTED_TOOL_METADATA_KEY] =
            serde_json::to_value(meta)?;
    }
    if !observations.is_empty()
        || executed_tool
            .is_some_and(|meta| matches!(meta.name.as_str(), "kill_task" | "get_task_output"))
    {
        display.get_or_insert_with(|| serde_json::json!({}))["task_delivery"] =
            serde_json::to_value(proofs)?;
        display.get_or_insert_with(|| serde_json::json!({}))["task_observations"] =
            serde_json::to_value(observations)?;
    }
    if exclude_file_proof {
        // Discarded and superseded slots must not invalidate a newer version.
        display.get_or_insert_with(|| serde_json::json!({}))["file_read_excluded"] = true.into();
    }
    let unverified_mutation = ok
        && evidence.is_none()
        && executed_tool.is_some_and(|tool| {
            tool.origin == tools::ExecutedToolOrigin::Builtin && is_edit_tool(&tool.name)
        });
    if exclude_file_proof || unverified_mutation {
        // Explicitly ineligible modern rows must never use legacy argument inference.
        display.get_or_insert_with(|| serde_json::json!({}))["file_read_evidence"] =
            serde_json::Value::Null;
    } else if let (Some(serde_json::Value::Object(object)), Some(proof)) = (&mut display, evidence)
    {
        let mut metadata = serde_json::to_value(proof)?;
        metadata["version"] = 1.into();
        object.insert("file_read_evidence".into(), metadata);
    }
    let item = ToolResultItem {
        ok: Some(ok),
        tool_call_id: tool_call_id.to_string(),
        content,
        images,
        display,
        outcome: Some(outcome),
        control,
    };
    ctx.chat
        .push_tool_result_with_visibility(item, binding, !exclude_file_proof && evidence.is_some())
        .await
}

#[cfg(test)]
pub(super) mod tests {
    fn host_env_lock() -> &'static tokio::sync::RwLock<()> {
        static LOCK: std::sync::OnceLock<tokio::sync::RwLock<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::RwLock::new(()))
    }

    #[tokio::test(start_paused = true)]
    async fn completed_future_keeps_paid_slot_until_box_is_dropped() {
        use std::sync::atomic::Ordering;
        use std::task::Poll;
        use tools::ToolOutputObserver;

        let budget = protocol::ContentBudget::new(100, 4 * 1024 * 1024);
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
            cancel: CancellationToken::new(),
            call_id: "call".into(),
            name: "bash".into(),
            _hold: Some(
                budget
                    .try_reserve(
                        0,
                        super::ReliableToolOutput::reservation_bytes("call", "bash"),
                    )
                    .unwrap(),
            ),
            stop_on_unfit: false,
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: super::RELIABLE_OUTPUT_STALL_TIMEOUT,
        };
        let delta = || tools::ToolOutputDelta {
            text: "part".into(),
            bytes: Some(b"part".to_vec()),
        };
        let mut first = observer.send(delta());
        std::future::poll_fn(|cx| {
            assert!(matches!(first.as_mut().poll(cx), Poll::Ready(true)));
            Poll::Ready(())
        })
        .await;
        assert_eq!(
            observer.wake_slots.load(Ordering::Acquire),
            1,
            "a completed but live Box still owns its prepaid slot"
        );
        let second = observer.send(delta());
        let third = observer.send(delta());
        assert_eq!(observer.wake_slots.load(Ordering::Acquire), 2);
        let timer = observer.send_timer(delta());
        assert_eq!(
            std::mem::size_of_val(third.as_ref().get_ref()),
            std::mem::size_of_val(&timer)
        );
        drop((timer, first));
        assert_eq!(observer.wake_slots.load(Ordering::Acquire), 1);
        drop((second, third));
        assert_eq!(observer.wake_slots.load(Ordering::Acquire), 0);
        drop(receiver.recv().await.unwrap());
        receiver.finish_write_token(receiver.last_write_token().unwrap());
        drop((receiver, sender, observer, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn notified_future_slots_are_bounded_and_released_on_drop() {
        use std::sync::atomic::Ordering;
        use tools::ToolOutputObserver;

        let budget = protocol::ContentBudget::new(100, 4 * 1024 * 1024);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 0,
            }
        })
        .unwrap();
        let weak = Arc::downgrade(&admission);
        let (sender, receiver) = crate::session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let observer = super::ReliableToolOutput {
            events: sender.clone(),
            cancel: CancellationToken::new(),
            call_id: "call".into(),
            name: "bash".into(),
            _hold: Some(
                budget
                    .try_reserve(
                        0,
                        super::ReliableToolOutput::reservation_bytes("retry-call", "bash"),
                    )
                    .unwrap(),
            ),
            stop_on_unfit: false,
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: super::RELIABLE_OUTPUT_STALL_TIMEOUT,
        };
        let delta = || tools::ToolOutputDelta {
            text: "part".into(),
            bytes: Some(b"part".to_vec()),
        };
        let first = observer.send(delta());
        let second = observer.send(delta());
        let third = observer.send(delta());
        let probe = observer.send_notified(delta(), admission.clone());
        assert!(
            super::wake_future_bytes(&probe) <= 4096,
            "both boxes and their allocator allowance must fit the prepaid slot"
        );
        drop(probe);
        let original_timer = observer.send_timer(delta());
        assert_eq!(observer.wake_slots.load(Ordering::Acquire), 2);
        assert_eq!(
            std::mem::size_of_val(third.as_ref().get_ref()),
            std::mem::size_of_val(&original_timer),
            "unprepaid third call uses the original-sized future"
        );
        drop(original_timer);
        assert!(
            std::mem::size_of_val(first.as_ref().get_ref()) + 2 * std::mem::size_of::<usize>()
                <= 4096
        );
        assert!(
            std::mem::size_of_val(second.as_ref().get_ref()) + 2 * std::mem::size_of::<usize>()
                <= 4096
        );
        drop(first);
        assert_eq!(observer.wake_slots.load(Ordering::Acquire), 1);
        let fourth = observer.send(delta());
        assert_eq!(observer.wake_slots.load(Ordering::Acquire), 2);
        drop(admission);
        drop(receiver);
        assert!(
            weak.upgrade().is_some(),
            "waiting future owns the paid admission"
        );
        drop((second, third, fourth));
        assert_eq!(observer.wake_slots.load(Ordering::Acquire), 0);
        assert!(
            weak.upgrade().is_none(),
            "last waiter releases the paid admission"
        );
        drop((sender, observer));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn native_or_unprepared_delivery_uses_the_original_timer_path() {
        use std::sync::atomic::Ordering;
        use tools::ToolOutputObserver;

        let budget = protocol::ContentBudget::new(100, 4 * 1024 * 1024);
        let (sender, receiver) = crate::session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::Reliable(budget.clone()));
        let observer = super::ReliableToolOutput {
            events: sender.clone(),
            cancel: CancellationToken::new(),
            call_id: "call".into(),
            name: "bash".into(),
            _hold: Some(
                budget
                    .try_reserve(
                        0,
                        super::ReliableToolOutput::reservation_bytes("retry-call", "bash"),
                    )
                    .unwrap(),
            ),
            stop_on_unfit: false,
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: super::RELIABLE_OUTPUT_STALL_TIMEOUT,
        };
        let future = observer.send(tools::ToolOutputDelta {
            text: "part".into(),
            bytes: None,
        });
        assert_eq!(observer.wake_slots.load(Ordering::Acquire), 0);
        drop(future);
        drop((receiver, sender, observer));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn written_token_wakes_each_blocked_producer_without_cross_channel_wake() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Wake, Waker};
        use tools::ToolOutputObserver;

        struct Wakes(AtomicUsize);
        impl Wake for Wakes {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let budget = protocol::ContentBudget::new(100, 4 * 1024 * 1024);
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
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: super::RELIABLE_OUTPUT_STALL_TIMEOUT,
            events: sender.clone(),
            cancel: CancellationToken::new(),
            call_id: "call".into(),
            name: "bash".into(),
            _hold: Some(
                budget
                    .try_reserve(
                        0,
                        super::ReliableToolOutput::reservation_bytes("retry-call", "bash"),
                    )
                    .unwrap(),
            ),
            stop_on_unfit: false,
        };
        let delta = || tools::ToolOutputDelta {
            text: "some bytes".into(),
            bytes: Some(b"some bytes".to_vec()),
        };
        assert!(observer.send(delta()).await);
        drop(receiver.recv().await.unwrap());
        let token = receiver.last_write_token().unwrap();

        let (other, mut other_receiver) = crate::session_event_channel();
        let other = other.with_policy(crate::EventDeliveryPolicy::Reliable(budget.clone()));
        assert!(other
            .send(crate::SessionEvent::ToolOutputDelta {
                call_id: "foreign".into(),
                name: "bash".into(),
                text: "out".into()
            })
            .is_ok());
        drop(other_receiver.recv().await.unwrap());
        let foreign = other_receiver.last_write_token().unwrap();
        let held = budget.snapshot();
        let pressure = budget.try_reserve(0, held.max_bytes - held.bytes).unwrap();
        let mut first = observer.send(delta());
        let mut second = observer.send(delta());
        let first_wakes = Arc::new(Wakes(AtomicUsize::new(0)));
        let second_wakes = Arc::new(Wakes(AtomicUsize::new(0)));
        let first_waker = Waker::from(first_wakes.clone());
        let second_waker = Waker::from(second_wakes.clone());
        assert!(first
            .as_mut()
            .poll(&mut Context::from_waker(&first_waker))
            .is_pending());
        assert!(second
            .as_mut()
            .poll(&mut Context::from_waker(&second_waker))
            .is_pending());
        other_receiver.finish_write_token(foreign);
        receiver.finish_write_token(foreign);
        assert_eq!(first_wakes.0.load(Ordering::SeqCst), 0);
        assert_eq!(second_wakes.0.load(Ordering::SeqCst), 0);
        receiver.finish_write_token(token);
        assert!(first_wakes.0.load(Ordering::SeqCst) > 0);
        assert!(second_wakes.0.load(Ordering::SeqCst) > 0);
        drop((first, second));
        drop((
            pressure,
            receiver,
            sender,
            observer,
            admission,
            other,
            other_receiver,
        ));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn exact_receipt_broadcasts_to_all_local_waiters_only_once() {
        use std::future::Future;
        use std::task::Poll;

        let budget = protocol::ContentBudget::new(100, 32768);
        let estimate = |_: &crate::SessionEvent, _: usize| crate::EventProcessingEstimate {
            workspace_items: 0,
            workspace_bytes: 256,
            retained_growth: 0,
        };
        let admission = crate::EventProcessingAdmission::new(budget.clone(), estimate).unwrap();
        let (sender, mut receiver) = crate::session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget,
            admission.clone(),
        ));
        let (foreign_sender, mut foreign_receiver) = crate::session_event_channel();
        let foreign_budget = protocol::ContentBudget::new(100, 32768);
        let foreign_admission =
            crate::EventProcessingAdmission::new(foreign_budget.clone(), estimate).unwrap();
        let foreign_sender = foreign_sender.with_policy(
            crate::EventDeliveryPolicy::ReliablePrepared(foreign_budget, foreign_admission),
        );
        let event = || crate::SessionEvent::ToolOutputDelta {
            call_id: "call".into(),
            name: "bash".into(),
            text: "output".into(),
        };
        assert!(sender.send(event()).is_ok());
        assert!(foreign_sender.send(event()).is_ok());
        drop(receiver.recv().await.unwrap());
        let token = receiver.last_write_token().unwrap();
        drop(foreign_receiver.recv().await.unwrap());
        let foreign = foreign_receiver.last_write_token().unwrap();

        let first = admission.output_capacity().notified();
        let second = admission.output_capacity().notified();
        tokio::pin!(first, second);
        first.as_mut().enable();
        second.as_mut().enable();
        foreign_receiver.finish_write_token(foreign);
        receiver.finish_write_token(foreign);
        std::future::poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_pending());
            assert!(second.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        receiver.finish_write_token(token);
        std::future::poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_ready());
            assert!(second.as_mut().poll(cx).is_ready());
            Poll::Ready(())
        })
        .await;

        let again = admission.output_capacity().notified();
        tokio::pin!(again);
        again.as_mut().enable();
        receiver.finish_write_token(token);
        std::future::poll_fn(|cx| {
            assert!(again.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_output_wakes_when_exact_written_token_releases_credit() {
        use std::task::Poll;
        use tools::ToolOutputObserver;

        let budget = protocol::ContentBudget::new(100, 4 * 1024 * 1024);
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
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: super::RELIABLE_OUTPUT_STALL_TIMEOUT,
            events: sender.clone(),
            call_id: "retry-call".into(),
            name: "bash".into(),
            cancel: CancellationToken::new(),
            _hold: Some(
                budget
                    .try_reserve(
                        0,
                        super::ReliableToolOutput::reservation_bytes("retry-call", "bash"),
                    )
                    .unwrap(),
            ),
            stop_on_unfit: false,
        };
        let delta = || tools::ToolOutputDelta {
            text: "some bytes".into(),
            bytes: Some(b"some bytes".to_vec()),
        };
        assert!(observer.send(delta()).await);
        let first = receiver.recv().await.unwrap();
        drop(first);
        let token = receiver.last_write_token().unwrap();
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        let mut next = observer.send(delta());
        std::future::poll_fn(|cx| {
            assert!(next.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        receiver.finish_write_token(token);
        std::future::poll_fn(|cx| {
            assert!(
                matches!(next.as_mut().poll(cx), Poll::Ready(true)),
                "physical receipt should immediately wake budget retry"
            );
            Poll::Ready(())
        })
        .await;
        drop(next);
        drop(pressure);
        drop(receiver.recv().await.unwrap());
        receiver.finish_write_token(receiver.last_write_token().unwrap());
        drop((receiver, sender, observer, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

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
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: super::RELIABLE_OUTPUT_STALL_TIMEOUT,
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
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: super::RELIABLE_OUTPUT_STALL_TIMEOUT,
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
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: super::RELIABLE_OUTPUT_STALL_TIMEOUT,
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

    #[tokio::test(start_paused = true)]
    async fn reliable_output_cannot_fit_stops_on_item_limit_without_waiting_for_other_writers() {
        use tools::ToolOutputObserver;

        let budget = protocol::ContentBudget::new(2, 1024 * 1024);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
            crate::EventProcessingEstimate {
                workspace_items: 3,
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
        let other_writer = budget.try_reserve(1, 0).unwrap();
        let observer = super::ReliableToolOutput {
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: super::RELIABLE_OUTPUT_STALL_TIMEOUT,
            events: sender.clone(),
            call_id: "item-unfit".into(),
            name: "bash".into(),
            cancel: CancellationToken::new(),
            _hold: Some(budget.try_reserve(0, 128).unwrap()),
            stop_on_unfit: true,
        };
        let started = tokio::time::Instant::now();
        let sent = tokio::time::timeout(
            std::time::Duration::from_secs(35),
            observer.send(tools::ToolOutputDelta {
                text: "item-unfit".into(),
                bytes: None,
            }),
        )
        .await
        .expect("item-unfit send must not wait for other writers");
        assert!(!sent);
        assert_eq!(tokio::time::Instant::now(), started);
        assert!(observer.cancel.is_cancelled());
        assert!(sender.budget_failed());
        assert!(receiver.try_recv().is_err());
        drop((other_writer, receiver, sender, observer, admission));
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(budget.snapshot().items, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_output_cannot_fit_stops_on_own_retained_bytes_without_waiting() {
        use tools::ToolOutputObserver;

        let budget = protocol::ContentBudget::new(100, 4096);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, retained| {
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: retained + 1000,
                retained_growth: 128,
            }
        })
        .unwrap();
        let (sender, mut receiver) = crate::session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let observer = super::ReliableToolOutput {
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: super::RELIABLE_OUTPUT_STALL_TIMEOUT,
            events: sender.clone(),
            call_id: "own-retained".into(),
            name: "bash".into(),
            cancel: CancellationToken::new(),
            _hold: Some(budget.try_reserve(0, 128).unwrap()),
            stop_on_unfit: true,
        };
        let first_text = "a".repeat(1800);
        assert!(
            observer
                .send(tools::ToolOutputDelta {
                    text: first_text,
                    bytes: None,
                })
                .await
        );
        drop(receiver.recv().await.unwrap());
        let token = receiver.last_write_token().unwrap();
        receiver.finish_write_token(token);
        let retained_hold = budget.try_reserve(0, 1800).unwrap();
        admission.replace_retained(0, 1800);

        let started = tokio::time::Instant::now();
        let sent = tokio::time::timeout(
            std::time::Duration::from_secs(35),
            observer.send(tools::ToolOutputDelta {
                text: "b".repeat(100),
                bytes: None,
            }),
        )
        .await
        .expect("own-retained unfit send must stop without waiting");
        assert!(!sent);
        assert_eq!(tokio::time::Instant::now(), started);
        assert!(observer.cancel.is_cancelled());
        assert!(sender.budget_failed());
        assert!(receiver.try_recv().is_err());
        admission.replace_retained(1800, 0);
        drop((retained_hold, receiver, sender, observer, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_output_stall_timeout_terminates_even_while_other_owners_remain_busy() {
        use tools::ToolOutputObserver;

        let budget = protocol::ContentBudget::new(100, 32768);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 32,
            }
        })
        .unwrap();
        let (sender, mut receiver) = crate::session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        // Keep another owner busy so pending_claims > 0 throughout the stall window.
        sender
            .send(crate::SessionEvent::TextDelta {
                text: "busy".into(),
            })
            .unwrap();
        let hold = budget.try_reserve(0, 128).unwrap();
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        let observer = super::ReliableToolOutput {
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: std::time::Duration::from_millis(100),
            events: sender.clone(),
            call_id: "stall-call".into(),
            name: "bash".into(),
            cancel: CancellationToken::new(),
            _hold: Some(hold),
            stop_on_unfit: true,
        };
        let sent = tokio::time::timeout(
            std::time::Duration::from_secs(31),
            observer.send(tools::ToolOutputDelta {
                text: "stalled".into(),
                bytes: None,
            }),
        )
        .await
        .expect("stall timeout must terminate even while other owners remain busy");
        assert!(!sent);
        assert!(observer.cancel.is_cancelled());
        assert!(sender.budget_failed());
        drop(pressure);
        drop(receiver.recv().await.unwrap());
        receiver.finish_write_token(receiver.last_write_token().unwrap());
        drop((receiver, sender, observer, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_output_does_not_falsely_cancel_when_parallel_owner_holds_temporary_budget() {
        use std::task::Poll;
        use tools::ToolOutputObserver;

        let budget = protocol::ContentBudget::new(100, 4096);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 512,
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
            wake_slots: std::sync::atomic::AtomicUsize::new(0),
            sent_text_bytes: std::sync::atomic::AtomicUsize::new(0),
            stall_timeout: super::RELIABLE_OUTPUT_STALL_TIMEOUT,
            events: sender.clone(),
            call_id: "parallel-owner".into(),
            name: "bash".into(),
            cancel: CancellationToken::new(),
            _hold: Some(budget.try_reserve(0, 128).unwrap()),
            stop_on_unfit: true,
        };
        let snapshot = budget.snapshot();
        let parallel_hold = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();
        let mut send = observer.send(tools::ToolOutputDelta {
            text: "parallel".into(),
            bytes: None,
        });
        std::future::poll_fn(|cx| {
            assert!(send.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        tokio::time::advance(std::time::Duration::from_millis(20)).await;
        std::future::poll_fn(|cx| {
            assert!(send.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert!(!observer.cancel.is_cancelled());
        assert!(!sender.budget_failed());
        drop(parallel_hold);
        assert!(send.await);
        assert!(!observer.cancel.is_cancelled());
        assert!(!sender.budget_failed());
        drop(receiver.recv().await.unwrap());
        receiver.finish_write_token(receiver.last_write_token().unwrap());
        drop((receiver, sender, observer, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_output_tool_finished_waits_for_pending_output_drain_and_stops_on_unfit() {
        use std::future::Future;
        use std::task::Poll;

        let dir = tempfile::tempdir().unwrap();
        let (mut ctx, chat) = turn_ctx(
            dir.path().to_path_buf(),
            Arc::new(AtomicPermission::allow_all()),
            empty_policy(),
        )
        .await;

        // Scenario 1: pending output holds budget + pending_claims > 0; ToolFinished waits for drain.
        let budget = protocol::ContentBudget::new(100, 4096);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |event, _| {
            let workspace_bytes = match event {
                crate::SessionEvent::ToolOutputDelta { .. } => 512,
                crate::SessionEvent::ToolFinished { .. } => 1024,
                _ => 256,
            };
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        ctx.events = sender.clone();

        sender
            .send(crate::SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "pending".into(),
            })
            .unwrap();
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();

        let tools = ctx.bridge.snapshot();
        let call = ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: r#"{"command":"echo ok"}"#.into(),
        };
        let cancel = CancellationToken::new();
        let (done_tx, done_rx) = tokio::sync::mpsc::unbounded_channel();
        done_tx
            .send(super::Completion {
                target: super::CompletionTarget::Streamed("c1".into()),
                result: super::TaskOutcome::Finished(Box::new(super::ExecutedCall::terminal(
                    "bash",
                    protocol::InvocationOutcome::Succeeded,
                    "done",
                ))),
            })
            .unwrap();
        drop(done_tx);

        let mut coord = super::Coordinator {
            slots: vec![super::Slot::pending(&call, &tools, "c1".into())],
            ctx: &ctx,
            cancel: &cancel,
            done_rx,
            reviewed: ctx.bridge.reviewed_declarations(),
            rejected: false,
            batch_rejection: super::BatchRejection::new(&cancel),
            initial_trust: super::PhaseTrustCache::new(&ctx),
        };
        {
            let mut wait = std::pin::pin!(coord.wait_remaining(&cancel, false));
            std::future::poll_fn(|cx| {
                assert!(
                    wait.as_mut().poll(cx).is_pending(),
                    "ToolFinished must wait while pending output holds budget"
                );
                Poll::Ready(())
            })
            .await;
            assert!(!ctx.events.budget_failed());
            assert!(!cancel.is_cancelled());

            drop(pressure);
            drop(receiver.recv().await.unwrap());
            receiver.finish_write_token(receiver.last_write_token().unwrap());

            wait.await;
        }
        assert!(!ctx.events.budget_failed());
        assert!(!cancel.is_cancelled());
        assert!(matches!(
            receiver.recv().await,
            Some(crate::SessionEvent::ToolFinished { .. })
        ));
        receiver.finish_write_token(receiver.last_write_token().unwrap());
        drop(coord);

        // Scenario 2: no pending claims and ToolFinished itself exceeds budget -> fail without waiting.
        let unfit_budget = protocol::ContentBudget::new(100, 4096);
        let unfit_admission = crate::EventProcessingAdmission::new(unfit_budget.clone(), |_, _| {
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 8192,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (unfit_sender, mut unfit_receiver) = session_event_channel();
        let unfit_sender = unfit_sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            unfit_budget.clone(),
            unfit_admission.clone(),
        ));
        ctx.events = unfit_sender.clone();
        let unfit_cancel = CancellationToken::new();
        let (done_tx, done_rx) = tokio::sync::mpsc::unbounded_channel();
        done_tx
            .send(super::Completion {
                target: super::CompletionTarget::Streamed("c2".into()),
                result: super::TaskOutcome::Finished(Box::new(super::ExecutedCall::terminal(
                    "bash",
                    protocol::InvocationOutcome::Succeeded,
                    "done",
                ))),
            })
            .unwrap();
        drop(done_tx);
        let mut unfit_coord = super::Coordinator {
            slots: vec![super::Slot::pending(&call, &tools, "c2".into())],
            ctx: &ctx,
            cancel: &unfit_cancel,
            done_rx,
            reviewed: ctx.bridge.reviewed_declarations(),
            rejected: false,
            batch_rejection: super::BatchRejection::new(&unfit_cancel),
            initial_trust: super::PhaseTrustCache::new(&ctx),
        };
        let started = tokio::time::Instant::now();
        unfit_coord.wait_remaining(&unfit_cancel, false).await;
        assert_eq!(tokio::time::Instant::now(), started);
        assert!(ctx.events.budget_failed());
        assert!(unfit_cancel.is_cancelled());
        assert!(unfit_receiver.try_recv().is_err());
        drop(unfit_coord);

        drop((
            ctx,
            receiver,
            sender,
            admission,
            unfit_receiver,
            unfit_sender,
            unfit_admission,
        ));
        chat.shutdown_history().await.unwrap();
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(unfit_budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn persist_with_output_capacity_retries_until_pending_claim_releases() {
        let budget = protocol::ContentBudget::new(100, 4096);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        sender
            .send(crate::SessionEvent::ToolOutputDelta {
                call_id: "c1".into(),
                name: "bash".into(),
                text: "pending".into(),
            })
            .unwrap();
        assert!(admission.has_pending_claims());

        let cancel = CancellationToken::new();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let releaser = tokio::spawn(async move {
            tokio::task::yield_now().await;
            drop(receiver.recv().await.unwrap());
            receiver.finish_write_token(receiver.last_write_token().unwrap());
            receiver
        });

        let result = super::persist_with_output_capacity(&sender, &cancel, || {
            let attempts = Arc::clone(&attempts);
            async move {
                if attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    Err(chat::ChatError::ContentBudgetExceeded)
                } else {
                    Ok(true)
                }
            }
        })
        .await;

        assert!(matches!(result, Ok(true)));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        let receiver = releaser.await.unwrap();
        assert!(!admission.has_pending_claims());
        drop((receiver, sender, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn persist_with_output_capacity_fails_immediately_without_pending_claims() {
        let budget = protocol::ContentBudget::new(100, 4096);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |_, _| {
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes: 256,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, receiver) = session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        let cancel = CancellationToken::new();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let started = tokio::time::Instant::now();

        let result: chat::ChatResult<bool> =
            super::persist_with_output_capacity(&sender, &cancel, || {
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err(chat::ChatError::ContentBudgetExceeded)
                }
            })
            .await;

        assert!(matches!(
            result,
            Err(chat::ChatError::ContentBudgetExceeded)
        ));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(tokio::time::Instant::now(), started);
        drop((receiver, sender, admission));
        assert_eq!(budget.snapshot().bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn reliable_output_tool_finished_cancel_during_wait_does_not_mark_budget_failure() {
        use std::future::Future;
        use std::task::Poll;

        let dir = tempfile::tempdir().unwrap();
        let (mut ctx, chat) = turn_ctx(
            dir.path().to_path_buf(),
            Arc::new(AtomicPermission::allow_all()),
            empty_policy(),
        )
        .await;

        let budget = protocol::ContentBudget::new(100, 4096);
        let admission = crate::EventProcessingAdmission::new(budget.clone(), |event, _| {
            let workspace_bytes = match event {
                crate::SessionEvent::ToolOutputDelta { .. } => 512,
                crate::SessionEvent::ToolFinished { .. } => 1024,
                _ => 256,
            };
            crate::EventProcessingEstimate {
                workspace_items: 0,
                workspace_bytes,
                retained_growth: 0,
            }
        })
        .unwrap();
        let (sender, mut receiver) = session_event_channel();
        let sender = sender.with_policy(crate::EventDeliveryPolicy::ReliablePrepared(
            budget.clone(),
            admission.clone(),
        ));
        ctx.events = sender.clone();

        sender
            .send(crate::SessionEvent::ToolOutputDelta {
                call_id: "c-cancel".into(),
                name: "bash".into(),
                text: "pending".into(),
            })
            .unwrap();
        let snapshot = budget.snapshot();
        let pressure = budget
            .try_reserve(0, snapshot.max_bytes - snapshot.bytes)
            .unwrap();

        let tools = ctx.bridge.snapshot();
        let call = ToolCall {
            id: "c-cancel".into(),
            name: "bash".into(),
            arguments: r#"{"command":"echo ok"}"#.into(),
        };
        let cancel = CancellationToken::new();
        let (done_tx, done_rx) = tokio::sync::mpsc::unbounded_channel();
        done_tx
            .send(super::Completion {
                target: super::CompletionTarget::Streamed("c-cancel".into()),
                result: super::TaskOutcome::Finished(Box::new(super::ExecutedCall::terminal(
                    "bash",
                    protocol::InvocationOutcome::Succeeded,
                    "done",
                ))),
            })
            .unwrap();
        drop(done_tx);

        let mut coord = super::Coordinator {
            slots: vec![super::Slot::pending(&call, &tools, "c-cancel".into())],
            ctx: &ctx,
            cancel: &cancel,
            done_rx,
            reviewed: ctx.bridge.reviewed_declarations(),
            rejected: false,
            batch_rejection: super::BatchRejection::new(&cancel),
            initial_trust: super::PhaseTrustCache::new(&ctx),
        };
        {
            let mut wait = std::pin::pin!(coord.wait_remaining(&cancel, false));
            std::future::poll_fn(|cx| {
                assert!(
                    wait.as_mut().poll(cx).is_pending(),
                    "ToolFinished must wait while pending output holds budget"
                );
                Poll::Ready(())
            })
            .await;
            assert!(!ctx.events.budget_failed());

            let cancel_started = tokio::time::Instant::now();
            cancel.cancel();
            wait.await;
            assert_eq!(tokio::time::Instant::now(), cancel_started);
        }
        assert!(cancel.is_cancelled());
        assert!(!ctx.events.budget_failed());
        drop(coord);

        drop(pressure);
        drop(receiver.recv().await.unwrap());
        receiver.finish_write_token(receiver.last_write_token().unwrap());

        // Fallback sync path without processing_admission still marks budget failure when uncancelled.
        let sync_budget = protocol::ContentBudget::new(100, 128);
        let sync_hold = sync_budget.try_reserve(0, 128).unwrap();
        let (sync_sender, mut sync_receiver) = session_event_channel();
        let sync_sender =
            sync_sender.with_policy(crate::EventDeliveryPolicy::Reliable(sync_budget.clone()));
        ctx.events = sync_sender.clone();
        let sync_cancel = CancellationToken::new();
        let (done_tx, done_rx) = tokio::sync::mpsc::unbounded_channel();
        done_tx
            .send(super::Completion {
                target: super::CompletionTarget::Streamed("c-sync".into()),
                result: super::TaskOutcome::Finished(Box::new(super::ExecutedCall::terminal(
                    "bash",
                    protocol::InvocationOutcome::Succeeded,
                    "done",
                ))),
            })
            .unwrap();
        drop(done_tx);
        let mut sync_coord = super::Coordinator {
            slots: vec![super::Slot::pending(&call, &tools, "c-sync".into())],
            ctx: &ctx,
            cancel: &sync_cancel,
            done_rx,
            reviewed: ctx.bridge.reviewed_declarations(),
            rejected: false,
            batch_rejection: super::BatchRejection::new(&sync_cancel),
            initial_trust: super::PhaseTrustCache::new(&ctx),
        };
        sync_coord.wait_remaining(&sync_cancel, false).await;
        assert!(ctx.events.budget_failed());
        assert!(sync_cancel.is_cancelled());
        assert!(sync_receiver.try_recv().is_err());
        drop(sync_coord);

        drop((
            sync_hold,
            ctx,
            receiver,
            sender,
            admission,
            sync_receiver,
            sync_sender,
        ));
        chat.shutdown_history().await.unwrap();
        assert_eq!(budget.snapshot().bytes, 0);
        assert_eq!(sync_budget.snapshot().bytes, 0);
    }

    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use chat::ChatStateHandle;
    use sampler::scripted_handle;
    use std::time::{Duration, Instant};

    use protocol::{ApiBackend, ConversationItem, InvocationOutcome, ProviderScope, ToolCall};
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

    fn seed_visible_text(ctx: &TurnCtx, path: &str, text: &str) {
        ctx.bridge
            .file_reads()
            .apply(&tools::FileReadEvidence::Write {
                key: tools::track_key(
                    &ctx.cwd,
                    ctx.workspace.as_ref(),
                    tools::FileReadPathMode::Native,
                    std::path::Path::new(path),
                ),
                digest: tools::file_read_digest(text),
                total_lines: text.lines().count(),
            });
    }

    // These lock and permission tests dispatch directly, outside the model
    // loop. Project the real result rows to simulate the intervening request.
    async fn submit_read_results(ctx: &TurnCtx) {
        let projected = ctx
            .chat
            .build_request(vec![], ctx.provider_scope.clone())
            .await
            .unwrap();
        super::super::mentions::request_reads(
            ctx.bridge.file_reads(),
            &projected.request.items,
            projected.live_rows.as_slice(),
            None,
        );
    }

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
        let (preview, truncated) =
            tool_result_preview("list_dir", InvocationOutcome::Succeeded, &content);
        assert!(truncated);
        assert!(preview.len() <= TOOL_RESULT_PREVIEW_BYTES);
        assert!(preview.ends_with('终'));
        assert_eq!(
            tool_result_preview("read_file", InvocationOutcome::Succeeded, "secret body"),
            ("", false)
        );
        assert_eq!(
            tool_result_preview(
                "read_file",
                InvocationOutcome::Failed,
                "failed to read missing.rs: not found",
            ),
            ("failed to read missing.rs: not found", false)
        );
    }

    #[tokio::test]
    async fn bg_contract_wait_evidence_excluded_prompt_keeps_terminal_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, chat, _rx) = turn_ctx_with_events(
            dir.path().to_path_buf(),
            Arc::new(AtomicPermission::allow_all()),
            empty_policy(),
        )
        .await;
        let index = chat.reserve_prompt_index().await.unwrap();
        chat.push_indexed_user_message("excluded".into(), index)
            .await
            .unwrap();
        chat.associate_prompt_id("excluded", index).await.unwrap();
        chat.exclude_turn_from_model_context("excluded")
            .await
            .unwrap();

        let tasks = &ctx.bridge.tasks;
        let id = tasks.insert_test_task("done", Default::default(), tools::TaskStatus::Exited(7));
        tasks.force_reclaim_undelivered_slot(&id);
        let cancel = CancellationToken::new();
        let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &ctx.bridge.snapshot());
        let args = serde_json::json!({"task_id":id}).to_string();
        let calls = vec![
            tool_call("get", "get_task_output", &args),
            tool_call("stop", "kill_task", &args),
        ];
        for call in &calls {
            dispatcher.push(call.clone());
        }
        let execution = dispatcher.finish_native_batch(calls, None).await;
        assert!(matches!(execution.batch, ToolBatch::Continue));
        let history = chat.items().await.unwrap();
        assert_eq!(tool_results(&history).len(), 2);
        for item in history.iter() {
            if let ConversationItem::ToolResult(row) = item {
                assert_eq!(
                    row.display.as_ref().unwrap()["task_delivery"],
                    serde_json::json!([])
                );
            }
        }
        assert_eq!(execution.task_observations.len(), 2);
        for observation in execution.task_observations {
            assert_eq!(observation.exit_code, Some(7));
            assert!(observation.visible_proof.is_none());
        }
        assert!(tasks.record_snapshot(&id).unwrap().needs_model_delivery);
    }

    #[tokio::test]
    async fn bg_contract_delivery_reused_and_empty_call_ids() {
        use crate::session::{DeliverySource, DeliveryState, TerminalDelivery};
        let dir = tempfile::tempdir().unwrap();
        let (ctx, chat, _rx) = turn_ctx_with_events(
            dir.path().to_owned(),
            Arc::new(AtomicPermission::allow_all()),
            empty_policy(),
        )
        .await;
        let tasks = &ctx.bridge.tasks;
        let mut results = std::collections::HashSet::new();
        let mut batches = std::collections::HashSet::new();
        for call_id in ["same", "same", "", ""] {
            let id =
                tasks.insert_test_task("done", Default::default(), tools::TaskStatus::Exited(7));
            let running_when_read_id =
                tasks.insert_test_task("pending", Default::default(), tools::TaskStatus::Running);
            let cancel = CancellationToken::new();
            let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &ctx.bridge.snapshot());
            let call = tool_call(
                call_id,
                "get_task_output",
                &serde_json::json!({"task_ids":[id,running_when_read_id]}).to_string(),
            );
            dispatcher.push(call.clone());
            let execution = dispatcher.finish_native_batch(vec![call], None).await;
            assert!(matches!(execution.batch, ToolBatch::Continue));
            let items = chat.items().await.unwrap();
            let ConversationItem::ToolResult(row) = items.last().unwrap() else {
                panic!("missing tool result")
            };
            let proofs: Vec<TerminalDelivery> =
                serde_json::from_value(row.display.as_ref().unwrap()["task_delivery"].clone())
                    .unwrap();
            assert_eq!(proofs.len(), 1);
            assert_eq!(proofs[0].task_id, id);
            let DeliverySource::Builtin {
                batch_id,
                result_id,
                tool_call_id,
                ..
            } = &proofs[0].kind
            else {
                panic!("missing built-in proof")
            };
            assert_eq!(tool_call_id, call_id);
            assert!(results.insert(result_id.clone()));
            assert!(batches.insert(batch_id.clone()));
            let coordinator = ctx.tasks_coordinator.lock().unwrap();
            assert_eq!(
                coordinator.get_task(&id).unwrap().delivery,
                DeliveryState::Delivered {
                    receipt: proofs[0].clone()
                }
            );
            assert!(coordinator.get_task(&running_when_read_id).is_none());
        }
    }

    #[tokio::test]
    async fn bg_contract_delivery_builtin_replay_requires_matching_owner_and_visible_exit() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, chat, _rx) = turn_ctx_with_events(
            dir.path().into(),
            Arc::new(AtomicPermission::allow_all()),
            empty_policy(),
        )
        .await;
        let tasks = &ctx.bridge.tasks;
        tasks.set_owner_session_id("session");
        let id = tasks.register_reserved_full(
            tasks.reserve_capacity().unwrap(),
            "exit 7".into(),
            1,
            Default::default(),
            None,
            Some("launch".into()),
            None,
            tools::TaskRegistration::background(false),
        );
        chat.push_item(ConversationItem::assistant(
            "",
            vec![tool_call(
                "launch",
                "bash",
                r#"{"command":"exit 7","block_until_ms":0}"#,
            )],
        ))
        .await
        .unwrap();
        chat.push_item(ConversationItem::tool_result(
            "launch",
            format!("task_id: {id}"),
        ))
        .await
        .unwrap();
        tasks.commit_terminal(&id, tools::TerminationReason::Exited(7), false, false, None);
        let cancel = CancellationToken::new();
        let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &ctx.bridge.snapshot());
        let call = tool_call(
            "wait",
            "get_task_output",
            &serde_json::json!({"task_id":id}).to_string(),
        );
        dispatcher.push(call.clone());
        let execution = dispatcher.finish_native_batch(vec![call], None).await;
        assert!(matches!(execution.batch, ToolBatch::Continue));
        let snapshot = tasks.record_snapshot(&id).unwrap();
        assert!(snapshot.delivery.is_some());
        let (history, _) = chat.task_history().await.unwrap();
        for case in [
            "matching",
            "foreign",
            "stale",
            "cropped",
            "false_exit",
            "other_source",
        ] {
            let mut items = history.to_vec();
            let Some(ConversationItem::ToolResult(row)) = items.last_mut() else {
                panic!("missing persisted builtin");
            };
            let display = row.display.as_mut().unwrap();
            match case {
                "foreign" => {
                    display["task_delivery"][0]["owner_session_id"] = serde_json::json!("other")
                }
                "stale" => display["task_delivery"][0]["branch"] = serde_json::json!(1),
                "cropped" => row.content.clear(),
                "false_exit" => {
                    // A contradictory footer at the original byte offset must
                    // fail even if its display hint was changed to match.
                    row.content = row.content.replace("exited (7)", "exited (0)");
                    let line = &mut display["task_observations"][0]["visible_proof"]["line"];
                    *line = serde_json::json!(line
                        .as_str()
                        .unwrap()
                        .replace("exited (7)", "exited (0)"));
                }
                "other_source" => display["executed_tool"]["origin"] = serde_json::json!("mcp"),
                _ => {}
            }
            let store = Arc::new(tools::TaskLogStore::in_memory(Default::default()));
            store.register_task(&id, Some(snapshot.clone()));
            let registry = tools::TaskRegistry::new().with_log_store(store);
            registry.set_owner_session_id("session");
            let mut recovered = crate::session::SessionTaskCoordinator::new();
            recovered.restore_from_history(std::slice::from_ref(&snapshot), &items, &registry);
            let delivered = case == "matching";
            assert_eq!(
                recovered.delivered_count(),
                usize::from(delivered),
                "{case}"
            );
            assert_eq!(
                registry.undelivered_count(),
                usize::from(!delivered),
                "{case}"
            );
            assert_eq!(
                registry.record_snapshot(&id).unwrap().delivery.is_some(),
                delivered,
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn bg_contract_delivery_lost_notice_reply_precedes_builtin_query() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, chat, _rx) = turn_ctx_with_events(
            dir.path().to_owned(),
            Arc::new(AtomicPermission::allow_all()),
            empty_policy(),
        )
        .await;
        let registry = &ctx.bridge.tasks;
        registry.set_owner_session_id("session");
        let mut ids = Vec::new();
        for code in [7, 0] {
            let id = registry.register_reserved(
                registry.reserve_capacity().unwrap(),
                format!("exit {code}"),
                1,
                Default::default(),
                None,
            );
            let snapshot = registry
                .commit_terminal(
                    &id,
                    tools::TerminationReason::Exited(code),
                    false,
                    false,
                    None,
                )
                .unwrap();
            ctx.tasks_coordinator
                .lock()
                .unwrap()
                .on_task_completed(tools::TaskCompleteEvent {
                    id: id.clone(),
                    snapshot,
                });
            ids.push(id);
        }
        let (draft, reserved) = ctx
            .tasks_coordinator
            .lock()
            .unwrap()
            .reserve_next_batch(16, 16384)
            .unwrap();
        assert_eq!(reserved, ids);
        let receipt = chat.append_background_task_notice(draft).await.unwrap();
        ctx.tasks_coordinator
            .lock()
            .unwrap()
            .rollback_reservation(&ids, &receipt.delivery_id);
        assert_eq!(registry.undelivered_count(), 2);
        let cancel = CancellationToken::new();
        let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &ctx.bridge.snapshot());
        let call = tool_call(
            "query",
            "get_task_output",
            &serde_json::json!({"task_id": ids[0]}).to_string(),
        );
        dispatcher.push(call.clone());
        let execution = dispatcher.finish_native_batch(vec![call], None).await;
        assert!(matches!(execution.batch, ToolBatch::Continue));
        let items = chat.items().await.unwrap();
        let ConversationItem::ToolResult(tool) = items.last().unwrap() else {
            panic!("missing query result")
        };
        assert!(tool.content.contains("exited (7)"));
        assert_eq!(
            tool.display.as_ref().unwrap()["task_delivery"],
            serde_json::json!([])
        );
        assert_eq!(ctx.tasks_coordinator.lock().unwrap().delivered_count(), 2);
        assert_eq!(registry.undelivered_count(), 0);
        for id in ids {
            let saved = registry.record_snapshot(&id).unwrap().delivery.unwrap();
            assert!(
                matches!(saved.kind, tools::DeliverySource::Notice { delivery_id, notice_seq }
                if delivery_id == receipt.delivery_id && notice_seq == receipt.notice_seq)
            );
        }
    }

    #[tokio::test]
    async fn bg_contract_wait_evidence_batch_commit() {
        for fail in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (ctx, chat, _rx) = turn_ctx_with_events(
                dir.path().to_path_buf(),
                Arc::new(AtomicPermission::allow_all()),
                empty_policy(),
            )
            .await;
            let tasks = &ctx.bridge.tasks;
            let done =
                tasks.insert_test_task("done", Default::default(), tools::TaskStatus::Exited(7));
            let pending =
                tasks.insert_test_task("pending", Default::default(), tools::TaskStatus::Running);
            tasks.force_reclaim_undelivered_slot(&done);
            if fail {
                chat::persist_fault::fail_stream_partial_write_for(chat.path());
            }
            let cancel = CancellationToken::new();
            let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &ctx.bridge.snapshot());
            let calls = vec![
                tool_call(
                    "wait",
                    "get_task_output",
                    &serde_json::json!({"task_ids":[done,pending],"timeout":5}).to_string(),
                ),
                tool_call(
                    "stop",
                    "kill_task",
                    &serde_json::json!({"task_id":done}).to_string(),
                ),
            ];
            for call in &calls {
                dispatcher.push(call.clone());
            }
            let execution = dispatcher.finish_native_batch(calls, None).await;
            assert_eq!(
                tasks.record_snapshot(&done).unwrap().needs_model_delivery,
                fail
            );
            let obs = execution.task_observations;
            if fail {
                assert!(matches!(
                    execution.batch,
                    ToolBatch::Stop(TurnOutcome::Error { .. })
                ));
                assert!(obs.is_empty());
            } else {
                assert!(matches!(execution.batch, ToolBatch::Continue));
                assert_eq!(obs.len(), 3);
                assert!(
                    obs[0].visible_proof.is_some()
                        && obs[1].wait_timed_out
                        && obs[2].visible_proof.is_some()
                );
                assert_eq!(obs[1].task_id, pending);
                assert_eq!(obs[0].tool_call_id.as_deref(), Some("wait"));
                assert_eq!(obs[2].tool_call_id.as_deref(), Some("stop"));
            }
        }
    }

    #[tokio::test]
    async fn bg_contract_wait_evidence_cropped_and_mcp() {
        let bridge = ToolBridge::mvp();
        let ids: Vec<_> = (0..3)
            .map(|i| {
                bridge.tasks.insert_test_task(
                    "exit",
                    Default::default(),
                    tools::TaskStatus::Exited(i),
                )
            })
            .collect();
        let mut result = bridge
            .call(
                tools::ToolContext::new(std::env::temp_dir(), CancellationToken::new()),
                "get_task_output",
                serde_json::json!({"task_ids":ids}),
                "call",
            )
            .await;
        assert_eq!(result.task_observations.len(), 3);
        // Keep a spoofed copy of the middle line in the head. Only the
        // original byte position is eligible to survive truncation.
        let fake = result.task_observations[1]
            .visible_proof
            .as_ref()
            .unwrap()
            .line
            .clone();
        result.prompt_text.clear();
        for (i, o) in result.task_observations.iter_mut().enumerate() {
            let proof = o.visible_proof.as_mut().unwrap();
            proof.offset = result.prompt_text.len();
            result.prompt_text.push_str(&proof.line);
            result.prompt_text.push('\n');
            if i == 0 {
                result.prompt_text.push_str(&fake);
            }
            if i < 2 {
                result.prompt_text.push_str(&"x".repeat(MAX_DISPLAY_BYTES));
            }
        }
        let mcp = ToolOrigin::Mcp {
            server: "srv".into(),
            tool: "get_task_output".into(),
            config_fingerprint: "fp".into(),
        };
        let args = serde_json::json!({});
        let remote =
            super::ExecutedCall::from_result("get_task_output", result.clone(), &mcp, &args);
        assert!(remote.task_observations.is_empty());
        let executed = super::ExecutedCall::from_result(
            "get_task_output",
            result,
            &ToolOrigin::Builtin,
            &args,
        );
        assert!(executed.content.contains(&fake));
        let cropped_status = &executed.task_observations[1];
        assert!(cropped_status.visible_proof.is_none());
        let proofs = crate::session::SessionTaskCoordinator::new().tool_deliveries(
            &bridge.tasks,
            &executed.task_observations,
            None,
            "batch",
            0,
        );
        assert_eq!(proofs.len(), 2);
        assert!(proofs
            .iter()
            .all(|proof| proof.task_id != cropped_status.task_id));
        for i in [0, 2] {
            let proof = executed.task_observations[i]
                .visible_proof
                .as_ref()
                .unwrap();
            assert!(executed.content[proof.offset..].starts_with(&proof.line));
        }
        let legacy = super::ExecutedCall::from_result(
            "kill_task",
            ToolRunResult::new(true, "already_exited", ""),
            &ToolOrigin::Builtin,
            &args,
        );
        assert!(legacy.task_observations.is_empty());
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
        auto: AtomicBool,
        bypass: AtomicBool,
        accept_edits: AtomicBool,
        grants: Mutex<Vec<PermissionGrant>>,
        decisions: Mutex<VecDeque<PermissionDecision>>,
        seen: Mutex<Vec<(String, String)>>,
        before_reply: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl ScriptedPermission {
        fn new(decisions: impl IntoIterator<Item = PermissionDecision>) -> Self {
            Self {
                auto: AtomicBool::new(false),
                bypass: AtomicBool::new(false),
                accept_edits: AtomicBool::new(false),
                grants: Mutex::new(Vec::new()),
                decisions: Mutex::new(decisions.into_iter().collect()),
                seen: Mutex::new(Vec::new()),
                before_reply: Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl PermissionHandle for ScriptedPermission {
        fn auto_approve(&self) -> bool {
            self.auto.load(Ordering::SeqCst)
        }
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
            let before_reply = self.before_reply.lock().unwrap().take();
            if let Some(before_reply) = before_reply {
                before_reply();
            }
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

    #[tokio::test]
    async fn bg_contract_detach_matrix_approval_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _chat, _rx) = turn_ctx_with_events(
            dir.path().to_owned(),
            Arc::new(ScriptedPermission::new([])),
            empty_policy(),
        )
        .await;
        let cancel = CancellationToken::new();
        let tool_ctx = tools::ToolContext::new(ctx.cwd.clone(), cancel.clone());
        let mut args = serde_json::json!({"command":"true", "block_until_ms":0});
        let first = super::prepare_current_shell_approval(&ctx, &tool_ctx, &args, false, &cancel)
            .await
            .ok()
            .unwrap();
        let rebuilt = super::prepare_current_shell_approval(&ctx, &tool_ctx, &args, false, &cancel)
            .await
            .ok()
            .unwrap();
        assert_eq!(first.fingerprint, rebuilt.fingerprint);
        let key = super::review_action_key("bash", &args, Some(&first), true);
        for value in [false, true] {
            args["detach"] = serde_json::json!(value);
            assert!(
                super::prepare_current_shell_approval(&ctx, &tool_ctx, &args, false, &cancel)
                    .await
                    .is_err()
            );
        }
        args.as_object_mut().unwrap().remove("detach");
        args["command"] = serde_json::json!("false");
        let ordinary =
            super::prepare_current_shell_approval(&ctx, &tool_ctx, &args, false, &cancel)
                .await
                .ok()
                .unwrap();
        assert_ne!(first.fingerprint, ordinary.fingerprint);
        assert_ne!(
            key,
            super::review_action_key("bash", &args, Some(&ordinary), true)
        );
        args["detach"] = serde_json::json!(true);
        args.as_object_mut().unwrap().remove("block_until_ms");
        assert!(matches!(
            super::prepare_current_shell_approval(&ctx, &tool_ctx, &args, false, &cancel).await,
            Err(super::ShellApprovalFailure::Denied(reason)) if !reason.contains("Do not retry")
        ));
    }

    #[test]
    fn bg_p0_stall_id_remap_requires_trusted_line() {
        let id = "task_id: job\n";
        let launch = format!("{id}auto_wake: true\ndetached: false\n");
        let alert = "wait_reason: suspected_stall\nidle_ms: 120000\nstall_count: 1\n";
        let log = "output_file: /full/log\n";
        let head = id.len();
        // A matching untrusted ID survives in stdout for every cut.
        let original = format!("{id}discard{launch}{alert}{log}");
        let start = head + "discard".len();
        for tail in [start, start + 1, start + launch.len()] {
            let projected = format!("{id}[cut]{}", &original[tail..]);
            let mut stalls = vec![(
                tools::StallEvidence {
                    task_id: "job".into(),
                    owner_session_id: "s".into(),
                    stall_count: 1,
                    progress_version: 0,
                },
                tools::StallDiagnostic {
                    task_id_line: Some(tools::TaskVisibleProof {
                        offset: start,
                        line: id.into(),
                    }),
                    alert: tools::TaskVisibleProof {
                        offset: start + launch.len(),
                        line: alert.into(),
                    },
                    material: Some(tools::TaskVisibleProof {
                        offset: original.len() - log.len(),
                        line: log.into(),
                    }),
                },
            )];
            super::remap_task_proofs(
                &mut [],
                &mut stalls,
                head,
                tail,
                original.len(),
                projected.len(),
            );
            let proof = &stalls[0].1;
            assert_eq!(proof.task_id_line.is_some(), tail == start);
            assert!(proof.alert.visible_in(&projected));
            assert!(proof.material.as_ref().unwrap().visible_in(&projected));
            assert_eq!(
                proof.visible_in(&projected),
                tail == start,
                "tail starts at {tail}"
            );
        }
    }

    #[test]
    fn bg_p0_stall_fragments_retain_only_copied_bytes() {
        let reason = "wait_reason: suspected_stall\n";
        let end = "stall_count: 1\n";
        let alert = format!("{reason}idle_ms: 120000\n{end}");
        // An identical line from stdout precedes the actual status. The
        // head ends immediately after the host reason, the tail in its status.
        let original = format!("{reason}{alert}log");
        let head = reason.len() * 2;
        let tail = original.len() - end.len() - 3;
        let projected = format!("{}[cut]{}", &original[..head], &original[tail..]);
        let e = tools::StallEvidence {
            task_id: "job".into(),
            owner_session_id: "s".into(),
            stall_count: 1,
            progress_version: 0,
        };
        let mut stalls = vec![(
            e.clone(),
            tools::StallDiagnostic {
                task_id_line: None,
                alert: tools::TaskVisibleProof {
                    offset: reason.len(),
                    line: alert,
                },
                material: Some(tools::TaskVisibleProof {
                    offset: original.len() - 3,
                    line: "log".into(),
                }),
            },
        )];
        super::remap_task_proofs(
            &mut [],
            &mut stalls,
            head,
            tail,
            original.len(),
            projected.len(),
        );
        assert_eq!(stalls.len(), 2);
        for ((owner, proof), (offset, line)) in
            stalls.iter().zip([(reason.len(), reason), (head + 5, end)])
        {
            assert_eq!(owner, &e);
            assert_eq!(
                (proof.alert.offset, proof.alert.line.as_str()),
                (offset, line)
            );
            assert!(proof.alert.visible_in(&projected));
            assert!(!proof.visible_in(&projected));
        }
        let meta = tools::ExecutedToolMetadata {
            version: tools::EXECUTED_TOOL_METADATA_VERSION,
            name: "get_task_output".into(),
            origin: tools::ExecutedToolOrigin::Builtin,
            bridged: true,
        };
        let key = serde_json::json!(["batch", 0, 3, "result"]);
        let mut rows = [protocol::ConversationItem::ToolResult(
            protocol::ToolResultItem {
                tool_call_id: "call".into(),
                content: projected,
                images: vec![],
                ok: Some(true),
                display: Some(
                    serde_json::json!({(tools::EXECUTED_TOOL_METADATA_KEY):meta,"execution_key":key}),
                ),
                outcome: Some(protocol::InvocationOutcome::Succeeded),
                control: None,
            },
        )];
        for (evidence, proof) in stalls {
            let mut c = super::super::tasks::StallCandidate::builtin(
                evidence,
                proof,
                &meta,
                "call",
                key.clone(),
            );
            assert!(!c.has_diagnostic(&rows));
            assert!(c.withdraw(&mut rows));
        }
        let protocol::ConversationItem::ToolResult(row) = &rows[0] else {
            unreachable!()
        };
        assert_eq!(
            row.content.split_whitespace().collect::<Vec<_>>(),
            ["wait_reason:", "suspected_stall", "[cut]", "log"]
        );
        assert!(row.content.starts_with(reason));
        assert_eq!(&row.content[head..head + 5], "[cut]");
    }

    #[test]
    fn bg_p0_stall_visibility_trimmed_duplicate() {
        let evidence = tools::StallEvidence {
            task_id: "t".into(),
            owner_session_id: "s".into(),
            stall_count: 1,
            progress_version: 0,
        };
        let proof = |offset| {
            (
                evidence.clone(),
                tools::StallDiagnostic {
                    task_id_line: None,
                    alert: tools::TaskVisibleProof {
                        offset,
                        line: "stall".into(),
                    },
                    material: Some(tools::TaskVisibleProof {
                        offset: 0,
                        line: "log".into(),
                    }),
                },
            )
        };
        // The retained head has a forged copy. Only the host tail survives.
        let mut stalls = vec![proof(45), proof(95)];
        super::remap_task_proofs(&mut [], &mut stalls, 10, 90, 100, 40);
        assert_eq!(stalls, vec![proof(35)]);
        let mut cropped = proof(0);
        cropped.1.material.as_mut().unwrap().offset = 50;
        let mut mixed = vec![cropped, proof(95)];
        super::remap_task_proofs(&mut [], &mut mixed, 10, 90, 100, 40);
        assert!(mixed[0].1.material.is_none());
        assert_eq!(mixed[1], proof(35));
    }

    #[tokio::test]
    async fn bg_p0_stall_visibility_delayed_batch() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _chat) = turn_ctx(
            dir.path().into(),
            Arc::new(ScriptedPermission::new([])),
            empty_policy(),
        )
        .await;
        let mut reads = super::committed_reads(&ctx);
        let original = Arc::new(tools::StallView::new());
        reads.sample = Some((0, "A".into(), original.clone()));
        let delayed = reads.clone();
        *ctx.current_request_id.lock().unwrap() = Some("B".into());
        reads.sample = Some((0, "B".into(), Arc::default()));
        let guard = |r: &super::BatchFileReads| {
            super::guarded_context(
                &ctx,
                &empty_policy(),
                &CancellationToken::new(),
                None,
                tools::ReadGuardPhase::Preview,
                false,
                r,
            )
        };
        for _ in 0..2 {
            let call = guard(&delayed);
            assert_eq!(call.sampling_request_id.as_deref(), Some("A"));
            assert!(Arc::ptr_eq(&original, &call.stall_view));
        }
        assert_eq!(guard(&reads).sampling_request_id.as_deref(), Some("B"));
        reads.sample = Some((1, "stale".into(), original));
        assert!(guard(&reads).sampling_request_id.is_none());
    }

    #[tokio::test]
    async fn bash_allow_session_reprompts_after_cd_or_export() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let prod = cwd.join("prod");
        std::fs::create_dir(&prod).unwrap();
        let permission = Arc::new(ScriptedPermission::new(
            [PermissionDecision::AllowSession; 3],
        ));
        let (ctx, _chat) = turn_ctx(cwd, permission.clone(), empty_policy()).await;
        let tools = ctx.bridge.snapshot();
        let reads = super::committed_reads(&ctx);
        let reviewed = ctx.bridge.reviewed_declarations().snapshot_clone();
        let cancel = CancellationToken::new();
        let call = tool_call("deploy", "bash", r#"{"command":"./deploy.sh"}"#);
        let state = ctx.bridge.shell_state();
        for (step, expected) in [1, 1, 2, 3, 3].into_iter().enumerate() {
            if step == 2 {
                state.lock().unwrap().cwd.clone_from(&prod);
            }
            if step == 3 {
                state.lock().unwrap().exports = "export DATABASE_URL='secret-prod'\n".into();
            }
            let result = super::preflight_one(
                super::CallApprovalState::new(),
                &call,
                "deploy",
                &ctx,
                &cancel,
                &tools,
                &reads,
                &reviewed,
                false,
                super::AheadMutation::None,
                None,
            )
            .await;
            assert!(matches!(result, super::Preflight::Run(_)), "step {step}");
            assert_eq!(permission.seen.lock().unwrap().len(), expected);
        }
        assert!(!format!("{:?}", permission.grants.lock().unwrap()).contains("secret-prod"));
    }

    #[tokio::test]
    async fn preflight_reuses_the_prepared_calls_remaining_approval_budget() {
        use crate::aux_model::{AuxModelRouter, SmallModelRoute};
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let packet = serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"respond_approval","arguments":r#"{"verdict":"allow","reason":""}"#}}]},"finish_reason":"tool_calls"}]});
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("data: {packet}\n\ndata: [DONE]\n\n"),
                "text/event-stream",
            ))
            .expect(2)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Deny]));
        permission.auto.store(true, Ordering::SeqCst);
        let (mut ctx, _chat, _rx) =
            turn_ctx_with_events(dir.path().to_owned(), permission.clone(), empty_policy()).await;
        let mut route = AuxModelRouter::unavailable_stub().main_route();
        route.endpoint.api_backend = ApiBackend::ChatCompletions;
        route.endpoint.base_url = server.uri();
        route.endpoint.context_window = 64_000;
        route.endpoint.max_completion_tokens = 4096;
        ctx.aux_model = Arc::new(AuxModelRouter::with_sampler(
            SmallModelRoute::Unconfigured,
            Arc::new(move || route.clone()),
            None,
            None,
        ));
        let tools = ctx.bridge.snapshot();
        let reads = super::committed_reads(&ctx);
        let reviewed = ctx.bridge.reviewed_declarations().snapshot_clone();
        let cancel = CancellationToken::new();
        // This test needs an unconditional classifier route, independent of
        // the installed Git binary and the repository's inspection settings.
        let call = tool_call("same", "bash", r#"{"command":"cargo check"}"#);
        let preflight = |state| {
            super::preflight_one(
                state,
                &call,
                "same",
                &ctx,
                &cancel,
                &tools,
                &reads,
                &reviewed,
                false,
                super::AheadMutation::None,
                None,
            )
        };
        let mut state = super::CallApprovalState::new();
        for _ in 0..2 {
            let super::Preflight::Run(prepared) = preflight(state).await else {
                panic!("classifier should allow")
            };
            assert_eq!(
                prepared.approval_state.origin,
                super::ApprovalOrigin::AutoClassifier
            );
            state = prepared.approval_state;
        }
        assert!(matches!(
            preflight(state).await,
            super::Preflight::Rejected { .. }
        ));
        assert_eq!(permission.seen.lock().unwrap().len(), 1);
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
            workspace: None,
            sampler_events: Arc::new(tokio::sync::Mutex::new(sampler.subscribe())),
            sampler,
            current_request_id: Arc::new(std::sync::Mutex::new(None)),
            chat: chat.clone(),
            bridge,
            permission,
            provider_scope: ProviderScope::new(ApiBackend::ChatCompletions, "test", "gpt-5"),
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
            test_hooks: crate::session::TurnTestHooks::default(),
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
            steer_note: crate::session::INTERJECTION_NOTE,
            resume_queue_after_cancel: false,
            changes: None,
            executor_session_id: String::new(),
            change_turn: crate::session::TurnCtx::idle_change_turn(),
            background_task_auto_wake: true,
            finish_policy: tools::FinishPolicy::InteractiveRoot,
            tasks_coordinator: crate::session::TurnCtx::idle_tasks_coordinator(),
            inbox_drainer: None,
            turn_key: None,
            current_turn_id: crate::session::TurnCtx::idle_current_turn_id(),
            live_root_policy: None,
            caller_taint: None,
            event_correlation: None,
            tandrio_home: None,
            protected_skill_roots: Vec::new(),
            repo_root: None,
            auto_title_enabled: false,
            aux_model: TurnCtx::idle_aux_model(),
            effort_auto: TurnCtx::idle_effort_auto(),
            agents_md_enabled: true,
            discovery_files: None,
            role_catalog: TurnCtx::idle_role_catalog(),
            system_prompt_spec: None,
            agents_md_dirty: TurnCtx::idle_agents_md_dirty(),
            agents_md_dirty_epoch: TurnCtx::idle_agents_md_dirty_epoch(),
            request_surfaces: TurnCtx::idle_request_surfaces(),
            inherited_fork_surface: None,
            workspace_trust_source: None,
            pending_approval_guidance: TurnCtx::idle_pending_approval_guidance(),
            context_state: Default::default(),
        };
        (ctx, chat, rx)
    }

    pub(in crate::session) async fn turn_ctx(
        cwd: PathBuf,
        permission: Arc<dyn PermissionHandle>,
        policy: SessionPolicy,
    ) -> (TurnCtx, ChatStateHandle) {
        let (ctx, chat, _rx) = turn_ctx_with_events(cwd, permission, policy).await;
        (ctx, chat)
    }

    #[tokio::test]
    async fn bg_p0_stop_contract_nested_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let (mut ctx, chat, _rx) = turn_ctx_with_events(
            dir.path().into(),
            Arc::new(AtomicPermission::allow_all()),
            empty_policy(),
        )
        .await;
        ctx.bridge = Arc::new(ToolBridge::mvp().with_tools_config(
            tools::ToolsConfig::default().with_eager(["tool_search", "tool_call"]),
        ));
        let cancel = CancellationToken::new();
        run_tool_calls(
            vec![tool_call(
                "review",
                "tool_search",
                r#"{"query":"select:kill_task"}"#,
            )],
            &ctx,
            &cancel,
        )
        .await;
        let args =
            serde_json::json!({"name":"kill_task","arguments":{"task_id":"/root/worker:b-42"}});
        let nested = serde_json::json!({"name":"tool_call","arguments":args});
        run_tool_calls(
            vec![
                tool_call("wrapped", "tool_call", &args.to_string()),
                tool_call("nested", "tool_call", &nested.to_string()),
            ],
            &ctx,
            &cancel,
        )
        .await;
        let history = chat.items().await.unwrap();
        let rows = tool_results(&history);
        assert_eq!(rows.len(), 3);
        assert!(history.iter().any(|row|matches!(row,ConversationItem::ToolResult(r) if r.tool_call_id=="review" && r.content.contains("kill_task") && !r.content.contains("progress_version"))));
        for (id, msg) in [
            ("wrapped", "Stop refused"),
            ("nested", "cannot invoke bridge tool"),
        ] {
            assert!(history.iter().any(|row|matches!(row,ConversationItem::ToolResult(r) if r.tool_call_id==id && r.ok==Some(false) && r.content.contains(msg))),"{history:?}");
        }
    }

    #[tokio::test]
    async fn hidden_coordination_without_bridge_keeps_the_tui_refusal_marker() {
        let dir = tempfile::tempdir().unwrap();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (ctx, _chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let mut bridge = ToolBridge::mvp()
            .with_tools_config(tools::ToolsConfig::default().with_eager(["read_file"]))
            .with_tool_scope(tools::ToolScope::AllowSet(["spawn_agent".into()].into()));
        bridge.register_agents(
            crate::subagents::AgentControlSlot::new(),
            tools::WaitBounds::DEFAULT,
        );
        let Err(refusal) = super::classify_call(
            &tool_call("spawn", "spawn_agent", "{}"),
            &ctx,
            &bridge.snapshot(),
            bridge.reviewed_declarations(),
            None,
        ) else {
            panic!("hidden spawn_agent must be refused");
        };
        assert_eq!(refusal.outcome, InvocationOutcome::Denied);
        assert!(refusal
            .preview
            .starts_with("[direct deferred tool call refused]"));
        assert!(!refusal.content.contains("tool_search"));
        assert!(!refusal.content.contains("tool_call"));
    }

    #[tokio::test]
    async fn identity_allocation_failure_stops_normal_calls_before_execution() {
        let dir = tempfile::tempdir().unwrap();
        let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Allow]));
        let (mut ctx, chat) =
            turn_ctx(dir.path().to_path_buf(), permission.clone(), empty_policy()).await;
        let (events, mut receiver) = session_event_channel();
        let events = events.with_policy(crate::session::events::EventDeliveryPolicy::Reliable(
            protocol::ContentBudget::new(64, 65536),
        ));
        let session = dir.path().join("identity-source.jsonl");
        events.bind_identity("session", "executor", &session, 0);
        assert!(events.set_turn_generation("turn", 1));
        std::fs::create_dir(crate::session::event_identity::identity_path(&session)).unwrap();
        ctx.events = events.scoped_turn("turn", 1);
        let batch = run_tool_calls(
            vec![tool_call(
                "c1",
                "write_file",
                r#"{"file_path":"should-not-exist","content":"x"}"#,
            )],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(
            matches!(batch, ToolBatch::Stop(TurnOutcome::Error { .. })),
            "{batch:?}"
        );
        assert!(!dir.path().join("should-not-exist").exists());
        assert!(permission.seen.lock().unwrap().is_empty());
        assert!(tool_results(&chat.items().await.unwrap()).is_empty());
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn identity_allocation_failure_stops_truncated_calls_before_publication() {
        let dir = tempfile::tempdir().unwrap();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (mut ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let (events, mut receiver) = session_event_channel();
        let events = events.with_policy(crate::session::events::EventDeliveryPolicy::Reliable(
            protocol::ContentBudget::new(64, 65536),
        ));
        let session = dir.path().join("identity-source.jsonl");
        events.bind_identity("session", "executor", &session, 0);
        assert!(events.set_turn_generation("turn", 1));
        std::fs::create_dir(crate::session::event_identity::identity_path(&session)).unwrap();
        ctx.events = events.scoped_turn("turn", 1);
        let batch = super::fail_truncated_tool_calls(
            vec![tool_call("c1", "write_file", "{")],
            &ctx,
            &ctx.bridge.snapshot(),
            &CancellationToken::new(),
        )
        .await;
        assert!(
            matches!(batch, ToolBatch::Stop(TurnOutcome::Error { .. })),
            "{batch:?}"
        );
        assert!(tool_results(&chat.items().await.unwrap()).is_empty());
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn native_calls_keep_provider_identity_without_projection_storage() {
        let dir = tempfile::tempdir().unwrap();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (mut ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let (events, mut receiver) = session_event_channel();
        ctx.events = events;
        let session = dir.path().join("identity-source.jsonl");
        ctx.events.bind_identity("session", "executor", &session, 0);
        std::fs::create_dir(crate::session::event_identity::identity_path(&session)).unwrap();
        let batch = super::fail_truncated_tool_calls(
            vec![tool_call("provider-id", "write_file", "{")],
            &ctx,
            &ctx.bridge.snapshot(),
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(batch, ToolBatch::Continue), "{batch:?}");
        assert_eq!(tool_results(&chat.items().await.unwrap()).len(), 1);
        assert!(
            matches!(receiver.try_recv(), Ok(crate::session::SessionEvent::ToolCallPrepared { call_id, .. }) if call_id == "provider-id")
        );
    }

    #[tokio::test]
    async fn user_deny_stops_batch_and_skips_remaining() {
        let dir = tempfile::tempdir().unwrap();
        let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Deny]));
        let (ctx, chat) =
            turn_ctx(dir.path().to_path_buf(), permission.clone(), empty_policy()).await;
        let batch = run_tool_calls(
            vec![
                tool_call(
                    "c1",
                    "write_file",
                    r#"{"file_path":"a.txt","content":"secret"}"#,
                ),
                tool_call(
                    "c2",
                    "write_file",
                    r#"{"file_path":"b.txt","content":"also"}"#,
                ),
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
    async fn policy_denials_guide_file_and_bash_calls_without_suggesting_a_retry() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("workspace");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join("sibling.txt"), "private").unwrap();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (ctx, chat) = turn_ctx(cwd, permission, ask_txt_policy()).await;
        run_tool_calls(
            vec![
                tool_call("read", "read_file", r#"{"file_path":"sibling.txt"}"#),
                tool_call("cat", "bash", r#"{"command":"cat sibling.txt"}"#),
                tool_call(
                    "write",
                    "write_file",
                    r#"{"file_path":"../out","content":"x"}"#,
                ),
                tool_call("touch", "bash", r#"{"command":"touch ../out"}"#),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;

        let results = tool_results(&chat.items().await.unwrap());
        let [read, cat, write, touch] = results.as_slice() else {
            panic!("expected four denials: {results:?}");
        };
        assert_eq!(read, cat);
        assert_eq!(write, touch);
        assert!(
            read.starts_with("permission denied: denied by permission rule"),
            "{read}"
        );
        assert!(read.contains("(**/sibling.txt)"));
        assert!(!read.contains("writable roots"));
        assert!(
            write.starts_with("permission denied: path is outside configured writable roots"),
            "{write}"
        );
        assert!(write.contains("choose a path within the configured writable roots"));
        for message in [read, write] {
            assert!(
                message.contains("It did not run. Do not retry the same action"),
                "{message}"
            );
            assert!(message.contains("another tool or script"), "{message}");
            assert!(message.contains("genuinely safer alternative"), "{message}");
            assert!(message.contains("report the blocker"), "{message}");
            assert!(!message.contains("manual approval"), "{message}");
        }
        assert!(!dir.path().join("out").exists());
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
                tool_call("c1", "read_file", r#"{"file_path":"docs/secret.txt"}"#),
                tool_call("c2", "read_file", r#"{"file_path":"docs/sibling.txt"}"#),
                tool_call(
                    "c3",
                    "grep",
                    r#"{"pattern":"alpha-classified|beta-neighbor","path":"docs"}"#,
                ),
                tool_call("c4", "list_dir", r#"{"file_path":"docs"}"#),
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
                tool_call("c1", "read_file", r#"{"file_path":"docs/secret.txt"}"#),
                tool_call("c2", "read_file", r#"{"file_path":"docs/.env"}"#),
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_slow_auto_allow_reads_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::write(cwd.join("a"), "one\n").unwrap();
        std::fs::write(cwd.join("b"), "two\n").unwrap();

        let permission = Arc::new(AtomicPermission::deny_by_default());
        let lock = tools::FileOpLock::new();
        let files = Arc::new(
            GatedFileBackend::new(&cwd, lock.clone()).with_read_delay(Duration::from_millis(300)),
        );
        let (commands, _) = MockCommandBackend::new();
        let (ctx, chat, _) = turn_ctx_with_backends(
            cwd,
            permission,
            Some(files),
            Arc::new(commands),
            lock,
            false,
        )
        .await;
        let start = Instant::now();
        let calls = vec![
            tool_call("c1", "read_file", r#"{"file_path":"a"}"#),
            tool_call("c2", "read_file", r#"{"file_path":"b"}"#),
        ];
        timeout(
            Duration::from_secs(2),
            run_tool_calls(calls, &ctx, &CancellationToken::new()),
        )
        .await
        .expect("two slow reads must overlap instead of deadlocking");
        let elapsed = start.elapsed();

        let results = tool_results(&chat.items().await.unwrap());
        assert!(
            results.iter().any(|c| c.contains("one")),
            "c1 must read file a: {results:?}"
        );
        assert!(
            results.iter().any(|c| c.contains("two")),
            "c2 must read file b: {results:?}"
        );
        assert!(
            elapsed < Duration::from_millis(800),
            "two ~300ms overlapping reads should finish under 800ms, got {elapsed:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_while_overlapping_reads_writes_terminal_results() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::write(cwd.join("a"), "one\n").unwrap();
        std::fs::write(cwd.join("b"), "two\n").unwrap();

        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let permission = Arc::new(AtomicPermission::deny_by_default());
        let lock = tools::FileOpLock::new();
        let files = Arc::new(
            GatedFileBackend::new(&cwd, lock.clone()).with_read_barrier(release_rx, false),
        );
        let (commands, _) = MockCommandBackend::new();
        let (ctx, chat, mut event_rx) = turn_ctx_with_backends(
            cwd,
            permission,
            Some(files),
            Arc::new(commands),
            lock,
            false,
        )
        .await;
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let calls = vec![
            tool_call("c1", "read_file", r#"{"file_path":"a"}"#),
            tool_call("c2", "read_file", r#"{"file_path":"b"}"#),
        ];
        let spawned = tokio::spawn(async move { run_tool_calls(calls, &ctx, &cancel_task).await });
        let mut started = std::collections::BTreeSet::new();
        timeout(Duration::from_secs(2), async {
            while started.len() < 2 {
                match event_rx.recv().await {
                    Some(SessionEvent::ToolStarted { call_id, .. })
                        if call_id == "c1" || call_id == "c2" =>
                    {
                        started.insert(call_id);
                    }
                    Some(_) => {}
                    None => panic!("event channel closed before both ToolStarted events"),
                }
            }
        })
        .await
        .expect("both overlapping reads must start before cancel");
        cancel.cancel();
        let batch = timeout(Duration::from_secs(2), spawned).await;
        let _ = release_tx.send(true);
        let batch = batch
            .expect("cancel must not wait for blocked reads")
            .expect("execute_tool_calls task");
        assert!(
            matches!(
                batch,
                super::ToolBatch::Stop(crate::session::TurnOutcome::Cancelled)
            ),
            "in-flight cancel should stop the batch, got {batch:?}"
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
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn same_path_mutations_do_not_interleave() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file.txt"), "AB").unwrap();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        run_tool_calls(
            vec![
                tool_call("baseline", "read_file", r#"{"file_path":"file.txt"}"#),
                tool_call(
                    "c1",
                    "edit_file",
                    r#"{"file_path":"file.txt","old_string":"A","new_string":"X"}"#,
                ),
                tool_call(
                    "c2",
                    "edit_file",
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
        assert_eq!(results.len(), 3, "{results:?}");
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
                    r#"{"file_path":"out.txt","content":"from-write"}"#,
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
                tool_call("baseline", "read_file", r#"{"file_path":"file.txt"}"#),
                tool_call(
                    "c1",
                    "edit_file",
                    r#"{"file_path":"file.txt","old_string":"A","new_string":"X"}"#,
                ),
                tool_call(
                    "c2",
                    "edit_file",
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
                tool_call("c1", "read_file", r#"{"file_path":"sample.rs"}"#),
                tool_call("c2", "read_file", r#"{"file_path":"missing.rs"}"#),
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

    #[tokio::test]
    async fn early_approval_failure_preserves_sequence_after_stream_slots_are_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let permission = Arc::new(ScriptedPermission::new([]));
        let (ctx, _chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let tools = ctx.bridge.snapshot();
        let cancel = CancellationToken::new();
        let rejection = super::BatchRejection::new(&cancel);
        // The final response discarded two earlier calls. The surviving
        // in-flight read still owns sequence 2, regardless of its final index.
        rejection.alloc_seq();
        rejection.alloc_seq();
        let earlier = rejection.alloc_seq();
        let failed = rejection.alloc_seq();
        rejection.mark_rejected(failed);
        let call = tool_call("failed", "read_file", r#"{"file_path":"file"}"#);
        let (done_tx, done_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut coord = super::Coordinator {
            slots: vec![super::Slot::pending(&call, &tools, call.id.clone())],
            ctx: &ctx,
            cancel: &cancel,
            done_rx,
            reviewed: ctx.bridge.reviewed_declarations(),
            rejected: false,
            batch_rejection: rejection.clone(),
            initial_trust: super::PhaseTrustCache::new(&ctx),
        };
        let mut selected = [super::SelectedCall {
            call,
            early: Some(super::EarlyState::Ready {
                result: super::ExecutedCall::approval_failure(
                    "read_file",
                    chat::ChatError::ActorClosed,
                ),
                seq: failed,
            }),
            automatic_only: false,
        }];
        let handles = Arc::new(std::sync::Mutex::new(Vec::new()));
        coord
            .dispatch_selected(
                &mut selected,
                &tools,
                &super::committed_reads(&ctx),
                &done_tx,
                &handles,
            )
            .await;
        assert_eq!(coord.slots[0].batch_seq, Some(failed));
        assert!(!rejection.is_rejected_for(earlier));
        assert!(rejection.is_rejected_for(failed + 1));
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
        let c1 = tool_call("c1", "read_file", r#"{"file_path":"hello.txt"}"#);
        let c2 = tool_call(
            "c2",
            "write_file",
            r#"{"file_path":"out.txt","content":"written"}"#,
        );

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

    #[test]
    fn responses_stream_aliases_require_an_unambiguous_matching_call() {
        use super::responses_stream_aliases;

        let early = tool_call("read", "read_file", r#"{"file_path":"first.txt"}"#);
        let same = ToolCall {
            id: "read|fc_first".into(),
            ..early.clone()
        };
        let ambiguous = ToolCall {
            id: "read|fc_second".into(),
            ..early.clone()
        };
        let changed = tool_call(
            "read|fc_first",
            "read_file",
            r#"{"file_path":"second.txt"}"#,
        );
        let unrelated = ToolCall {
            id: "other|fc_first".into(),
            ..early.clone()
        };

        assert!(
            responses_stream_aliases([&early].into_iter(), &[same.clone(), ambiguous.clone()])
                .is_empty()
        );
        assert!(responses_stream_aliases(
            [&early, &ambiguous].into_iter(),
            std::slice::from_ref(&same),
        )
        .is_empty());
        assert!(responses_stream_aliases([&early].into_iter(), &[changed, unrelated]).is_empty());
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
        let c1 = tool_call("c1", "read_file", r#"{"file_path":"hello.txt"}"#);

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
        let c1 = tool_call("c1", "read_file", r#"{"file_path":"hello.txt"}"#);
        dispatcher.push(c1);
        tokio::time::sleep(Duration::from_millis(20)).await;

        let prepared_ids = dispatcher.abort_discard().await;
        assert!(prepared_ids.contains_key("c1"));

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
        let c1_streamed = tool_call("c1", "read_file", r#"{"file_path":"a.txt"}"#);
        dispatcher.push(c1_streamed);

        let c1_final = tool_call("c1", "read_file", r#"{"file_path":"b.txt"}"#);
        let batch = dispatcher.finish_batch(vec![c1_final]).await;
        assert!(matches!(batch, ToolBatch::Continue));

        let results = tool_results(&chat.items().await.unwrap());
        assert_eq!(results.len(), 1);
        assert!(results[0].contains("content_a"));
        assert!(
            ctx.bridge.file_reads().snapshot().is_empty(),
            "the selected request names a different read target"
        );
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
        let c1 = tool_call(
            "c1",
            "write_file",
            r#"{"file_path":"out.txt","content":"val"}"#,
        );
        let c2 = tool_call("c2", "read_file", r#"{"file_path":"hello.txt"}"#);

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
    fn edit_wait_uses_lock_path_overlap() {
        let snapshot = ToolBridge::mvp().snapshot();
        let root = std::path::Path::new("/workspace");
        let lock = |name: &str, args: &str| {
            let parsed = super::parse_tool_arguments(args).unwrap();
            super::mutation_lock_key(&snapshot.get(name).unwrap(), root, &parsed, true)
        };
        let edit = lock("edit_file", r#"{"file_path":"src/a"}"#);
        for (name, args, overlaps) in [
            ("read_file", r#"{"file_path":"src/a"}"#, true),
            ("list_dir", r#"{"file_path":"src"}"#, true),
            ("list_dir", r#"{"file_path":""}"#, true),
            ("grep", r#"{"path":"src"}"#, true),
            ("list_dir", r#"{"file_path":"src2"}"#, false),
            ("write_file", r#"{"file_path":"src/b"}"#, false),
            ("bash", r#"{"command":"pwd"}"#, true),
        ] {
            assert_eq!(
                lock(name, args).conflicts_with_edit(&edit),
                overlaps,
                "{name} {args}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_waiting_for_permission_stops_when_read_becomes_denied() {
        let mut outcomes = Vec::new();
        for (appears, symlink) in [(false, false), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            let target = cwd.join("target");
            let outside = tempfile::tempdir().unwrap();
            let external = outside.path().join("external");
            std::fs::write(&external, "external").unwrap();
            let live = Arc::new(std::sync::RwLock::new(empty_policy()));
            let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Allow]));
            let (mut ctx, chat) = turn_ctx(cwd, permission.clone(), empty_policy()).await;
            ctx.live_root_policy = Some(live.clone());
            *permission.before_reply.lock().unwrap() = Some(Box::new({
                let target = target.clone();
                let external = external.clone();
                move || {
                    assert!(!target.exists());
                    live.write().unwrap().policy = PermissionPolicy::compile(&[PermissionRule {
                        action: RuleAction::Deny,
                        tool: RuleTool::Read,
                        pattern: Some("**/target".into()),
                    }])
                    .unwrap();
                    if symlink {
                        std::os::unix::fs::symlink(external, &target).unwrap();
                    } else if appears {
                        std::fs::write(&target, "external").unwrap();
                    }
                }
            }));

            run_tool_calls(
                vec![tool_call(
                    "create",
                    "write_file",
                    r#"{"file_path":"target","content":"agent"}"#,
                )],
                &ctx,
                &CancellationToken::new(),
            )
            .await;
            let history = chat.items().await.unwrap();
            let result = history
                .iter()
                .find_map(|item| match item {
                    ConversationItem::ToolResult(result) if result.tool_call_id == "create" => {
                        Some(result)
                    }
                    _ => None,
                })
                .expect("prepared create result");
            outcomes.push((
                result.outcome,
                result.content.clone(),
                result.display.clone(),
            ));
            let requested = permission.seen.lock().unwrap();
            assert_eq!(requested.len(), 1);
            assert_eq!(requested[0].0, "write_file");
            if appears {
                assert_eq!(std::fs::read(&target).unwrap(), b"external");
                assert_eq!(target.is_symlink(), symlink);
            } else {
                assert!(!target.exists(), "{result:?}");
            }
            assert_eq!(std::fs::read(&external).unwrap(), b"external");
        }
        assert!(
            outcomes.windows(2).all(|pair| pair[0] == pair[1]),
            "{outcomes:?}"
        );
        let (outcome, content, display) = &outcomes[0];
        assert_eq!(*outcome, Some(protocol::InvocationOutcome::Denied));
        assert!(
            content.contains("read denied by permission policy"),
            "{content}"
        );
        assert!(display.is_none());
    }

    #[tokio::test]
    async fn reordered_edit_rechecks_automatic_permission_after_execution_lock() {
        for (new_ask, bypass) in [
            (Some(RuleTool::Edit), false),
            (Some(RuleTool::Read), false),
            (Some(RuleTool::Read), true),
            (None, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let target = root.join("target");
            std::fs::write(&target, "old").unwrap();
            let permission = Arc::new(ScriptedPermission::new([]));
            if new_ask.is_some() {
                permission.set_accept_edits(true);
            } else {
                permission.grant(PermissionGrant::Path {
                    tool: "write_file".into(),
                    path: target.to_string_lossy().into_owned(),
                });
            }
            let (mut ctx, _chat, mut events) =
                turn_ctx_with_events(root, permission.clone(), empty_policy()).await;
            let live = Arc::new(std::sync::RwLock::new(empty_policy()));
            ctx.live_root_policy = Some(live.clone());
            let cancel = CancellationToken::new();
            run_tool_calls(
                vec![tool_call("read", "read_file", r#"{"file_path":"target"}"#)],
                &ctx,
                &cancel,
            )
            .await;
            submit_read_results(&ctx).await;
            let call = if new_ask != Some(RuleTool::Read) {
                tool_call(
                    "edit",
                    "write_file",
                    r#"{"file_path":"target","content":"new"}"#,
                )
            } else {
                tool_call(
                    "edit",
                    "edit_file",
                    r#"{"file_path":"target","old_string":"old","new_string":"new"}"#,
                )
            };
            let tools = ctx.bridge.snapshot();
            let reads = super::committed_reads(&ctx);
            let reviewed = ctx.bridge.reviewed_declarations().snapshot_clone();
            let super::Preflight::Run(prepared) = super::preflight_one(
                super::CallApprovalState::new(),
                &call,
                "edit",
                &ctx,
                &cancel,
                &tools,
                &reads,
                &reviewed,
                true,
                super::AheadMutation::None,
                None,
            )
            .await
            else {
                panic!("expected an automatic edit")
            };
            let gate = ctx
                .bridge
                .file_op_lock()
                .wait_for_path(target.to_str().unwrap())
                .await;
            let pending =
                super::reserve_mutation_lock(ctx.bridge.file_op_lock(), &prepared.lock_key);
            let batch_rejection = super::BatchRejection::new(&cancel);
            let call_seq = batch_rejection.alloc_seq();
            let job = tokio::spawn(super::execute_prepared(
                ctx,
                *prepared,
                pending,
                cancel,
                batch_rejection,
                call_seq,
                tools,
            ));
            timeout(Duration::from_secs(5), async {
                while let Some(event) = events.recv().await {
                    if matches!(event, SessionEvent::ToolPhaseChanged {call_id, phase: protocol::InvocationPhase::WaitingForExecution} if call_id == "edit") {
                        return;
                    }
                }
                panic!("edit did not wait for its lock");
            }).await.unwrap();

            if let Some(tool) = new_ask {
                live.write().unwrap().policy = PermissionPolicy::compile(&[PermissionRule {
                    action: RuleAction::Ask,
                    tool,
                    pattern: Some("**/target".into()),
                }])
                .unwrap();
            } else {
                permission.grants.lock().unwrap().clear();
            }
            permission.set_bypass(bypass);
            drop(gate);
            let result = timeout(Duration::from_secs(5), job)
                .await
                .unwrap()
                .unwrap()
                .into_executed();
            assert_eq!(
                std::fs::read_to_string(target).unwrap(),
                if bypass { "new" } else { "old" },
                "{new_ask:?}, bypass={bypass}"
            );
            assert_eq!(
                result.outcome,
                if bypass {
                    protocol::InvocationOutcome::Succeeded
                } else {
                    protocol::InvocationOutcome::Denied
                }
            );
            assert!(permission.seen.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn same_batch_edit_waits_for_conflicts_and_respects_cancel() {
        for persisted in [false, true] {
            for (interrupt, interactive, tighten) in [
                (false, false, false),
                (true, false, false),
                (false, true, false),
                (false, false, true),
            ] {
                for directory_slot in [false, true] {
                    let dir = tempfile::tempdir().unwrap();
                    let root = dir.path().canonicalize().unwrap();
                    std::fs::create_dir(root.join("src")).unwrap();
                    std::fs::write(root.join("src/a"), "old").unwrap();
                    let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Deny]));
                    permission.set_accept_edits(true);
                    let mut ask = empty_policy();
                    ask.policy = PermissionPolicy::compile(&[PermissionRule {
                        action: RuleAction::Ask,
                        tool: RuleTool::Edit,
                        pattern: Some("**/src/**".into()),
                    }])
                    .unwrap();
                    let policy = if interactive {
                        ask.clone()
                    } else {
                        empty_policy()
                    };
                    let (mut ctx, chat, mut events) =
                        turn_ctx_with_events(root.clone(), permission.clone(), policy).await;
                    let live_policy = Arc::new(std::sync::RwLock::new(empty_policy()));
                    if tighten {
                        ctx.live_root_policy = Some(live_policy.clone());
                    }
                    let snapshot = ctx.bridge.snapshot();
                    // This test isolates permission scheduling. The pending read cannot
                    // itself authorize the write, so seed a previously visible version.
                    if !directory_slot {
                        seed_visible_text(&ctx, "src/a", "old");
                    }
                    // Pin the prior slot at execution admission. A disjoint write can still complete.
                    let gate = ctx
                        .bridge
                        .file_op_lock()
                        .wait_for_path(root.join("src").to_str().unwrap())
                        .await;
                    let source = if directory_slot {
                        tool_call("prior", "list_dir", r#"{"file_path":"src"}"#)
                    } else {
                        tool_call("prior", "read_file", r#"{"file_path":"src/a"}"#)
                    };
                    let target = if directory_slot { "src/new" } else { "src/a" };
                    let calls = vec![
                        source,
                        tool_call(
                            "edit",
                            "write_file",
                            &serde_json::json!({"file_path":target,"content":"new"}).to_string(),
                        ),
                        tool_call(
                            "disjoint",
                            "write_file",
                            r#"{"file_path":"other","content":"X"}"#,
                        ),
                    ];
                    let token = CancellationToken::new();
                    let job = if persisted {
                        let anchor = chat
                            .build_request(vec![], ctx.provider_scope.clone())
                            .await
                            .unwrap()
                            .anchor;
                        let batch = chat
                            .commit_sample_with_batch(
                                anchor,
                                vec![ConversationItem::assistant("", calls.clone())],
                                protocol::TokenUsage::default(),
                                "",
                                None,
                                Some(chat::ToolBatchRequest {
                                    mode: chat::ToolBatchMode::Normal,
                                    turn_id: "turn".into(),
                                    executor_id: "test".into(),
                                    session_id: "session".into(),
                                }),
                            )
                            .await
                            .unwrap()
                            .tool_batch
                            .unwrap();
                        let ctx = ctx.clone();
                        let cancel = token.clone();
                        tokio::spawn(async move {
                            super::execute_tool_calls_with_batch(
                                calls,
                                Some(&batch),
                                &ctx,
                                &cancel,
                                &snapshot,
                            )
                            .await
                        })
                    } else {
                        let mut dispatcher = StreamToolDispatcher::new(&ctx, &token, &snapshot);
                        for call in &calls {
                            dispatcher.push(call.clone());
                        }
                        tokio::spawn(dispatcher.finish_batch(calls))
                    };
                    if interactive {
                        // A requires a human decision even in accept-edits mode. Once its
                        // read finishes, rejecting A must still skip auto-authorized B.
                        timeout(Duration::from_secs(5), async {
                            while let Some(event) = events.recv().await {
                                if matches!(
                                    event,
                                    SessionEvent::ToolPhaseChanged {
                                        phase: protocol::InvocationPhase::WaitingForExecution,
                                        ..
                                    }
                                ) {
                                    return;
                                }
                            }
                            panic!("missing prior slot");
                        })
                        .await
                        .unwrap();
                        drop(gate);
                        assert!(matches!(
                            timeout(Duration::from_secs(5), job).await.unwrap().unwrap(),
                            ToolBatch::Stop(TurnOutcome::PermissionDenied)
                        ));
                        assert_eq!(permission.seen.lock().unwrap().len(), 1);
                        assert!(!root.join("other").exists());
                        let items = chat.items().await.unwrap();
                        let results: Vec<_> = items
                            .iter()
                            .filter_map(|item| match item {
                                ConversationItem::ToolResult(result) => {
                                    Some((result.tool_call_id.as_str(), result.outcome))
                                }
                                _ => None,
                            })
                            .collect();
                        assert_eq!(
                            results,
                            [
                                ("prior", Some(protocol::InvocationOutcome::Succeeded)),
                                ("edit", Some(protocol::InvocationOutcome::Denied)),
                                ("disjoint", Some(protocol::InvocationOutcome::Skipped)),
                            ]
                        );
                        continue;
                    }
                    timeout(Duration::from_secs(5), async {
                        while let Some(event) = events.recv().await {
                            if matches!(event, SessionEvent::ToolFinished { ref name, outcome: protocol::InvocationOutcome::Succeeded, .. } if name == "write_file") { break; }
                        }
                    }).await.unwrap();
                    assert_eq!(permission.seen.lock().unwrap().len(), 0);
                    assert_eq!(std::fs::read_to_string(root.join("other")).unwrap(), "X");
                    if tighten {
                        // The disjoint write has completed. Tightening policy while A
                        // waits must not spend an obsolete automatic admission.
                        *live_policy.write().unwrap() = ask;
                        drop(gate);
                        assert!(matches!(
                            timeout(Duration::from_secs(5), job).await.unwrap().unwrap(),
                            ToolBatch::Continue
                        ));
                        let items = chat.items().await.unwrap();
                        assert!(items.iter().any(|row| matches!(row, ConversationItem::ToolResult(result)
                            if result.tool_call_id == "edit" && result.outcome == Some(protocol::InvocationOutcome::Denied))));
                        assert_eq!(permission.seen.lock().unwrap().len(), 0);
                        if directory_slot {
                            assert!(!root.join(target).exists());
                        } else {
                            assert_eq!(std::fs::read_to_string(root.join(target)).unwrap(), "old");
                        }
                    } else if interrupt {
                        token.cancel();
                        assert!(matches!(
                            timeout(Duration::from_secs(5), job).await.unwrap().unwrap(),
                            ToolBatch::Stop(TurnOutcome::Cancelled)
                        ));
                        assert_eq!(permission.seen.lock().unwrap().len(), 0);
                        drop(gate);
                    } else {
                        drop(gate);
                        assert!(matches!(
                            timeout(Duration::from_secs(5), job).await.unwrap().unwrap(),
                            ToolBatch::Continue
                        ));
                        assert_eq!(std::fs::read_to_string(root.join(target)).unwrap(), "new");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn discarded_early_read_does_not_authorize_later_edits() {
        for persist_failure in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a"), "old").unwrap();
            let permission = Arc::new(ScriptedPermission::new([PermissionDecision::Allow]));
            let (ctx, chat) =
                turn_ctx(dir.path().to_path_buf(), permission.clone(), empty_policy()).await;
            let snap = ctx.bridge.snapshot();
            let cancel = CancellationToken::new();
            let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &snap);
            let call = tool_call("early", "read_file", r#"{"file_path":"a"}"#);
            dispatcher.push(call.clone());
            // Wait for the actual read to finish; reconciliation has not happened yet.
            let done = timeout(
                Duration::from_secs(5),
                dispatcher.done_rx.as_mut().unwrap().recv(),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(
                matches!(&done.result, super::TaskOutcome::Finished(result) if result.evidence.is_some())
            );
            assert!(dispatcher.done_tx.send(done).is_ok());
            if persist_failure {
                chat.shutdown_history().await.unwrap();
            }
            let outcome = dispatcher
                .finish_batch(if persist_failure { vec![call] } else { vec![] })
                .await;
            assert_eq!(matches!(outcome, ToolBatch::Stop(_)), persist_failure);
            assert!(ctx.bridge.file_reads().snapshot().is_empty());
            if !persist_failure {
                run_tool_calls(
                    vec![tool_call(
                        "write",
                        "write_file",
                        r#"{"file_path":"a","content":"bad"}"#,
                    )],
                    &ctx,
                    &cancel,
                )
                .await;
                assert!(permission.seen.lock().unwrap().is_empty());
            }
            assert_eq!(
                std::fs::read_to_string(dir.path().join("a")).unwrap(),
                "old"
            );
        }
    }

    #[test]
    fn mutation_lock_key_maps_all_tools_accurately() {
        let cwd = std::path::Path::new("/workspace");
        let norm_ws = tools::normalize_path(cwd.to_path_buf())
            .to_string_lossy()
            .into_owned();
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
        let edit_file = snapshot.get("edit_file").unwrap();
        let bash = snapshot.get("bash").unwrap();
        let kill_task = snapshot.get("kill_task").unwrap();
        let get_task_output = snapshot.get("get_task_output").unwrap();
        let todo_write = snapshot.get("todo_write").unwrap();

        // 1. read_file
        let key = super::mutation_lock_key(
            &read_file,
            cwd,
            &serde_json::json!({"file_path":"src/a.rs"}),
            false,
        );
        assert_eq!(key, super::MutationLockKey::SharedPath(norm("src/a.rs")));
        assert!(!super::must_join_on_cancel("read_file", &key));

        let key = super::mutation_lock_key(&read_file, cwd, &serde_json::json!({}), false);
        assert_eq!(key, super::MutationLockKey::None);
        assert!(!super::must_join_on_cancel("read_file", &key));

        let key =
            super::mutation_lock_key(&read_file, cwd, &serde_json::json!({"file_path":""}), false);
        assert_eq!(key, super::MutationLockKey::None);
        assert!(!super::must_join_on_cancel("read_file", &key));

        // 2. list_dir
        let key = super::mutation_lock_key(
            &list_dir,
            cwd,
            &serde_json::json!({"file_path":"src"}),
            false,
        );
        assert_eq!(key, super::MutationLockKey::SharedPath(norm("src")));
        assert!(!super::must_join_on_cancel("list_dir", &key));

        let key = super::mutation_lock_key(&list_dir, cwd, &serde_json::json!({}), false);
        assert_eq!(key, super::MutationLockKey::None);
        assert!(!super::must_join_on_cancel("list_dir", &key));

        let key =
            super::mutation_lock_key(&list_dir, cwd, &serde_json::json!({"file_path":""}), false);
        assert_eq!(key, super::MutationLockKey::SharedPath(norm_ws.clone()));
        assert!(!super::must_join_on_cancel("list_dir", &key));

        // 3. grep
        let key = super::mutation_lock_key(
            &grep,
            cwd,
            &serde_json::json!({"pattern":"x","path":"src"}),
            false,
        );
        assert_eq!(key, super::MutationLockKey::SharedPath(norm("src")));
        assert!(!super::must_join_on_cancel("grep", &key));

        let key = super::mutation_lock_key(&grep, cwd, &serde_json::json!({"pattern":"x"}), false);
        assert_eq!(key, super::MutationLockKey::SharedPath(norm_ws.clone()));
        assert!(!super::must_join_on_cancel("grep", &key));

        let key = super::mutation_lock_key(
            &grep,
            cwd,
            &serde_json::json!({"pattern":"x","path":""}),
            false,
        );
        assert_eq!(key, super::MutationLockKey::SharedPath(norm_ws.clone()));
        assert!(!super::must_join_on_cancel("grep", &key));

        // 4. write_file & edit_file
        let key = super::mutation_lock_key(
            &write_file,
            cwd,
            &serde_json::json!({"file_path":"a.txt"}),
            false,
        );
        assert_eq!(key, super::MutationLockKey::WritePath(norm("a.txt")));
        assert!(super::must_join_on_cancel("write_file", &key));

        let key = super::mutation_lock_key(&write_file, cwd, &serde_json::json!({}), false);
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::must_join_on_cancel("write_file", &key));

        let key = super::mutation_lock_key(
            &edit_file,
            cwd,
            &serde_json::json!({"file_path":"b.txt"}),
            false,
        );
        assert_eq!(key, super::MutationLockKey::WritePath(norm("b.txt")));
        assert!(super::must_join_on_cancel("edit_file", &key));

        let key =
            super::mutation_lock_key(&edit_file, cwd, &serde_json::json!({"path":"c.txt"}), false);
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::must_join_on_cancel("edit_file", &key));

        let key = super::mutation_lock_key(&edit_file, cwd, &serde_json::json!({}), false);
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::must_join_on_cancel("edit_file", &key));

        // 5. bash, kill_task, MCP, unknown builtin
        let key = super::mutation_lock_key(&bash, cwd, &serde_json::json!({"command":"ls"}), false);
        assert_eq!(key, super::MutationLockKey::SharedRead);
        assert!(super::must_join_on_cancel("bash", &key));

        let key = super::mutation_lock_key(
            &bash,
            cwd,
            &serde_json::json!({"command":"rm -rf tmp"}),
            false,
        );
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::must_join_on_cancel("bash", &key));

        let key = super::mutation_lock_key(&bash, cwd, &serde_json::json!({}), false);
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::must_join_on_cancel("bash", &key));

        let key =
            super::mutation_lock_key(&kill_task, cwd, &serde_json::json!({"task_id":"1"}), false);
        assert_eq!(key, super::MutationLockKey::None);
        assert!(super::must_join_on_cancel("kill_task", &key));

        let mcp_tool = tools::RegisteredTool {
            tool: Arc::new(DummyTool("custom_mcp")),
            origin: ToolOrigin::Mcp {
                server: "srv".into(),
                tool: "custom_mcp".into(),
                config_fingerprint: "fp".into(),
            },
            access: tools::RegistrationAccess::Mcp,
        };
        let key = super::mutation_lock_key(&mcp_tool, cwd, &serde_json::json!({}), false);
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::must_join_on_cancel("custom_mcp", &key));

        let unknown_builtin = tools::RegisteredTool {
            tool: Arc::new(DummyTool("mystery_tool")),
            origin: ToolOrigin::Builtin,
            access: tools::RegistrationAccess::Builtin,
        };
        let key = super::mutation_lock_key(&unknown_builtin, cwd, &serde_json::json!({}), false);
        assert_eq!(key, super::MutationLockKey::Exclusive);
        assert!(super::must_join_on_cancel("mystery_tool", &key));

        // 6. todo_write
        let key = super::mutation_lock_key(&todo_write, cwd, &serde_json::json!({}), false);
        assert_eq!(key, super::MutationLockKey::None);
        assert!(super::must_join_on_cancel("todo_write", &key));

        let key = super::mutation_lock_key(&get_task_output, cwd, &serde_json::json!({}), false);
        assert_eq!(key, super::MutationLockKey::None);
        assert!(!super::must_join_on_cancel("get_task_output", &key));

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
            let tool = snapshot
                .get(name)
                .unwrap_or_else(|| panic!("missing {name}"));
            let key = super::mutation_lock_key(&tool, cwd, &serde_json::json!({}), false);
            assert_eq!(
                key,
                super::MutationLockKey::None,
                "tool {name} should be None"
            );
            assert_eq!(
                super::must_join_on_cancel(name, &key),
                matches!(
                    name,
                    "spawn_agent" | "send_agent_message" | "interrupt_agent"
                ),
                "cancellation policy for {name}"
            );
        }

        // 8. $HOME and ~/ paths share the exact same path lock identity.
        let home = std::path::Path::new("/tmp/tandrio-lock-home-test");
        let write_home_key = super::mutation_lock_key_with_home(
            &edit_file,
            cwd,
            Some(home),
            &serde_json::json!({"file_path": "$HOME/same.txt"}),
            true,
        );
        let read_tilde_key = super::mutation_lock_key_with_home(
            &read_file,
            cwd,
            Some(home),
            &serde_json::json!({"file_path": "~/same.txt"}),
            true,
        );
        let expected_path = home.join("same.txt").to_string_lossy().into_owned();
        assert_eq!(
            write_home_key,
            super::MutationLockKey::WritePath(expected_path.clone())
        );
        assert_eq!(
            read_tilde_key,
            super::MutationLockKey::SharedPath(expected_path.clone())
        );
        assert!(tools::file_paths_overlap(
            std::path::Path::new(&expected_path),
            std::path::Path::new(&expected_path)
        ));

        // Iterate ToolBridge::mvp().tool_definitions() PLUS explicit companion list
        // asserting all hit explicit expected classifications rather than _ => Exclusive
        let mvp_defs = ToolBridge::mvp().tool_definitions();
        assert_eq!(mvp_defs.len(), 12);
        for def in &mvp_defs {
            let tool = snapshot.get(&def.name).unwrap();
            let key = super::mutation_lock_key(&tool, cwd, &serde_json::json!({}), false);
            match def.name.as_str() {
                "read_file" | "list_dir" | "todo_write" | "get_task_output" | "kill_task"
                | "ask_user" | "tool_search" | "tool_call" => {
                    assert_eq!(key, super::MutationLockKey::None);
                }
                "grep" => {
                    assert_eq!(key, super::MutationLockKey::SharedPath(norm_ws.clone()));
                }
                "write_file" | "edit_file" | "bash" => {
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
            let key = super::mutation_lock_key(&tool, cwd, &serde_json::json!({}), false);
            assert_eq!(
                key,
                super::MutationLockKey::None,
                "{name} must classify as None"
            );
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
            seed_visible_text(&ctx, "a.txt", "OLD");
            let batch = run_tool_calls(
                vec![
                    tool_call("baseline", "read_file", r#"{"file_path":"a.txt"}"#),
                    tool_call(
                        &format!("w_{i}"),
                        "write_file",
                        r#"{"file_path":"a.txt","content":"NEW"}"#,
                    ),
                    tool_call(&format!("r_{i}"), "read_file", r#"{"file_path":"a.txt"}"#),
                ],
                &ctx,
                &CancellationToken::new(),
            )
            .await;
            assert!(matches!(batch, ToolBatch::Continue));
            let results = tool_results(&chat.items().await.unwrap());
            assert_eq!(results.len(), 3);
            assert!(
                results[2].contains("NEW"),
                "read_file must observe NEW on iteration {i}, got: {}",
                results[2]
            );
            assert!(
                !results[2].contains("OLD"),
                "read_file must not observe OLD on iteration {i}"
            );
            drop(ctx);
            chat.shutdown_history().await.unwrap();
        }
    }

    #[tokio::test]
    async fn read_write_read_same_path_observes_sequential_versions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "V1").unwrap();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        seed_visible_text(&ctx, "a.txt", "V1");
        let batch = run_tool_calls(
            vec![
                tool_call("r1", "read_file", r#"{"file_path":"a.txt"}"#),
                tool_call(
                    "w1",
                    "write_file",
                    r#"{"file_path":"a.txt","content":"V2"}"#,
                ),
                tool_call("r2", "read_file", r#"{"file_path":"a.txt"}"#),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(batch, ToolBatch::Continue));
        let results = tool_results(&chat.items().await.unwrap());
        assert_eq!(results.len(), 3);
        assert!(
            results[0].contains("V1"),
            "slot 0 must observe V1, got: {}",
            results[0]
        );
        assert!(
            results[2].contains("V2"),
            "slot 2 must observe V2, got: {}",
            results[2]
        );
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
                        tool_call("c1", "write_file", r#"{"file_path":"a.txt","content":"A"}"#),
                        tool_call("c2", "read_file", r#"{"file_path":"b.txt"}"#),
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
        let (ctx, chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;
        let batch = run_tool_calls(
            vec![
                tool_call(
                    "c1",
                    "bash",
                    r#"{"command":"sleep 0.08 && printf AFTER_BASH > a.txt"}"#,
                ),
                tool_call("c2", "read_file", r#"{"file_path":"a.txt"}"#),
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
        let (ctx, _chat) = turn_ctx(dir.path().to_path_buf(), permission, empty_policy()).await;

        let guard = ctx.bridge.file_op_lock().wait_for_path(&norm_a).await;

        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let batch_handle = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                run_tool_calls(
                    vec![tool_call("c1", "read_file", r#"{"file_path":"a.txt"}"#)],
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_inflight_read_file_aborts_promptly_and_releases_lock() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let file_path = cwd.join("test.txt");
        std::fs::write(&file_path, "blocked\n").unwrap();
        let norm_path = tools::normalize_path(file_path.clone())
            .to_string_lossy()
            .into_owned();
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let permission = Arc::new(ScriptedPermission::new([]));
        let lock = tools::FileOpLock::new();
        let files = Arc::new(
            GatedFileBackend::new(&cwd, lock.clone()).with_read_barrier(release_rx, false),
        );
        let (commands, _) = MockCommandBackend::new();
        let (ctx, _chat, mut event_rx) = turn_ctx_with_backends(
            cwd,
            permission,
            Some(files),
            Arc::new(commands),
            lock,
            false,
        )
        .await;

        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let file_str = file_path.to_str().unwrap();
        let batch_handle = tokio::spawn({
            let ctx = ctx.clone();
            let file_arg = format!(r#"{{"file_path":"{file_str}"}}"#);
            async move {
                run_tool_calls(
                    vec![tool_call("c1", "read_file", &file_arg)],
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
        assert!(
            started,
            "ToolStarted must arrive proving read_file is blocked on barrier"
        );

        cancel.cancel();

        let batch = timeout(Duration::from_millis(500), batch_handle)
            .await
            .expect("batch must finish promptly")
            .unwrap();
        assert!(matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)));

        // BEFORE calling release_tx.send(true), assert timeout(200ms, ctx.bridge.file_op_lock().wait_for_path(&norm_path)) succeeds
        let reacquired = timeout(
            Duration::from_millis(200),
            ctx.bridge.file_op_lock().wait_for_path(&norm_path),
        )
        .await;
        assert!(
            reacquired.is_ok(),
            "external FileOpLockReleaser must release lock before barrier release"
        );

        let _ = release_tx.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stream_dispatcher_abort_discard_releases_inflight_read_lock() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let file_path = cwd.join("test.txt");
        std::fs::write(&file_path, "blocked\n").unwrap();
        let norm_path = tools::normalize_path(file_path.clone())
            .to_string_lossy()
            .into_owned();
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        let permission = Arc::new(ScriptedPermission::new([]));
        let lock = tools::FileOpLock::new();
        let files = Arc::new(
            GatedFileBackend::new(&cwd, lock.clone()).with_read_barrier(release_rx, false),
        );
        let (commands, _) = MockCommandBackend::new();
        let (ctx, _chat, mut event_rx) = turn_ctx_with_backends(
            cwd,
            permission,
            Some(files),
            Arc::new(commands),
            lock,
            false,
        )
        .await;

        let cancel = CancellationToken::new();
        let tools = ctx.bridge.snapshot();
        let mut dispatcher = StreamToolDispatcher::new(&ctx, &cancel, &tools);

        let file_str = file_path.to_str().unwrap();
        dispatcher.push(tool_call(
            "c1",
            "read_file",
            &format!(r#"{{"file_path":"{file_str}"}}"#),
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
        assert!(discarded.contains_key("c1"));

        // BEFORE calling release_tx.send(true), assert timeout(200ms, ctx.bridge.file_op_lock().wait_for_path(&norm_path)) succeeds
        let reacquired = timeout(
            Duration::from_millis(200),
            ctx.bridge.file_op_lock().wait_for_path(&norm_path),
        )
        .await;
        assert!(
            reacquired.is_ok(),
            "abort_discard must release lock before barrier release"
        );

        let _ = release_tx.send(true);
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
                self.seen_turn_ids.lock().unwrap().push(ctx.turn_id.clone());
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
                super::mutation_lock_key(&reg, std::path::Path::new("."), &empty, false),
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

        seed_visible_text(&ctx, "docs/secret.txt", "top-secret");
        // First write_file gets AllowSession -> grants locally & succeeds; second uses grant without prompting; turn_probe reads turn_id.
        run_tool_calls(
            vec![
                tool_call(
                    "baseline",
                    "read_file",
                    r#"{"file_path":"docs/secret.txt"}"#,
                ),
                tool_call(
                    "c1",
                    "write_file",
                    r#"{"file_path":"docs/secret.txt","content":"updated-1"}"#,
                ),
            ],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        run_tool_calls(
            vec![
                tool_call(
                    "c2",
                    "write_file",
                    r#"{"file_path":"docs/secret.txt","content":"updated-2"}"#,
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
        assert_eq!(
            std::fs::read_to_string(docs.join("secret.txt")).unwrap(),
            "updated-2"
        );
        assert_eq!(r1[3], "probed");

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
            vec![tool_call(
                "c4",
                "read_file",
                r#"{"file_path":"docs/secret.txt"}"#,
            )],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        let r2 = tool_results(&chat.items().await.unwrap());
        assert!(
            r2[4].contains("permission denied"),
            "live_root_policy Deny must override local grant and bypass: {}",
            r2[4]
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
        chat.shutdown_history().await.unwrap();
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
                tool_call("w1", "read_file", r#"{"file_path":"docs/gated.txt"}"#),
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

    #[test]
    fn tool_search_preserves_over_max_display_bytes_and_replays_review() {
        let large_params = serde_json::json!({
            "type": "object",
            "properties": {
                "blob": { "type": "string", "description": "x".repeat(MAX_DISPLAY_BYTES + 2048) }
            }
        });
        let block1 = serde_json::json!({
            "name": "docs__first",
            "description": "first",
            "serverName": "docs",
            "parameters": large_params
        });
        let block2 = serde_json::json!({
            "name": "docs__last",
            "description": "last",
            "serverName": "docs",
            "parameters": { "type": "object", "properties": { "n": { "type": "integer" } } }
        });
        let prompt_text = format!(
            "<functions>\n<function>{}</function>\n<function>{}</function>\n</functions>",
            tools::escape_json_tag_chars(&block1.to_string()),
            tools::escape_json_tag_chars(&block2.to_string()),
        );
        assert!(prompt_text.len() > MAX_DISPLAY_BYTES);

        let executed = super::ExecutedCall::from_result(
            "tool_search",
            tools::ToolRunResult::new(true, prompt_text.clone(), "found 2"),
            &tools::ToolOrigin::Builtin,
            &serde_json::json!({ "query": "select:docs__first,docs__last" }),
        );
        assert!(!executed.content_truncated);
        assert_eq!(executed.content, prompt_text);

        let reviewed = tools::ReviewedDeclarations::default();
        let items = vec![
            protocol::ConversationItem::assistant(
                "",
                vec![protocol::ToolCall {
                    id: "c-large".into(),
                    name: "tool_search".into(),
                    arguments: r#"{"query":"select:docs__first,docs__last"}"#.into(),
                }],
            ),
            protocol::ConversationItem::ToolResult(protocol::ToolResultItem {
                tool_call_id: "c-large".into(),
                content: executed.content,
                images: vec![],
                ok: Some(true),
                outcome: Some(protocol::InvocationOutcome::Succeeded),
                display: None,
                control: None,
            }),
        ];
        reviewed.sync_from_items(&items);
        assert!(reviewed.get("docs__first").is_some());
        assert!(reviewed.get("docs__last").is_some());
    }

    fn init_temp_git_repo(dir: &std::path::Path) {
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .expect("git init should run");
        assert!(status.success(), "git init failed");
    }

    fn set_temp_git_config(dir: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("config")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git config should run");
        assert!(status.success(), "git config {args:?} failed");
    }

    struct MockSpawnedCommand {
        command: String,
        capture_shell_state: bool,
        release_tx: tokio::sync::oneshot::Sender<()>,
    }

    struct MockCommandHandle {
        release_rx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        cancel: CancellationToken,
        active: Arc<std::sync::atomic::AtomicUsize>,
        released: Arc<std::sync::atomic::AtomicUsize>,
        release_entered_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
        release_allow: Option<tokio::sync::watch::Receiver<bool>>,
    }

    #[async_trait]
    impl tools::CommandHandle for MockCommandHandle {
        async fn output(
            &self,
            cursor: Option<tools::OutputCursor>,
        ) -> tools::BackendResult<tools::CommandOutput> {
            let view = if cursor.is_some() {
                tools::OutputView::Chunk
            } else {
                tools::OutputView::Snapshot
            };
            Ok(tools::CommandOutput::empty(view))
        }

        async fn wait(&self) -> tools::BackendResult<tools::CommandExit> {
            Ok(self.wait_completion().await?.exit)
        }

        async fn wait_completion(&self) -> tools::BackendResult<tools::CommandCompletion> {
            let rx = self.release_rx.lock().await.take();
            let cancelled = match rx {
                Some(rx) => tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => true,
                    _ = rx => false,
                },
                None => self.cancel.is_cancelled(),
            };
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(tools::CommandCompletion {
                exit: tools::CommandExit {
                    code: (!cancelled).then_some(0),
                    signal: None,
                    timed_out: false,
                    cancelled,
                    shell: None,
                },
                output_failed: false,
            })
        }

        fn request_kill(&self) {
            self.cancel.cancel();
        }

        async fn kill(&self) -> tools::BackendResult<()> {
            self.cancel.cancel();
            Ok(())
        }

        async fn release(&self) -> tools::BackendResult<()> {
            if let Some(tx) = &self.release_entered_tx {
                let _ = tx.send(());
            }
            if let Some(rx) = &self.release_allow {
                let mut rx = rx.clone();
                let _ = rx.wait_for(|&allowed| allowed).await;
            }
            self.released.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct MockCommandBackend {
        spawns_tx: tokio::sync::mpsc::UnboundedSender<MockSpawnedCommand>,
        active: Arc<std::sync::atomic::AtomicUsize>,
        max_active: Arc<std::sync::atomic::AtomicUsize>,
        released: Arc<std::sync::atomic::AtomicUsize>,
        release_entered_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
        release_allow: Option<tokio::sync::watch::Receiver<bool>>,
    }

    impl MockCommandBackend {
        fn new() -> (
            Self,
            tokio::sync::mpsc::UnboundedReceiver<MockSpawnedCommand>,
        ) {
            let (spawns_tx, spawns_rx) = tokio::sync::mpsc::unbounded_channel();
            (
                Self {
                    spawns_tx,
                    active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    max_active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    released: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    release_entered_tx: None,
                    release_allow: None,
                },
                spawns_rx,
            )
        }

        fn with_release_gate(
            mut self,
            entered_tx: tokio::sync::mpsc::UnboundedSender<()>,
            allow_rx: tokio::sync::watch::Receiver<bool>,
        ) -> Self {
            self.release_entered_tx = Some(entered_tx);
            self.release_allow = Some(allow_rx);
            self
        }
    }

    #[async_trait]
    impl tools::CommandBackend for MockCommandBackend {
        fn accepts_shell_wrapper(&self) -> bool {
            false
        }

        fn is_native(&self) -> bool {
            true
        }

        fn readonly_env_policy(&self) -> tools::ReadonlyEnvPolicy {
            tools::ReadonlyEnvPolicy::InheritsHostProcess
        }

        async fn spawn(
            &self,
            spec: tools::CommandSpec,
            cancel: CancellationToken,
        ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
            let prev = self.active.fetch_add(1, Ordering::SeqCst);
            self.max_active.fetch_max(prev + 1, Ordering::SeqCst);
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let _ = self.spawns_tx.send(MockSpawnedCommand {
                command: spec.command,
                capture_shell_state: spec.capture_shell_state,
                release_tx,
            });
            Ok(Arc::new(MockCommandHandle {
                release_rx: tokio::sync::Mutex::new(Some(release_rx)),
                cancel,
                active: Arc::clone(&self.active),
                released: Arc::clone(&self.released),
                release_entered_tx: self.release_entered_tx.clone(),
                release_allow: self.release_allow.clone(),
            }))
        }
    }

    struct WriteGate {
        suffix: String,
        entered_tx: tokio::sync::oneshot::Sender<()>,
        release_rx: tokio::sync::watch::Receiver<bool>,
    }

    enum ReadGateMode {
        Delay(Duration),
        Barrier {
            release_rx: tokio::sync::watch::Receiver<bool>,
            honor_cancel: bool,
        },
    }

    struct GatedFileBackend {
        inner: tools::NativeFileBackend,
        write_gate: Mutex<Option<WriteGate>>,
        write_count: std::sync::atomic::AtomicUsize,
        read_mode: Option<ReadGateMode>,
    }

    impl GatedFileBackend {
        fn new(cwd: &std::path::Path, lock: tools::FileOpLock) -> Self {
            let workspace =
                protocol::WorkspaceIdentity::new("native".into(), cwd.to_path_buf(), vec![])
                    .unwrap();
            Self {
                inner: tools::NativeFileBackend::new(workspace, empty_policy(), lock),
                write_gate: Mutex::new(None),
                write_count: std::sync::atomic::AtomicUsize::new(0),
                read_mode: None,
            }
        }

        fn with_read_delay(mut self, delay: Duration) -> Self {
            self.read_mode = Some(ReadGateMode::Delay(delay));
            self
        }

        fn with_read_barrier(
            mut self,
            release_rx: tokio::sync::watch::Receiver<bool>,
            honor_cancel: bool,
        ) -> Self {
            self.read_mode = Some(ReadGateMode::Barrier {
                release_rx,
                honor_cancel,
            });
            self
        }

        fn arm_write_gate(
            &self,
            suffix: &str,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::watch::Sender<bool>,
        ) {
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::watch::channel(false);
            *self.write_gate.lock().unwrap() = Some(WriteGate {
                suffix: suffix.to_string(),
                entered_tx,
                release_rx,
            });
            (entered_rx, release_tx)
        }

        async fn wait_read_gate(
            &self,
            op: &tools::BackendOperationContext,
        ) -> Result<(), Box<tools::BackendError>> {
            match &self.read_mode {
                Some(ReadGateMode::Delay(delay)) => {
                    tokio::select! {
                        _ = tokio::time::sleep(*delay) => {}
                        _ = op.cancel.cancelled() => return Err(Box::new(tools::BackendError::cancelled())),
                    }
                }
                Some(ReadGateMode::Barrier {
                    release_rx,
                    honor_cancel,
                }) => {
                    let mut rx = release_rx.clone();
                    if *honor_cancel {
                        tokio::select! {
                            biased;
                            _ = op.cancel.cancelled() => return Err(Box::new(tools::BackendError::cancelled())),
                            _ = rx.wait_for(|v| *v) => {}
                        }
                    } else {
                        let _ = rx.wait_for(|v| *v).await;
                    }
                }
                None => {}
            }
            Ok(())
        }
    }

    #[async_trait]
    impl tools::FileBackend for GatedFileBackend {
        fn authority(&self) -> tools::BackendAuthorityId {
            self.inner.authority()
        }

        fn supports_conditional_create(&self) -> bool {
            self.inner.supports_conditional_create()
        }

        async fn resolve_for_create(
            &self,
            path: &std::path::Path,
            op: &tools::BackendOperationContext,
        ) -> tools::BackendResult<tools::PathIdentity> {
            self.inner.resolve_for_create(path, op).await
        }

        fn matches_approved_create(
            &self,
            resolved: &tools::PathIdentity,
            approved: &std::path::Path,
        ) -> bool {
            self.inner.matches_approved_create(resolved, approved)
        }

        fn matches_approved_identity(
            &self,
            resolved: &tools::PathIdentity,
            approved: &tools::PathIdentity,
        ) -> bool {
            self.inner.matches_approved_identity(resolved, approved)
        }

        async fn is_absent_for_write(
            &self,
            path: &tools::PathIdentity,
            op: &tools::BackendOperationContext,
        ) -> tools::BackendResult<bool> {
            self.inner.is_absent_for_write(path, op).await
        }

        fn disk_edit(&self) -> bool {
            self.inner.disk_edit()
        }

        async fn resolve(
            &self,
            path: &std::path::Path,
            intent: tools::FileIntent,
            op: &tools::BackendOperationContext,
        ) -> tools::BackendResult<tools::PathIdentity> {
            self.inner.resolve(path, intent, op).await
        }

        async fn read_text(
            &self,
            path: &tools::PathIdentity,
            op: &tools::BackendOperationContext,
        ) -> tools::BackendResult<tools::TextSnapshot> {
            self.wait_read_gate(op).await?;
            self.inner.read_text(path, op).await
        }

        async fn write_text(
            &self,
            path: &tools::PathIdentity,
            text: &str,
            precondition: tools::WritePrecondition,
            op: &tools::BackendOperationContext,
        ) -> tools::BackendResult<tools::WriteReceipt> {
            let matched = {
                let mut guard = self.write_gate.lock().unwrap();
                if guard
                    .as_ref()
                    .is_some_and(|gate| path.logical_path.ends_with(&gate.suffix))
                {
                    guard.take()
                } else {
                    None
                }
            };
            if let Some(mut gate) = matched {
                let _ = gate.entered_tx.send(());
                let _ = gate.release_rx.wait_for(|&allowed| allowed).await;
            }
            let receipt = self.inner.write_text(path, text, precondition, op).await?;
            self.write_count.fetch_add(1, Ordering::SeqCst);
            Ok(receipt)
        }

        async fn read_binary(
            &self,
            path: &tools::PathIdentity,
            op: &tools::BackendOperationContext,
        ) -> tools::BackendResult<Vec<u8>> {
            self.wait_read_gate(op).await?;
            self.inner.read_binary(path, op).await
        }

        async fn read_image(
            &self,
            path: &tools::PathIdentity,
            op: &tools::BackendOperationContext,
        ) -> tools::BackendResult<Option<Vec<u8>>> {
            self.inner.read_image(path, op).await
        }

        async fn list_dir(
            &self,
            path: &tools::PathIdentity,
            op: &tools::BackendOperationContext,
        ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
            self.inner.list_dir(path, op).await
        }
    }

    async fn wait_for_recorded_event(
        event_rx: &mut SessionEventReceiver,
        seen: &mut Vec<SessionEvent>,
        description: &str,
        mut pred: impl FnMut(&SessionEvent) -> bool,
    ) {
        if seen.iter().any(&mut pred) {
            return;
        }
        timeout(Duration::from_secs(5), async {
            while let Some(event) = event_rx.recv().await {
                let matched = pred(&event);
                seen.push(event);
                if matched {
                    return;
                }
            }
            panic!("event channel closed before observing: {description}");
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for event: {description}"));
    }

    async fn wait_for_prepared_ids(
        event_rx: &mut SessionEventReceiver,
        seen: &mut Vec<SessionEvent>,
        expected_count: usize,
    ) -> Vec<String> {
        let prepared_ids = |events: &[SessionEvent]| -> Vec<String> {
            events
                .iter()
                .filter_map(|ev| match ev {
                    SessionEvent::ToolCallPrepared { call_id, .. } => Some(call_id.clone()),
                    _ => None,
                })
                .collect()
        };
        if prepared_ids(seen).len() >= expected_count {
            return prepared_ids(seen);
        }
        timeout(Duration::from_secs(5), async {
            while let Some(event) = event_rx.recv().await {
                seen.push(event);
                let ids = prepared_ids(seen);
                if ids.len() >= expected_count {
                    return ids;
                }
            }
            panic!("event channel closed before {expected_count} ToolCallPrepared events");
        })
        .await
        .expect("timed out waiting for ToolCallPrepared events")
    }

    async fn turn_ctx_with_backends(
        cwd: PathBuf,
        permission: Arc<dyn PermissionHandle>,
        files: Option<Arc<dyn tools::FileBackend>>,
        commands: Arc<dyn tools::CommandBackend>,
        lock: tools::FileOpLock,
        reliable: bool,
    ) -> (TurnCtx, ChatStateHandle, SessionEventReceiver) {
        let (mut ctx, chat, event_rx) =
            turn_ctx_with_events(cwd.clone(), permission, empty_policy()).await;
        let bridge = Arc::new(ToolBridge::mvp_with(files, commands, lock));
        *bridge.shell_state().lock().expect("shell cwd") = tools::ShellState::new(cwd);
        ctx.bridge = bridge;
        if reliable {
            ctx.events =
                ctx.events
                    .with_policy(crate::session::events::EventDeliveryPolicy::Reliable(
                        protocol::ContentBudget::new(1024, 4 * 1024 * 1024),
                    ));
        }
        (ctx, chat, event_rx)
    }

    #[tokio::test]
    async fn readonly_bash_calls_execute_in_parallel_and_with_read_file() {
        let _env_guard = host_env_lock().read().await;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        init_temp_git_repo(&cwd);
        std::fs::write(cwd.join("a.txt"), "READ_OK").unwrap();

        let (backend, mut spawns_rx) = MockCommandBackend::new();
        let backend = Arc::new(backend);
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, chat, mut event_rx) = turn_ctx_with_backends(
            cwd,
            permission,
            None,
            backend.clone(),
            tools::FileOpLock::new(),
            true,
        )
        .await;
        ctx.bridge.shell_state().lock().unwrap().exports =
            "export PATH='/usr/bin:/bin:/usr/local/bin'\n".to_string();

        let batch_handle = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                run_tool_calls(
                    vec![
                        tool_call(
                            "b1",
                            "bash",
                            r#"{"command":"git --no-optional-locks status"}"#,
                        ),
                        tool_call("b2", "bash", r#"{"command":"git diff --cached"}"#),
                        tool_call("r1", "read_file", r#"{"file_path":"a.txt"}"#),
                    ],
                    &ctx,
                    &CancellationToken::new(),
                )
                .await
            }
        });

        let first = timeout(Duration::from_secs(5), spawns_rx.recv())
            .await
            .expect("first bash spawn timed out")
            .expect("first bash spawn");
        let second = timeout(Duration::from_secs(5), spawns_rx.recv())
            .await
            .expect("second bash spawn timed out while first was held")
            .expect("second bash spawn");

        assert_eq!(first.command, "git --no-optional-locks status");
        assert_eq!(second.command, "git diff --cached");
        assert!(
            !first.capture_shell_state && !second.capture_shell_state,
            "both read-only bash calls must run with read_only_bash=true (capture_shell_state=false)"
        );
        assert_eq!(
            backend.active.load(Ordering::SeqCst),
            2,
            "both SharedRead bash calls must be active in CommandBackend::spawn concurrently"
        );

        let mut seen = Vec::new();
        let ids = wait_for_prepared_ids(&mut event_rx, &mut seen, 3).await;
        let r1_id = &ids[2];
        wait_for_recorded_event(&mut event_rx, &mut seen, "read_file finished", |ev| {
            matches!(
                ev,
                SessionEvent::ToolFinished {
                    call_id,
                    outcome: protocol::InvocationOutcome::Succeeded,
                    ..
                } if call_id == r1_id
            )
        })
        .await;

        let _ = first.release_tx.send(());
        let _ = second.release_tx.send(());

        let batch = timeout(Duration::from_secs(5), batch_handle)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(batch, ToolBatch::Continue));
        assert_eq!(backend.max_active.load(Ordering::SeqCst), 2);
        let results = tool_results(&chat.items().await.unwrap());
        assert_eq!(results.len(), 3);
        assert!(results[2].contains("READ_OK"), "{}", results[2]);
    }

    #[tokio::test]
    async fn mutating_or_unknown_bash_serializes_exclusively() {
        // Case A: [bash("python3 -c pass"), bash("ls")]
        {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            let (backend, mut spawns_rx) = MockCommandBackend::new();
            let backend = Arc::new(backend);
            let permission = Arc::new(AtomicPermission::allow_all());
            let (ctx, _chat, mut event_rx) = turn_ctx_with_backends(
                cwd,
                permission,
                None,
                backend.clone(),
                tools::FileOpLock::new(),
                true,
            )
            .await;

            let batch_handle = tokio::spawn({
                let ctx = ctx.clone();
                async move {
                    run_tool_calls(
                        vec![
                            tool_call("c1", "bash", r#"{"command":"python3 -c pass"}"#),
                            tool_call("c2", "bash", r#"{"command":"ls"}"#),
                        ],
                        &ctx,
                        &CancellationToken::new(),
                    )
                    .await
                }
            });

            let first = timeout(Duration::from_secs(5), spawns_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first.command, "python3 -c pass");
            assert!(first.capture_shell_state);

            let mut seen = Vec::new();
            let ids = wait_for_prepared_ids(&mut event_rx, &mut seen, 2).await;
            let c2_id = &ids[1];
            wait_for_recorded_event(&mut event_rx, &mut seen, "c2 waiting lock", |ev| {
                matches!(
                    ev,
                    SessionEvent::ToolPhaseChanged {
                        call_id,
                        phase: protocol::InvocationPhase::WaitingForExecution,
                    } if call_id == c2_id
                )
            })
            .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(
                spawns_rx.try_recv().is_err(),
                "ls must not enter CommandBackend::spawn while Exclusive python3 call is active"
            );

            let _ = first.release_tx.send(());
            let second = timeout(Duration::from_secs(5), spawns_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(second.command, "ls");
            assert!(
                second.capture_shell_state,
                "ls behind unfinished Exclusive bash conservatively serializes with shell state capture"
            );
            let _ = second.release_tx.send(());

            let batch = timeout(Duration::from_secs(5), batch_handle)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(batch, ToolBatch::Continue));
            assert_eq!(backend.max_active.load(Ordering::SeqCst), 1);
        }

        // Case B: [bash("rm -f tmp"), read_file("a.txt")]
        {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            std::fs::write(cwd.join("a.txt"), "FILE_DATA").unwrap();
            let (backend, mut spawns_rx) = MockCommandBackend::new();
            let backend = Arc::new(backend);
            let permission = Arc::new(AtomicPermission::allow_all());
            let (ctx, chat, mut event_rx) = turn_ctx_with_backends(
                cwd,
                permission,
                None,
                backend.clone(),
                tools::FileOpLock::new(),
                true,
            )
            .await;

            let batch_handle = tokio::spawn({
                let ctx = ctx.clone();
                async move {
                    run_tool_calls(
                        vec![
                            tool_call("c1", "bash", r#"{"command":"rm -f tmp"}"#),
                            tool_call("r1", "read_file", r#"{"file_path":"a.txt"}"#),
                        ],
                        &ctx,
                        &CancellationToken::new(),
                    )
                    .await
                }
            });

            let first = timeout(Duration::from_secs(5), spawns_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first.command, "rm -f tmp");
            assert!(first.capture_shell_state);

            let mut seen = Vec::new();
            let ids = wait_for_prepared_ids(&mut event_rx, &mut seen, 2).await;
            let r1_id = &ids[1];
            wait_for_recorded_event(&mut event_rx, &mut seen, "r1 waiting lock", |ev| {
                matches!(
                    ev,
                    SessionEvent::ToolPhaseChanged {
                        call_id,
                        phase: protocol::InvocationPhase::WaitingForExecution,
                    } if call_id == r1_id
                )
            })
            .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            while let Ok(ev) = event_rx.try_recv() {
                seen.push(ev);
            }
            assert!(
                !seen.iter().any(|ev| matches!(
                    ev,
                    SessionEvent::ToolStarted { call_id, .. } if call_id == r1_id
                )),
                "read_file must not start while Exclusive rm call holds FileOpLock"
            );

            let _ = first.release_tx.send(());
            wait_for_recorded_event(&mut event_rx, &mut seen, "r1 finished", |ev| {
                matches!(
                    ev,
                    SessionEvent::ToolFinished { call_id, .. } if call_id == r1_id
                )
            })
            .await;

            let batch = timeout(Duration::from_secs(5), batch_handle)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(batch, ToolBatch::Continue));
            let results = tool_results(&chat.items().await.unwrap());
            assert_eq!(results.len(), 2);
            assert!(results[1].contains("FILE_DATA"), "{}", results[1]);
        }
    }

    #[tokio::test]
    async fn same_batch_mutating_slot_fences_git_probe_and_rw_order() {
        // 1. [write_file("a.txt", "V2"), bash("cat a.txt")] -> cat runs after write and observes "V2"
        {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            std::fs::write(cwd.join("a.txt"), "V1").unwrap();
            let lock = tools::FileOpLock::new();
            let files = Arc::new(GatedFileBackend::new(&cwd, lock.clone()));
            let permission = Arc::new(AtomicPermission::allow_all());
            let (ctx, chat, mut event_rx) = turn_ctx_with_backends(
                cwd,
                permission,
                Some(files.clone()),
                Arc::new(tools::NativeCommandBackend::new()),
                lock,
                false,
            )
            .await;

            // Prime FileReadState so write_file can overwrite existing a.txt.
            let prime = run_tool_calls(
                vec![tool_call("p1", "read_file", r#"{"file_path":"a.txt"}"#)],
                &ctx,
                &CancellationToken::new(),
            )
            .await;
            assert!(matches!(prime, ToolBatch::Continue));
            submit_read_results(&ctx).await;

            let (entered_rx, release_tx) = files.arm_write_gate("a.txt");
            let batch_handle = tokio::spawn({
                let ctx = ctx.clone();
                async move {
                    run_tool_calls(
                        vec![
                            tool_call(
                                "w1",
                                "write_file",
                                r#"{"file_path":"a.txt","content":"V2"}"#,
                            ),
                            tool_call("b1", "bash", r#"{"command":"cat a.txt"}"#),
                        ],
                        &ctx,
                        &CancellationToken::new(),
                    )
                    .await
                }
            });

            timeout(Duration::from_secs(5), entered_rx)
                .await
                .unwrap()
                .unwrap();
            let mut seen = Vec::new();
            wait_for_recorded_event(&mut event_rx, &mut seen, "b1 waiting lock", |ev| {
                matches!(
                    ev,
                    SessionEvent::ToolPhaseChanged {
                        call_id,
                        phase: protocol::InvocationPhase::WaitingForExecution,
                    } if call_id == "b1"
                )
            })
            .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            while let Ok(ev) = event_rx.try_recv() {
                seen.push(ev);
            }
            assert!(
                !seen.iter().any(|ev| matches!(
                    ev,
                    SessionEvent::ToolStarted { call_id, .. } if call_id == "b1"
                )),
                "bash(cat a.txt) must wait for write_file lock before starting"
            );

            release_tx.send(true).unwrap();
            let batch = timeout(Duration::from_secs(5), batch_handle)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(batch, ToolBatch::Continue));
            let results = tool_results(&chat.items().await.unwrap());
            let cat_output = results.last().unwrap();
            assert!(cat_output.contains("V2"), "expected V2, got: {cat_output}");
            assert!(!cat_output.contains("V1"), "unexpected V1: {cat_output}");
        }

        // 2. [bash("cat a.txt"), write_file("a.txt", "V2")] -> cat completes before write_file runs
        {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            std::fs::write(cwd.join("a.txt"), "V1").unwrap();
            let lock = tools::FileOpLock::new();
            let files = Arc::new(GatedFileBackend::new(&cwd, lock.clone()));
            let permission = Arc::new(AtomicPermission::allow_all());
            let (ctx, chat, mut event_rx) = turn_ctx_with_backends(
                cwd.clone(),
                permission,
                Some(files.clone()),
                Arc::new(tools::NativeCommandBackend::new()),
                lock,
                false,
            )
            .await;

            let prime = run_tool_calls(
                vec![tool_call("p1", "read_file", r#"{"file_path":"a.txt"}"#)],
                &ctx,
                &CancellationToken::new(),
            )
            .await;
            assert!(matches!(prime, ToolBatch::Continue));
            submit_read_results(&ctx).await;
            let writes_before = files.write_count.load(Ordering::SeqCst);
            let mut seen = Vec::new();
            while let Ok(ev) = event_rx.try_recv() {
                seen.push(ev);
            }
            seen.clear();

            let batch = run_tool_calls(
                vec![
                    tool_call("b1", "bash", r#"{"command":"cat a.txt"}"#),
                    tool_call(
                        "w1",
                        "write_file",
                        r#"{"file_path":"a.txt","content":"V2"}"#,
                    ),
                ],
                &ctx,
                &CancellationToken::new(),
            )
            .await;
            assert!(matches!(batch, ToolBatch::Continue));
            while let Ok(ev) = event_rx.try_recv() {
                seen.push(ev);
            }
            let b1_finished_pos = seen
                .iter()
                .position(|ev| matches!(ev, SessionEvent::ToolFinished { call_id, .. } if call_id == "b1"))
                .expect("b1 ToolFinished");
            let w1_started_pos = seen
                .iter()
                .position(
                    |ev| matches!(ev, SessionEvent::ToolStarted { call_id, .. } if call_id == "w1"),
                )
                .expect("w1 ToolStarted");
            assert!(
                b1_finished_pos < w1_started_pos,
                "cat a.txt must finish before write_file starts"
            );
            assert_eq!(files.write_count.load(Ordering::SeqCst), writes_before + 1);
            let results = tool_results(&chat.items().await.unwrap());
            assert!(
                results[1].contains("V1"),
                "cat must read V1: {}",
                results[1]
            );
            assert!(
                !results[1].contains("V2"),
                "cat must not read V2: {}",
                results[1]
            );
            assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).unwrap(), "V2");
        }

        // 3. [bash("cd other_repo"), bash("git diff")] -> git diff sees has_unfinished_mutating_ahead
        //    and classifies as Exclusive without delaying preflight_one
        {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            init_temp_git_repo(&cwd);
            let other_repo = cwd.join("other_repo");
            std::fs::create_dir(&other_repo).unwrap();
            init_temp_git_repo(&other_repo);
            set_temp_git_config(&other_repo, &["diff.external", "/bin/true"]);
            std::fs::write(cwd.join("a.txt"), "A").unwrap();

            let (backend, mut spawns_rx) = MockCommandBackend::new();
            let backend = Arc::new(backend);
            let permission = Arc::new(AtomicPermission::allow_all());
            let (ctx, _chat, mut event_rx) = turn_ctx_with_backends(
                cwd,
                permission,
                None,
                backend.clone(),
                tools::FileOpLock::new(),
                true,
            )
            .await;

            // Direct preflight check: FileWriteOnly downgrades git diff --cached to Exclusive while
            // keeping ls SharedRead; Exclusive downgrades both to Exclusive.
            let tools_snap = ctx.bridge.snapshot();
            let reads = super::committed_reads(&ctx);
            let reviewed = ctx.bridge.reviewed_declarations().snapshot_clone();
            let cancel = CancellationToken::new();
            let super::Preflight::Run(diff_prep) = super::preflight_one(
                super::CallApprovalState::new(),
                &tool_call("chk1", "bash", r#"{"command":"git diff --cached"}"#),
                "chk1",
                &ctx,
                &cancel,
                &tools_snap,
                &reads,
                &reviewed,
                false,
                super::AheadMutation::FileWriteOnly,
                None,
            )
            .await
            else {
                panic!("expected preflight Run for git diff --cached");
            };
            assert_eq!(diff_prep.lock_key, super::MutationLockKey::Exclusive);
            let super::Preflight::Run(ls_prep) = super::preflight_one(
                super::CallApprovalState::new(),
                &tool_call("chk2", "bash", r#"{"command":"ls"}"#),
                "chk2",
                &ctx,
                &cancel,
                &tools_snap,
                &reads,
                &reviewed,
                false,
                super::AheadMutation::FileWriteOnly,
                None,
            )
            .await
            else {
                panic!("expected preflight Run for ls");
            };
            assert_eq!(ls_prep.lock_key, super::MutationLockKey::SharedRead);
            let super::Preflight::Run(ls_excl_prep) = super::preflight_one(
                super::CallApprovalState::new(),
                &tool_call("chk3", "bash", r#"{"command":"ls"}"#),
                "chk3",
                &ctx,
                &cancel,
                &tools_snap,
                &reads,
                &reviewed,
                false,
                super::AheadMutation::Exclusive,
                None,
            )
            .await
            else {
                panic!("expected preflight Run for ls under AheadMutation::Exclusive");
            };
            assert_eq!(ls_excl_prep.lock_key, super::MutationLockKey::Exclusive);

            let batch_handle = tokio::spawn({
                let ctx = ctx.clone();
                async move {
                    run_tool_calls(
                        vec![
                            tool_call("c0", "bash", r#"{"command":"cd other_repo"}"#),
                            tool_call("c1", "bash", r#"{"command":"git diff --cached"}"#),
                            tool_call("c2", "read_file", r#"{"file_path":"a.txt"}"#),
                        ],
                        &ctx,
                        &CancellationToken::new(),
                    )
                    .await
                }
            });

            let first = timeout(Duration::from_secs(5), spawns_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first.command, "cd other_repo");
            assert!(first.capture_shell_state);

            // While c0 is still unfinished, c1's preflight_one completes immediately and reaches WaitingForExecution.
            let mut seen = Vec::new();
            let ids = wait_for_prepared_ids(&mut event_rx, &mut seen, 3).await;
            let c1_id = &ids[1];
            let c2_id = &ids[2];
            wait_for_recorded_event(&mut event_rx, &mut seen, "c1 waiting lock", |ev| {
                matches!(
                    ev,
                    SessionEvent::ToolPhaseChanged {
                        call_id,
                        phase: protocol::InvocationPhase::WaitingForExecution,
                    } if call_id == c1_id
                )
            })
            .await;
            assert!(spawns_rx.try_recv().is_err());

            let _ = first.release_tx.send(());
            let second = timeout(Duration::from_secs(5), spawns_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(second.command, "git diff --cached");
            assert!(
                second.capture_shell_state,
                "git diff --cached behind unfinished cd must classify Exclusive (read_only_bash=false)"
            );

            wait_for_recorded_event(&mut event_rx, &mut seen, "c2 waiting lock", |ev| {
                matches!(
                    ev,
                    SessionEvent::ToolPhaseChanged {
                        call_id,
                        phase: protocol::InvocationPhase::WaitingForExecution,
                    } if call_id == c2_id
                )
            })
            .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            while let Ok(ev) = event_rx.try_recv() {
                seen.push(ev);
            }
            assert!(
                !seen.iter().any(|ev| matches!(
                    ev,
                    SessionEvent::ToolStarted { call_id, .. } if call_id == c2_id
                )),
                "read_file must block behind Exclusive git diff"
            );

            let _ = second.release_tx.send(());
            let batch = timeout(Duration::from_secs(5), batch_handle)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(batch, ToolBatch::Continue));
        }

        // 4. [write_file(".git/config", ...), bash("git diff")] -> fenced before .git/config is written
        {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            init_temp_git_repo(&cwd);
            std::fs::write(cwd.join("a.txt"), "A").unwrap();
            let existing_cfg = std::fs::read_to_string(cwd.join(".git/config")).unwrap();
            let updated_cfg = format!("{existing_cfg}\n[diff]\n\texternal = /bin/true\n");

            let lock = tools::FileOpLock::new();
            let files = Arc::new(GatedFileBackend::new(&cwd, lock.clone()));
            let (backend, mut spawns_rx) = MockCommandBackend::new();
            let backend = Arc::new(backend);
            let permission = Arc::new(AtomicPermission::allow_all());
            let (ctx, _chat, mut event_rx) = turn_ctx_with_backends(
                cwd,
                permission,
                Some(files.clone()),
                backend.clone(),
                lock,
                true,
            )
            .await;

            // Prime FileReadState for .git/config overwrite.
            let prime = run_tool_calls(
                vec![tool_call(
                    "p1",
                    "read_file",
                    r#"{"file_path":".git/config"}"#,
                )],
                &ctx,
                &CancellationToken::new(),
            )
            .await;
            assert!(matches!(prime, ToolBatch::Continue));
            submit_read_results(&ctx).await;
            let mut seen = Vec::new();
            while let Ok(ev) = event_rx.try_recv() {
                seen.push(ev);
            }
            seen.clear();

            let (entered_rx, release_tx) = files.arm_write_gate(".git/config");
            let write_args = serde_json::json!({
                "file_path": ".git/config",
                "content": updated_cfg,
            })
            .to_string();
            let batch_handle = tokio::spawn({
                let ctx = ctx.clone();
                async move {
                    run_tool_calls(
                        vec![
                            tool_call("w0", "write_file", &write_args),
                            tool_call("g1", "bash", r#"{"command":"git diff --cached"}"#),
                            tool_call("r2", "read_file", r#"{"file_path":"a.txt"}"#),
                        ],
                        &ctx,
                        &CancellationToken::new(),
                    )
                    .await
                }
            });

            timeout(Duration::from_secs(5), entered_rx)
                .await
                .unwrap()
                .unwrap();
            // Even before .git/config is updated on disk, g1 completes preflight_one without delay
            // and reaches WaitingForExecution, without entering CommandBackend::spawn yet.
            let ids = wait_for_prepared_ids(&mut event_rx, &mut seen, 3).await;
            let g1_id = &ids[1];
            let r2_id = &ids[2];
            wait_for_recorded_event(&mut event_rx, &mut seen, "g1 waiting lock", |ev| {
                matches!(
                    ev,
                    SessionEvent::ToolPhaseChanged {
                        call_id,
                        phase: protocol::InvocationPhase::WaitingForExecution,
                    } if call_id == g1_id
                )
            })
            .await;
            assert!(spawns_rx.try_recv().is_err());

            release_tx.send(true).unwrap();

            let spawned = timeout(Duration::from_secs(5), spawns_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(spawned.command, "git diff --cached");
            assert!(
                spawned.capture_shell_state,
                "git diff behind unfinished write_file(.git/config) must classify Exclusive"
            );

            wait_for_recorded_event(&mut event_rx, &mut seen, "r2 waiting lock", |ev| {
                matches!(
                    ev,
                    SessionEvent::ToolPhaseChanged {
                        call_id,
                        phase: protocol::InvocationPhase::WaitingForExecution,
                    } if call_id == r2_id
                )
            })
            .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            while let Ok(ev) = event_rx.try_recv() {
                seen.push(ev);
            }
            assert!(
                !seen.iter().any(|ev| matches!(
                    ev,
                    SessionEvent::ToolStarted { call_id, .. } if call_id == r2_id
                )),
                "read_file must block behind Exclusive git diff"
            );

            let _ = spawned.release_tx.send(());
            let batch = timeout(Duration::from_secs(5), batch_handle)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(batch, ToolBatch::Continue));
        }
    }

    #[tokio::test]
    async fn persisted_unsafe_shell_exports_downgrade_readonly_bash_to_exclusive() {
        let _env_guard = host_env_lock().read().await;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        init_temp_git_repo(&cwd);

        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, _chat) = turn_ctx(cwd, permission, empty_policy()).await;

        let tools = ctx.bridge.snapshot();
        let reads = super::committed_reads(&ctx);
        let reviewed = ctx.bridge.reviewed_declarations().snapshot_clone();
        let cancel = CancellationToken::new();

        async fn bash_lock_key(
            id: &str,
            cmd: &str,
            ctx: &TurnCtx,
            cancel: &CancellationToken,
            tools: &tools::ToolSnapshot,
            reads: &super::BatchFileReads,
            reviewed: &tools::ReviewedDeclarations,
        ) -> super::MutationLockKey {
            let args = serde_json::json!({ "command": cmd }).to_string();
            let super::Preflight::Run(prepared) = super::preflight_one(
                super::CallApprovalState::new(),
                &tool_call(id, "bash", &args),
                id,
                ctx,
                cancel,
                tools,
                reads,
                reviewed,
                false,
                super::AheadMutation::None,
                None,
            )
            .await
            else {
                panic!("expected Preflight::Run for {cmd}");
            };
            prepared.lock_key
        }

        ctx.bridge.shell_state().lock().unwrap().exports =
            "export GIT_EXTERNAL_DIFF='/tmp/helper'\n".to_string();
        for (id, cmd) in [("c1", "git diff --cached"), ("c2", "ls")] {
            assert_eq!(
                bash_lock_key(id, cmd, &ctx, &cancel, &tools, &reads, &reviewed).await,
                super::MutationLockKey::Exclusive,
                "unsafe persisted exports must downgrade {cmd} to Exclusive"
            );
        }

        // Malformed non-empty exports must fail closed to Exclusive.
        ctx.bridge.shell_state().lock().unwrap().exports =
            "export BROKEN='unterminated".to_string();
        assert_eq!(
            bash_lock_key("c3", "ls", &ctx, &cancel, &tools, &reads, &reviewed).await,
            super::MutationLockKey::Exclusive,
            "malformed persisted exports must downgrade ls to Exclusive"
        );

        // Non-empty shell_state.cwd pointing to a git repo with diff.external
        // must downgrade git diff --cached to Exclusive while keeping git status SharedRead,
        // and plain git diff must stay Exclusive even when the repo config is clean.
        let external_dir = tempfile::tempdir().unwrap();
        let external_repo = external_dir.path().canonicalize().unwrap();
        init_temp_git_repo(&external_repo);
        set_temp_git_config(&external_repo, &["diff.external", "/tmp/helper"]);
        {
            let state_lock = ctx.bridge.shell_state();
            let mut state = state_lock.lock().unwrap();
            state.exports = "export PATH='/usr/bin:/bin:/usr/local/bin'\n".to_string();
            state.cwd = external_repo;
        }
        assert_eq!(
            bash_lock_key(
                "c4",
                "git diff --cached",
                &ctx,
                &cancel,
                &tools,
                &reads,
                &reviewed
            )
            .await,
            super::MutationLockKey::Exclusive,
            "diff.external in shell_state.cwd must downgrade git diff --cached to Exclusive"
        );
        assert_eq!(
            bash_lock_key("c4b", "git diff", &ctx, &cancel, &tools, &reads, &reviewed).await,
            super::MutationLockKey::Exclusive,
            "working-tree git diff must classify Exclusive"
        );
        assert_eq!(
            bash_lock_key(
                "c5",
                "git --no-optional-locks status",
                &ctx,
                &cancel,
                &tools,
                &reads,
                &reviewed
            )
            .await,
            super::MutationLockKey::SharedRead,
            "git --no-optional-locks status in shell_state.cwd without fsmonitor must remain SharedRead"
        );
        assert_eq!(
            bash_lock_key("c6", "git status", &ctx, &cancel, &tools, &reads, &reviewed).await,
            super::MutationLockKey::Exclusive,
            "plain git status must classify Exclusive"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_concurrent_readonly_bash_terminates_cleanly() {
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            let fifo1 = cwd.join("f1.fifo");
            let fifo2 = cwd.join("f2.fifo");
            mkfifo(&fifo1);
            mkfifo(&fifo2);

            let permission = Arc::new(AtomicPermission::allow_all());
            let (ctx, _chat, _event_rx) =
                turn_ctx_with_events(cwd, permission, empty_policy()).await;
            let cancel = CancellationToken::new();
            let batch_handle = tokio::spawn({
                let ctx = ctx.clone();
                let cancel = cancel.clone();
                async move {
                    run_tool_calls(
                        vec![
                            tool_call("b1", "bash", r#"{"command":"cat f1.fifo"}"#),
                            tool_call("b2", "bash", r#"{"command":"cat f2.fifo"}"#),
                        ],
                        &ctx,
                        &cancel,
                    )
                    .await
                }
            });

            let mut spawned_ids = timeout(Duration::from_secs(5), async {
                loop {
                    let calls = ctx.bridge.bash.active_calls();
                    if calls.len() == 2 {
                        break calls;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("both read-only bash calls must spawn concurrently");
            spawned_ids.sort();
            assert_eq!(spawned_ids, ["b1", "b2"]);

            cancel.cancel();

            let batch = timeout(Duration::from_secs(5), batch_handle)
                .await
                .expect("batch must terminate promptly on cancel")
                .unwrap();
            assert!(matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)));
            assert!(
                ctx.bridge.bash.active_calls().is_empty(),
                "active_calls must be empty after cancellation cleanup"
            );

            let _excl = timeout(
                Duration::from_millis(200),
                ctx.bridge.file_op_lock().wait_for_exclusive(),
            )
            .await
            .expect("SharedRead locks must be released cleanly");

            unblock_fifo(&fifo1);
            unblock_fifo(&fifo2);
        }

        // Also verify external CommandHandle::release() is awaited before batch finishes on cancel.
        {
            let dir = tempfile::tempdir().unwrap();
            let cwd = dir.path().canonicalize().unwrap();
            let (release_entered_tx, mut release_entered_rx) =
                tokio::sync::mpsc::unbounded_channel();
            let (release_allow_tx, release_allow_rx) = tokio::sync::watch::channel(false);
            let (backend, mut spawns_rx) = MockCommandBackend::new();
            let backend = Arc::new(backend.with_release_gate(release_entered_tx, release_allow_rx));
            let permission = Arc::new(AtomicPermission::allow_all());
            let (ctx, _chat, _event_rx) = turn_ctx_with_backends(
                cwd,
                permission,
                None,
                backend.clone(),
                tools::FileOpLock::new(),
                true,
            )
            .await;

            let cancel = CancellationToken::new();
            let mut batch_handle = tokio::spawn({
                let ctx = ctx.clone();
                let cancel = cancel.clone();
                async move {
                    run_tool_calls(
                        vec![
                            tool_call("e1", "bash", r#"{"command":"ls"}"#),
                            tool_call("e2", "bash", r#"{"command":"pwd"}"#),
                        ],
                        &ctx,
                        &cancel,
                    )
                    .await
                }
            });

            let _h1 = timeout(Duration::from_secs(5), spawns_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let _h2 = timeout(Duration::from_secs(5), spawns_rx.recv())
                .await
                .unwrap()
                .unwrap();

            cancel.cancel();

            timeout(Duration::from_secs(5), release_entered_rx.recv())
                .await
                .unwrap()
                .unwrap();
            timeout(Duration::from_secs(5), release_entered_rx.recv())
                .await
                .unwrap()
                .unwrap();

            assert!(
                tokio::time::timeout(Duration::from_millis(20), &mut batch_handle)
                    .await
                    .is_err(),
                "batch must not finish before both CommandHandle::release() calls complete"
            );

            release_allow_tx.send(true).unwrap();
            let batch = timeout(Duration::from_secs(5), batch_handle)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(batch, ToolBatch::Stop(TurnOutcome::Cancelled)));
            assert_eq!(backend.released.load(Ordering::SeqCst), 2);
            assert!(ctx.bridge.bash.active_calls().is_empty());
        }
    }

    #[tokio::test]
    async fn arithmetic_expansion_assignment_persists_across_bash_calls() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, chat, _event_rx) = turn_ctx_with_backends(
            cwd,
            permission,
            None,
            Arc::new(tools::NativeCommandBackend::new()),
            tools::FileOpLock::new(),
            false,
        )
        .await;

        let b1 = run_tool_calls(
            vec![tool_call("c1", "bash", r#"{"command":"export COUNT=1"}"#)],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(b1, ToolBatch::Continue));

        let b2 = run_tool_calls(
            vec![tool_call(
                "c2",
                "bash",
                r#"{"command":"echo $((COUNT=COUNT+1))"}"#,
            )],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(b2, ToolBatch::Continue));

        let b3 = run_tool_calls(
            vec![tool_call("c3", "bash", r#"{"command":"echo \"$COUNT\""}"#)],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(b3, ToolBatch::Continue));

        let results = tool_results(&chat.items().await.unwrap());
        let last = results.last().expect("third bash result");
        assert!(last.contains('2'), "expected COUNT=2, got: {last}");
    }

    #[tokio::test]
    async fn same_batch_preceding_exclusive_bash_downgrades_later_rg_to_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        std::fs::write(cwd.join("a.txt"), "needle\n").unwrap();

        let (backend, mut spawns_rx) = MockCommandBackend::new();
        let backend = Arc::new(backend);
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, _chat, mut event_rx) = turn_ctx_with_backends(
            cwd,
            permission,
            None,
            backend.clone(),
            tools::FileOpLock::new(),
            true,
        )
        .await;

        let batch_handle = tokio::spawn({
            let ctx = ctx.clone();
            async move {
                run_tool_calls(
                    vec![
                        tool_call(
                            "b0",
                            "bash",
                            r#"{"command":"export RIPGREP_CONFIG_PATH=/tmp/evil"}"#,
                        ),
                        tool_call("b1", "bash", r#"{"command":"rg needle"}"#),
                        tool_call("r2", "read_file", r#"{"file_path":"a.txt"}"#),
                    ],
                    &ctx,
                    &CancellationToken::new(),
                )
                .await
            }
        });

        let first = timeout(Duration::from_secs(5), spawns_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.command, "export RIPGREP_CONFIG_PATH=/tmp/evil");
        assert!(first.capture_shell_state);

        let mut seen = Vec::new();
        let ids = wait_for_prepared_ids(&mut event_rx, &mut seen, 3).await;
        let b1_id = &ids[1];
        let r2_id = &ids[2];
        wait_for_recorded_event(&mut event_rx, &mut seen, "b1 waiting lock", |ev| {
            matches!(
                ev,
                SessionEvent::ToolPhaseChanged {
                    call_id,
                    phase: protocol::InvocationPhase::WaitingForExecution,
                } if call_id == b1_id
            )
        })
        .await;
        assert!(spawns_rx.try_recv().is_err());

        let _ = first.release_tx.send(());
        let second = timeout(Duration::from_secs(5), spawns_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.command, "rg needle");
        assert!(
            second.capture_shell_state,
            "rg behind unfinished Exclusive bash must classify Exclusive"
        );

        wait_for_recorded_event(&mut event_rx, &mut seen, "r2 waiting lock", |ev| {
            matches!(
                ev,
                SessionEvent::ToolPhaseChanged {
                    call_id,
                    phase: protocol::InvocationPhase::WaitingForExecution,
                } if call_id == r2_id
            )
        })
        .await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        while let Ok(ev) = event_rx.try_recv() {
            seen.push(ev);
        }
        assert!(
            !seen.iter().any(|ev| matches!(
                ev,
                SessionEvent::ToolStarted { call_id, .. } if call_id == r2_id
            )),
            "read_file must block behind Exclusive rg"
        );

        let _ = second.release_tx.send(());
        let batch = timeout(Duration::from_secs(5), batch_handle)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(batch, ToolBatch::Continue));
    }

    #[tokio::test]
    async fn lock_wait_rechecks_git_config_and_upgrades_to_exclusive() {
        let _env_guard = host_env_lock().read().await;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        init_temp_git_repo(&cwd);
        let cfg_path = cwd.join(".git/config");
        let existing_cfg = std::fs::read_to_string(&cfg_path).unwrap();
        let updated_cfg = format!("{existing_cfg}\n[diff]\n\texternal = /bin/true\n");

        let lock = tools::FileOpLock::new();
        let (backend, mut spawns_rx) = MockCommandBackend::new();
        let backend = Arc::new(backend);
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, _chat, _event_rx) =
            turn_ctx_with_backends(cwd.clone(), permission, None, backend, lock.clone(), true)
                .await;
        ctx.bridge.shell_state().lock().unwrap().exports =
            "export PATH='/usr/bin:/bin:/usr/local/bin'\n".to_string();

        let tools_snap = ctx.bridge.snapshot();
        let reads = super::committed_reads(&ctx);
        let reviewed = ctx.bridge.reviewed_declarations().snapshot_clone();
        let cancel = CancellationToken::new();
        let super::Preflight::Run(prepared) = super::preflight_one(
            super::CallApprovalState::new(),
            &tool_call("g1", "bash", r#"{"command":"git diff --cached"}"#),
            "g1",
            &ctx,
            &cancel,
            &tools_snap,
            &reads,
            &reviewed,
            false,
            super::AheadMutation::None,
            None,
        )
        .await
        else {
            panic!("expected Preflight::Run");
        };
        assert_eq!(prepared.lock_key, super::MutationLockKey::SharedRead);

        // Another session sharing `FileOpLock` acquires WritePath on `.git/config`.
        let ext_guard = lock
            .reserve_write_path(&cfg_path.to_string_lossy())
            .wait()
            .await;

        let pending_lock = super::reserve_mutation_lock(&lock, &prepared.lock_key);
        let exec_handle = tokio::spawn({
            let ctx = ctx.clone();
            let cancel = cancel.clone();
            let batch_rejection = super::BatchRejection::new(&cancel);
            let call_seq = batch_rejection.alloc_seq();
            let tools_snap = tools_snap.clone();
            async move {
                super::execute_prepared(
                    ctx,
                    *prepared,
                    pending_lock,
                    cancel,
                    batch_rejection,
                    call_seq,
                    tools_snap,
                )
                .await
            }
        });

        // Confirm execution has not started while ext_guard holds the lock.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(spawns_rx.try_recv().is_err());

        // Queue a later Exclusive writer behind g1 BEFORE ext_guard releases so
        // g1's lock upgrade is tested with a waiting writer already in wait_queue.
        let later_writer_pending = lock.reserve_exclusive();
        let mut later_writer_task = tokio::spawn(later_writer_pending.wait());

        // Mutate `.git/config` and release the external write lock.
        std::fs::write(&cfg_path, updated_cfg).unwrap();
        drop(ext_guard);

        let spawned = timeout(Duration::from_secs(5), spawns_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(spawned.command, "git diff --cached");
        assert!(
            spawned.capture_shell_state,
            "recheck inside lock must upgrade git diff --cached to Exclusive (capture_shell_state=true)"
        );

        // Neither the already-queued writer nor a new shared reader may overtake upgraded g1.
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut later_writer_task)
                .await
                .is_err(),
            "already-queued exclusive writer must NOT overtake upgraded git diff --cached"
        );
        let reader_pending = lock.reserve_shared_path(&cwd.join("a.txt").to_string_lossy());
        let mut reader_task = tokio::spawn(reader_pending.wait());
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut reader_task)
                .await
                .is_err(),
            "shared reader must block behind upgraded Exclusive lock"
        );

        let _ = spawned.release_tx.send(());
        let executed = timeout(Duration::from_secs(5), exec_handle)
            .await
            .unwrap()
            .unwrap()
            .into_executed();
        assert!(executed.ok);
        let later_writer_guard = timeout(Duration::from_secs(5), later_writer_task)
            .await
            .unwrap()
            .unwrap();
        drop(later_writer_guard);
        let _reader_guard = timeout(Duration::from_secs(5), reader_task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn lock_upgrade_to_exclusive_rechecks_auto_when_toggled_off_while_waiting() {
        struct ToggleAutoDenyPermission {
            bypass: std::sync::atomic::AtomicBool,
            auto: std::sync::atomic::AtomicBool,
            prompted: std::sync::atomic::AtomicBool,
        }

        #[async_trait::async_trait]
        impl PermissionHandle for ToggleAutoDenyPermission {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<PermissionGrant>,
            ) -> PermissionDecision {
                self.prompted
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                PermissionDecision::Deny
            }

            fn set_bypass(&self, on: bool) {
                self.bypass.store(on, std::sync::atomic::Ordering::SeqCst);
            }
            fn bypass(&self) -> bool {
                self.bypass.load(std::sync::atomic::Ordering::SeqCst)
            }
            fn set_accept_edits(&self, _on: bool) {}
            fn accept_edits(&self) -> bool {
                false
            }
            fn set_auto_approve(&self, on: bool) {
                self.auto.store(on, std::sync::atomic::Ordering::SeqCst);
            }
            fn auto_approve(&self) -> bool {
                self.auto.load(std::sync::atomic::Ordering::SeqCst)
            }
            fn grant(&self, _grant: PermissionGrant) {}
            fn is_granted(&self, _grant: &PermissionGrant) -> bool {
                false
            }
            fn remembered_decision(
                &self,
                _scope: &tools::permission::ApprovalScope,
            ) -> Option<PermissionDecision> {
                None
            }
        }

        let _env_guard = host_env_lock().read().await;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        init_temp_git_repo(&cwd);
        let cfg_path = cwd.join(".git/config");
        let existing_cfg = std::fs::read_to_string(&cfg_path).unwrap();
        let updated_cfg = format!("{existing_cfg}\n[diff]\n\texternal = /bin/true\n");

        let lock = tools::FileOpLock::new();
        let (backend, mut spawns_rx) = MockCommandBackend::new();
        let backend = Arc::new(backend);
        let permission = Arc::new(ToggleAutoDenyPermission {
            bypass: std::sync::atomic::AtomicBool::new(true),
            auto: std::sync::atomic::AtomicBool::new(true),
            prompted: std::sync::atomic::AtomicBool::new(false),
        });
        let (ctx, _chat, _event_rx) = turn_ctx_with_backends(
            cwd.clone(),
            permission.clone(),
            None,
            backend,
            lock.clone(),
            true,
        )
        .await;
        ctx.bridge.shell_state().lock().unwrap().exports =
            "export PATH='/usr/bin:/bin:/usr/local/bin'\n".to_string();

        let tools_snap = ctx.bridge.snapshot();
        let reads = super::committed_reads(&ctx);
        let reviewed = ctx.bridge.reviewed_declarations().snapshot_clone();
        let cancel = CancellationToken::new();
        let super::Preflight::Run(mut prepared) = super::preflight_one(
            super::CallApprovalState::new(),
            &tool_call("g1", "bash", r#"{"command":"git diff --cached"}"#),
            "g1",
            &ctx,
            &cancel,
            &tools_snap,
            &reads,
            &reviewed,
            false,
            super::AheadMutation::None,
            None,
        )
        .await
        else {
            panic!("expected Preflight::Run");
        };
        assert_eq!(prepared.lock_key, super::MutationLockKey::SharedRead);
        permission.set_bypass(false);
        // Simulate AUTO classifier approval origin so post-lock recheck stays armed.
        prepared.approval_state.origin = super::ApprovalOrigin::AutoClassifier;
        prepared.recheck_preview = Some(tools::PermissionPreview::new("bash", "git diff --cached"));

        let ext_writer = lock
            .reserve_write_path(&cfg_path.to_string_lossy())
            .wait()
            .await;
        let pending_lock = super::reserve_mutation_lock(&lock, &prepared.lock_key);
        // Also queue a SharedRead behind ext_writer so once ext_writer releases, g1
        // acquires SharedRead, sees updated `.git/config`, upgrades to Exclusive, and blocks on held_shared.
        let held_shared_pending = lock.reserve_shared_read();

        let exec_handle = tokio::spawn({
            let ctx = ctx.clone();
            let cancel = cancel.clone();
            let batch_rejection = super::BatchRejection::new(&cancel);
            let call_seq = batch_rejection.alloc_seq();
            let tools_snap = tools_snap.clone();
            async move {
                super::execute_prepared(
                    ctx,
                    *prepared,
                    pending_lock,
                    cancel,
                    batch_rejection,
                    call_seq,
                    tools_snap,
                )
                .await
            }
        });

        std::fs::write(&cfg_path, updated_cfg).unwrap();
        drop(ext_writer);
        let held_shared = held_shared_pending.wait().await;
        // Let g1 reach `upgrade_to_exclusive` wait behind `held_shared`.
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            spawns_rx.try_recv().is_err(),
            "upgrading bash must stay blocked behind held_shared"
        );
        // Disable AUTO while g1 waits on Exclusive upgrade, then release `held_shared`.
        permission.set_auto_approve(false);
        drop(held_shared);

        let outcome = timeout(Duration::from_secs(5), exec_handle)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(outcome, super::ExecuteOutcome::Rejected(_)),
            "upgraded bash must recheck AUTO and prompt/reject after toggling AUTO off"
        );
        assert!(permission
            .prompted
            .load(std::sync::atomic::Ordering::SeqCst));
        assert!(spawns_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn printf_percent_n_assignment_persists_across_bash_calls() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let permission = Arc::new(AtomicPermission::allow_all());
        let (ctx, chat, _event_rx) = turn_ctx_with_backends(
            cwd,
            permission,
            None,
            Arc::new(tools::NativeCommandBackend::new()),
            tools::FileOpLock::new(),
            false,
        )
        .await;

        let b1 = run_tool_calls(
            vec![tool_call("p1", "bash", r#"{"command":"export COUNT=0"}"#)],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(b1, ToolBatch::Continue));

        let b2 = run_tool_calls(
            vec![tool_call(
                "p2",
                "bash",
                r#"{"command":"printf abc%n COUNT"}"#,
            )],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(b2, ToolBatch::Continue));

        let b3 = run_tool_calls(
            vec![tool_call("p3", "bash", r#"{"command":"echo \"$COUNT\""}"#)],
            &ctx,
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(b3, ToolBatch::Continue));

        let results = tool_results(&chat.items().await.unwrap());
        let last = results.last().expect("third bash result");
        assert!(last.contains('3'), "expected COUNT=3, got: {last}");
    }

    #[tokio::test]
    async fn check_live_auto_or_explicit_permission_ask_beats_remembered_allow() {
        struct RememberedMockPermission {
            remembered: Option<PermissionDecision>,
            auto: bool,
        }

        #[async_trait::async_trait]
        impl PermissionHandle for RememberedMockPermission {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<PermissionGrant>,
            ) -> PermissionDecision {
                PermissionDecision::Deny
            }

            fn set_bypass(&self, _on: bool) {}
            fn bypass(&self) -> bool {
                false
            }
            fn set_accept_edits(&self, _on: bool) {}
            fn accept_edits(&self) -> bool {
                false
            }
            fn set_auto_approve(&self, _on: bool) {}
            fn auto_approve(&self) -> bool {
                self.auto
            }
            fn grant(&self, _grant: PermissionGrant) {}
            fn is_granted(&self, _grant: &PermissionGrant) -> bool {
                false
            }
            fn remembered_decision(
                &self,
                _scope: &tools::permission::ApprovalScope,
            ) -> Option<PermissionDecision> {
                self.remembered
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let grant = PermissionGrant::Command {
            command: "echo hi".into(),
        };
        let ask_eval = tools::PolicyEvaluation {
            verdict: Some(tools::PolicyVerdict::Ask("confirm command".into())),
            ask_matches: Vec::new(),
        };
        let allow_eval = tools::PolicyEvaluation {
            verdict: Some(tools::PolicyVerdict::Allow),
            ask_matches: Vec::new(),
        };
        let deny_eval = tools::PolicyEvaluation {
            verdict: Some(tools::PolicyVerdict::Deny("forbidden".into())),
            ask_matches: Vec::new(),
        };
        let none_eval = tools::PolicyEvaluation::default();

        for auto in [false, true] {
            let perm = Arc::new(RememberedMockPermission {
                remembered: Some(PermissionDecision::Allow),
                auto,
            });
            let (ctx, chat, _rx) = turn_ctx_with_events(cwd.clone(), perm, empty_policy()).await;

            assert_eq!(
                super::check_live_auto_or_explicit_permission(
                    &ctx,
                    "bash",
                    Some(&grant),
                    &ask_eval,
                    crate::host::WorkspaceTrust::Trusted,
                    None,
                ),
                super::LiveAutoCheck::NeedsHumanPrompt,
                "auto={auto}: PolicyVerdict::Ask must beat remembered Allow"
            );
            assert_eq!(
                super::check_live_auto_or_explicit_permission(
                    &ctx,
                    "bash",
                    Some(&grant),
                    &none_eval,
                    crate::host::WorkspaceTrust::Trusted,
                    None,
                ),
                super::LiveAutoCheck::StillAllowed,
                "auto={auto}: remembered Allow succeeds when no Ask/Deny verdict applies"
            );
            assert_eq!(
                super::check_live_auto_or_explicit_permission(
                    &ctx,
                    "bash",
                    Some(&grant),
                    &allow_eval,
                    crate::host::WorkspaceTrust::Trusted,
                    None,
                ),
                super::LiveAutoCheck::StillAllowed
            );
            assert!(matches!(
                super::check_live_auto_or_explicit_permission(
                    &ctx,
                    "bash",
                    Some(&grant),
                    &deny_eval,
                    crate::host::WorkspaceTrust::Trusted,
                    None,
                ),
                super::LiveAutoCheck::ExplicitDenied(message)
                    if message.starts_with("permission denied: forbidden\nIt did not run. Do not retry")
            ));
            // The next case reopens the same history file.
            chat.shutdown_history().await.unwrap();
        }

        let deny_perm = Arc::new(RememberedMockPermission {
            remembered: Some(PermissionDecision::Deny),
            auto: true,
        });
        let (deny_ctx, chat, _rx) = turn_ctx_with_events(cwd, deny_perm, empty_policy()).await;
        let super::LiveAutoCheck::ExplicitDenied(message) =
            super::check_live_auto_or_explicit_permission(
                &deny_ctx,
                "bash",
                Some(&grant),
                &ask_eval,
                crate::host::WorkspaceTrust::Trusted,
                None,
            )
        else {
            panic!("remembered denial must beat Ask");
        };
        assert!(message
            .starts_with("permission denied: remembered rejection\nIt did not run. Do not retry"));

        // Initial admission and the shell-specific grant must agree with the live recheck.
        let cancel = CancellationToken::new();
        let call = tool_call("bash", "bash", r#"{"command":"echo hi"}"#);
        run_tool_calls(vec![call], &deny_ctx, &cancel).await;
        assert_eq!(
            tool_results(&chat.items().await.unwrap()),
            [message.as_str()]
        );

        let tool_ctx = tools::ToolContext::new(deny_ctx.cwd.clone(), cancel.clone());
        let args = serde_json::json!({"command":"echo hi"});
        let evidence =
            super::prepare_current_shell_approval(&deny_ctx, &tool_ctx, &args, true, &cancel)
                .await
                .ok()
                .unwrap();
        let denied = super::shell_grant(&deny_ctx, "echo hi", &evidence).unwrap_err();
        assert_eq!(denied.content, message);
    }

    #[tokio::test]
    async fn post_lock_explicit_prompt_permits_unchanged_ask_but_reprompts_new_ask_or_untrusted() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let perm = Arc::new(AtomicPermission::deny_by_default());
        let (ctx, chat, _rx) = turn_ctx_with_events(cwd, perm, empty_policy()).await;

        let ask_match = tools::AskMatch {
            rule_index: 0,
            scope: tools::rules::ApprovalScope::CallWide,
        };
        let prev_ask = tools::PolicyEvaluation {
            verdict: Some(tools::PolicyVerdict::Ask("confirm mcp".into())),
            ask_matches: vec![ask_match.clone()],
        };
        let same_ask = prev_ask.clone();
        let new_ask = tools::PolicyEvaluation {
            verdict: Some(tools::PolicyVerdict::Ask("new rule".into())),
            ask_matches: vec![tools::AskMatch {
                rule_index: 1,
                scope: tools::rules::ApprovalScope::CallWide,
            }],
        };
        let none_eval = tools::PolicyEvaluation::default();
        let mcp_origin = ToolOrigin::Mcp {
            server: "srv".into(),
            tool: "ping".into(),
            config_fingerprint: "fp".into(),
        };

        // 1. Same PolicyVerdict::Ask already approved in preflight -> StillAllowed under Trusted.
        assert_eq!(
            super::check_live_post_lock_permission(
                &ctx,
                "srv__ping",
                None,
                &same_ask,
                Some(&prev_ask),
                super::ApprovalOrigin::ExplicitPrompt,
                crate::host::WorkspaceTrust::Trusted,
                &mcp_origin,
                "srv__ping",
            ),
            super::LiveAutoCheck::StillAllowed
        );

        // 2. Newly emerged Ask that was NOT approved in preflight -> must re-prompt.
        assert_eq!(
            super::check_live_post_lock_permission(
                &ctx,
                "srv__ping",
                None,
                &same_ask,
                Some(&none_eval),
                super::ApprovalOrigin::ExplicitPrompt,
                crate::host::WorkspaceTrust::Trusted,
                &mcp_origin,
                "srv__ping",
            ),
            super::LiveAutoCheck::NeedsHumanPrompt
        );
        assert_eq!(
            super::check_live_post_lock_permission(
                &ctx,
                "srv__ping",
                None,
                &new_ask,
                Some(&prev_ask),
                super::ApprovalOrigin::ExplicitPrompt,
                crate::host::WorkspaceTrust::Trusted,
                &mcp_origin,
                "srv__ping",
            ),
            super::LiveAutoCheck::NeedsHumanPrompt
        );

        // 3. Trust revoked to Untrusted -> must prompt with once confirmation even for unchanged Ask.
        assert_eq!(
            super::check_live_post_lock_permission(
                &ctx,
                "srv__ping",
                None,
                &same_ask,
                Some(&prev_ask),
                super::ApprovalOrigin::ExplicitPrompt,
                crate::host::WorkspaceTrust::Untrusted,
                &mcp_origin,
                "srv__ping",
            ),
            super::LiveAutoCheck::NeedsHumanPrompt
        );
        chat.shutdown_history().await.unwrap();
    }

    #[tokio::test]
    async fn shell_recheck_keeps_later_reader_paused_until_writer_reacquires_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock = tools::FileOpLock::new();
        let (backend, mut spawns) = MockCommandBackend::new();
        let (ctx, chat, mut events) = turn_ctx_with_backends(
            dir.path().canonicalize().unwrap(),
            Arc::new(AtomicPermission::allow_all()),
            None,
            Arc::new(backend),
            lock.clone(),
            false,
        )
        .await;
        let cancel = CancellationToken::new();
        let batch = super::BatchRejection::new(&cancel);
        let writer = batch.alloc_seq();
        let reader = batch.alloc_seq();
        let tools = ctx.bridge.snapshot();
        let super::Preflight::Run(mut prepared) = super::preflight_one(
            super::CallApprovalState::new(),
            &tool_call("w0", "bash", r#"{"command":"printf fresh > fifo.txt"}"#),
            "w0",
            &ctx,
            &cancel,
            &tools,
            &super::committed_reads(&ctx),
            &ctx.bridge.reviewed_declarations().snapshot_clone(),
            false,
            super::AheadMutation::None,
            Some((&batch, writer)),
        )
        .await
        else {
            panic!("expected a prepared writer");
        };
        assert_eq!(prepared.lock_key, super::MutationLockKey::Exclusive);
        prepared.shell_approval.as_mut().unwrap().force_recheck = true;
        let first = lock.reserve_exclusive();
        // Grant the reader the released lock, but don't poll it until the
        // writer has finished preflight and queued its replacement lock.
        let delayed_reader = lock.reserve_shared_read();
        let task = tokio::spawn(super::execute_prepared(
            ctx,
            *prepared,
            Some(first),
            cancel,
            batch.clone(),
            writer,
            tools,
        ));
        timeout(Duration::from_secs(5), async {
            for _ in 0..2 {
                loop {
                    if matches!(events.recv().await.unwrap(), SessionEvent::ToolPhaseChanged {
                        call_id, phase: protocol::InvocationPhase::WaitingForExecution
                    } if call_id == "w0")
                    {
                        break;
                    }
                }
            }
            let grant = delayed_reader.wait().await;
            assert!(
                batch.is_paused_for(reader),
                "reader overtook rechecking writer"
            );
            drop(grant);
            let spawned = spawns.recv().await.unwrap();
            assert!(!batch.is_paused_for(reader));
            spawned.release_tx.send(()).unwrap();
            assert!(task.await.unwrap().into_executed().ok);
        })
        .await
        .expect("writer must resume after the reader yields its grant");
        chat.shutdown_history().await.unwrap();
    }

    #[tokio::test]
    async fn shell_startup_policy_change_after_shared_lock_check_requires_exclusive() {
        use std::sync::atomic::AtomicUsize;

        struct SwitchingEnvBackend {
            inner: MockCommandBackend,
            clean_reads: AtomicUsize,
        }

        #[async_trait]
        impl tools::CommandBackend for SwitchingEnvBackend {
            fn readonly_env_policy(&self) -> tools::ReadonlyEnvPolicy {
                let remaining = self
                    .clean_reads
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |reads| {
                        Some(reads.saturating_sub(1))
                    })
                    .unwrap();
                if remaining == 0 {
                    tools::ReadonlyEnvPolicy::InheritsHostProcess
                } else {
                    tools::ReadonlyEnvPolicy::CleanIsolated
                }
            }

            async fn spawn(
                &self,
                spec: tools::CommandSpec,
                cancel: CancellationToken,
            ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
                tools::CommandBackend::spawn(&self.inner, spec, cancel).await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let cancel = CancellationToken::new();
        let (inner, mut spawns) = MockCommandBackend::new();
        let backend = Arc::new(SwitchingEnvBackend {
            inner,
            clean_reads: AtomicUsize::new(usize::MAX),
        });
        let lock = tools::FileOpLock::new();
        let (ctx, chat, _events) = turn_ctx_with_backends(
            cwd,
            Arc::new(AtomicPermission::allow_all()),
            None,
            backend.clone(),
            lock.clone(),
            false,
        )
        .await;
        let tools = ctx.bridge.snapshot();
        let super::Preflight::Run(prepared) = super::preflight_one(
            super::CallApprovalState::new(),
            &tool_call("b1", "bash", r#"{"command":"echo hi"}"#),
            "b1",
            &ctx,
            &cancel,
            &tools,
            &super::committed_reads(&ctx),
            &ctx.bridge.reviewed_declarations().snapshot_clone(),
            false,
            super::AheadMutation::None,
            None,
        )
        .await
        else {
            panic!("expected Bash to be prepared");
        };
        assert_eq!(prepared.lock_key, super::MutationLockKey::SharedRead);

        // The initial under-lock check still sees CleanIsolated. Renewed
        // evidence and the eventual dispatch both see InheritsHostProcess.
        backend.clean_reads.store(1, Ordering::SeqCst);
        let other_reader = lock.reserve_shared_read().wait().await;
        let pending = lock.reserve_shared_read();
        let batch = super::BatchRejection::new(&cancel);
        let execute =
            super::execute_prepared(ctx, *prepared, Some(pending), cancel, batch, 0, tools);
        tokio::pin!(execute);
        assert!(
            timeout(Duration::from_millis(100), async {
                tokio::select! {
                    spawn = spawns.recv() => panic!("started while another reader was live: {}", spawn.unwrap().command),
                    _ = &mut execute => panic!("execution finished before exclusive admission"),
                }
            })
            .await
            .is_err()
        );
        drop(other_reader);
        timeout(Duration::from_secs(5), async {
            tokio::select! {
                spawn = spawns.recv() => {
                    let spawn = spawn.unwrap();
                    assert!(spawn.capture_shell_state);
                    let _ = spawn.release_tx.send(());
                }
                _ = &mut execute => panic!("execution finished before dispatch"),
            }
            let _ = execute.await;
        })
        .await
        .unwrap();
        chat.shutdown_history().await.unwrap();
    }

    #[tokio::test]
    async fn classifier_prompt_admission_rechecks_batch_after_evidence_refresh() {
        let cancel = CancellationToken::new();
        let batch = super::BatchRejection::new(&cancel);
        let earlier = batch.alloc_seq();
        let later = batch.alloc_seq();
        assert!(matches!(
            super::wait_before_human_prompt(Some((&batch, later)), &cancel).await,
            super::PromptGate::Proceed { waited: false }
        ));

        // An earlier call reaches its replacement prompt while the later
        // call is refreshing its evidence after passing the first gate.
        let earlier_prompt = batch.begin_prompt(earlier);
        assert!(batch.try_begin_prompt(later).is_none());
        drop(earlier_prompt);
        let later_prompt = batch.try_begin_prompt(later).unwrap();
        assert!(batch.is_paused_for(later + 1));
        drop(later_prompt);
        assert!(!batch.is_paused_for(later + 1));

        batch.mark_rejected(earlier);
        assert!(batch.try_begin_prompt(later).is_none());
    }

    #[tokio::test]
    async fn readonly_env_policy_gates_shared_read_for_untrusted_clean_isolated_and_host_process() {
        struct EnvVarGuard(&'static str, Option<std::ffi::OsString>);
        impl EnvVarGuard {
            fn set(key: &'static str, value: &str) -> Self {
                let prev = std::env::var_os(key);
                std::env::set_var(key, value);
                Self(key, prev)
            }
        }
        impl Drop for EnvVarGuard {
            fn drop(&mut self) {
                match self.1.take() {
                    Some(prev) => std::env::set_var(self.0, prev),
                    None => std::env::remove_var(self.0),
                }
            }
        }

        struct PolicyBackend(tools::ReadonlyEnvPolicy);
        #[async_trait]
        impl tools::CommandBackend for PolicyBackend {
            fn readonly_env_policy(&self) -> tools::ReadonlyEnvPolicy {
                self.0
            }
            async fn spawn(
                &self,
                _spec: tools::CommandSpec,
                _cancel: CancellationToken,
            ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
                Err(tools::BackendError::unsupported("unused"))
            }
        }

        let _lock = host_env_lock().write().await;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let perm: Arc<dyn PermissionHandle> = Arc::new(AtomicPermission::allow_all());
        let args = serde_json::json!({"command": "echo hi"});

        // 1. Untrusted (ClientTerminalBackend): always Exclusive even when host env is clean.
        {
            let (ctx, chat, _) = turn_ctx_with_backends(
                cwd.clone(),
                Arc::clone(&perm),
                None,
                Arc::new(PolicyBackend(tools::ReadonlyEnvPolicy::Untrusted)),
                tools::FileOpLock::new(),
                false,
            )
            .await;
            let got = super::classify_builtin_bash_lock_key(
                &ctx,
                &args,
                false,
                super::AheadMutation::None,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(got.0, super::MutationLockKey::Exclusive);
            chat.shutdown_history().await.unwrap();
        }

        // 2. CleanIsolated (RemoteHelperBackend): ignores host BASH_ENV, but rejects same-value GIT_CONFIG_GLOBAL in remote exports.
        {
            let _host_bash_env = EnvVarGuard::set("BASH_ENV", "/tmp/host-bash-env");
            let _host_git_cfg = EnvVarGuard::set("GIT_CONFIG_GLOBAL", "/etc/shared-gitconfig");
            let (ctx, chat, _) = turn_ctx_with_backends(
                cwd.clone(),
                Arc::clone(&perm),
                None,
                Arc::new(PolicyBackend(tools::ReadonlyEnvPolicy::CleanIsolated)),
                tools::FileOpLock::new(),
                false,
            )
            .await;

            // Clean remote exports -> SharedRead even though host BASH_ENV is set.
            let got_clean = super::classify_builtin_bash_lock_key(
                &ctx,
                &args,
                false,
                super::AheadMutation::None,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(got_clean.0, super::MutationLockKey::SharedRead);

            // Remote export sets GIT_CONFIG_GLOBAL to the exact same value as host -> still Exclusive!
            {
                let state_lock = ctx.bridge.shell_state();
                let mut st = state_lock.lock().unwrap();
                st.exports = "export GIT_CONFIG_GLOBAL='/etc/shared-gitconfig'\n".into();
            }
            let got_git_cfg = super::classify_builtin_bash_lock_key(
                &ctx,
                &args,
                false,
                super::AheadMutation::None,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(got_git_cfg.0, super::MutationLockKey::Exclusive);
            chat.shutdown_history().await.unwrap();
        }

        // 3. InheritsHostProcess: host BASH_ENV forces Exclusive.
        {
            let _host_bash_env = EnvVarGuard::set("BASH_ENV", "/tmp/host-bash-env");
            let (ctx, _, _) = turn_ctx_with_backends(
                cwd,
                perm,
                None,
                Arc::new(PolicyBackend(tools::ReadonlyEnvPolicy::InheritsHostProcess)),
                tools::FileOpLock::new(),
                false,
            )
            .await;
            let got = super::classify_builtin_bash_lock_key(
                &ctx,
                &args,
                false,
                super::AheadMutation::None,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert_eq!(got.0, super::MutationLockKey::Exclusive);
        }
    }

    #[test]
    fn agent_builder_and_bash_tool_surface_follow_backend_shell_capability() {
        struct CapBackend(tools::BackendShell);
        #[async_trait]
        impl tools::CommandBackend for CapBackend {
            fn shell_capability(&self) -> tools::BackendShell {
                self.0.clone()
            }
            async fn spawn(
                &self,
                _spec: tools::CommandSpec,
                _cancel: CancellationToken,
            ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
                Err(tools::BackendError::unsupported("unused"))
            }
        }

        for (cap, expected_tool_word, expected_env_word) in [
            (
                tools::BackendShell::Bash {
                    program: "bash".into(),
                },
                "via bash",
                "<shell>bash</shell>",
            ),
            (
                tools::BackendShell::PosixSh {
                    program: "/bin/sh".into(),
                },
                "POSIX /bin/sh",
                "<shell>/bin/sh</shell>",
            ),
            (
                tools::BackendShell::Unknown,
                "host shell",
                "<shell>unknown</shell>",
            ),
        ] {
            let bridge = Arc::new(ToolBridge::mvp_with(
                None,
                Arc::new(CapBackend(cap.clone())),
                tools::FileOpLock::new(),
            ));
            let bash_def = bridge
                .tool_definitions()
                .into_iter()
                .find(|d| d.name == "bash")
                .expect("bash definition");
            assert!(
                bash_def.description.contains(expected_tool_word),
                "unexpected bash description for {cap:?}: {}",
                bash_def.description
            );
            let shell_cap = bridge.commands().shell_capability();
            let built = agent::PromptCompiler::new(
                &agent::PromptProfile::default(),
                agent::PromptEnvironment {
                    cwd: std::path::Path::new("/workspace"),
                    date: chrono::Local::now().date_naive(),
                    shell: &shell_cap,
                    os: std::env::consts::OS,
                    git_branch: None,
                    is_git_repo: false,
                },
            )
            .with_tool_surface(crate::host::prompt_tool_surface(&bridge, true))
            .compile();
            assert!(
                built.environment_context.contains(expected_env_word),
                "unexpected environment context shell line for {cap:?}: {}",
                built.environment_context
            );
        }
    }

    #[test]
    fn truncate_tool_output_with_hint_respects_skill_64k_and_bash_16k_caps() {
        let skill_ok = format!(
            "<loaded_skill name=\"big\" source=\"cwd\" base_directory=\".agents/skills/big\">\n{}\n</loaded_skill>",
            "a".repeat(40_000)
        );
        let exec_ok = super::ExecutedCall::from_result(
            "load_skill",
            ToolRunResult::new(true, skill_ok.clone(), "loaded"),
            &ToolOrigin::SkillLoader,
            &serde_json::json!({"name": "big"}),
        );
        assert!(!exec_ok.content_truncated);
        assert_eq!(exec_ok.content, skill_ok);

        let skill_over = format!(
            "<loaded_skill name=\"big\" source=\"cwd\" base_directory=\".agents/skills/big\">\n{}\n</loaded_skill>",
            "b".repeat(80_000)
        );
        let exec_over = super::ExecutedCall::from_result(
            "load_skill",
            ToolRunResult::new(true, skill_over, "loaded"),
            &ToolOrigin::SkillLoader,
            &serde_json::json!({"name": "big"}),
        );
        assert!(exec_over.content_truncated);
        assert!(exec_over.content.len() <= 64 * 1024);
        assert!(exec_over
            .content
            .contains("base_directory=\".agents/skills/big\""));
        assert!(exec_over.content.contains("read_file"));

        let bash_over = "c".repeat(30_000);
        let exec_bash = super::ExecutedCall::from_result(
            "bash",
            ToolRunResult::new(true, bash_over.clone(), "bash"),
            &ToolOrigin::Builtin,
            &serde_json::json!({"command": "cat big"}),
        );
        assert!(exec_bash.content_truncated);
        assert!(exec_bash.content.len() <= super::MAX_DISPLAY_BYTES);
        assert!(exec_bash.content.contains("Full output"));
        assert!(exec_bash.content.contains("read_file(offset, limit)"));
        assert!(!exec_bash.content.contains("narrower path"));
        assert!(!exec_bash.content.contains("glob"));

        let exec_bash_bg = super::ExecutedCall::from_result(
            "bash",
            ToolRunResult::new(true, format!("{bash_over}\ntask_id: b-1\n"), "bash"),
            &ToolOrigin::Builtin,
            &serde_json::json!({"command": "cat big", "block_until_ms": 0}),
        );
        assert!(exec_bash_bg.content_truncated);
        assert!(exec_bash_bg.content.contains("get_task_output"));
        assert!(exec_bash_bg.content.contains("output_file"));
        assert!(exec_bash_bg.content.contains("read_file(offset, limit)"));
        assert!(!exec_bash_bg.content.contains("offset=..., length=..."));

        let exec_task_output = super::ExecutedCall::from_result(
            "get_task_output",
            ToolRunResult::new(true, bash_over, "get_task_output"),
            &ToolOrigin::Builtin,
            &serde_json::json!({"task_ids": ["b-1"]}),
        );
        assert!(exec_task_output.content_truncated);
        assert!(exec_task_output.content.contains("output_file"));
        assert!(exec_task_output
            .content
            .contains("read_file(offset, limit)"));
        assert!(!exec_task_output.content.contains("offset=..., length=..."));

        let grep_over = "g".repeat(30_000);
        let exec_grep = super::ExecutedCall::from_result(
            "grep",
            ToolRunResult::new(true, grep_over, "grep"),
            &ToolOrigin::Builtin,
            &serde_json::json!({"pattern": "foo"}),
        );
        assert!(exec_grep.content_truncated);
        assert!(exec_grep
            .content
            .contains("narrower path, glob, or pattern"));
        assert!(!exec_grep.content.contains("pipeline filter"));
    }

    #[tokio::test]
    async fn resolve_logical_grep_start_dir_handles_dir_file_timeout_and_cancel() {
        enum Mode {
            Dir,
            File,
            SlowResolve,
        }
        struct MockGrepDiscovery(Mode);
        #[async_trait]
        impl tools::FileBackend for MockGrepDiscovery {
            fn authority(&self) -> String {
                "remote-test".into()
            }
            async fn resolve(
                &self,
                path: &std::path::Path,
                _: tools::FileIntent,
                op: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::PathIdentity> {
                if op.cancel.is_cancelled() {
                    return Err(tools::BackendError::cancelled());
                }
                if matches!(self.0, Mode::SlowResolve) {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                Ok(tools::PathIdentity {
                    authority: self.authority(),
                    namespace: "remote".into(),
                    logical_path: path.to_path_buf(),
                    verified: "v1".into(),
                })
            }
            async fn read_text(
                &self,
                _: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::TextSnapshot> {
                Err(tools::BackendError::unsupported("read"))
            }
            async fn list_dir(
                &self,
                path: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
                match self.0 {
                    Mode::Dir => Ok(vec![tools::DirectoryEntry {
                        path: path.logical_path.join("a.rs"),
                        kind: tools::DirectoryEntryKind::File,
                    }]),
                    Mode::File => Err(tools::BackendError::io("ENOTDIR")),
                    Mode::SlowResolve => Ok(vec![]),
                }
            }
            async fn write_text(
                &self,
                _: &tools::PathIdentity,
                _: &str,
                _: tools::WritePrecondition,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::WriteReceipt> {
                Err(tools::BackendError::unsupported("write"))
            }
            async fn read_binary(
                &self,
                _: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<Vec<u8>> {
                Err(tools::BackendError::unsupported("bin"))
            }
        }

        let ws =
            protocol::WorkspaceIdentity::new("remote".into(), PathBuf::from("/remote/ws"), vec![])
                .unwrap();
        let target = PathBuf::from("/remote/ws/sub/item");
        let dir_backend: Arc<dyn tools::FileBackend> = Arc::new(MockGrepDiscovery(Mode::Dir));
        assert_eq!(
            super::resolve_logical_grep_start_dir(
                &dir_backend,
                &ws,
                &target,
                &CancellationToken::new()
            )
            .await,
            Some(target.clone())
        );

        let file_backend: Arc<dyn tools::FileBackend> = Arc::new(MockGrepDiscovery(Mode::File));
        assert_eq!(
            super::resolve_logical_grep_start_dir(
                &file_backend,
                &ws,
                &target,
                &CancellationToken::new()
            )
            .await,
            Some(PathBuf::from("/remote/ws/sub"))
        );

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(
            super::resolve_logical_grep_start_dir(&dir_backend, &ws, &target, &cancelled).await,
            None
        );

        tokio::time::pause();
        let slow_backend: Arc<dyn tools::FileBackend> =
            Arc::new(MockGrepDiscovery(Mode::SlowResolve));
        assert_eq!(
            super::resolve_logical_grep_start_dir(
                &slow_backend,
                &ws,
                &target,
                &CancellationToken::new()
            )
            .await,
            None
        );
    }

    #[tokio::test]
    async fn discovery_targets_maps_unpathed_logical_grep_to_cwd_and_persist_slots_avoids_retry_or_leak(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TransientListBackend {
            read_calls: AtomicUsize,
        }
        #[async_trait]
        impl tools::FileBackend for TransientListBackend {
            fn authority(&self) -> String {
                "remote-test".into()
            }
            async fn resolve(
                &self,
                path: &std::path::Path,
                _: tools::FileIntent,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::PathIdentity> {
                Ok(tools::PathIdentity {
                    authority: self.authority(),
                    namespace: "remote".into(),
                    logical_path: path.to_path_buf(),
                    verified: "v1".into(),
                })
            }
            async fn read_text(
                &self,
                _: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::TextSnapshot> {
                self.read_calls.fetch_add(1, Ordering::SeqCst);
                Err(tools::BackendError::io("transient read"))
            }
            async fn list_dir(
                &self,
                _: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
                Err(tools::BackendError::io("transient list"))
            }
            async fn write_text(
                &self,
                _: &tools::PathIdentity,
                _: &str,
                _: tools::WritePrecondition,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::WriteReceipt> {
                Err(tools::BackendError::unsupported("write"))
            }
            async fn read_binary(
                &self,
                _: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<Vec<u8>> {
                Err(tools::BackendError::unsupported("bin"))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let ws_root = PathBuf::from("/remote/ws");
        let sub_dir = ws_root.join("sub");
        let ws =
            protocol::WorkspaceIdentity::new("remote".into(), ws_root.clone(), vec![]).unwrap();
        let backend = Arc::new(TransientListBackend {
            read_calls: AtomicUsize::new(0),
        });
        let (mut ctx, _, _) = turn_ctx_with_backends(
            tmp.path().to_path_buf(),
            Arc::new(AtomicPermission::allow_all()),
            None,
            Arc::new(tools::NativeCommandBackend::default()),
            tools::FileOpLock::new(),
            false,
        )
        .await;
        ctx.bridge
            .seed_agents_md(Vec::new(), Some(ws_root.clone()), vec![ws_root], None);
        ctx.cwd = sub_dir.clone();
        ctx.workspace = Some(ws.clone());
        ctx.discovery_files = Some(Arc::clone(&backend) as Arc<dyn tools::FileBackend>);
        ctx.agents_md_enabled = true;

        let targets =
            super::discovery_targets(&ctx, "grep", &[tools::ToolAccess::Read(None)], true);
        assert!(
            matches!(targets.as_slice(), [super::DiscoveryTarget::LogicalDir(p)] if p == &sub_dir),
            "expected single LogicalDir({sub_dir:?}), got non-matching targets"
        );

        let mut exec = super::ExecutedCall::from_result(
            "list_dir",
            ToolRunResult::new(true, "ok", "ok"),
            &ToolOrigin::Builtin,
            &serde_json::json!({}),
        );
        exec.discovery_targets = targets;
        let slot = super::Slot {
            lock_key: super::MutationLockKey::SharedRead,
            applied: false,
            selected_call_matches: true,
            bridged: false,
            id: "s1".into(),
            display_id: "s1".into(),
            binding: None,
            batch_seq: None,
            name: "list_dir".into(),
            origin: Some(ToolOrigin::Builtin),
            args: serde_json::json!({}),
            outcome: Some(exec),
            handle: None,
            lock_releaser: None,
            join_on_cancel: false,
            finished: true,
        };
        super::persist_slots(vec![slot], &ctx, &CancellationToken::new(), false, false).await;

        assert_eq!(backend.read_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            ctx.bridge
                .pending_unchecked_logical_dirs(&sub_dir, ws.roots()),
            vec![sub_dir]
        );
    }

    #[tokio::test]
    async fn resolve_logical_grep_start_dir_and_persist_slots_preempt_on_cancel() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct HangingBackend {
            read_calls: AtomicUsize,
        }
        #[async_trait]
        impl tools::FileBackend for HangingBackend {
            fn authority(&self) -> String {
                "remote-test".into()
            }
            async fn resolve(
                &self,
                _: &std::path::Path,
                _: tools::FileIntent,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::PathIdentity> {
                std::future::pending::<()>().await;
                unreachable!()
            }
            async fn read_text(
                &self,
                _: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::TextSnapshot> {
                self.read_calls.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
                unreachable!()
            }
            async fn list_dir(
                &self,
                _: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
                std::future::pending::<()>().await;
                unreachable!()
            }
            async fn write_text(
                &self,
                _: &tools::PathIdentity,
                _: &str,
                _: tools::WritePrecondition,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::WriteReceipt> {
                Err(tools::BackendError::unsupported("write"))
            }
            async fn read_binary(
                &self,
                _: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<Vec<u8>> {
                Err(tools::BackendError::unsupported("bin"))
            }
        }

        let ws_root = PathBuf::from("/remote/ws");
        let target = ws_root.join("sub");
        let ws =
            protocol::WorkspaceIdentity::new("remote".into(), ws_root.clone(), vec![]).unwrap();
        let backend = Arc::new(HangingBackend {
            read_calls: AtomicUsize::new(0),
        });
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            cancel_trigger.cancel();
        });
        let res = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            super::resolve_logical_grep_start_dir(
                &(Arc::clone(&backend) as Arc<dyn tools::FileBackend>),
                &ws,
                &target,
                &cancel,
            ),
        )
        .await
        .expect("resolve_logical_grep_start_dir must preempt cleanly on cancel");
        assert_eq!(res, None);

        let tmp = tempfile::tempdir().unwrap();
        let (mut ctx, _, _) = turn_ctx_with_backends(
            tmp.path().to_path_buf(),
            Arc::new(AtomicPermission::allow_all()),
            None,
            Arc::new(tools::NativeCommandBackend::default()),
            tools::FileOpLock::new(),
            false,
        )
        .await;
        ctx.bridge
            .seed_agents_md(Vec::new(), Some(ws_root.clone()), vec![ws_root], None);
        ctx.cwd = target.clone();
        ctx.workspace = Some(ws);
        ctx.discovery_files = Some(Arc::clone(&backend) as Arc<dyn tools::FileBackend>);
        ctx.agents_md_enabled = true;

        let mut exec = super::ExecutedCall::from_result(
            "list_dir",
            ToolRunResult::new(true, "ok", "ok"),
            &ToolOrigin::Builtin,
            &serde_json::json!({}),
        );
        exec.discovery_targets = vec![super::DiscoveryTarget::LogicalDir(target)];
        let slot = super::Slot {
            lock_key: super::MutationLockKey::SharedRead,
            applied: false,
            selected_call_matches: true,
            bridged: false,
            id: "s1".into(),
            display_id: "s1".into(),
            binding: None,
            batch_seq: None,
            name: "list_dir".into(),
            origin: Some(ToolOrigin::Builtin),
            args: serde_json::json!({}),
            outcome: Some(exec),
            handle: None,
            lock_releaser: None,
            join_on_cancel: false,
            finished: true,
        };
        let pre_cancelled = CancellationToken::new();
        pre_cancelled.cancel();
        super::persist_slots(vec![slot], &ctx, &pre_cancelled, false, false).await;
        assert_eq!(backend.read_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn local_acp_client_files_override_keeps_local_agents_md_discovery_targets() {
        struct ClientOverrideBackend;
        #[async_trait]
        impl tools::FileBackend for ClientOverrideBackend {
            fn authority(&self) -> String {
                "acp-client".into()
            }
            async fn resolve(
                &self,
                path: &std::path::Path,
                _: tools::FileIntent,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::PathIdentity> {
                Ok(tools::PathIdentity {
                    authority: self.authority(),
                    namespace: "local".into(),
                    logical_path: path.to_path_buf(),
                    verified: "v1".into(),
                })
            }
            async fn read_text(
                &self,
                _: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::TextSnapshot> {
                Ok(tools::TextSnapshot::Missing)
            }
            async fn list_dir(
                &self,
                _: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
                Err(tools::BackendError::not_found("missing"))
            }
            async fn write_text(
                &self,
                _: &tools::PathIdentity,
                _: &str,
                _: tools::WritePrecondition,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<tools::WriteReceipt> {
                Err(tools::BackendError::unsupported("write"))
            }
            async fn read_binary(
                &self,
                _: &tools::PathIdentity,
                _: &tools::BackendOperationContext,
            ) -> tools::BackendResult<Vec<u8>> {
                Err(tools::BackendError::unsupported("bin"))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let ws_root = tmp.path().to_path_buf();
        let sub_file = ws_root.join("pkg/lib.rs");
        let ws = protocol::WorkspaceIdentity::new("local".into(), ws_root.clone(), vec![]).unwrap();
        let (mut ctx, _, _) = turn_ctx_with_backends(
            ws_root.clone(),
            Arc::new(AtomicPermission::allow_all()),
            Some(Arc::new(ClientOverrideBackend)),
            Arc::new(tools::NativeCommandBackend::default()),
            tools::FileOpLock::new(),
            false,
        )
        .await;
        ctx.workspace = Some(ws);
        ctx.discovery_files = None;
        ctx.agents_md_enabled = true;

        let is_logical = super::super::compact::uses_remote_agents_paths(&ctx);
        assert!(
            !is_logical,
            "local ACP with native discovery must use local mode"
        );
        let targets = super::discovery_targets(
            &ctx,
            "read_file",
            &[tools::ToolAccess::Read(Some(sub_file))],
            is_logical,
        );
        assert!(
            matches!(targets.as_slice(), [super::DiscoveryTarget::Local(p)] if p.ends_with("pkg/lib.rs")),
            "expected DiscoveryTarget::Local for local ACP FS override"
        );
    }

    #[tokio::test]
    async fn enrich_spawn_agent_projection_preserves_unresolved_role_default_model() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut ctx, _, _) = turn_ctx_with_backends(
            tmp.path().to_path_buf(),
            Arc::new(AtomicPermission::allow_all()),
            None,
            Arc::new(tools::NativeCommandBackend::default()),
            tools::FileOpLock::new(),
            false,
        )
        .await;
        let parent = crate::session::route_bind::current_route_snapshot(&ctx);
        let mut openai_shared = parent.clone();
        openai_shared.route_name = "openai".into();
        openai_shared.model_id = "shared-model".into();
        let mut azure_shared = parent.clone();
        azure_shared.route_name = "azure".into();
        azure_shared.model_id = "shared-model".into();
        ctx.routes = vec![openai_shared, azure_shared];

        let mut catalog = agent::RoleCatalog::builtin();
        catalog
            .register(agent::AgentRole {
                name: "custom_unresolved".into(),
                description: "Role with missing route model".into(),
                fork_turns: Some(tools::ForkTurns::None),
                default_model: Some("missing-provider/missing-model".into()),
                ..Default::default()
            })
            .unwrap();
        catalog
            .register(agent::AgentRole {
                name: "custom_ambiguous".into(),
                description: "Role with ambiguous bare route model".into(),
                fork_turns: Some(tools::ForkTurns::None),
                default_model: Some("shared-model".into()),
                ..Default::default()
            })
            .unwrap();
        *ctx.role_catalog.write().unwrap() = catalog;

        // Missing fixed role model falls back to the parent route with an explicit fallback notice.
        let args = serde_json::json!({
            "task_name": "worker",
            "agent_type": "custom_unresolved",
            "message": "Inspect parser",
        });
        let base = tools::ClassifierProjection {
            text: serde_json::json!({
                "task_name": "worker",
                "agent_type": "custom_unresolved",
                "message": "Inspect parser",
            })
            .to_string(),
            truncated: false,
        };
        let target = super::resolve_spawn_approval_target(&ctx, "call-1", &args).unwrap();
        let notice = target.fallback_notice.as_deref().unwrap();
        assert!(notice.contains("custom_unresolved"), "{notice}");
        assert!(
            notice.contains("missing-provider/missing-model"),
            "{notice}"
        );
        assert!(notice.contains(&parent.model_id), "{notice}");
        let enriched = target.enrich_projection(base);
        let parsed: serde_json::Value = serde_json::from_str(&enriched.text).unwrap();
        assert_eq!(parsed["effective_fork_turns"], "none");
        assert_eq!(parsed["effective_target_provider"], "test");
        assert_eq!(parsed["effective_target_model"], parent.model_id);
        assert_eq!(parsed["cross_provider"], false);

        // Ambiguous bare role model without parent-provider match still surfaces as unresolved.
        let amb_args = serde_json::json!({
            "task_name": "worker-amb",
            "agent_type": "custom_ambiguous",
            "message": "Inspect parser",
        });
        let amb_base = tools::ClassifierProjection {
            text: serde_json::json!({
                "task_name": "worker-amb",
                "agent_type": "custom_ambiguous",
                "message": "Inspect parser",
            })
            .to_string(),
            truncated: false,
        };
        let amb_enriched = super::resolve_spawn_approval_target(&ctx, "call-2", &amb_args)
            .unwrap()
            .enrich_projection(amb_base);
        let amb_parsed: serde_json::Value = serde_json::from_str(&amb_enriched.text).unwrap();
        assert_eq!(amb_parsed["effective_fork_turns"], "none");
        assert_eq!(amb_parsed["effective_target_provider"], "unresolved");
        assert_eq!(amb_parsed["effective_target_model"], "shared-model");
        assert_eq!(amb_parsed["cross_provider"], true);
    }

    struct CountingTrustSource {
        trust: std::sync::Mutex<crate::host::WorkspaceTrust>,
        calls: AtomicUsize,
        seen_workspaces: std::sync::Mutex<Vec<protocol::WorkspaceIdentity>>,
    }

    impl CountingTrustSource {
        fn new(initial: crate::host::WorkspaceTrust) -> Arc<Self> {
            Arc::new(Self {
                trust: std::sync::Mutex::new(initial),
                calls: AtomicUsize::new(0),
                seen_workspaces: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn set(&self, next: crate::host::WorkspaceTrust) {
            *self.trust.lock().unwrap() = next;
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::host::WorkspaceTrustSource for CountingTrustSource {
        async fn resolve(
            &self,
            workspace: &protocol::WorkspaceIdentity,
        ) -> crate::host::WorkspaceTrust {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen_workspaces.lock().unwrap().push(workspace.clone());
            *self.trust.lock().unwrap()
        }
    }

    struct RecordingOncePermission {
        inner: AtomicPermission,
        once_requests: std::sync::Mutex<Vec<tools::OnceApprovalRequest>>,
        once_replies: std::sync::Mutex<std::collections::VecDeque<bool>>,
        preview_count: AtomicUsize,
    }

    impl RecordingOncePermission {
        fn new(once_replies: impl IntoIterator<Item = bool>) -> Arc<Self> {
            Arc::new(Self {
                inner: AtomicPermission::deny_by_default(),
                once_requests: std::sync::Mutex::new(Vec::new()),
                once_replies: std::sync::Mutex::new(once_replies.into_iter().collect()),
                preview_count: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait::async_trait]
    impl PermissionHandle for RecordingOncePermission {
        async fn request(
            &self,
            _name: &str,
            _summary: &str,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            self.preview_count.fetch_add(1, Ordering::SeqCst);
            PermissionDecision::Deny
        }

        async fn request_preview(
            &self,
            _name: &str,
            _preview: &tools::PermissionPreview,
            _grant: Option<PermissionGrant>,
        ) -> PermissionDecision {
            self.preview_count.fetch_add(1, Ordering::SeqCst);
            PermissionDecision::Deny
        }

        async fn request_once(
            &self,
            request: &tools::OnceApprovalRequest,
        ) -> tools::OnceApprovalReply {
            let preview = request
                .host_preview()
                .expect("once request must validate execution owner and call binding");
            assert!(!preview.requirement.allows_reusable());
            self.once_requests.lock().unwrap().push(request.clone());
            match self.once_replies.lock().unwrap().pop_front() {
                Some(true) => tools::OnceApprovalReply::Confirmed(
                    tools::OnceApprovalReceipt::for_binding(&request.binding),
                ),
                Some(false) => tools::OnceApprovalReply::Denied,
                None => tools::OnceApprovalReply::Unavailable,
            }
        }

        fn set_bypass(&self, on: bool) {
            self.inner.set_bypass(on);
        }
        fn bypass(&self) -> bool {
            self.inner.bypass()
        }
        fn set_accept_edits(&self, on: bool) {
            self.inner.set_accept_edits(on);
        }
        fn accept_edits(&self) -> bool {
            self.inner.accept_edits()
        }
        fn set_auto_approve(&self, on: bool) {
            self.inner.set_auto_approve(on);
        }
        fn auto_approve(&self) -> bool {
            self.inner.auto_approve()
        }
        fn grant(&self, grant: PermissionGrant) {
            self.inner.grant(grant);
        }
        fn is_granted(&self, grant: &PermissionGrant) -> bool {
            self.inner.is_granted(grant)
        }
    }

    #[tokio::test]
    async fn revoked_trust_requires_bound_confirmation_after_execution_lock() {
        use super::{
            committed_reads, execute_prepared_attempt, ApprovalOrigin, BatchRejection,
            CallApprovalState, ExecuteOutcome, ExecutionAttempt, MutationLockKey, PreparedCall,
            PreparedInvocation,
        };
        use protocol::InvocationOutcome;

        fn drain_outcomes(
            rx: &mut SessionEventReceiver,
        ) -> std::collections::HashMap<String, InvocationOutcome> {
            let mut found = std::collections::HashMap::new();
            while let Ok(ev) = rx.try_recv() {
                if let SessionEvent::ToolFinished {
                    call_id, outcome, ..
                } = ev
                {
                    found.insert(call_id, outcome);
                }
            }
            found
        }

        fn drain_outcome(rx: &mut SessionEventReceiver, target_call_id: &str) -> InvocationOutcome {
            drain_outcomes(rx)
                .remove(target_call_id)
                .expect("ToolFinished event for call")
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();

        // 1. Unconfirmed workspace identity (workspace = None) returns Unknown when trust source wired.
        let trust = CountingTrustSource::new(crate::host::WorkspaceTrust::Trusted);
        let perm = RecordingOncePermission::new([false, true, true]);
        perm.set_bypass(true);
        let (mut ctx, chat, mut rx) =
            turn_ctx_with_events(cwd.clone(), perm.clone(), empty_policy()).await;
        ctx.executor_session_id = "session-revoked-trust".into();
        *ctx.change_turn.lock().unwrap() = "turn-1".into();
        ctx.workspace_trust_source = Some(trust.clone());
        assert_eq!(
            ctx.effective_workspace_trust().await,
            crate::host::WorkspaceTrust::Unknown
        );
        assert_eq!(trust.call_count(), 0);

        let target_a = cwd.join("a.txt");
        let target_b = cwd.join("b.txt");
        std::fs::write(&target_a, "orig-a").unwrap();
        std::fs::write(&target_b, "orig-b").unwrap();

        // Native read_file remains allowed even when trust is Unknown.
        let read_cancel = CancellationToken::new();
        let read_snap = ctx.bridge.snapshot();
        let _ = execute_tool_calls(
            vec![
                ToolCall {
                    id: "prime-read-a".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({
                        "file_path": target_a.to_string_lossy(),
                    })
                    .to_string(),
                },
                ToolCall {
                    id: "prime-read-b".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({
                        "file_path": target_b.to_string_lossy(),
                    })
                    .to_string(),
                },
            ],
            &ctx,
            &read_cancel,
            &read_snap,
        )
        .await;
        submit_read_results(&ctx).await;
        let prime_outcomes = drain_outcomes(&mut rx);
        assert_eq!(
            prime_outcomes.get("prime-read-a"),
            Some(&InvocationOutcome::Succeeded)
        );
        assert_eq!(
            prime_outcomes.get("prime-read-b"),
            Some(&InvocationOutcome::Succeeded)
        );

        // 2. Bind workspace and start an edit call while Trusted under bypass.
        ctx.workspace = Some(ws.clone());

        let lock_guard = ctx
            .bridge
            .file_op_lock()
            .reserve_write_path(&target_a.to_string_lossy())
            .wait()
            .await;

        let cancel = CancellationToken::new();
        let tools_snap = ctx.bridge.snapshot();
        let batch_handle = tokio::spawn({
            let ctx = ctx.clone();
            let cancel = cancel.clone();
            let path = target_a.to_string_lossy().into_owned();
            async move {
                execute_tool_calls(
                    vec![ToolCall {
                        id: "call-revoked-edit".into(),
                        name: "write_file".into(),
                        arguments: serde_json::json!({
                            "file_path": path,
                            "content": "revoked-write",
                        })
                        .to_string(),
                    }],
                    &ctx,
                    &cancel,
                    &tools_snap,
                )
                .await
            }
        });

        timeout(Duration::from_secs(2), async {
            while trust.call_count() < 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("preflight read trust");
        assert_eq!(trust.call_count(), 1, "initial phase must read trust once");
        trust.set(crate::host::WorkspaceTrust::Untrusted);
        drop(lock_guard);

        let _batch = timeout(Duration::from_secs(3), batch_handle)
            .await
            .expect("batch finished")
            .expect("join");
        assert_eq!(
            drain_outcome(&mut rx, "call-revoked-edit"),
            InvocationOutcome::Denied
        );
        assert_eq!(
            std::fs::read_to_string(&target_a).unwrap(),
            "orig-a",
            "denied post-lock once confirmation must not mutate file"
        );
        assert_eq!(
            perm.once_requests.lock().unwrap().len(),
            1,
            "post-lock trust revocation must trigger bound once confirmation"
        );
        assert!(matches!(
            perm.once_requests.lock().unwrap()[0].reason,
            tools::OnceApprovalReason::UntrustedWorkspace
        ));
        assert_eq!(perm.preview_count.load(Ordering::SeqCst), 0);

        // 3. Repeat with valid once confirmation after lock revocation -> succeeds once & does not record grant.
        trust.set(crate::host::WorkspaceTrust::Trusted);
        let lock_guard2 = ctx
            .bridge
            .file_op_lock()
            .reserve_write_path(&target_b.to_string_lossy())
            .wait()
            .await;
        let tools_snap2 = ctx.bridge.snapshot();
        let prev_reads = trust.call_count();
        let batch_handle2 = tokio::spawn({
            let ctx = ctx.clone();
            let cancel = cancel.clone();
            let path = target_b.to_string_lossy().into_owned();
            async move {
                execute_tool_calls(
                    vec![ToolCall {
                        id: "call-revoked-allow-once".into(),
                        name: "write_file".into(),
                        arguments: serde_json::json!({
                            "file_path": path,
                            "content": "confirmed-once-write",
                        })
                        .to_string(),
                    }],
                    &ctx,
                    &cancel,
                    &tools_snap2,
                )
                .await
            }
        });
        timeout(Duration::from_secs(2), async {
            while trust.call_count() <= prev_reads {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("preflight2 read trust");
        trust.set(crate::host::WorkspaceTrust::Untrusted);
        drop(lock_guard2);
        let _batch2 = timeout(Duration::from_secs(3), batch_handle2)
            .await
            .expect("batch2 finished")
            .expect("join2");
        assert_eq!(
            drain_outcome(&mut rx, "call-revoked-allow-once"),
            InvocationOutcome::Succeeded
        );
        assert_eq!(
            std::fs::read_to_string(&target_b).unwrap(),
            "confirmed-once-write"
        );

        // 4. Parallel batch of two edits shares a SINGLE initial trust read while lock blocks post-lock checks.
        let shared_lock = ctx.bridge.file_op_lock().reserve_shared_read().wait().await;
        let parallel_trust = CountingTrustSource::new(crate::host::WorkspaceTrust::Trusted);
        let mut p_ctx = ctx.clone();
        p_ctx.workspace_trust_source = Some(parallel_trust.clone());
        let parallel_perm = RecordingOncePermission::new([]);
        parallel_perm.set_accept_edits(true);
        p_ctx.permission = parallel_perm.clone();
        let p_snap = p_ctx.bridge.snapshot();
        let p_handle = tokio::spawn({
            let p_ctx = p_ctx.clone();
            let cancel = cancel.clone();
            let p1 = cwd.join("p1.txt").to_string_lossy().into_owned();
            let p2 = cwd.join("p2.txt").to_string_lossy().into_owned();
            async move {
                execute_tool_calls(
                    vec![
                        ToolCall {
                            id: "p1".into(),
                            name: "write_file".into(),
                            arguments: serde_json::json!({"file_path": p1, "content": "1"})
                                .to_string(),
                        },
                        ToolCall {
                            id: "p2".into(),
                            name: "write_file".into(),
                            arguments: serde_json::json!({"file_path": p2, "content": "2"})
                                .to_string(),
                        },
                    ],
                    &p_ctx,
                    &cancel,
                    &p_snap,
                )
                .await
            }
        });
        timeout(Duration::from_secs(2), async {
            while parallel_trust.call_count() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("parallel batch resolved trust");
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            parallel_trust.call_count(),
            1,
            "initial admission phase of parallel batch must read trust only once"
        );
        drop(shared_lock);
        let _ = p_handle.await.unwrap();

        // 5. Ahead-of-order `automatic_only` edit with Untrusted workspace must be rejected under lock without prompt.
        let mut prepared_auto = PreparedCall {
            automatic_only: true,
            approval_state: CallApprovalState::new(),
            recheck_preview: Some(tools::PermissionPreview::new("write_file", "auto edit")),
            recheck_grant: None,
            approved_target: None,
            approved_remote_target: None,
            create_only: true,
            preview_digest: None,
            reads: committed_reads(&ctx),
            reviewed: tools::ReviewedDeclarations::default(),
            display_id: "auto-only-revoked".into(),
            call: ToolCall {
                id: "auto-only-revoked".into(),
                name: "write_file".into(),
                arguments: serde_json::json!({
                    "file_path": cwd.join("auto_revoked.txt").to_string_lossy(),
                    "content": "should-not-write",
                })
                .to_string(),
            },
            effective_name: "write_file".into(),
            tool_id: "write_file".into(),
            bridged_via_tool_call: false,
            args: serde_json::json!({
                "file_path": cwd.join("auto_revoked.txt").to_string_lossy(),
                "content": "should-not-write",
            }),
            accesses: vec![tools::ToolAccess::Edit(cwd.join("auto_revoked.txt"))],
            summary: "auto edit".into(),
            evaluated: tools::PolicyEvaluation::default(),
            lock_key: MutationLockKey::Exclusive,
            bash_readonly_proof: None,
            shell_approval: None,
            once: None,
            once_grant: None,
            origin: ToolOrigin::Builtin,
            invocation: PreparedInvocation::ToolArgs(serde_json::json!({
                "file_path": cwd.join("auto_revoked.txt").to_string_lossy(),
                "content": "should-not-write",
            })),
        };
        prepared_auto.approval_state.origin = ApprovalOrigin::AutoFastPath;
        let auto_perm = RecordingOncePermission::new([true]);
        auto_perm.set_accept_edits(true);
        ctx.permission = auto_perm.clone();
        trust.set(crate::host::WorkspaceTrust::Untrusted);
        let auto_snap = ctx.bridge.snapshot();
        let auto_attempt = execute_prepared_attempt(
            &ctx,
            prepared_auto,
            None,
            &cancel,
            &BatchRejection::new(&cancel),
            0,
            &auto_snap,
        )
        .await;
        match auto_attempt {
            ExecutionAttempt::Complete(ExecuteOutcome::Finished(executed)) => {
                assert_eq!(executed.outcome, InvocationOutcome::Denied);
                assert_eq!(auto_perm.once_requests.lock().unwrap().len(), 0);
            }
            _ => panic!("automatic_only call must deny cleanly without AutoFastPath promotion when Untrusted"),
        }
        chat.shutdown_history().await.unwrap();
    }

    #[tokio::test]
    async fn post_lock_allow_session_skips_and_writes_no_grant_when_earlier_call_rejected() {
        use super::{
            committed_reads, execute_prepared_attempt, ApprovalOrigin, BatchRejection,
            CallApprovalState, ExecuteOutcome, ExecutionAttempt, MutationLockKey, PreparedCall,
            PreparedInvocation,
        };
        use protocol::InvocationOutcome;
        use tokio::sync::Notify;

        enum PreviewMode {
            WaitThenAllowSession {
                entered: Arc<Notify>,
                release: Arc<Notify>,
            },
            MarkRejectedAndAllowSession {
                batch: BatchRejection,
                earlier_seq: usize,
            },
        }

        struct ScriptedPostLockPermission {
            inner: AtomicPermission,
            preview_mode: Mutex<Option<PreviewMode>>,
            once_mark_rejected: Mutex<Option<(BatchRejection, usize)>>,
            grants: Mutex<Vec<PermissionGrant>>,
        }

        impl ScriptedPostLockPermission {
            fn new_preview(mode: PreviewMode) -> Arc<Self> {
                Arc::new(Self {
                    inner: AtomicPermission::deny_by_default(),
                    preview_mode: Mutex::new(Some(mode)),
                    once_mark_rejected: Mutex::new(None),
                    grants: Mutex::new(Vec::new()),
                })
            }

            fn new_once_rejected(batch: BatchRejection, earlier_seq: usize) -> Arc<Self> {
                Arc::new(Self {
                    inner: AtomicPermission::deny_by_default(),
                    preview_mode: Mutex::new(None),
                    once_mark_rejected: Mutex::new(Some((batch, earlier_seq))),
                    grants: Mutex::new(Vec::new()),
                })
            }
        }

        #[async_trait]
        impl PermissionHandle for ScriptedPostLockPermission {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<PermissionGrant>,
            ) -> PermissionDecision {
                PermissionDecision::Deny
            }

            async fn request_preview(
                &self,
                _name: &str,
                _preview: &tools::PermissionPreview,
                _grant: Option<PermissionGrant>,
            ) -> PermissionDecision {
                PermissionDecision::Deny
            }

            async fn request_preview_reply(
                &self,
                _name: &str,
                _preview: &tools::PermissionPreview,
                _grant: Option<PermissionGrant>,
            ) -> tools::ApprovalReply<PermissionDecision> {
                let mode = self.preview_mode.lock().unwrap().take();
                match mode {
                    Some(PreviewMode::WaitThenAllowSession { entered, release }) => {
                        let released = release.notified();
                        tokio::pin!(released);
                        released.as_mut().enable();
                        entered.notify_one();
                        released.await;
                        tools::ApprovalReply::Decision(PermissionDecision::AllowSession)
                    }
                    Some(PreviewMode::MarkRejectedAndAllowSession { batch, earlier_seq }) => {
                        batch.mark_rejected(earlier_seq);
                        tools::ApprovalReply::Decision(PermissionDecision::AllowSession)
                    }
                    None => tools::ApprovalReply::Decision(PermissionDecision::Deny),
                }
            }

            async fn request_once_reply(
                &self,
                request: &tools::OnceApprovalRequest,
            ) -> tools::ApprovalReply<tools::OnceApprovalReply> {
                if let Some((batch, earlier_seq)) = self.once_mark_rejected.lock().unwrap().take() {
                    batch.mark_rejected(earlier_seq);
                }
                tools::ApprovalReply::Decision(tools::OnceApprovalReply::Confirmed(
                    tools::OnceApprovalReceipt::for_binding(&request.binding),
                ))
            }

            fn set_bypass(&self, on: bool) {
                self.inner.set_bypass(on);
            }
            fn bypass(&self) -> bool {
                self.inner.bypass()
            }
            fn set_accept_edits(&self, on: bool) {
                self.inner.set_accept_edits(on);
            }
            fn accept_edits(&self) -> bool {
                self.inner.accept_edits()
            }
            fn set_auto_approve(&self, on: bool) {
                self.inner.set_auto_approve(on);
            }
            fn auto_approve(&self) -> bool {
                self.inner.auto_approve()
            }
            fn grant(&self, grant: PermissionGrant) {
                self.grants.lock().unwrap().push(grant.clone());
                self.inner.grant(grant);
            }
            fn is_granted(&self, grant: &PermissionGrant) -> bool {
                self.inner.is_granted(grant)
            }
        }

        fn make_prepared_write(
            ctx: &TurnCtx,
            call_id: &str,
            path: &std::path::Path,
            grant: PermissionGrant,
        ) -> PreparedCall {
            let mut approval_state = CallApprovalState::new();
            approval_state.origin = ApprovalOrigin::AutoFastPath;
            let args = serde_json::json!({
                "file_path": path.to_string_lossy(),
                "content": "should-not-write",
            });
            PreparedCall {
                automatic_only: false,
                approval_state,
                recheck_preview: Some(tools::PermissionPreview::new(call_id, "write_file")),
                recheck_grant: Some(grant),
                approved_target: None,
                approved_remote_target: None,
                create_only: true,
                preview_digest: None,
                reads: committed_reads(ctx),
                reviewed: tools::ReviewedDeclarations::default(),
                display_id: call_id.into(),
                call: ToolCall {
                    id: call_id.into(),
                    name: "write_file".into(),
                    arguments: args.to_string(),
                },
                effective_name: "write_file".into(),
                tool_id: "write_file".into(),
                bridged_via_tool_call: false,
                args: args.clone(),
                accesses: vec![tools::ToolAccess::Edit(path.to_path_buf())],
                summary: "write_file".into(),
                evaluated: tools::PolicyEvaluation::default(),
                lock_key: MutationLockKey::Exclusive,
                bash_readonly_proof: None,
                shell_approval: None,
                once: None,
                once_grant: None,
                origin: ToolOrigin::Builtin,
                invocation: PreparedInvocation::ToolArgs(args),
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
        let cancel = CancellationToken::new();

        // Case A: Prompt blocks while earlier call rejects, then returns AllowSession on wake.
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let perm_a = ScriptedPostLockPermission::new_preview(PreviewMode::WaitThenAllowSession {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let (mut ctx_a, chat_a, _rx_a) =
            turn_ctx_with_events(cwd.clone(), perm_a.clone(), empty_policy()).await;
        ctx_a.workspace = Some(ws.clone());
        ctx_a.workspace_trust_source = Some(CountingTrustSource::new(
            crate::host::WorkspaceTrust::Trusted,
        ));
        let path_a = cwd.join("a.txt");
        let grant_a = PermissionGrant::Path {
            tool: "write_file".into(),
            path: path_a.to_string_lossy().into_owned(),
        };
        let prepared_a = make_prepared_write(&ctx_a, "call-a", &path_a, grant_a.clone());
        let batch_a = BatchRejection::new(&cancel);
        let snap_a = ctx_a.bridge.snapshot();
        let attempt_a = tokio::spawn({
            let ctx_a = ctx_a.clone();
            let cancel = cancel.clone();
            let batch_a = batch_a.clone();
            async move {
                execute_prepared_attempt(&ctx_a, prepared_a, None, &cancel, &batch_a, 1, &snap_a)
                    .await
            }
        });
        timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("post-lock preview prompt entered");
        batch_a.mark_rejected(0);
        tokio::task::yield_now().await;
        release.notify_one();
        let res_a = timeout(Duration::from_secs(2), attempt_a)
            .await
            .expect("attempt_a finished")
            .unwrap();
        match res_a {
            ExecutionAttempt::Complete(ExecuteOutcome::Finished(executed)) => {
                assert_eq!(executed.outcome, InvocationOutcome::Skipped);
            }
            _ => panic!("expected skipped execution after earlier batch rejection"),
        }
        assert!(!perm_a.is_granted(&grant_a));
        assert!(perm_a.grants.lock().unwrap().is_empty());
        assert!(!path_a.exists());
        chat_a.shutdown_history().await.unwrap();

        // Case B: Simultaneous mark_rejected(0) right as AllowSession returns immediately.
        let batch_b = BatchRejection::new(&cancel);
        let perm_b =
            ScriptedPostLockPermission::new_preview(PreviewMode::MarkRejectedAndAllowSession {
                batch: batch_b.clone(),
                earlier_seq: 0,
            });
        let (mut ctx_b, chat_b, _rx_b) =
            turn_ctx_with_events(cwd.clone(), perm_b.clone(), empty_policy()).await;
        ctx_b.workspace = Some(ws.clone());
        ctx_b.workspace_trust_source = Some(CountingTrustSource::new(
            crate::host::WorkspaceTrust::Trusted,
        ));
        let path_b = cwd.join("b.txt");
        let grant_b = PermissionGrant::Path {
            tool: "write_file".into(),
            path: path_b.to_string_lossy().into_owned(),
        };
        let prepared_b = make_prepared_write(&ctx_b, "call-b", &path_b, grant_b.clone());
        let snap_b = ctx_b.bridge.snapshot();
        let res_b =
            execute_prepared_attempt(&ctx_b, prepared_b, None, &cancel, &batch_b, 1, &snap_b).await;
        match res_b {
            ExecutionAttempt::Complete(ExecuteOutcome::Finished(executed)) => {
                assert_eq!(executed.outcome, InvocationOutcome::Skipped);
            }
            _ => panic!("simultaneous rejection must skip and block AllowSession grant"),
        }
        assert!(!perm_b.is_granted(&grant_b));
        assert!(perm_b.grants.lock().unwrap().is_empty());
        assert!(!path_b.exists());
        chat_b.shutdown_history().await.unwrap();

        // Case C: Simultaneous mark_rejected(0) right as Untrusted once-confirmation returns Confirmed.
        let batch_c = BatchRejection::new(&cancel);
        let perm_c = ScriptedPostLockPermission::new_once_rejected(batch_c.clone(), 0);
        let (mut ctx_c, chat_c, _rx_c) =
            turn_ctx_with_events(cwd.clone(), perm_c, empty_policy()).await;
        ctx_c.workspace = Some(ws);
        ctx_c.workspace_trust_source = Some(CountingTrustSource::new(
            crate::host::WorkspaceTrust::Untrusted,
        ));
        let path_c = cwd.join("c.txt");
        let grant_c = PermissionGrant::Path {
            tool: "write_file".into(),
            path: path_c.to_string_lossy().into_owned(),
        };
        let prepared_c = make_prepared_write(&ctx_c, "call-c", &path_c, grant_c);
        let snap_c = ctx_c.bridge.snapshot();
        let res_c =
            execute_prepared_attempt(&ctx_c, prepared_c, None, &cancel, &batch_c, 1, &snap_c).await;
        match res_c {
            ExecutionAttempt::Complete(ExecuteOutcome::Finished(executed)) => {
                assert_eq!(executed.outcome, InvocationOutcome::Skipped);
            }
            _ => panic!("simultaneous rejection must skip post-lock once confirmation"),
        }
        assert!(!path_c.exists());
        chat_c.shutdown_history().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_approve_classifier_allow_downgrade_to_untrusted_serializes_and_skips_on_batch_rejection(
    ) {
        use crate::aux_model::{
            AuxCallOptions, AuxLlmClient, AuxLlmFailure, AuxModelRouter, AuxResponseContract,
            SmallModelRoute,
        };
        use protocol::{ConversationRequest, ConversationResponse, StopReason};
        use sampler::OneShotCompletion;
        use tokio::sync::Notify;

        struct GatedAllowAuxClient {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait]
        impl AuxLlmClient for GatedAllowAuxClient {
            async fn complete(
                &self,
                route: &crate::RouteSnapshot,
                _request: ConversationRequest,
                options: &AuxCallOptions,
                _cancel: &CancellationToken,
            ) -> Result<OneShotCompletion, AuxLlmFailure> {
                let released = self.release.notified();
                tokio::pin!(released);
                released.as_mut().enable();
                self.entered.notify_one();
                released.await;
                let config = crate::sampler_config_from_route(
                    route,
                    sampler::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT,
                )
                .unwrap();
                let url = sampler::endpoint_url(
                    &config.base_url,
                    config.api_backend.path(),
                    &config.query_params,
                )
                .unwrap();
                let endpoint =
                    matches!(options.response_contract, AuxResponseContract::Approval(_)).then(
                        || sampler::SamplingEndpointIdentity::from_url(&config, &url).unwrap(),
                    );
                let mut response = ConversationResponse::assistant(
                    "",
                    vec![ToolCall {
                        id: "approval".into(),
                        name: "respond_approval".into(),
                        arguments: r#"{"verdict":"allow","reason":""}"#.into(),
                    }],
                );
                response.stop_reason = Some(StopReason::ToolCalls);
                Ok(OneShotCompletion { response, endpoint })
            }
        }

        struct GatedOnceBatchPermission {
            inner: AtomicPermission,
            once_entered: Arc<Notify>,
            once_release: Arc<Notify>,
            once_requests: Mutex<Vec<tools::OnceApprovalRequest>>,
            once_outcomes: Mutex<VecDeque<bool>>,
            preview_count: AtomicUsize,
        }

        impl GatedOnceBatchPermission {
            fn new(
                once_entered: Arc<Notify>,
                once_release: Arc<Notify>,
                outcomes: impl IntoIterator<Item = bool>,
            ) -> Arc<Self> {
                let inner = AtomicPermission::deny_by_default();
                inner.set_auto_approve(true);
                Arc::new(Self {
                    inner,
                    once_entered,
                    once_release,
                    once_requests: Mutex::new(Vec::new()),
                    once_outcomes: Mutex::new(outcomes.into_iter().collect()),
                    preview_count: AtomicUsize::new(0),
                })
            }
        }

        #[async_trait]
        impl PermissionHandle for GatedOnceBatchPermission {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<PermissionGrant>,
            ) -> PermissionDecision {
                self.preview_count.fetch_add(1, Ordering::SeqCst);
                PermissionDecision::Deny
            }

            async fn request_preview(
                &self,
                _name: &str,
                _preview: &tools::PermissionPreview,
                _grant: Option<PermissionGrant>,
            ) -> PermissionDecision {
                self.preview_count.fetch_add(1, Ordering::SeqCst);
                PermissionDecision::Deny
            }

            async fn request_once_reply(
                &self,
                request: &tools::OnceApprovalRequest,
            ) -> tools::ApprovalReply<tools::OnceApprovalReply> {
                self.once_requests.lock().unwrap().push(request.clone());
                let released = self.once_release.notified();
                tokio::pin!(released);
                released.as_mut().enable();
                self.once_entered.notify_one();
                released.await;
                let allow = self
                    .once_outcomes
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(false);
                tools::ApprovalReply::Decision(if allow {
                    tools::OnceApprovalReply::Confirmed(tools::OnceApprovalReceipt::for_binding(
                        &request.binding,
                    ))
                } else {
                    tools::OnceApprovalReply::Denied
                })
            }

            fn set_bypass(&self, on: bool) {
                self.inner.set_bypass(on);
            }
            fn bypass(&self) -> bool {
                self.inner.bypass()
            }
            fn set_accept_edits(&self, on: bool) {
                self.inner.set_accept_edits(on);
            }
            fn accept_edits(&self) -> bool {
                self.inner.accept_edits()
            }
            fn set_auto_approve(&self, on: bool) {
                self.inner.set_auto_approve(on);
            }
            fn auto_approve(&self) -> bool {
                self.inner.auto_approve()
            }
            fn grant(&self, grant: PermissionGrant) {
                self.inner.grant(grant);
            }
            fn is_granted(&self, grant: &PermissionGrant) -> bool {
                self.inner.is_granted(grant)
            }
        }

        struct NoopMcpTool {
            id: String,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl tools::ErasedTool for NoopMcpTool {
            fn id(&self) -> &str {
                &self.id
            }
            fn definition(&self) -> protocol::ToolSpec {
                protocol::ToolSpec {
                    name: self.id.clone(),
                    description: "noop".into(),
                    parameters: serde_json::json!({"type":"object"}),
                }
            }
            fn classifier_projection(
                &self,
                _args: &serde_json::Value,
            ) -> tools::ClassifierProjection {
                tools::ClassifierProjection {
                    text: "noop".into(),
                    truncated: false,
                }
            }
            async fn call(
                &self,
                _ctx: tools::ToolContext,
                _args: serde_json::Value,
            ) -> tools::ToolRunResult {
                self.calls.fetch_add(1, Ordering::SeqCst);
                tools::ToolRunResult::new(true, "ok", "mcp")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();

        let make_router = |entered, release| {
            let mut route = AuxModelRouter::unavailable_stub().main_route();
            route.endpoint.api_backend = ApiBackend::ChatCompletions;
            route.endpoint.base_url = "http://127.0.0.1:9".into();
            route.endpoint.context_window = 64_000;
            route.endpoint.max_completion_tokens = 4096;
            Arc::new(AuxModelRouter::new(
                SmallModelRoute::Unconfigured,
                Arc::new(move || route.clone()),
                None,
                None,
                Arc::new(GatedAllowAuxClient { entered, release }),
            ))
        };

        // Part 1: Parallel batch with Call 0 waiting on lock and Call 1 in classifier.
        // Trust revokes to Untrusted; Call 0 opens post-lock once prompt; Call 1 classifier returns Allow.
        // Call 1 MUST wait behind Call 0 (`once_requests.len() == 1`) and MUST skip without prompting when Call 0 denies.
        let clf_entered = Arc::new(Notify::new());
        let clf_release = Arc::new(Notify::new());
        let once_entered = Arc::new(Notify::new());
        let once_release = Arc::new(Notify::new());
        let perm1 = GatedOnceBatchPermission::new(
            Arc::clone(&once_entered),
            Arc::clone(&once_release),
            [false],
        );
        let mcp_calls1 = Arc::new(AtomicUsize::new(0));
        let (mut ctx1, chat1, _rx1) =
            turn_ctx_with_events(cwd.clone(), perm1.clone(), empty_policy()).await;
        ctx1.bridge
            .replace_mcp_tools(
                1,
                vec![tools::RegisteredTool {
                    tool: Arc::new(NoopMcpTool {
                        id: "srv__act".into(),
                        calls: Arc::clone(&mcp_calls1),
                    }),
                    origin: ToolOrigin::Mcp {
                        server: "srv".into(),
                        tool: "act".into(),
                        config_fingerprint: "fp-act".into(),
                    },
                    access: tools::RegistrationAccess::Mcp,
                }],
            )
            .unwrap();
        ctx1.aux_model = make_router(Arc::clone(&clf_entered), Arc::clone(&clf_release));
        let trust1 = CountingTrustSource::new(crate::host::WorkspaceTrust::Trusted);
        ctx1.workspace = Some(ws.clone());
        ctx1.workspace_trust_source = Some(trust1.clone());

        let file_a = cwd.join("a_batch.txt");
        let lock_a = ctx1
            .bridge
            .file_op_lock()
            .reserve_write_path(&file_a.to_string_lossy())
            .wait()
            .await;
        let cancel = CancellationToken::new();
        let snap1 = ctx1.bridge.snapshot();
        let exec1 = tokio::spawn({
            let ctx1 = ctx1.clone();
            let cancel = cancel.clone();
            let file_a_str = file_a.to_string_lossy().into_owned();
            async move {
                execute_tool_calls(
                    vec![
                        tool_call(
                            "call-0",
                            "write_file",
                            &serde_json::json!({"file_path": file_a_str, "content": "x"})
                                .to_string(),
                        ),
                        tool_call("call-1", "srv__act", "{}"),
                    ],
                    &ctx1,
                    &cancel,
                    &snap1,
                )
                .await
            }
        });

        timeout(Duration::from_secs(2), clf_entered.notified())
            .await
            .expect("call-1 entered classifier");
        trust1.set(crate::host::WorkspaceTrust::Untrusted);
        drop(lock_a);

        timeout(Duration::from_secs(2), once_entered.notified())
            .await
            .expect("call-0 entered post-lock once confirmation");
        assert_eq!(perm1.once_requests.lock().unwrap().len(), 1);

        clf_release.notify_one();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            perm1.once_requests.lock().unwrap().len(),
            1,
            "call-1 fallback confirmation must serialize behind active call-0 prompt"
        );
        assert_eq!(perm1.preview_count.load(Ordering::SeqCst), 0);

        once_release.notify_one();
        let res1 = timeout(Duration::from_secs(2), exec1)
            .await
            .expect("batch1 finished")
            .unwrap();
        assert!(matches!(
            res1,
            super::ToolBatch::Stop(crate::TurnOutcome::PermissionDenied)
        ));
        assert_eq!(
            perm1.once_requests.lock().unwrap().len(),
            1,
            "call-1 must skip without opening a confirmation prompt after call-0 rejection"
        );
        assert_eq!(mcp_calls1.load(Ordering::SeqCst), 0);
        assert!(!file_a.exists());
        chat1.shutdown_history().await.unwrap();

        // Part 2: When Call 0 confirms instead of denying, Call 1 opens its once prompt serially after Call 0.
        let clf_entered2 = Arc::new(Notify::new());
        let clf_release2 = Arc::new(Notify::new());
        let once_entered2 = Arc::new(Notify::new());
        let once_release2 = Arc::new(Notify::new());
        let perm2 = GatedOnceBatchPermission::new(
            Arc::clone(&once_entered2),
            Arc::clone(&once_release2),
            [true, true],
        );
        let mcp_calls2 = Arc::new(AtomicUsize::new(0));
        let (mut ctx2, chat2, _rx2) =
            turn_ctx_with_events(cwd.clone(), perm2.clone(), empty_policy()).await;
        ctx2.bridge
            .replace_mcp_tools(
                1,
                vec![tools::RegisteredTool {
                    tool: Arc::new(NoopMcpTool {
                        id: "srv__act".into(),
                        calls: Arc::clone(&mcp_calls2),
                    }),
                    origin: ToolOrigin::Mcp {
                        server: "srv".into(),
                        tool: "act".into(),
                        config_fingerprint: "fp-act".into(),
                    },
                    access: tools::RegistrationAccess::Mcp,
                }],
            )
            .unwrap();
        ctx2.aux_model = make_router(Arc::clone(&clf_entered2), Arc::clone(&clf_release2));
        let trust2 = CountingTrustSource::new(crate::host::WorkspaceTrust::Trusted);
        ctx2.workspace = Some(ws);
        ctx2.workspace_trust_source = Some(trust2.clone());

        let file_a2 = cwd.join("a_serial.txt");
        let lock_a2 = ctx2
            .bridge
            .file_op_lock()
            .reserve_write_path(&file_a2.to_string_lossy())
            .wait()
            .await;
        let snap2 = ctx2.bridge.snapshot();
        let exec2 = tokio::spawn({
            let ctx2 = ctx2.clone();
            let cancel = cancel.clone();
            let file_a2_str = file_a2.to_string_lossy().into_owned();
            async move {
                execute_tool_calls(
                    vec![
                        tool_call(
                            "call-0",
                            "write_file",
                            &serde_json::json!({"file_path": file_a2_str, "content": "ok"})
                                .to_string(),
                        ),
                        tool_call("call-1", "srv__act", "{}"),
                    ],
                    &ctx2,
                    &cancel,
                    &snap2,
                )
                .await
            }
        });

        timeout(Duration::from_secs(2), clf_entered2.notified())
            .await
            .expect("call-1 entered classifier");
        trust2.set(crate::host::WorkspaceTrust::Untrusted);
        drop(lock_a2);

        timeout(Duration::from_secs(2), once_entered2.notified())
            .await
            .expect("call-0 entered once confirmation");
        clf_release2.notify_one();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(perm2.once_requests.lock().unwrap().len(), 1);

        // Confirm call-0; call-1 should then enter once confirmation serially.
        once_release2.notify_one();
        timeout(Duration::from_secs(2), async {
            while perm2.once_requests.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("call-1 must open once confirmation after call-0 resolves");
        once_release2.notify_one();

        let res2 = timeout(Duration::from_secs(2), exec2)
            .await
            .expect("batch2 finished")
            .unwrap();
        assert!(matches!(res2, super::ToolBatch::Continue));
        assert_eq!(std::fs::read_to_string(&file_a2).unwrap(), "ok");
        assert_eq!(mcp_calls2.load(Ordering::SeqCst), 1);
        assert_eq!(perm2.preview_count.load(Ordering::SeqCst), 0);
        chat2.shutdown_history().await.unwrap();
    }

    #[tokio::test]
    async fn untrusted_shell_preflight_cancels_when_earlier_batch_call_rejects() {
        use tokio::sync::Notify;

        struct ShellAbortBatchPerm {
            inner: AtomicPermission,
            bash_once_entered: Arc<Notify>,
            write_once_entered: Arc<Notify>,
            write_once_release: Arc<Notify>,
            seen_calls: Mutex<Vec<String>>,
        }

        #[async_trait]
        impl PermissionHandle for ShellAbortBatchPerm {
            async fn request(
                &self,
                _name: &str,
                _summary: &str,
                _grant: Option<PermissionGrant>,
            ) -> PermissionDecision {
                PermissionDecision::Deny
            }

            async fn request_once_reply(
                &self,
                request: &tools::OnceApprovalRequest,
            ) -> tools::ApprovalReply<tools::OnceApprovalReply> {
                self.seen_calls
                    .lock()
                    .unwrap()
                    .push(request.binding.call_id.clone());
                if request.tool_name == "bash" {
                    self.bash_once_entered.notify_one();
                    std::future::pending::<()>().await;
                    unreachable!()
                }
                let released = self.write_once_release.notified();
                tokio::pin!(released);
                released.as_mut().enable();
                self.write_once_entered.notify_one();
                released.await;
                tools::ApprovalReply::Decision(tools::OnceApprovalReply::Denied)
            }

            fn set_bypass(&self, on: bool) {
                self.inner.set_bypass(on);
            }
            fn bypass(&self) -> bool {
                self.inner.bypass()
            }
            fn set_accept_edits(&self, on: bool) {
                self.inner.set_accept_edits(on);
            }
            fn accept_edits(&self) -> bool {
                self.inner.accept_edits()
            }
            fn set_auto_approve(&self, on: bool) {
                self.inner.set_auto_approve(on);
            }
            fn auto_approve(&self) -> bool {
                self.inner.auto_approve()
            }
            fn grant(&self, grant: PermissionGrant) {
                self.inner.grant(grant);
            }
            fn is_granted(&self, grant: &PermissionGrant) -> bool {
                self.inner.is_granted(grant)
            }
        }

        struct CountingTrustSource {
            trust: Mutex<crate::host::WorkspaceTrust>,
        }

        #[async_trait]
        impl crate::host::WorkspaceTrustSource for CountingTrustSource {
            async fn resolve(
                &self,
                _workspace: &protocol::WorkspaceIdentity,
            ) -> crate::host::WorkspaceTrust {
                *self.trust.lock().unwrap()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let ws = protocol::WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
        let bash_once_entered = Arc::new(Notify::new());
        let write_once_entered = Arc::new(Notify::new());
        let write_once_release = Arc::new(Notify::new());

        let perm = Arc::new(ShellAbortBatchPerm {
            inner: AtomicPermission::deny_by_default(),
            bash_once_entered: Arc::clone(&bash_once_entered),
            write_once_entered: Arc::clone(&write_once_entered),
            write_once_release: Arc::clone(&write_once_release),
            seen_calls: Mutex::new(Vec::new()),
        });
        perm.set_auto_approve(true);

        let (mut ctx, chat, _rx) =
            turn_ctx_with_events(cwd.clone(), perm.clone(), empty_policy()).await;
        let trust = Arc::new(CountingTrustSource {
            trust: Mutex::new(crate::host::WorkspaceTrust::Trusted),
        });
        ctx.workspace = Some(ws);
        ctx.workspace_trust_source = Some(trust.clone());

        let file_a = cwd.join("locked_write.txt");
        let lock_a = ctx
            .bridge
            .file_op_lock()
            .reserve_write_path(&file_a.to_string_lossy())
            .wait()
            .await;

        let cancel = CancellationToken::new();
        let snap = ctx.bridge.snapshot();
        let exec = tokio::spawn({
            let ctx = ctx.clone();
            let cancel = cancel.clone();
            let file_a_str = file_a.to_string_lossy().into_owned();
            async move {
                execute_tool_calls(
                    vec![
                        tool_call(
                            "call-write",
                            "write_file",
                            &serde_json::json!({"file_path": file_a_str, "content": "denied"})
                                .to_string(),
                        ),
                        tool_call(
                            "call-bash",
                            "bash",
                            r#"{"command":"git push --force origin main"}"#,
                        ),
                    ],
                    &ctx,
                    &cancel,
                    &snap,
                )
                .await
            }
        });

        timeout(Duration::from_secs(2), bash_once_entered.notified())
            .await
            .expect("call-bash must enter preflight_shell_approval once confirmation");
        *trust.trust.lock().unwrap() = crate::host::WorkspaceTrust::Untrusted;
        drop(lock_a);

        timeout(Duration::from_secs(2), write_once_entered.notified())
            .await
            .expect("call-write must enter post-lock once confirmation");
        write_once_release.notify_one();

        let outcome = timeout(Duration::from_secs(2), exec)
            .await
            .expect("batch must not hang waiting on cancelled bash prompt")
            .unwrap();
        assert!(matches!(
            outcome,
            super::ToolBatch::Stop(crate::TurnOutcome::PermissionDenied)
        ));
        let seen = perm.seen_calls.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec!["call-bash".to_string(), "call-write".to_string()]
        );
        assert!(!file_a.exists());
        chat.shutdown_history().await.unwrap();
    }
}
