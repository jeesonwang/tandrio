//! Ordinary questions. The model cannot choose the sensitivity class.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::interaction::{
    with_pattern_scope, FormSchema, InteractionError, InteractionHandle, NativeInteraction,
    Sensitivity, UserAnswer, UserQuestion,
};
use crate::tool::{Tool, ToolContext, ToolControl, ToolRunResult};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AskUserArgs {
    /// Question shown to the user. This does not set a safety class.
    pub question: String,
    /// Optional form schema. Known secret fields never use this form.
    #[serde(default)]
    pub schema: Option<Value>,
}

pub struct AskUserTool {
    pub interaction: Arc<Mutex<Option<Arc<dyn InteractionHandle>>>>,
}

#[async_trait]
impl Tool for AskUserTool {
    type Args = AskUserArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "ask_user"
    }

    fn description(&self) -> &'static str {
        "Ask the user an ordinary question and wait until a later prompt continues the turn. \
         Do not use this for API keys, tokens, passwords, or other secrets. \
         The host classifies those and will not accept a form or a chat fallback for them."
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let interaction = self
            .interaction
            .lock()
            .expect("ask_user interaction")
            .clone()
            .unwrap_or_else(|| Arc::new(NativeInteraction) as Arc<dyn InteractionHandle>);
        if args.schema.as_ref().is_some_and(schema_is_secret) {
            return secret_question(&interaction, ctx, &args.question).await;
        }
        let Some(raw) = args.schema else {
            return waiting(&args.question);
        };
        let schema = match with_pattern_scope(
            &ctx.execution_owner.session_id,
            None,
            ctx.cancel.clone(),
            || FormSchema::new(raw),
        ) {
            Ok(schema) => schema,
            Err(InteractionError::ExecutorUnavailable) => {
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Failed,
                    "pattern executor unavailable",
                    "pattern executor unavailable",
                );
            }
            Err(InteractionError::BudgetExceeded) => {
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Failed,
                    "interaction budget exceeded",
                    "interaction budget exceeded",
                );
            }
            Err(InteractionError::Cancelled) => {
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "interaction cancelled",
                    "interaction cancelled",
                );
            }
            Err(_) => {
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Failed,
                    "invalid interaction schema",
                    "invalid interaction schema",
                );
            }
        };
        let question = UserQuestion::Form {
            message: args.question.clone(),
            schema,
            sensitivity: Sensitivity::Ordinary,
        };
        match interaction.ask(question, ctx.cancel.clone()).await {
            Ok(UserAnswer::NeedsFollowUp { message }) => waiting(&message),
            Ok(UserAnswer::Accept(value)) => {
                ToolRunResult::new(true, value.to_string(), "user answered the form")
            }
            Ok(UserAnswer::Decline) => ToolRunResult::from_outcome(
                protocol::InvocationOutcome::Denied,
                "user declined the question",
                "user declined the question",
            ),
            Ok(UserAnswer::Cancel) | Err(InteractionError::Cancelled) => {
                ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "cancelled",
                    "cancelled",
                )
            }
            Ok(UserAnswer::UrlAccepted { .. }) => rejected(),
            Err(InteractionError::InvalidAnswer) => ToolRunResult::from_outcome(
                protocol::InvocationOutcome::Failed,
                "invalid interaction answer",
                "invalid interaction answer",
            ),
            Err(InteractionError::InvalidParams)
            | Err(InteractionError::SecureInteractionUnavailable) => rejected(),
            Err(_) => ToolRunResult::from_outcome(
                protocol::InvocationOutcome::Failed,
                "interaction failed",
                "interaction failed",
            ),
        }
    }
}

fn waiting(message: &str) -> ToolRunResult {
    let question_id = uuid::Uuid::now_v7().to_string();
    ToolRunResult::from_outcome(
        protocol::InvocationOutcome::Failed,
        format!(
            "Waiting for the user. The question was shown and has not been answered.\n{message}"
        ),
        "waiting for your reply",
    )
    .with_control(ToolControl::WaitingUser {
        question_id,
        message: message.to_string(),
    })
}

fn rejected() -> ToolRunResult {
    ToolRunResult::from_outcome(
        protocol::InvocationOutcome::Failed,
        "secure interaction is unavailable",
        "secure interaction is unavailable",
    )
    .with_control(ToolControl::Rejected {
        code: -32602,
        message: "secure interaction is unavailable".into(),
    })
}

async fn secret_question(
    interaction: &Arc<dyn InteractionHandle>,
    ctx: &ToolContext,
    message: &str,
) -> ToolRunResult {
    let question = UserQuestion::Url {
        message: message.to_string(),
        url: String::new(),
        elicitation_id: String::new(),
        sensitivity: Sensitivity::Secret,
    };
    match interaction.ask(question, ctx.cancel.clone()).await {
        Ok(UserAnswer::UrlAccepted { .. }) => ToolRunResult::from_outcome(
            protocol::InvocationOutcome::Failed,
            "The user consented to the secure prompt. No credential was returned and authentication is not complete.",
            "secure consent recorded",
        ),
        Ok(UserAnswer::Decline) => ToolRunResult::from_outcome(
            protocol::InvocationOutcome::Denied,
            "user declined the secure prompt",
            "user declined the secure prompt",
        ),
        Ok(UserAnswer::Cancel) | Err(InteractionError::Cancelled) => ToolRunResult::from_outcome(
            protocol::InvocationOutcome::Cancelled,
            "cancelled",
            "cancelled",
        ),
        Ok(UserAnswer::NeedsFollowUp { .. }) | Ok(UserAnswer::Accept(_)) => rejected(),
        Err(InteractionError::InvalidParams)
        | Err(InteractionError::SecureInteractionUnavailable)
        | Err(InteractionError::UnsupportedMode) => rejected(),
        Err(_) => ToolRunResult::from_outcome(
            protocol::InvocationOutcome::Failed,
            "interaction failed",
            "interaction failed",
        ),
    }
}

fn schema_is_secret(schema: &Value) -> bool {
    schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| properties.keys().any(|name| secret_name(name)))
}

fn secret_name(name: &str) -> bool {
    let name = name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect::<String>();
    matches!(
        name.as_str(),
        "apikey"
            | "token"
            | "password"
            | "secret"
            | "credential"
            | "accesstoken"
            | "refreshtoken"
            | "authorization"
    ) || name.contains("password")
        || name.contains("secret")
        || name.contains("apikey")
}
