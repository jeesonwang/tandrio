use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tools::interaction::{
    format_questions_fallback, InteractionError, InteractionHandle, QuestionItem, Sensitivity,
    UserAnswer, UserQuestion,
};

pub struct QuestionAsk {
    pub(crate) prompt_id: uuid::Uuid,
    pub(crate) questions: Vec<QuestionItem>,
    pub(crate) reply: oneshot::Sender<Result<UserAnswer, InteractionError>>,
}

impl QuestionAsk {
    pub fn is_closed(&self) -> bool {
        self.reply.is_closed()
    }

    pub fn respond(self, answer: UserAnswer) {
        let _ = self.reply.send(Ok(answer));
    }

    pub fn cancel(self) {
        let _ = self.reply.send(Ok(UserAnswer::Cancel));
    }
}

pub struct InteractiveQuestion {
    asks: mpsc::UnboundedSender<QuestionAsk>,
}

impl InteractiveQuestion {
    pub fn pair() -> (Arc<Self>, mpsc::UnboundedReceiver<QuestionAsk>) {
        let (asks, rx) = mpsc::unbounded_channel();
        (Arc::new(Self { asks }), rx)
    }
}

#[async_trait]
impl InteractionHandle for InteractiveQuestion {
    async fn ask(
        &self,
        question: UserQuestion,
        cancel: CancellationToken,
    ) -> Result<UserAnswer, InteractionError> {
        if cancel.is_cancelled() {
            return Err(InteractionError::Cancelled);
        }
        match question {
            UserQuestion::Questions {
                sensitivity: Sensitivity::Secret,
                ..
            }
            | UserQuestion::Form {
                sensitivity: Sensitivity::Secret,
                ..
            }
            | UserQuestion::Url {
                sensitivity: Sensitivity::Secret,
                ..
            } => Err(InteractionError::SecureInteractionUnavailable),
            UserQuestion::Form { message, .. } => Ok(UserAnswer::NeedsFollowUp { message }),
            UserQuestion::Url { .. } => Err(InteractionError::UnsupportedMode),
            UserQuestion::Questions { questions, .. } => {
                let fallback = format_questions_fallback(&questions);
                let (reply, rx) = oneshot::channel();
                let ask = QuestionAsk {
                    prompt_id: uuid::Uuid::now_v7(),
                    questions,
                    reply,
                };
                if self.asks.send(ask).is_err() {
                    return Ok(UserAnswer::NeedsFollowUp { message: fallback });
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(InteractionError::Cancelled),
                    res = rx => res.unwrap_or(Err(InteractionError::Cancelled)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tools::implementations::ask_user::{AskUserArgs, AskUserTool};
    use tools::interaction::{QuestionAnswer, QuestionOption};
    use tools::{Tool, ToolContext, ToolControl};

    fn sample_args(multi_select: bool) -> AskUserArgs {
        AskUserArgs {
            questions: vec![QuestionItem {
                question: "Which backend should we use?".into(),
                header: "Backend".into(),
                options: vec![
                    QuestionOption {
                        label: "Postgres".into(),
                        description: "Relational SQL store".into(),
                    },
                    QuestionOption {
                        label: "SQLite".into(),
                        description: "Embedded local store".into(),
                    },
                ],
                multi_select,
            }],
        }
    }

    #[tokio::test]
    async fn interactive_question_roundtrips_answers_decline_and_cancel_through_ask_user() {
        let (handle, mut rx) = InteractiveQuestion::pair();
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle))),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());

        let fut = tokio::spawn({
            let tool_handle = tool.interaction.clone();
            let ctx_cancel = ctx.cancel.clone();
            async move {
                let inner = AskUserTool {
                    interaction: tool_handle,
                };
                inner
                    .run(&ToolContext::new("/".into(), ctx_cancel), sample_args(true))
                    .await
            }
        });
        let ask = rx.recv().await.expect("question ask");
        assert_eq!(ask.questions.len(), 1);
        ask.respond(UserAnswer::Questions(vec![QuestionAnswer {
            selected: vec!["Postgres".into()],
            other: Some("DuckDB".into()),
        }]));
        let res = fut.await.unwrap();
        assert!(res.ok);
        let parsed: serde_json::Value = serde_json::from_str(&res.prompt_text).unwrap();
        assert_eq!(
            parsed["answers"][0]["selected"],
            serde_json::json!(["Postgres"])
        );
        assert_eq!(parsed["answers"][0]["other"], "DuckDB");

        // Decline path
        let (handle2, mut rx2) = InteractiveQuestion::pair();
        let tool2 = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle2))),
        };
        let fut2 = tokio::spawn(async move { tool2.run(&ctx, sample_args(false)).await });
        let ask2 = rx2.recv().await.expect("second ask");
        ask2.respond(UserAnswer::Decline);
        let res2 = fut2.await.unwrap();
        assert_eq!(res2.outcome, protocol::InvocationOutcome::Denied);

        // Cancel path
        let (handle3, mut rx3) = InteractiveQuestion::pair();
        let tool3 = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle3))),
        };
        let ctx3 = ToolContext::new("/".into(), CancellationToken::new());
        let fut3 = tokio::spawn(async move { tool3.run(&ctx3, sample_args(false)).await });
        let ask3 = rx3.recv().await.expect("third ask");
        ask3.cancel();
        let res3 = fut3.await.unwrap();
        assert_eq!(res3.outcome, protocol::InvocationOutcome::Cancelled);
    }

    #[tokio::test]
    async fn interactive_question_rejects_secrets_and_falls_back_when_ui_closed() {
        let (handle, rx) = InteractiveQuestion::pair();
        let tool = AskUserTool {
            interaction: Arc::new(Mutex::new(Some(handle))),
        };
        let ctx = ToolContext::new("/".into(), CancellationToken::new());
        let secret = tool
            .run(
                &ctx,
                AskUserArgs {
                    questions: vec![QuestionItem {
                        question: "Please enter your API key".into(),
                        header: "Auth".into(),
                        options: vec![
                            QuestionOption {
                                label: "Enter".into(),
                                description: "Type it".into(),
                            },
                            QuestionOption {
                                label: "Skip".into(),
                                description: "Skip".into(),
                            },
                        ],
                        multi_select: false,
                    }],
                },
            )
            .await;
        assert!(matches!(
            secret.control,
            Some(ToolControl::Rejected { code: -32602, .. })
        ));

        drop(rx);
        let fallback = tool.run(&ctx, sample_args(false)).await;
        assert!(matches!(
            fallback.control,
            Some(ToolControl::WaitingUser { .. })
        ));
    }
}
