use async_trait::async_trait;
use protocol::InvocationOutcome;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::deferred::{
    deferred_declaration_fingerprint, resolve_registered_tool_name, strip_matching_quotes,
    strip_mcp_prefix, ReviewedDeclarations, ToolNameResolution,
};
use crate::registry::{RegisteredTool, ToolSnapshot};
use crate::tool::{ClassifierProjection, Tool, ToolContext, ToolRunResult};

pub const DEFERRED_TOOL_CALL_REFUSAL_PREFIX: &str = "[tool_call bridge refused] ";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolCallArgs {
    #[schemars(description = "Exact deferred tool name returned by tool_search.")]
    pub name: String,
    #[schemars(
        description = "Arguments matching the deferred tool schema returned by tool_search."
    )]
    pub arguments: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone)]
pub struct ResolvedDeferredCall {
    pub target_name: String,
    pub registered: RegisteredTool,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredCallRefusal {
    pub outcome: InvocationOutcome,
    pub message: String,
}

fn bridge_refusal(outcome: InvocationOutcome, message: impl AsRef<str>) -> DeferredCallRefusal {
    DeferredCallRefusal {
        outcome,
        message: format!("{DEFERRED_TOOL_CALL_REFUSAL_PREFIX}{}", message.as_ref()),
    }
}

fn unregistered_target(snapshot: &ToolSnapshot, name: &str) -> DeferredCallRefusal {
    let hint = if snapshot.is_bridge_available() {
        "Run tool_search to find available deferred tools."
    } else {
        "No deferred-tool discovery is available in this session."
    };
    bridge_refusal(
        InvocationOutcome::Failed,
        format!("Deferred tool \"{name}\" is not registered in this session. {hint}"),
    )
}

pub fn describe_bridged_argument_error(target_name: &str, message: &str) -> String {
    let trimmed = message.trim_end_matches('.');
    format!(
        "Deferred tool \"{target_name}\" (called through tool_call) rejected the arguments: {trimmed}. Pass arguments matching the schema returned by tool_search for \"{target_name}\"."
    )
}

pub fn resolve_deferred_tool_call(
    snapshot: &ToolSnapshot,
    reviewed: &ReviewedDeclarations,
    raw_envelope: &serde_json::Value,
) -> Result<ResolvedDeferredCall, DeferredCallRefusal> {
    if !snapshot.contains("tool_call") {
        if !snapshot.scope().allows("tool_call")
            && (snapshot.is_registered_anywhere("tool_call")
                || snapshot.is_declared_anywhere("tool_call"))
        {
            return Err(bridge_refusal(
                InvocationOutcome::Denied,
                "tool_call is not allowed in this agent session (restricted by role tool scope).",
            ));
        }
        return Err(bridge_refusal(
            InvocationOutcome::Failed,
            "tool_call is not registered in this session.",
        ));
    }

    let parsed: ToolCallArgs = serde_json::from_value(raw_envelope.clone()).map_err(|err| {
        bridge_refusal(
            InvocationOutcome::Failed,
            format!("invalid tool_call arguments: {err}"),
        )
    })?;

    let raw_name = parsed.name.trim();
    if raw_name.is_empty() {
        return Err(bridge_refusal(
            InvocationOutcome::Failed,
            "tool_call requires a non-empty deferred tool name.",
        ));
    }

    let target_name = match resolve_registered_tool_name(raw_name, snapshot) {
        ToolNameResolution::Exact(name) => name,
        ToolNameResolution::Ambiguous(candidates) => {
            return Err(bridge_refusal(
                InvocationOutcome::Failed,
                format!(
                    "\"{}\" matches more than one registered tool by case ({}). Call tool_call with the exact name.",
                    parsed.name,
                    candidates.join(", ")
                ),
            ));
        }
        ToolNameResolution::NotFound => {
            let candidate = strip_matching_quotes(raw_name);
            let stripped = strip_mcp_prefix(candidate);
            let disallowed_match = snapshot
                .registered_or_declared_names()
                .into_iter()
                .find(|n| {
                    !snapshot.scope().allows(n)
                        && (n == candidate
                            || n.eq_ignore_ascii_case(candidate)
                            || stripped.is_some_and(|s| n == s || n.eq_ignore_ascii_case(s)))
                });
            if let Some(disallowed_name) = disallowed_match {
                return Err(bridge_refusal(
                    InvocationOutcome::Denied,
                    format!(
                        "Deferred tool \"{disallowed_name}\" is not allowed in this agent session."
                    ),
                ));
            }
            return Err(unregistered_target(snapshot, &parsed.name));
        }
    };

    if matches!(target_name.as_str(), "tool_call" | "tool_search") {
        return Err(bridge_refusal(
            InvocationOutcome::Failed,
            format!("tool_call cannot invoke bridge tool \"{target_name}\"."),
        ));
    }

    let Some(target) = snapshot.get(&target_name) else {
        if !snapshot.matches_inherited_tasks(&target_name) {
            return Err(bridge_refusal(
                InvocationOutcome::Denied,
                "The deferred task declaration no longer matches the inherited fork.",
            ));
        }
        return Err(unregistered_target(snapshot, &parsed.name));
    };

    if !snapshot.is_deferred_and_hidden(&target_name) {
        return Err(bridge_refusal(
            InvocationOutcome::Failed,
            format!(
                "Tool \"{target_name}\" is already visible to the model or is not deferred. Call it directly instead of using tool_call."
            ),
        ));
    }

    if !snapshot.contains("tool_search") {
        return Err(bridge_refusal(
            InvocationOutcome::Denied,
            format!(
                "Deferred tool \"{target_name}\" is unreachable in this session: tool_search is not registered, so the tool_search + tool_call bridge is incomplete and deferred tools cannot be invoked via tool_call."
            ),
        ));
    }

    let Some(reviewed_fp) = reviewed.get(&target_name) else {
        return Err(bridge_refusal(
            InvocationOutcome::Failed,
            format!(
                "Deferred tool \"{target_name}\" has no verified schema review in the current context. Run tool_search with select:{target_name} and call it with the returned schema."
            ),
        ));
    };

    if reviewed_fp != deferred_declaration_fingerprint(&target) {
        return Err(bridge_refusal(
            InvocationOutcome::Failed,
            format!(
                "Deferred tool \"{target_name}\" changed since tool_search last returned it. Run tool_search with select:{target_name} and call it with the current schema."
            ),
        ));
    }

    Ok(ResolvedDeferredCall {
        target_name,
        registered: target,
        arguments: serde_json::Value::Object(parsed.arguments),
    })
}

impl crate::TaskOperation {
    /// Validate typed results against the authorized target, including the
    /// registered origin returned by resolve_deferred_tool_call.
    pub fn matches_execution(self, name: &str, origin: &crate::ToolOrigin) -> bool {
        matches!(origin, crate::ToolOrigin::Builtin)
            && matches!(
                (self, name),
                (Self::GetTaskOutput, "get_task_output") | (Self::KillTask, "kill_task")
            )
    }
}

pub struct ToolCallTool;

#[async_trait]
impl Tool for ToolCallTool {
    type Args = ToolCallArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "tool_call"
    }

    fn description(&self) -> &'static str {
        "Invoke a deferred tool with a reviewed schema. \
         Pass the exact deferred tool name and arguments matching the reviewed schema. \
         Permissions and approvals apply to the underlying tool."
    }

    fn should_defer(&self) -> bool {
        false
    }

    fn always_load(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &'static str {
        "deferred bridge invoke execute"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let mut schema = crate::schema::generate_schema::<Self::Args>();
        if let Some(name) = schema
            .get_mut("properties")
            .and_then(|p| p.get_mut("name"))
            .and_then(serde_json::Value::as_object_mut)
        {
            name.insert("minLength".to_string(), serde_json::json!(1));
        }
        schema
    }

    fn classifier_input(&self, args: &Self::Args) -> String {
        self.classifier_projection(args).text
    }

    fn classifier_projection(&self, args: &Self::Args) -> ClassifierProjection {
        crate::classifier_input::fail_closed_tool_call_target(&args.name)
    }

    async fn run(&self, _ctx: &ToolContext, _args: Self::Args) -> Self::Output {
        ToolRunResult::new(
            false,
            "Error: tool_call must be dispatched through the session tool scheduler so the underlying tool keeps its permissions, locks, and approvals.",
            "tool_call requires scheduler dispatch",
        )
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use protocol::InvocationOutcome;

    use super::*;
    use crate::bridge::ToolBridge;
    use crate::deferred::ReviewedDeclarations;
    use crate::ToolScope;

    #[test]
    fn unknown_target_suggests_search_only_when_available() {
        let args = serde_json::json!({"name": "unknown_tool", "arguments": {}});
        let reviewed = ReviewedDeclarations::default();
        let without_search = ToolBridge::mvp()
            .with_tool_scope(ToolScope::Exclude(BTreeSet::from(["tool_search".into()])));
        for (bridge, hint) in [
            (
                ToolBridge::mvp(),
                "Run tool_search to find available deferred tools.",
            ),
            (
                without_search,
                "No deferred-tool discovery is available in this session.",
            ),
        ] {
            let err = resolve_deferred_tool_call(&bridge.snapshot(), &reviewed, &args)
                .err()
                .expect("unknown target must fail");
            assert_eq!(err.outcome, InvocationOutcome::Failed);
            assert_eq!(
                err.message,
                format!(
                    "{DEFERRED_TOOL_CALL_REFUSAL_PREFIX}Deferred tool \"unknown_tool\" \
                     is not registered in this session. {hint}"
                )
            );
        }
    }

    #[test]
    fn declared_but_disallowed_tool_call_returns_denied_and_missing_returns_failed() {
        let disallowed_snap = ToolBridge::mvp()
            .with_tool_scope(ToolScope::AllowSet(BTreeSet::from([
                "read_file".to_string()
            ])))
            .with_inherited_declared_names(Some(BTreeSet::from([
                "read_file".to_string(),
                "tool_call".to_string(),
            ])))
            .snapshot();
        let reviewed = ReviewedDeclarations::default();
        let args = serde_json::json!({"name": "bash", "arguments": {}});

        let err = resolve_deferred_tool_call(&disallowed_snap, &reviewed, &args)
            .err()
            .expect("disallowed tool_call must error");
        assert_eq!(err.outcome, InvocationOutcome::Denied);
        assert!(
            err.message.contains("role tool scope"),
            "unexpected message: {}",
            err.message
        );

        let missing_snap = ToolBridge::new().snapshot();
        let missing_err = resolve_deferred_tool_call(&missing_snap, &reviewed, &args)
            .err()
            .expect("missing tool_call must error");
        assert_eq!(missing_err.outcome, InvocationOutcome::Failed);
        assert!(missing_err.message.contains("not registered"));
    }
}
