//! Ordinary structured questions. The model cannot choose the sensitivity class.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::interaction::{
    format_questions_fallback, InteractionError, InteractionHandle, NativeInteraction,
    QuestionAnswer, QuestionItem, Sensitivity, UserAnswer, UserQuestion, MAX_ASK_USER_HEADER_CHARS,
    MAX_ASK_USER_OPTIONS, MAX_ASK_USER_QUESTIONS, MAX_ASK_USER_QUESTION_CHARS,
    MIN_ASK_USER_OPTIONS,
};
use crate::tool::{Tool, ToolContext, ToolControl, ToolRunResult};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AskUserArgs {
    /// 1 to 4 questions to ask the user.
    pub questions: Vec<QuestionItem>,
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
        "Ask only when only the user can decide and the answer changes the approach. \
         Do not ask what you can check in files or reasonably assume. \
         Provide 1-4 questions (question <= 500 chars, header <= 32 chars) with 2-4 concise options each; \
         put any recommended option first with '(Recommended)', and the UI automatically adds a free-text Other option. \
         Never use for permission requests, retrying denied actions, API keys, tokens, passwords or other secrets. \
         On 'Waiting for the user.', end the turn and await their answer. \
         On 'cancelled', do not assume an answer and do not immediately re-ask the same question. \
         Do not invent an answer and do not retry ask_user."
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn search_hint(&self) -> &'static str {
        "ask user question choice decision confirm"
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        if let Err(reason) = validate_questions(&args.questions) {
            return ToolRunResult::from_outcome(
                protocol::InvocationOutcome::Failed,
                reason,
                reason,
            );
        }
        let interaction = self
            .interaction
            .lock()
            .expect("ask_user interaction")
            .clone()
            .unwrap_or_else(|| Arc::new(NativeInteraction) as Arc<dyn InteractionHandle>);
        if questions_may_request_secret(&args.questions) {
            return secret_question(
                &interaction,
                ctx,
                "Continue using the secure authentication page.",
            )
            .await;
        }
        let fallback = format_questions_fallback(&args.questions);
        let question = UserQuestion::Questions {
            questions: args.questions,
            sensitivity: Sensitivity::Ordinary,
        };
        match interaction.ask(question.clone(), ctx.cancel.clone()).await {
            Ok(UserAnswer::NeedsFollowUp { message }) if message == fallback => waiting(&fallback),
            Ok(UserAnswer::Questions(answers)) => {
                let candidate = UserAnswer::Questions(answers.clone());
                if question.validate_answer(&candidate).is_err() {
                    return ToolRunResult::from_outcome(
                        protocol::InvocationOutcome::Failed,
                        "invalid interaction answer",
                        "invalid interaction answer",
                    );
                }
                let UserQuestion::Questions { questions, .. } = &question else {
                    unreachable!("constructed Questions above");
                };
                match encode_question_answers(questions, &answers) {
                    Ok(payload) => ToolRunResult::new(
                        true,
                        payload,
                        format!("user answered {} question(s)", answers.len()),
                    ),
                    Err(reason) => ToolRunResult::new(false, reason, reason),
                }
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
            Ok(UserAnswer::Accept(_) | UserAnswer::UrlAccepted { .. }) => rejected(),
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

fn validate_questions(questions: &[QuestionItem]) -> Result<(), &'static str> {
    if questions.is_empty() || questions.len() > MAX_ASK_USER_QUESTIONS {
        return Err("questions must contain 1 to 4 items");
    }
    for item in questions {
        let trimmed_question = item.question.trim();
        if trimmed_question.is_empty() {
            return Err("question text must not be empty");
        }
        if trimmed_question.chars().count() > MAX_ASK_USER_QUESTION_CHARS {
            return Err("question text must be at most 500 characters");
        }
        let trimmed_header = item.header.trim();
        if trimmed_header.is_empty() {
            return Err("question header must not be empty");
        }
        if trimmed_header.chars().count() > MAX_ASK_USER_HEADER_CHARS {
            return Err("question header must be at most 32 characters");
        }
        if item.options.len() < MIN_ASK_USER_OPTIONS || item.options.len() > MAX_ASK_USER_OPTIONS {
            return Err("each question must provide 2 to 4 options");
        }
        let mut seen = HashSet::new();
        for option in &item.options {
            let label = option.label.trim();
            if label.is_empty() || option.description.trim().is_empty() {
                return Err("each option must have a non-empty label and description");
            }
            if !seen.insert(label) {
                return Err("option labels within a question must be unique");
            }
        }
    }
    // The answer repeats the header, question and selected labels. Leave
    // enough room for an ordinary selection before showing the card.
    if serde_json::to_vec(questions).map_or(true, |body| body.len() > crate::MAX_DISPLAY_BYTES) {
        return Err("Questions too long. Shorten the questions and options.");
    }
    Ok(())
}

/// Check the exact wire representation, including escaping and all questions,
/// before a UI discards its draft or the shell truncates a successful result.
pub fn encode_question_answers(
    questions: &[QuestionItem],
    answers: &[QuestionAnswer],
) -> Result<String, &'static str> {
    const TOO_LONG: &str =
        "Answer too long. Shorten the custom text to fit 16 KiB including questions.";
    if answers.iter().any(|a| {
        a.other
            .as_ref()
            .is_some_and(|s| s.len() > crate::MAX_DISPLAY_BYTES)
    }) {
        return Err(TOO_LONG);
    }
    let items: Vec<Value> = questions
        .iter()
        .zip(answers.iter())
        .map(|(q, a)| {
            let mut obj = serde_json::Map::new();
            obj.insert("header".into(), json!(q.header));
            obj.insert("question".into(), json!(q.question));
            obj.insert("selected".into(), json!(a.selected));
            if let Some(other) = &a.other {
                obj.insert("other".into(), json!(other));
            }
            Value::Object(obj)
        })
        .collect();
    let encoded = json!({ "answers": items }).to_string();
    if encoded.len() > crate::MAX_DISPLAY_BYTES {
        return Err(TOO_LONG);
    }
    Ok(encoded)
}

/// Detect common requests for secret values across all fields of structured questions.
pub fn questions_may_request_secret(questions: &[QuestionItem]) -> bool {
    questions.iter().any(|item| {
        question_may_request_secret(&item.question)
            || contains_verification_code(&item.question)
            || text_requests_or_names_secret(&item.header)
            || item.options.iter().any(|option| {
                question_may_request_secret(&option.label)
                    || contains_verification_code(&option.label)
                    || question_may_request_secret(&option.description)
                    || contains_verification_code(&option.description)
            })
    })
}

fn text_requests_or_names_secret(text: &str) -> bool {
    question_may_request_secret(text)
        || contains_verification_code(text)
        || (text.split_whitespace().take(4).count() <= 3 && contains_secret_subject(text))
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

pub(crate) fn contains_secret_subject(text: &str) -> bool {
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

pub(crate) fn contains_verification_code(text: &str) -> bool {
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
        Ok(UserAnswer::NeedsFollowUp { .. } | UserAnswer::Accept(_) | UserAnswer::Questions(_)) => {
            rejected()
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interaction::QuestionOption;
    use tokio_util::sync::CancellationToken;

    fn option(label: &str, description: &str) -> QuestionOption {
        QuestionOption {
            label: label.into(),
            description: description.into(),
        }
    }

    fn item(header: &str, question: &str, multi_select: bool) -> QuestionItem {
        QuestionItem {
            question: question.into(),
            header: header.into(),
            options: vec![
                option("Alpha", "First approach"),
                option("Beta", "Second approach"),
            ],
            multi_select,
        }
    }

    #[test]
    fn legacy_question_and_schema_arguments_are_rejected() {
        for legacy in [
            json!({"question": "Which region?"}),
            json!({"question": "Choose", "schema": {"type": "object", "properties": {}}}),
            json!({"questions": [item("Env", "Which env?", false)], "extra": true}),
        ] {
            assert!(
                serde_json::from_value::<AskUserArgs>(legacy).is_err(),
                "legacy or extra fields must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn validation_rejects_out_of_bounds_and_invalid_questions() {
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(None)),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let five_questions = (0..5)
            .map(|i| item(&format!("Q{i}"), "Pick one?", false))
            .collect();
        let five_options = vec![QuestionItem {
            question: "Pick?".into(),
            header: "Choice".into(),
            options: (0..5).map(|i| option(&format!("Opt{i}"), "Desc")).collect(),
            multi_select: false,
        }];
        let one_option = vec![QuestionItem {
            question: "Pick?".into(),
            header: "Choice".into(),
            options: vec![option("Only", "Sole choice")],
            multi_select: false,
        }];
        let dup_option = vec![QuestionItem {
            question: "Pick?".into(),
            header: "Choice".into(),
            options: vec![option("Same", "One"), option(" Same ", "Two")],
            multi_select: false,
        }];
        let blank_fields = vec![
            vec![item("   ", "Pick?", false)],
            vec![item("Head", "  ", false)],
            vec![QuestionItem {
                question: "Pick?".into(),
                header: "Head".into(),
                options: vec![option("", "Desc"), option("Two", "Desc")],
                multi_select: false,
            }],
            vec![QuestionItem {
                question: "Pick?".into(),
                header: "Head".into(),
                options: vec![option("One", " "), option("Two", "Desc")],
                multi_select: false,
            }],
        ];
        let long_header = vec![item(&"H".repeat(33), "Pick?", false)];
        let long_question = vec![item("Choice", &"Q".repeat(501), false)];
        for questions in [
            vec![],
            five_questions,
            five_options,
            one_option,
            dup_option,
            long_header,
            long_question,
        ]
        .into_iter()
        .chain(blank_fields)
        {
            let res = tool.run(&ctx, AskUserArgs { questions }).await;
            assert_eq!(res.outcome, protocol::InvocationOutcome::Failed);
            assert!(res.control.is_none());
        }
        assert!(tool.description().contains("On 'cancelled', do not assume"));
    }

    #[tokio::test]
    async fn native_interaction_returns_waiting_user_with_formatted_questions() {
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(None)),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let questions = vec![item("Database", "Which database should we target?", false)];
        let expected = format_questions_fallback(&questions);
        let result = tool.run(&ctx, AskUserArgs { questions }).await;
        assert!(matches!(
            result.control,
            Some(ToolControl::WaitingUser { ref message, .. }) if message == &expected
        ));
    }

    struct CannedHandle(Result<UserAnswer, InteractionError>);

    #[async_trait]
    impl InteractionHandle for CannedHandle {
        async fn ask(
            &self,
            question: UserQuestion,
            _: CancellationToken,
        ) -> Result<UserAnswer, InteractionError> {
            assert!(matches!(
                question,
                UserQuestion::Questions {
                    sensitivity: Sensitivity::Ordinary,
                    ..
                }
            ));
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn oversized_answers_fail_before_shell_output_truncation() {
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        for text in ["x".repeat(20_000), "\"".repeat(9_000)] {
            let handle = Arc::new(CannedHandle(Ok(UserAnswer::Questions(vec![
                QuestionAnswer {
                    selected: Vec::new(),
                    other: Some(text),
                },
            ]))));
            let tool = AskUserTool {
                interaction: Arc::new(Mutex::new(Some(handle))),
            };
            let result = tool
                .run(
                    &ctx,
                    AskUserArgs {
                        questions: vec![item("Details", "Notes?", false)],
                    },
                )
                .await;
            assert!(!result.ok);
            assert!(result.prompt_text.contains("too long"));
            assert!(result.prompt_text.len() < 256);
        }
    }

    #[tokio::test]
    async fn interactive_answers_return_structured_json_and_revalidate() {
        let handle = Arc::new(CannedHandle(Ok(UserAnswer::Questions(vec![
            QuestionAnswer {
                selected: vec!["Alpha".into()],
                other: None,
            },
            QuestionAnswer {
                selected: vec!["Alpha".into(), "Beta".into()],
                other: Some("Gamma".into()),
            },
        ]))));
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle))),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let result = tool
            .run(
                &ctx,
                AskUserArgs {
                    questions: vec![
                        item("Primary", "Choose primary mode", false),
                        item("Extras", "Choose extra plugins", true),
                    ],
                },
            )
            .await;
        assert!(result.ok);
        assert_eq!(result.summary, "user answered 2 question(s)");
        let parsed: Value = serde_json::from_str(&result.prompt_text).unwrap();
        assert_eq!(
            parsed,
            json!({
                "answers": [
                    {
                        "header": "Primary",
                        "question": "Choose primary mode",
                        "selected": ["Alpha"]
                    },
                    {
                        "header": "Extras",
                        "question": "Choose extra plugins",
                        "selected": ["Alpha", "Beta"],
                        "other": "Gamma"
                    }
                ]
            })
        );

        let bad_handle = Arc::new(CannedHandle(Ok(UserAnswer::Questions(vec![
            QuestionAnswer {
                selected: vec!["Unknown".into()],
                other: None,
            },
        ]))));
        let bad_tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(bad_handle))),
        };
        let bad_res = bad_tool
            .run(
                &ctx,
                AskUserArgs {
                    questions: vec![item("Primary", "Choose primary mode", false)],
                },
            )
            .await;
        assert_eq!(bad_res.outcome, protocol::InvocationOutcome::Failed);
        assert_eq!(bad_res.prompt_text, "invalid interaction answer");
    }

    #[derive(Default)]
    struct SecretRecorder {
        ordinary: Mutex<usize>,
        secret: Mutex<usize>,
        consent: bool,
    }

    #[async_trait]
    impl InteractionHandle for SecretRecorder {
        async fn ask(
            &self,
            question: UserQuestion,
            _: CancellationToken,
        ) -> Result<UserAnswer, InteractionError> {
            match question {
                UserQuestion::Questions { .. } => {
                    *self.ordinary.lock().unwrap() += 1;
                    Ok(UserAnswer::Decline)
                }
                UserQuestion::Url {
                    message,
                    sensitivity: Sensitivity::Secret,
                    ..
                } => {
                    assert_eq!(message, "Continue using the secure authentication page.");
                    *self.secret.lock().unwrap() += 1;
                    if self.consent {
                        Ok(UserAnswer::UrlAccepted {
                            elicitation_id: "private-consent-id".into(),
                        })
                    } else {
                        Err(InteractionError::SecureInteractionUnavailable)
                    }
                }
                _ => panic!("unexpected interaction mode"),
            }
        }
    }

    #[tokio::test]
    async fn secret_requests_are_intercepted_across_question_header_and_options() {
        let cases = [
            vec![item("Auth", "Please enter your API key", false)],
            vec![item("Auth", "请输入你的密码", false)],
            vec![item("API key", "Choose an option", false)],
            vec![QuestionItem {
                question: "Provide credentials".into(),
                header: "Details".into(),
                options: vec![
                    option("Paste your password here", "Direct entry"),
                    option("Skip", "Continue without"),
                ],
                multi_select: false,
            }],
            vec![QuestionItem {
                question: "Verification".into(),
                header: "Code".into(),
                options: vec![
                    option("Code", "Please enter your verification code"),
                    option("Skip", "Skip"),
                ],
                multi_select: false,
            }],
        ];
        for questions in cases {
            let handle = Arc::new(SecretRecorder::default());
            let tool = AskUserTool {
                interaction: Arc::new(Mutex::new(Some(handle.clone()))),
            };
            let ctx = ToolContext::new("/".into(), CancellationToken::new());
            let result = tool.run(&ctx, AskUserArgs { questions }).await;
            assert!(matches!(
                result.control,
                Some(ToolControl::Rejected { code: -32602, .. })
            ));
            assert_eq!(*handle.ordinary.lock().unwrap(), 0);
            assert_eq!(*handle.secret.lock().unwrap(), 1);
        }

        // Architectural question about auth method with "Password" label remains ordinary.
        let handle = Arc::new(SecretRecorder::default());
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle.clone()))),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let result = tool
            .run(
                &ctx,
                AskUserArgs {
                    questions: vec![QuestionItem {
                        question: "Which authentication flow should we implement?".into(),
                        header: "Auth flow".into(),
                        options: vec![
                            option("Password", "Username and password login"),
                            option("OAuth", "External SSO provider"),
                        ],
                        multi_select: false,
                    }],
                },
            )
            .await;
        assert_eq!(result.outcome, protocol::InvocationOutcome::Denied);
        assert_eq!(*handle.ordinary.lock().unwrap(), 1);
        assert_eq!(*handle.secret.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn secret_consent_does_not_leak_id_or_complete_auth() {
        let handle = Arc::new(SecretRecorder {
            consent: true,
            ..Default::default()
        });
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle.clone()))),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let result = tool
            .run(
                &ctx,
                AskUserArgs {
                    questions: vec![item(
                        "Secret",
                        "Please enter your API key to continue",
                        false,
                    )],
                },
            )
            .await;
        assert_eq!(*handle.secret.lock().unwrap(), 1);
        assert_eq!(result.outcome, protocol::InvocationOutcome::Failed);
        assert!(result.control.is_none());
        assert!(result
            .prompt_text
            .contains("authentication is not complete"));
        assert!(!result.prompt_text.contains("private-consent-id"));
    }

    #[tokio::test]
    async fn mismatched_needs_followup_is_rejected_as_invalid_answer() {
        let handle = Arc::new(CannedHandle(Ok(UserAnswer::NeedsFollowUp {
            message: "tampered question".into(),
        })));
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle))),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let result = tool
            .run(
                &ctx,
                AskUserArgs {
                    questions: vec![item("Region", "Which region?", false)],
                },
            )
            .await;
        assert_eq!(result.outcome, protocol::InvocationOutcome::Failed);
        assert_eq!(result.prompt_text, "invalid interaction answer");
        assert!(result.control.is_none());
    }

    #[test]
    fn ask_user_description_and_schema_expose_limits_and_recommended_convention() {
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(None)),
        };
        let desc = tool.description();
        assert!(desc.contains("500"), "{desc}");
        assert!(desc.contains("32"), "{desc}");
        assert!(desc.contains("(Recommended)"), "{desc}");

        let schema = tool.parameters_schema().to_string();
        assert!(schema.contains("500"), "{schema}");
        assert!(schema.contains("32"), "{schema}");
        assert!(schema.contains("(Recommended)"), "{schema}");
    }
}
