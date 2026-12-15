use std::{fmt, sync::Arc};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use tools::{
    analyze_shell_command, permission::AtomicModeState, OnceApprovalReason, PolicyEvaluation,
    PolicyVerdict, SessionPolicy, ShellAnalysis, ShellAnalysisContext, ShellEnvironmentEvidence,
    ShellPolicyEvaluation, ShellStateSnapshot, ToolContext,
};

use super::{tool_calls::operation_policy, TurnCtx};

#[derive(Clone, Copy, Debug)]
pub(super) enum ShellReviewRequirement {
    None,
    VerifiedInspection,
    Classifier,
    HumanOnly(OnceApprovalReason),
}

pub(super) enum ShellApprovalFailure {
    Cancelled,
    Denied(String),
    BackendFailure,
    Stale,
}

pub(super) struct ShellApprovalEvidence {
    pub state: Arc<ShellStateSnapshot>,
    pub environment: Arc<ShellEnvironmentEvidence>,
    pub evaluation: PolicyEvaluation,
    pub requirement: ShellReviewRequirement,
    pub fingerprint: [u8; 32],
    pub auto: bool,
    pub can_replan: bool,
    pub inputs: Arc<ShellApprovalInputs>,
}

#[derive(PartialEq, Eq, Debug)]
pub(super) struct ShellPermissionMode {
    snapshot: Option<(AtomicModeState, u64)>,
    auto: bool,
    bypass: bool,
    accept_edits: bool,
}

impl ShellPermissionMode {
    pub(super) fn current(ctx: &TurnCtx) -> Self {
        let snapshot = ctx.permission.mode_snapshot();
        let (auto, bypass, accept_edits) = match snapshot {
            Some((mode, _)) => (
                mode == AtomicModeState::Auto,
                mode == AtomicModeState::Bypass,
                mode == AtomicModeState::AcceptEdits,
            ),
            None => {
                let bypass = ctx.permission.bypass();
                (
                    !bypass && ctx.permission.auto_approve(),
                    bypass,
                    ctx.permission.accept_edits(),
                )
            }
        };
        Self {
            snapshot,
            auto,
            bypass,
            accept_edits,
        }
    }
}

pub(super) struct ShellApprovalInputs {
    mode: ShellPermissionMode,
    policy: SessionPolicy,
    lock_epoch: u64,
    binds_mutation_epoch: bool,
}

impl ShellApprovalInputs {
    pub fn still_current(&self, ctx: &TurnCtx) -> bool {
        let policy = operation_policy(ctx, false);
        self.mode == ShellPermissionMode::current(ctx)
            && (!self.binds_mutation_epoch
                || self.lock_epoch == ctx.bridge.file_op_lock().mutation_epoch())
            && self.policy.writable_roots == policy.writable_roots
            && self.policy.enforce_workspace_boundary == policy.enforce_workspace_boundary
            && self.policy.bash_enforcement == policy.bash_enforcement
            && self.policy.sandbox_available == policy.sandbox_available
            && self.policy.policy.same_configuration(&policy.policy)
    }
}

pub(super) async fn prepare_current_shell_approval(
    ctx: &TurnCtx,
    tool_ctx: &ToolContext,
    args: &Value,
    read_only: bool,
    cancel: &CancellationToken,
) -> Result<ShellApprovalEvidence, ShellApprovalFailure> {
    loop {
        let policy = operation_policy(ctx, false);
        match prepare_shell_approval(ctx, tool_ctx, &policy, args, read_only, cancel).await {
            Err(ShellApprovalFailure::Stale) => continue,
            result => return result,
        }
    }
}

fn review_requirement(
    analysis: &ShellAnalysis,
    policy: &ShellPolicyEvaluation,
    auto: bool,
) -> ShellReviewRequirement {
    if !auto {
        return ShellReviewRequirement::None;
    }
    if let Some(operation) = analysis.dangerous.first() {
        return ShellReviewRequirement::HumanOnly(OnceApprovalReason::Dangerous(operation.kind));
    }
    if let Some(issue) = policy.unverifiable.first() {
        return ShellReviewRequirement::HumanOnly(OnceApprovalReason::Unverifiable(*issue));
    }
    if analysis.requires_classifier {
        ShellReviewRequirement::Classifier
    } else {
        ShellReviewRequirement::None
    }
}

struct Fingerprint(Sha256);

impl fmt::Write for Fingerprint {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0.update(text.as_bytes());
        Ok(())
    }
}

pub(super) async fn prepare_shell_approval(
    ctx: &TurnCtx,
    tool_ctx: &ToolContext,
    policy: &SessionPolicy,
    args: &Value,
    read_only: bool,
    cancel: &CancellationToken,
) -> Result<ShellApprovalEvidence, ShellApprovalFailure> {
    use fmt::Write;

    if cancel.is_cancelled() {
        return Err(ShellApprovalFailure::Cancelled);
    }
    if let Some(PolicyVerdict::Deny(reason)) = policy.bash_verdict() {
        return Err(ShellApprovalFailure::Denied(format!(
            "permission denied: {reason}"
        )));
    }
    let mut inputs = ShellApprovalInputs {
        mode: ShellPermissionMode::current(ctx),
        policy: policy.clone(),
        lock_epoch: ctx.bridge.file_op_lock().mutation_epoch(),
        binds_mutation_epoch: false,
    };
    let (state, exports) = {
        let owner = ctx.bridge.shell_state();
        let state = owner
            .lock()
            .map_err(|_| ShellApprovalFailure::BackendFailure)?;
        let mut snapshot = state.snapshot();
        if snapshot.cwd.as_os_str().is_empty() {
            snapshot.cwd.clone_from(&tool_ctx.cwd);
        }
        (Arc::new(snapshot), state.parse_exports())
    };
    let backend = ctx.bridge.commands();
    let shell = backend.shell_capability();
    let environment = Arc::new(ShellEnvironmentEvidence::capture(
        backend.as_ref(),
        &state,
        read_only,
    ));
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .ok_or(ShellApprovalFailure::BackendFailure)?;
    let analysis = analyze_shell_command(
        command,
        &ShellAnalysisContext {
            cwd: &state.cwd,
            exports: exports.as_deref().unwrap_or_default(),
            shell: &shell,
            environment: &environment,
        },
    );
    let native = ctx.bridge.native_shell_files().cloned();
    let native_command = backend.is_native();
    let workspace = ctx.repo_root.as_deref().unwrap_or(&tool_ctx.cwd);
    let (analysis, resolution, physical_root) =
        if analysis.files.is_empty() && analysis.directories.is_empty() {
            (analysis, tools::ShellPathResolution::default(), None)
        } else {
            let policy = policy.clone();
            let tool_ctx = tool_ctx.clone();
            let root = workspace.to_owned();
            let check_root = native_command
                && tool_ctx.is_local_native_file_io()
                && !policy.policy.uses_remote_paths();
            let query_cwd = state.cwd.clone();
            let query_env = exports.clone();
            let job = tokio::task::spawn_blocking(move || {
                let mut resolution = tool_ctx.resolve_shell_accesses(
                    &analysis,
                    &policy,
                    native.as_ref(),
                    native_command,
                );
                let physical_root = check_root.then(|| root.canonicalize().ok()).flatten();
                if let Some(root) = &physical_root {
                    resolution.inspect_queries(
                        &analysis,
                        &query_cwd,
                        root,
                        query_env.as_deref().unwrap_or_default(),
                        &tool_ctx.cancel,
                    );
                } else if !analysis.directories.is_empty() || analysis.git_inspection {
                    resolution
                        .issues
                        .push(tools::ShellAnalysisIssue::TargetProofUnavailable);
                }
                (analysis, resolution, physical_root)
            });
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ShellApprovalFailure::Cancelled),
                result = job => result.map_err(|_| ShellApprovalFailure::BackendFailure)?,
            }
        };
    let evaluated = resolution.evaluate(command, &analysis, policy, &tool_ctx.cwd);
    if !inputs.still_current(ctx)
        || (!analysis.files.is_empty()
            && inputs.lock_epoch != ctx.bridge.file_op_lock().mutation_epoch())
    {
        return Err(ShellApprovalFailure::Stale);
    }
    if let Some(PolicyVerdict::Deny(reason)) = &evaluated.evaluation.verdict {
        return Err(ShellApprovalFailure::Denied(format!(
            "permission denied: {reason}"
        )));
    }
    if evaluated.outside_write_boundary {
        return Err(ShellApprovalFailure::Denied(
            "permission denied: path is outside configured writable roots".into(),
        ));
    }
    let auto = inputs.mode.auto;
    let mut requirement = review_requirement(&analysis, &evaluated, auto);
    if auto
        && matches!(
            requirement,
            ShellReviewRequirement::None | ShellReviewRequirement::Classifier
        )
    {
        // Policy evaluation already checked all aliases. Compare the resolved
        // target against the physical root, not against every spelling of it
        // (e.g. macOS /var and /private/var).
        let in_scope = (state.cwd.starts_with(workspace)
            || physical_root
                .as_ref()
                .is_some_and(|root| state.cwd.starts_with(root)))
            && resolution.resolved.iter().all(|r| {
                r.local_evidence
                    .as_ref()
                    .and_then(|e| e.policy_paths.last())
                    .zip(physical_root.as_ref())
                    .is_some_and(|(path, root)| path.starts_with(root))
            });
        let reader = analysis.file_inspection.as_ref().filter(|_| {
            read_only
                && !analysis.requires_classifier
                && !analysis.files.is_empty()
                && analysis.safety == tools::ShellCommandSafety::ReadOnly
                && analysis
                    .files
                    .iter()
                    .all(|f| f.kind == tools::ShellAccessKind::Read)
        });
        if !in_scope {
            requirement = ShellReviewRequirement::HumanOnly(OnceApprovalReason::Unverifiable(
                tools::ShellAnalysisIssue::TargetProofUnavailable,
            ));
        } else if reader.is_some() || analysis.git_inspection {
            let cwd = state.cwd.clone();
            let workspace = physical_root.unwrap_or_else(|| workspace.to_owned());
            let reader = reader.cloned();
            let probe = tokio::task::spawn_blocking(move || {
                let env = exports.as_deref().unwrap_or_default();
                match reader {
                    Some(name) if tools::verified_system_reader(&name, env) => {
                        tools::InspectionTrust::Verified
                    }
                    Some(_) => tools::InspectionTrust::Review,
                    None => tools::git_inspection_trust(&cwd, &workspace, env),
                }
            });
            let inspection = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ShellApprovalFailure::Cancelled),
                result = probe => result.map_err(|_|ShellApprovalFailure::BackendFailure)?,
            };
            if !inputs.still_current(ctx)
                || inputs.lock_epoch != ctx.bridge.file_op_lock().mutation_epoch()
            {
                return Err(ShellApprovalFailure::Stale);
            }
            requirement = match inspection {
                tools::InspectionTrust::Verified if !analysis.requires_classifier => {
                    ShellReviewRequirement::VerifiedInspection
                }
                tools::InspectionTrust::Verified | tools::InspectionTrust::Review => {
                    ShellReviewRequirement::Classifier
                }
                tools::InspectionTrust::Unverified => ShellReviewRequirement::HumanOnly(
                    OnceApprovalReason::Unverifiable(tools::ShellAnalysisIssue::GitConfiguration),
                ),
            };
        }
    }
    inputs.binds_mutation_epoch = matches!(requirement, ShellReviewRequirement::HumanOnly(_));
    let mut fingerprint = Fingerprint(Sha256::new());
    fingerprint.0.update(b"tandrio-shell-approval-v1");
    fingerprint.0.update(environment.fingerprint());
    // Stream the private values directly into the digest. In particular the
    // full pre-grant Ask set is independent of an ordinary approval response.
    let _ = write!(
        fingerprint,
        "{:?}",
        (
            args,
            &state.cwd,
            &tool_ctx.cwd,
            (&tool_ctx.workspace, &tool_ctx.execution_owner),
            (
                ctx.bridge.commands_addr(),
                ctx.bridge.files_addr(),
                ctx.bridge.shell_state_owner()
            ),
            (
                &inputs.mode,
                inputs.binds_mutation_epoch.then_some(inputs.lock_epoch),
            ),
            (
                policy.policy.source_rule_layers(),
                policy.policy.uses_remote_paths(),
                &policy.writable_roots,
                policy.enforce_workspace_boundary,
                policy.bash_enforcement,
                policy.sandbox_available,
            ),
            shell,
            read_only,
            (&analysis, requirement),
            &resolution,
            &evaluated.evaluation.ask_matches,
        ),
    );
    // An opaque option or a missing command model is not permission to
    // execute. Only a different, independently verified invocation may run.
    // Any harder reason (including a later issue) must retain manual review.
    let can_replan =
        auto && matches!(
            requirement,
            ShellReviewRequirement::HumanOnly(OnceApprovalReason::Unverifiable(_))
        ) && !matches!(evaluated.evaluation.verdict, Some(PolicyVerdict::Ask(_)))
            && evaluated.evaluation.ask_matches.is_empty()
            && environment.is_verified()
            && analysis.safety != tools::ShellCommandSafety::Write
            && analysis
                .files
                .iter()
                .all(|file| file.kind == tools::ShellAccessKind::Read)
            && analysis.deferred_writes.is_empty()
            && evaluated.unverifiable.iter().all(|issue| {
                matches!(
                    issue,
                    tools::ShellAnalysisIssue::UnknownCommand
                        | tools::ShellAnalysisIssue::UnsupportedOptions
                )
            });
    Ok(ShellApprovalEvidence {
        can_replan,
        state,
        environment,
        evaluation: evaluated.evaluation,
        requirement,
        fingerprint: fingerprint.0.finalize().into(),
        auto,
        inputs: Arc::new(inputs),
    })
}
