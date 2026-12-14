pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[path = "integration/access.rs"]
mod access;
#[path = "integration/chat_completions_sse.rs"]
mod chat_completions_sse;
#[path = "integration/messages_sse.rs"]
mod messages_sse;
#[path = "integration/one_shot.rs"]
mod one_shot;
#[path = "integration/provider_error_logs.rs"]
mod provider_error_logs;
#[path = "integration/provider_errors.rs"]
mod provider_errors;
#[path = "integration/responses_sse.rs"]
mod responses_sse;
