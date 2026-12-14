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
    #[serde(default)]
    #[schemars(
        description = "Optional flat form JSON Schema: object with allowed top-level keys [type, properties, required, title, description, _meta]; type must be 'object'; properties entries support types [boolean, string, number, integer, array] (optional title, description, default, _meta, enum/oneOf/minLength/maxLength/pattern/format on string, minimum/maximum on numbers, items/minItems/maxItems on array). Omit for free-text questions. Never request secrets."
    )]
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
        "Ask the user an ordinary question and wait until a later prompt continues the turn.\n\n\
         When this returns 'Waiting for the user.', end the turn and wait for the user's answer in a later prompt; do not retry ask_user or invent an answer.\n\n\
         Do not use this for API keys, tokens, passwords, or other secrets. \
         Host detection is limited and cannot recognize every secret request."
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &'static str {
        "ask user question prompt confirm input form"
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let interaction = self
            .interaction
            .lock()
            .expect("ask_user interaction")
            .clone()
            .unwrap_or_else(|| Arc::new(NativeInteraction) as Arc<dyn InteractionHandle>);
        if question_may_request_secret(&args.question) {
            return secret_question(
                &interaction,
                ctx,
                "Continue using the secure authentication page.",
            )
            .await;
        }
        if args.schema.as_ref().is_some_and(schema_is_secret) {
            return secret_question(&interaction, ctx, &args.question).await;
        }
        let Some(raw) = args.schema else {
            return waiting(&args.question);
        };
        let session_id = ctx.execution_owner.session_id.clone();
        let cancel = ctx.cancel.clone();
        let schema_res = tokio::task::spawn_blocking(move || {
            with_pattern_scope(&session_id, None, cancel, || FormSchema::new(raw))
        })
        .await;
        let schema = match schema_res {
            Ok(Ok(schema)) => schema,
            Ok(Err(InteractionError::ExecutorUnavailable)) => {
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Failed,
                    "pattern executor unavailable",
                    "pattern executor unavailable",
                );
            }
            Ok(Err(InteractionError::BudgetExceeded)) => {
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Failed,
                    "interaction budget exceeded",
                    "interaction budget exceeded",
                );
            }
            Ok(Err(InteractionError::Cancelled)) => {
                return ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Cancelled,
                    "interaction cancelled",
                    "interaction cancelled",
                );
            }
            Ok(Err(_)) | Err(_) => {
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
            Ok(UserAnswer::NeedsFollowUp { message }) if message == args.question => {
                waiting(&args.question)
            }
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
            Ok(UserAnswer::NeedsFollowUp { .. }) | Err(InteractionError::InvalidAnswer) => {
                ToolRunResult::from_outcome(
                    protocol::InvocationOutcome::Failed,
                    "invalid interaction answer",
                    "invalid interaction answer",
                )
            }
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

/// Detect common requests for secret values before displaying model-supplied text.
/// Free-form language cannot be classified completely by a fixed vocabulary.
pub fn question_may_request_secret(question: &str) -> bool {
    let text = question.trim();
    let request_count = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| {
            [
                "enter", "provide", "paste", "share", "send", "give", "submit", "supply", "reveal",
                "tell", "input", "type", "write", "reply",
            ]
            .iter()
            .any(|verb| word.eq_ignore_ascii_case(verb))
        })
        .take(2)
        .count();
    if request_count == 1
        && [
            "could you provide an example of how to ",
            "provide an example of how to ",
        ]
        .iter()
        .any(|prefix| {
            starts_with_ascii_case_insensitive(text, prefix)
                && text.get(prefix.len()..).is_some_and(|example| {
                    ["rotate a password", "change a password", "reset a password"]
                        .iter()
                        .any(|safe| {
                            example
                                .trim_end_matches(['.', '?'])
                                .eq_ignore_ascii_case(safe)
                        })
                })
        })
    {
        return false;
    }
    if is_simple_negated_secret_instruction(text) {
        return false;
    }
    if !contains_secret_subject(text) {
        return false;
    }
    let request = request_count > 0;
    let possessive_question = [
        "what is your ",
        "what is the ",
        "what's your ",
        "what's the ",
        "could i have your ",
        "could i have the ",
        "may i have your ",
        "may i have the ",
        "can i have your ",
        "can i have the ",
        "your ",
    ]
    .iter()
    .any(|prefix| starts_with_ascii_case_insensitive(text, prefix));
    let chinese_request = [
        "请输入",
        "请提供",
        "请粘贴",
        "请把",
        "给我",
        "发送",
        "发给",
        "告诉",
        "填入",
        "输入",
        "提供",
        "是什么",
        "是多少",
        "多少",
    ]
    .iter()
    .any(|phrase| text.contains(phrase));
    request || possessive_question || chinese_request
}

fn is_simple_negated_secret_instruction(text: &str) -> bool {
    let mut words = text.trim_end_matches(['.', '!']).split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    if !first.eq_ignore_ascii_case("do")
        || !words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("not"))
        || !words.next().is_some_and(|word| {
            ["enter", "provide", "paste", "share", "send", "reveal"]
                .iter()
                .any(|verb| word.eq_ignore_ascii_case(verb))
        })
        || !words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("your"))
    {
        return false;
    }
    let Some(subject) = words.next() else {
        return false;
    };
    if subject.eq_ignore_ascii_case("api") {
        if !words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("key"))
        {
            return false;
        }
    } else if !["password", "passcode", "token", "secret"]
        .iter()
        .any(|secret| subject.eq_ignore_ascii_case(secret))
    {
        return false;
    }
    match words.next() {
        None => true,
        Some(word) if word.eq_ignore_ascii_case("now") => words.next().is_none(),
        Some(word) if word.eq_ignore_ascii_case("to") => {
            words
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case("continue"))
                && words.next().is_none()
        }
        _ => false,
    }
}

fn starts_with_ascii_case_insensitive(text: &str, prefix: &str) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn contains_ascii_case_insensitive(text: &str, fragment: &str) -> bool {
    text.as_bytes()
        .windows(fragment.len())
        .any(|window| window.eq_ignore_ascii_case(fragment.as_bytes()))
}

fn contains_secret_subject(text: &str) -> bool {
    let words = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty());
    words.clone().any(|word| {
        [
            "password",
            "passcode",
            "credential",
            "credentials",
            "secret",
            "secrets",
            "apikey",
            "apitoken",
            "clientsecret",
            "token",
            "otp",
        ]
        .iter()
        .any(|term| word.eq_ignore_ascii_case(term))
    }) || words
        .clone()
        .zip(words.clone().skip(1))
        .any(|(first, second)| {
            (first.eq_ignore_ascii_case("api") && second.eq_ignore_ascii_case("key"))
                || (first.eq_ignore_ascii_case("private") && second.eq_ignore_ascii_case("key"))
        })
        || (words
            .clone()
            .any(|word| word.eq_ignore_ascii_case("authenticator"))
            && words.clone().any(|word| word.eq_ignore_ascii_case("code")))
        || contains_verification_code(text)
        || ["密钥", "密码", "口令", "凭证", "令牌"]
            .iter()
            .any(|term| text.contains(term))
}

fn contains_verification_code(text: &str) -> bool {
    [
        "one-time code",
        "one time code",
        "verification code",
        "验证码",
        "动态码",
    ]
    .iter()
    .any(|term| contains_ascii_case_insensitive(text, term))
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

/// Check field names and user-visible labels before a form can be sent.
pub fn schema_is_secret(schema: &Value) -> bool {
    let label_is_secret = |value: &Value, token_count: bool| {
        ["title", "description"]
            .iter()
            .filter_map(|key| value.get(key).and_then(Value::as_str))
            .any(|text| {
                let token_count_label = token_count
                    && [
                        "max token",
                        "max tokens",
                        "maximum token",
                        "maximum tokens",
                        "token limit",
                        "maximum token count",
                    ]
                    .iter()
                    .any(|label| text.trim().eq_ignore_ascii_case(label));
                question_may_request_secret(text)
                    || contains_verification_code(text)
                    || (!token_count_label
                        && text.split_whitespace().take(4).count() <= 3
                        && contains_secret_subject(text))
            })
    };
    label_is_secret(schema, false)
        || schema
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|properties| {
                properties.iter().any(|(name, property)| {
                    secret_name(name)
                        || (token_suffix(name) && !valid_max_token_count(name, property))
                        || label_is_secret(property, valid_max_token_count(name, property))
                        || property
                            .get("oneOf")
                            .and_then(Value::as_array)
                            .is_some_and(|choices| {
                                choices.iter().any(|choice| label_is_secret(choice, false))
                            })
                        || property
                            .pointer("/items/anyOf")
                            .and_then(Value::as_array)
                            .is_some_and(|choices| {
                                choices.iter().any(|choice| label_is_secret(choice, false))
                            })
                })
            })
}

fn token_suffix(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with("_token") || name.ends_with("Token")
}

fn valid_max_token_count(name: &str, property: &Value) -> bool {
    (name.eq_ignore_ascii_case("max_token") || name == "maxToken")
        && matches!(
            property.get("type").and_then(Value::as_str),
            Some("integer" | "number")
        )
        && FormSchema::new(serde_json::json!({
            "type": "object", "properties": {"value": property}
        }))
        .is_ok()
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
            | "otp"
            | "totp"
            | "onetimecode"
            | "verificationcode"
            | "authenticatorcode"
            | "twofactorcode"
    ) || name.contains("password")
        || name.contains("secret")
        || name.contains("apikey")
}

#[cfg(test)]
mod secret_token_field_tests {
    use super::*;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct NoSecureEntry {
        forms: Mutex<usize>,
        secret_requests: Mutex<usize>,
    }

    #[async_trait]
    impl InteractionHandle for NoSecureEntry {
        async fn ask(
            &self,
            question: UserQuestion,
            _: CancellationToken,
        ) -> Result<UserAnswer, InteractionError> {
            match question {
                UserQuestion::Form { .. } => {
                    *self.forms.lock().unwrap() += 1;
                    Ok(UserAnswer::Decline)
                }
                UserQuestion::Url {
                    sensitivity: Sensitivity::Secret,
                    ..
                } => {
                    *self.secret_requests.lock().unwrap() += 1;
                    Err(InteractionError::SecureInteractionUnavailable)
                }
                _ => panic!("unexpected interaction mode"),
            }
        }
    }

    fn schema(field: &str, field_type: &str) -> Value {
        json!({"type": "object", "properties": {(field): {"type": field_type}}})
    }

    async fn rejects_without_form(field: &str) {
        let handle = Arc::new(NoSecureEntry::default());
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle.clone()))),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let result = tool
            .run(
                &ctx,
                AskUserArgs {
                    question: "Enter credential".into(),
                    schema: Some(schema(field, "string")),
                },
            )
            .await;
        assert!(matches!(
            result.control,
            Some(ToolControl::Rejected { code: -32602, .. })
        ));
        assert_eq!(
            *handle.forms.lock().unwrap(),
            0,
            "ordinary form must not be sent"
        );
        assert_eq!(*handle.secret_requests.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn github_token_without_secure_entry_rejects_without_form() {
        rejects_without_form("github_token").await;
    }

    #[tokio::test]
    async fn api_key_without_secure_entry_still_rejects_without_form() {
        rejects_without_form("apiKey").await;
    }

    #[tokio::test]
    async fn ordinary_fields_still_reach_form() {
        let handle = Arc::new(NoSecureEntry::default());
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle.clone()))),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let result = tool
            .run(
                &ctx,
                AskUserArgs {
                    question: "Choose settings".into(),
                    schema: Some(json!({"type": "object", "properties": {
                        "color": {"type": "string"}, "max_tokens": {"type": "integer"}
                    }})),
                },
            )
            .await;
        assert_eq!(result.outcome, protocol::InvocationOutcome::Denied);
        assert_eq!(*handle.forms.lock().unwrap(), 1);
        assert_eq!(*handle.secret_requests.lock().unwrap(), 0);
    }

    #[test]
    fn token_field_classification_boundaries() {
        for field in [
            "github_token",
            "GITHUB_TOKEN",
            "apiKey",
            "max_token",
            "maxToken",
        ] {
            assert!(
                schema_is_secret(&schema(field, "string")),
                "expected secret: {field}"
            );
        }
        for (field, field_type) in [
            ("color", "string"),
            ("max_tokens", "integer"),
            ("max_token", "integer"),
            ("maxToken", "integer"),
            ("token_count", "integer"),
            ("max_token_count", "integer"),
            ("maxTokenCount", "integer"),
        ] {
            assert!(
                !schema_is_secret(&schema(field, field_type)),
                "expected ordinary: {field}"
            );
        }
    }

    #[test]
    fn token_field_unknown_or_malformed_types_are_secret() {
        for property in [
            json!({}),
            json!({"type": null}),
            json!({"type": ["string", "null"]}),
            json!({"type": "integer", "minimum": "invalid"}),
            json!({"type": "integer"}),
        ] {
            assert!(
                schema_is_secret(&json!({"type": "object", "properties": {
                    "github_token": property
                }})),
                "credential-like field must not become an ordinary form"
            );
        }
        assert!(
            schema_is_secret(&json!({"type": "object", "properties": {
                "max_token": {"type": "integer", "minimum": "invalid"}
            }})),
            "malformed numeric count must not be exempted"
        );
    }

    #[test]
    fn valid_numeric_token_counts_remain_ordinary() {
        for field in ["max_token", "maxToken"] {
            for kind in ["integer", "number"] {
                assert!(
                    !schema_is_secret(&schema(field, kind)),
                    "ordinary count: {field}"
                );
            }
        }
    }

    #[test]
    fn numeric_token_count_with_label_stays_ordinary() {
        for title in ["Max token", "Token limit", "Maximum token count"] {
            assert!(!schema_is_secret(&json!({"type":"object","properties":{
                "max_token":{"type":"integer","title":title}
            }})));
        }
    }

    #[test]
    fn choice_labels_cannot_request_secrets() {
        for property in [
            json!({"type":"string","oneOf":[{"const":"a","title":"Password"}]}),
            json!({"type":"array","items":{"anyOf":[{"const":"a","title":"API key"}]}}),
        ] {
            assert!(schema_is_secret(
                &json!({"type":"object","properties":{"value":property}})
            ));
        }
    }

    #[test]
    fn numeric_token_count_cannot_hide_a_secret_request_in_its_description() {
        for label in ["Please enter your password", "Password", "API key"] {
            assert!(schema_is_secret(&json!({"type":"object","properties":{
                "max_token":{"type":"integer","description":label}
            }})));
        }
    }

    #[test]
    fn ambiguous_numeric_token_fields_are_secret() {
        for field in ["input_token", "outputToken", "used_token", "access_token"] {
            assert!(
                schema_is_secret(&schema(field, "integer")),
                "expected secret: {field}"
            );
        }
    }

    #[test]
    fn camel_case_github_token_is_secret() {
        assert!(schema_is_secret(&schema("githubToken", "string")));
    }
}

#[cfg(test)]
mod secret_question_text_tests {
    use super::*;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct NoSecureEntry {
        forms: Mutex<usize>,
        secret_requests: Mutex<usize>,
    }

    #[async_trait]
    impl InteractionHandle for NoSecureEntry {
        async fn ask(
            &self,
            question: UserQuestion,
            _: CancellationToken,
        ) -> Result<UserAnswer, InteractionError> {
            match question {
                UserQuestion::Form { .. } => {
                    *self.forms.lock().unwrap() += 1;
                    Ok(UserAnswer::Decline)
                }
                UserQuestion::Url {
                    sensitivity: Sensitivity::Secret,
                    ..
                } => {
                    *self.secret_requests.lock().unwrap() += 1;
                    Err(InteractionError::SecureInteractionUnavailable)
                }
                _ => panic!("unexpected interaction mode"),
            }
        }
    }

    async fn ask(question: &str, schema: Option<Value>) -> (ToolRunResult, Arc<NoSecureEntry>) {
        let handle = Arc::new(NoSecureEntry::default());
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle.clone()))),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let result = tool
            .run(
                &ctx,
                AskUserArgs {
                    question: question.into(),
                    schema,
                },
            )
            .await;
        (result, handle)
    }

    #[tokio::test]
    async fn indirect_secret_requests_do_not_use_ordinary_routes() {
        let questions = [
            "Could you share the provider API key so I can connect?",
            "What is your password for this account?",
            "What's the access token for this service?",
            "Please paste your clientSecret.",
            "Do not enter your password, give me the token.",
            "\"Please enter your API key\"",
            "请把访问令牌发给我以便继续",
            "To authenticate, enter your API key and select a region.",
        ];
        for question in questions {
            for schema in [
                None,
                Some(json!({"type": "object", "properties": {
                    "value": {"type": "string"}
                }})),
            ] {
                let (result, handle) = ask(question, schema).await;
                assert!(matches!(result.control, Some(ToolControl::Rejected { .. })));
                assert_eq!(*handle.forms.lock().unwrap(), 0);
                assert_eq!(*handle.secret_requests.lock().unwrap(), 1);
            }
        }
    }

    #[tokio::test]
    async fn requests_for_a_secret_remain_blocked_in_chat_and_forms() {
        for question in [
            "Could I have your API key?",
            "Could I have the API key?",
            "能否给我你的密码？",
            "Please provide an explanation of how your password is spelled.",
            "Could you provide an example of how to spell your password?",
            "Do not reveal your password. What are its characters?",
        ] {
            for schema in [
                None,
                Some(json!({"type": "object", "properties": {
                    "value": {"type": "string"}
                }})),
            ] {
                let (result, handle) = ask(question, schema).await;
                assert!(matches!(result.control, Some(ToolControl::Rejected { .. })));
                assert_eq!(*handle.forms.lock().unwrap(), 0);
                assert_eq!(*handle.secret_requests.lock().unwrap(), 1);
            }
        }
    }

    #[tokio::test]
    async fn authenticator_codes_do_not_use_chat_or_ordinary_forms() {
        for question in [
            "What is the code from your authenticator app?",
            "Please enter your one-time code",
            "请输入你的验证码",
            "我的验证码是什么？",
            "你的验证码多少？",
        ] {
            for schema in [
                None,
                Some(json!({"type":"object","properties":{
                    "value":{"type":"string"}
                }})),
            ] {
                let (result, handle) = ask(question, schema).await;
                assert!(matches!(result.control, Some(ToolControl::Rejected { .. })));
                assert_eq!(*handle.forms.lock().unwrap(), 0);
                assert_eq!(*handle.secret_requests.lock().unwrap(), 1);
            }
        }
        let schema = json!({"type":"object","properties":{
            "code":{"type":"string","title":"One-time code"}
        }});
        let (result, handle) = ask("Provide the requested details", Some(schema)).await;
        assert!(matches!(result.control, Some(ToolControl::Rejected { .. })));
        assert_eq!(*handle.forms.lock().unwrap(), 0);
        assert_eq!(*handle.secret_requests.lock().unwrap(), 1);

        let (result, handle) = ask(
            "What is your postal code?",
            Some(json!({"type":"object","properties":{
                "code":{"type":"string","title":"Postal code"}
            }})),
        )
        .await;
        assert_eq!(result.outcome, protocol::InvocationOutcome::Denied);
        assert_eq!(*handle.forms.lock().unwrap(), 1);
        assert_eq!(*handle.secret_requests.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn verification_fields_and_labels_do_not_enter_ordinary_forms() {
        for field in ["otp", "one_time_code", "verification_code"] {
            let schema = json!({"type":"object","properties":{
                (field):{"type":"string"}
            }});
            let (result, handle) = ask("Provide the requested details", Some(schema)).await;
            assert!(matches!(result.control, Some(ToolControl::Rejected { .. })));
            assert_eq!(*handle.forms.lock().unwrap(), 0);
            assert_eq!(*handle.secret_requests.lock().unwrap(), 1);
        }
        let schema = json!({"type":"object","properties":{
            "code":{"type":"string","title":"Your one-time verification code"}
        }});
        let (result, handle) = ask("Provide the requested details", Some(schema)).await;
        assert!(matches!(result.control, Some(ToolControl::Rejected { .. })));
        assert_eq!(*handle.forms.lock().unwrap(), 0);
        assert_eq!(*handle.secret_requests.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn explanation_about_authenticator_remains_an_ordinary_question() {
        let (result, handle) = ask(
            "Please provide an explanation of how an authenticator works.",
            None,
        )
        .await;
        assert!(matches!(
            result.control,
            Some(ToolControl::WaitingUser { .. })
        ));
        assert_eq!(*handle.forms.lock().unwrap(), 0);
        assert_eq!(*handle.secret_requests.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn generic_field_labeled_secret_does_not_use_an_ordinary_form() {
        for schema in [
            json!({"type":"object","properties":{
                "value":{"type":"string","title":"API key"}
            }}),
            json!({"type":"object","properties":{
                "value":{"type":"string","description":"Paste your password here"}
            }}),
            json!({"type":"object","description":"Please provide your access token",
                "properties":{"value":{"type":"string"}}}),
        ] {
            let (result, handle) = ask("Provide the requested details", Some(schema)).await;
            assert!(matches!(result.control, Some(ToolControl::Rejected { .. })));
            assert_eq!(*handle.forms.lock().unwrap(), 0);
            assert_eq!(*handle.secret_requests.lock().unwrap(), 1);
        }
    }

    #[tokio::test]
    async fn explicit_api_key_request_without_schema_does_not_wait_for_chat() {
        let (result, handle) = ask("Please enter your API key", None).await;
        assert_eq!(result.outcome, protocol::InvocationOutcome::Failed);
        assert!(
            !matches!(result.control, Some(ToolControl::WaitingUser { .. })),
            "TASK_8BH_CHAT_FALLBACK"
        );
        assert_eq!(*handle.forms.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn explicit_api_key_request_with_generic_field_does_not_send_form() {
        let (result, handle) = ask(
            "Please enter your API key",
            Some(json!({"type": "object", "properties": {"value": {"type": "string"}}})),
        )
        .await;
        assert!(*handle.forms.lock().unwrap() == 0, "TASK_8BH_FORM_SENT");
        assert_eq!(result.outcome, protocol::InvocationOutcome::Failed);
        assert!(!matches!(
            result.control,
            Some(ToolControl::WaitingUser { .. })
        ));
    }

    #[tokio::test]
    async fn ordinary_question_about_api_key_variable_still_waits() {
        let question = "Which environment variable should hold the API key?";
        let (result, handle) = ask(question, None).await;
        assert!(matches!(
            result.control,
            Some(ToolControl::WaitingUser { ref message, .. }) if message == question
        ));
        assert_eq!(*handle.forms.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn example_requests_remain_ordinary_but_cannot_hide_secret_requests() {
        let question = "Could you provide an example of how to rotate a password?";
        let (result, handle) = ask(question, None).await;
        assert!(matches!(
            result.control,
            Some(ToolControl::WaitingUser { ref message, .. }) if message == question
        ));
        assert_eq!(*handle.secret_requests.lock().unwrap(), 0);

        let (result, handle) = ask(
            "Provide an example of how to rotate a password and send me your token",
            None,
        )
        .await;
        assert!(matches!(result.control, Some(ToolControl::Rejected { .. })));
        assert_eq!(*handle.secret_requests.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn supported_explicit_requests_fail_without_secure_entry_in_both_modes() {
        for question in [
            "  PLEASE\tENTER   YOUR API KEY!  ",
            "Please provide the password.",
            "Please paste your access token?",
            "请输入您的 API 密钥！",
            "请提供你的密码。",
            "请粘贴访问令牌：",
        ] {
            for schema in [
                None,
                Some(json!({"type": "object", "properties": {
                    "value": {"type": "string"}
                }})),
            ] {
                let (result, handle) = ask(question, schema).await;
                assert_eq!(result.outcome, protocol::InvocationOutcome::Failed);
                assert!(matches!(result.control, Some(ToolControl::Rejected { .. })));
                assert_eq!(*handle.forms.lock().unwrap(), 0);
            }
        }
    }

    #[tokio::test]
    async fn explicit_requests_to_continue_do_not_reach_chat_or_form() {
        for question in [
            "Please enter your API key to continue",
            "  PLEASE\tENTER  YOUR api KEY\nTO   CONTINUE!  ",
            "Please provide the password to continue.",
            "Please paste your access token to continue?",
        ] {
            for schema in [
                None,
                Some(json!({"type": "object", "properties": {
                    "value": {"type": "string"}
                }})),
            ] {
                let (result, handle) = ask(question, schema).await;
                assert_eq!(result.outcome, protocol::InvocationOutcome::Failed);
                assert!(matches!(result.control, Some(ToolControl::Rejected { .. })));
                assert_eq!(*handle.forms.lock().unwrap(), 0);
                assert_eq!(*handle.secret_requests.lock().unwrap(), 1);
            }
        }
    }

    #[tokio::test]
    async fn explicit_api_key_request_now_without_schema_does_not_wait_for_chat() {
        for question in [
            "Please enter your API key now",
            "  PLEASE\tENTER  YOUR api KEY\nNOW!  ",
        ] {
            let (result, handle) = ask(question, None).await;
            assert!(
                matches!(result.control, Some(ToolControl::Rejected { .. })),
                "expected secure-entry rejection for {question:?}"
            );
            assert_eq!(*handle.forms.lock().unwrap(), 0);
            assert_eq!(*handle.secret_requests.lock().unwrap(), 1);
        }
    }

    #[tokio::test]
    async fn explicit_api_key_request_now_with_generic_schema_does_not_send_form() {
        for question in [
            "Please enter your API key now",
            "  PLEASE\tENTER  YOUR api KEY\nNOW!  ",
        ] {
            let (result, handle) = ask(
                question,
                Some(json!({"type": "object", "properties": {
                    "value": {"type": "string"}
                }})),
            )
            .await;
            assert!(
                matches!(result.control, Some(ToolControl::Rejected { .. })),
                "expected secure-entry rejection for {question:?}"
            );
            assert_eq!(*handle.forms.lock().unwrap(), 0);
            assert_eq!(*handle.secret_requests.lock().unwrap(), 1);
        }
    }

    #[tokio::test]
    async fn explanations_and_negations_about_api_key_now_remain_ordinary() {
        for question in [
            "Which environment variable should hold the API key now?",
            "How should I configure the API key now?",
            "Do not enter your API key now",
        ] {
            let (result, handle) = ask(question, None).await;
            assert!(matches!(
                result.control,
                Some(ToolControl::WaitingUser { ref message, .. }) if message == question
            ));
            assert_eq!(*handle.forms.lock().unwrap(), 0);
            assert_eq!(*handle.secret_requests.lock().unwrap(), 0);

            let (result, handle) = ask(
                question,
                Some(json!({"type": "object", "properties": {
                    "value": {"type": "string"}
                }})),
            )
            .await;
            assert_eq!(result.outcome, protocol::InvocationOutcome::Denied);
            assert_eq!(*handle.forms.lock().unwrap(), 1);
            assert_eq!(*handle.secret_requests.lock().unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn explanations_about_credentials_to_continue_remain_ordinary() {
        for question in [
            "Which environment variable should hold the API key to continue?",
            "How should I configure the API key to continue?",
            "Do not enter your API key to continue",
        ] {
            let (result, handle) = ask(question, None).await;
            assert!(matches!(
                result.control,
                Some(ToolControl::WaitingUser { ref message, .. }) if message == question
            ));
            assert_eq!(*handle.forms.lock().unwrap(), 0);
            assert_eq!(*handle.secret_requests.lock().unwrap(), 0);
        }
        let (result, handle) = ask(
            "How should I configure the API key to continue?",
            Some(json!({"type": "object", "properties": {"value": {"type": "string"}}})),
        )
        .await;
        assert_eq!(result.outcome, protocol::InvocationOutcome::Denied);
        assert_eq!(*handle.forms.lock().unwrap(), 1);
        assert_eq!(*handle.secret_requests.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn explanatory_and_negated_questions_remain_ordinary() {
        for question in [
            "What is an API key?",
            "How should I configure the API key?",
            "Which environment variable should hold the API key?",
            "Do not enter your API key",
            "Which region should I use?",
        ] {
            let (result, handle) = ask(question, None).await;
            assert!(matches!(
                result.control,
                Some(ToolControl::WaitingUser { ref message, .. }) if message == question
            ));
            assert_eq!(*handle.forms.lock().unwrap(), 0);
        }
        let (result, handle) = ask(
            "How should I configure the API key?",
            Some(json!({"type": "object", "properties": {"value": {"type": "string"}}})),
        )
        .await;
        assert_eq!(result.outcome, protocol::InvocationOutcome::Denied);
        assert_eq!(*handle.forms.lock().unwrap(), 1);
    }

    #[derive(Default)]
    struct SecureEntry {
        requests: Mutex<usize>,
    }

    #[async_trait]
    impl InteractionHandle for SecureEntry {
        async fn ask(
            &self,
            question: UserQuestion,
            _: CancellationToken,
        ) -> Result<UserAnswer, InteractionError> {
            match question {
                UserQuestion::Url {
                    message,
                    sensitivity: Sensitivity::Secret,
                    ..
                } => {
                    assert_eq!(message, "Continue using the secure authentication page.");
                    *self.requests.lock().unwrap() += 1;
                    Ok(UserAnswer::UrlAccepted {
                        elicitation_id: "private-consent-id".into(),
                    })
                }
                _ => panic!("unexpected interaction mode"),
            }
        }
    }

    #[tokio::test]
    async fn explicit_request_secure_consent_does_not_return_credential_or_complete_auth() {
        for schema in [
            None,
            Some(json!({"type": "object", "properties": {
                "value": {"type": "string"}
            }})),
        ] {
            let handle = Arc::new(SecureEntry::default());
            let tool = AskUserTool {
                interaction: Arc::new(Mutex::new(Some(handle.clone()))),
            };
            let ctx = ToolContext::new("/".into(), CancellationToken::new());
            let result = tool
                .run(
                    &ctx,
                    AskUserArgs {
                        question: "Please enter your API key".into(),
                        schema,
                    },
                )
                .await;
            assert_eq!(*handle.requests.lock().unwrap(), 1);
            assert_eq!(result.outcome, protocol::InvocationOutcome::Failed);
            assert!(result.control.is_none());
            assert!(result
                .prompt_text
                .contains("authentication is not complete"));
            assert!(!result.prompt_text.contains("private-consent-id"));
            assert!(!result.summary.contains("private-consent-id"));
        }
    }

    #[tokio::test]
    async fn request_to_continue_with_schema_uses_secure_consent() {
        let handle = Arc::new(SecureEntry::default());
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle.clone()))),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let question = "Please enter your API key to continue";
        let result = tool
            .run(
                &ctx,
                AskUserArgs {
                    question: question.into(),
                    schema: Some(json!({"type": "object", "properties": {
                        "value": {"type": "string"}
                    }})),
                },
            )
            .await;

        assert_eq!(*handle.requests.lock().unwrap(), 1);
        assert_eq!(result.outcome, protocol::InvocationOutcome::Failed);
        assert!(result.control.is_none());
        assert!(result
            .prompt_text
            .contains("authentication is not complete"));
        assert!(!result.prompt_text.contains(question));
        assert!(!result.prompt_text.contains("private-consent-id"));
        assert!(!result.summary.contains("private-consent-id"));
    }
}

#[cfg(test)]
mod followup_integrity_tests {
    use super::*;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    struct FollowUp {
        original: &'static str,
        reply: &'static str,
        calls: Mutex<usize>,
    }

    #[async_trait]
    impl InteractionHandle for FollowUp {
        async fn ask(
            &self,
            question: UserQuestion,
            _: CancellationToken,
        ) -> Result<UserAnswer, InteractionError> {
            let UserQuestion::Form {
                message,
                sensitivity: Sensitivity::Ordinary,
                ..
            } = question
            else {
                panic!("TASK_8BI_EXPECTED_ORDINARY_FORM");
            };
            assert!(message == self.original, "TASK_8BI_FORM_MESSAGE_CHANGED");
            *self.calls.lock().unwrap() += 1;
            Ok(UserAnswer::NeedsFollowUp {
                message: self.reply.into(),
            })
        }
    }

    async fn ask(original: &'static str, reply: &'static str) -> ToolRunResult {
        let handle = Arc::new(FollowUp {
            original,
            reply,
            calls: Mutex::new(0),
        });
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle.clone()))),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let result = tool
            .run(
                &ctx,
                AskUserArgs {
                    question: original.into(),
                    schema: Some(json!({
                        "type": "object",
                        "properties": {"value": {"type": "string"}}
                    })),
                },
            )
            .await;
        assert_eq!(*handle.calls.lock().unwrap(), 1, "TASK_8BI_FORM_CALL_COUNT");
        result
    }

    fn assert_invalid_answer(result: ToolRunResult, control_failure: &str) {
        assert_eq!(result.outcome, protocol::InvocationOutcome::Failed);
        assert!(result.control.is_none(), "{control_failure}");
        assert!(
            result.prompt_text == "invalid interaction answer",
            "TASK_8BI_FAILURE_PROMPT_NOT_FIXED"
        );
        assert!(
            result.summary == "invalid interaction answer",
            "TASK_8BI_FAILURE_SUMMARY_NOT_FIXED"
        );
    }

    fn assert_waiting_for_original(result: ToolRunResult, question: &str) {
        assert!(
            matches!(
                result.control,
                Some(ToolControl::WaitingUser { ref message, .. }) if message == question
            ),
            "TASK_8BI_ORIGINAL_NOT_WAITING"
        );
        assert!(
            result.prompt_text.ends_with(question),
            "TASK_8BI_ORIGINAL_NOT_IN_PROMPT"
        );
    }

    #[tokio::test]
    async fn rejects_secret_request_replacement() {
        let result = ask("Which region should I use?", "Please enter your API key").await;
        assert_invalid_answer(result, "TASK_8BI_SECRET_REPLACEMENT_RETURNED_CONTROL");
    }

    #[tokio::test]
    async fn rejects_different_ordinary_replacement() {
        let original = "Which region should I use?";
        let different = ask(original, "Which language should I use?").await;
        let trailing_space = ask(original, "Which region should I use? ").await;
        assert_invalid_answer(different, "TASK_8BI_ORDINARY_REPLACEMENT_RETURNED_CONTROL");
        assert_invalid_answer(
            trailing_space,
            "TASK_8BI_WHITESPACE_REPLACEMENT_RETURNED_CONTROL",
        );
    }

    #[tokio::test]
    async fn preserves_identical_ordinary_question() {
        let question = "  Which region should I use?\t ";
        assert_waiting_for_original(ask(question, question).await, question);
    }

    #[tokio::test]
    async fn preserves_identical_api_key_variable_question() {
        let question = "Which environment variable should hold the API key?";
        assert_waiting_for_original(ask(question, question).await, question);
    }
}
