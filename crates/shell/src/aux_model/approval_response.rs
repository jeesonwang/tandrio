use protocol::{ConversationItem, ConversationResponse, StopReason, ToolSpec};
use sampler::SamplingEndpointIdentity;
use serde::Deserialize;
use serde_json::json;

use super::approval::{clean_classifier_text, sanitize_classifier_reason, ApprovalStage};
use super::char_boundary_index;

pub(super) const RESPONSE_TOOL: &str = "respond_approval";

pub(super) fn approval_response_tool(stage: ApprovalStage) -> ToolSpec {
    let mut schema = json!({
        "type": "object",
        "properties": {
            "verdict": {"type": "string", "enum": ["allow", "block"]},
            "reason": {"type": "string"}
        },
        "required": ["verdict", "reason"],
        "additionalProperties": false
    });
    if stage != ApprovalStage::First {
        schema["properties"]["thinking"] = json!({"type": "string", "minLength": 1});
        schema["required"] = json!(["verdict", "reason", "thinking"]);
    }
    ToolSpec {
        name: RESPONSE_TOOL.into(),
        description: "Return the approval decision for the pending action.".into(),
        parameters: schema,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum ApprovalChoice {
    Allow,
    Block,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FirstApprovalResponse {
    verdict: ApprovalChoice,
    reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AuditedApprovalResponse {
    verdict: ApprovalChoice,
    reason: String,
    thinking: String,
}

pub(super) struct ApprovalDecision {
    pub verdict: ApprovalChoice,
    pub reason: String,
    audit: ApprovalAudit,
}

enum ApprovalAudit {
    NotRequested,
    Thinking(String),
}

#[derive(Debug, thiserror::Error)]
#[error("invalid structured approval response")]
pub(super) struct ApprovalResponseError;

pub(super) fn parse_approval_response(
    response: &ConversationResponse,
    stage: ApprovalStage,
) -> Result<ApprovalDecision, ApprovalResponseError> {
    if response.stop_reason != Some(StopReason::ToolCalls) {
        return Err(ApprovalResponseError);
    }
    let mut call = None;
    for item in &response.items {
        match item {
            ConversationItem::Reasoning(_) => {}
            ConversationItem::Assistant(a) if a.content.trim().is_empty() => {
                for tool in &a.tool_calls {
                    if tool.name != RESPONSE_TOOL || call.replace(tool).is_some() {
                        return Err(ApprovalResponseError);
                    }
                }
            }
            _ => return Err(ApprovalResponseError),
        }
    }
    let arguments = call.ok_or(ApprovalResponseError)?.arguments.as_str();
    if !arguments.trim_start().starts_with('{') {
        return Err(ApprovalResponseError);
    }
    let (verdict, reason, audit) = match stage {
        ApprovalStage::First => {
            let wire: FirstApprovalResponse =
                serde_json::from_str(arguments).map_err(|_| ApprovalResponseError)?;
            (wire.verdict, wire.reason, ApprovalAudit::NotRequested)
        }
        ApprovalStage::Review | ApprovalStage::Main => {
            let wire: AuditedApprovalResponse =
                serde_json::from_str(arguments).map_err(|_| ApprovalResponseError)?;
            if clean_classifier_text(&wire.thinking).trim().is_empty() {
                return Err(ApprovalResponseError);
            }
            (
                wire.verdict,
                wire.reason,
                ApprovalAudit::Thinking(wire.thinking),
            )
        }
    };
    let reason = match verdict {
        ApprovalChoice::Allow if reason.is_empty() => reason,
        ApprovalChoice::Block => {
            let clean = sanitize_classifier_reason(&reason);
            if clean.is_empty() {
                return Err(ApprovalResponseError);
            }
            clean
        }
        ApprovalChoice::Allow => return Err(ApprovalResponseError),
    };
    Ok(ApprovalDecision {
        verdict,
        reason,
        audit,
    })
}

impl ApprovalDecision {
    pub(super) fn record_audit(&self, stage: ApprovalStage, endpoint: &SamplingEndpointIdentity) {
        let ApprovalAudit::Thinking(raw) = &self.audit else {
            return;
        };
        if !tracing::enabled!(target: "tandrio::approval_audit", tracing::Level::DEBUG) {
            return;
        }
        let thinking = tools::redact_sensitive_text(&clean_classifier_text(raw));
        let cut = char_boundary_index(&thinking, 8000);
        tracing::debug!(
            target: "tandrio::approval_audit",
            stage = stage.as_str(), provider = %endpoint.provider_id, model = %endpoint.model,
            backend = endpoint.backend.as_str(), origin = %endpoint.origin, endpoint_id = %endpoint.endpoint_id,
            verdict = ?self.verdict, reason = %self.reason, thinking = &thinking[..cut],
            audit_truncated = cut < thinking.len(), "structured approval decision"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ToolCall;

    fn response(args: &str) -> ConversationResponse {
        let mut response = ConversationResponse::assistant(
            "  ",
            vec![ToolCall {
                id: "one".into(),
                name: RESPONSE_TOOL.into(),
                arguments: args.into(),
            }],
        );
        response.stop_reason = Some(StopReason::ToolCalls);
        response
    }

    #[test]
    fn strict_stage_object_rejects_duplicate_missing_extra_and_wrong_types() {
        for stage in [
            ApprovalStage::First,
            ApprovalStage::Review,
            ApprovalStage::Main,
        ] {
            let suffix = if stage == ApprovalStage::First {
                ""
            } else {
                r#","thinking":"checked""#
            };
            for invalid in [
                r#""verdict":"allow","verdict":"allow","reason":"""#,
                r#""verdict":"allow","reason":"","reason":"""#,
                r#""verdict":"allow","reason":"","extra":true"#,
                r#""verdict":"ALLOW","reason":"""#,
                r#""verdict":true,"reason":"""#,
                r#""verdict":"block","reason":"<b> </b>""#,
                r#""verdict":"allow","reason":" ""#,
                r#""verdict":"allow","reason":null"#,
                r#""reason":"""#,
                r#""verdict":"allow""#,
            ] {
                assert!(parse_approval_response(
                    &response(&format!("{{{invalid}{suffix}}}")),
                    stage
                )
                .is_err());
            }
            let valid = format!(r#"{{"verdict":"allow","reason":""{suffix}}}"#);
            assert!(parse_approval_response(&response(&valid), stage).is_ok());
            assert!(
                parse_approval_response(&response(r#"["allow","","thinking"]"#), stage).is_err()
            );
            for mode in ["multiple", "unknown", "text", "tokens"] {
                let mut r = response(&valid);
                let ConversationItem::Assistant(a) = &mut r.items[0] else {
                    unreachable!()
                };
                match mode {
                    "multiple" => a.tool_calls.push(a.tool_calls[0].clone()),
                    "unknown" => a.tool_calls[0].name = "other".into(),
                    "text" => a.content = "allow".into(),
                    "tokens" => r.stop_reason = Some(StopReason::MaxTokens),
                    _ => unreachable!(),
                }
                assert!(parse_approval_response(&r, stage).is_err());
            }
        }
        for stage in [ApprovalStage::Review, ApprovalStage::Main] {
            for extra in [
                "",
                r#","thinking":"""#,
                r#","thinking":"   ""#,
                r#","thinking":"<b>\u0000</b>""#,
                r#","thinking":null"#,
                r#","thinking":"yes","thinking":"no""#,
            ] {
                let args = format!(r#"{{"verdict":"allow","reason":""{extra}}}"#);
                assert!(parse_approval_response(&response(&args), stage).is_err());
            }
        }
    }
}
