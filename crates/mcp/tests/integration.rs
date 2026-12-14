pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[path = "integration/ambiguous_http_write_response.rs"]
mod ambiguous_http_write_response;
#[path = "integration/ambiguous_write_response.rs"]
mod ambiguous_write_response;
#[path = "integration/catalog.rs"]
mod catalog;
#[path = "integration/classifier_input.rs"]
mod classifier_input;
#[path = "integration/http_client.rs"]
mod http_client;
#[path = "integration/interaction.rs"]
mod interaction;
#[path = "integration/output.rs"]
mod output;
#[path = "integration/resources.rs"]
mod resources;
#[path = "integration/runtime.rs"]
mod runtime;
#[path = "integration/sse_client.rs"]
mod sse_client;
#[path = "integration/stdio_client.rs"]
mod stdio_client;
#[path = "integration/write_admission.rs"]
mod write_admission;
