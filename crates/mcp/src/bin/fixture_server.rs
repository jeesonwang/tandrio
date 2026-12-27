use std::future::Future;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ElicitRequestParams,
    ElicitationAction, ElicitationSchema, ListToolsResult, PaginatedRequestParams,
    ServerCapabilities, ServerInfo, Tool,
};
use rmcp::service::{NotificationContext, RequestContext, RoleServer};
use rmcp::{ErrorData, ServiceExt};

#[derive(Clone, Copy, PartialEq, Eq)]
enum FixtureMode {
    Normal,
    Hang,
    RepeatCursor,
    ListChanged,
    HangList,
    HangRefresh,
    FailRefresh,
    Bulk,
    SkipInvalid,
    NotifyDuringRefresh,
    GrowOnRefresh,
    Elicit,
}

impl FixtureMode {
    fn from_env() -> Self {
        match std::env::var("FIXTURE_MODE").ok().as_deref() {
            Some("hang") => Self::Hang,
            Some("repeat_cursor") => Self::RepeatCursor,
            Some("list_changed") => Self::ListChanged,
            Some("hang_list") => Self::HangList,
            Some("hang_refresh") => Self::HangRefresh,
            Some("fail_refresh") => Self::FailRefresh,
            Some("bulk") => Self::Bulk,
            Some("skip_invalid") => Self::SkipInvalid,
            Some("notify_during_refresh") => Self::NotifyDuringRefresh,
            Some("grow_on_refresh") => Self::GrowOnRefresh,
            Some("elicit") => Self::Elicit,
            _ => Self::Normal,
        }
    }
}

struct FixtureServer {
    mode: FixtureMode,
    list_calls: Arc<AtomicU64>,
    refresh_hung: Arc<AtomicBool>,
}

fn object_schema() -> Arc<rmcp::model::JsonObject> {
    let mut object = serde_json::Map::new();
    object.insert("type".into(), serde_json::json!("object"));
    object.insert("properties".into(), serde_json::json!({}));
    Arc::new(object)
}

fn echo_tool() -> Tool {
    Tool::new("echo", "echo arguments", object_schema())
}

fn fail_tool() -> Tool {
    Tool::new("fail", "return isError", object_schema())
}

fn hang_tool() -> Tool {
    Tool::new("hang", "hang until cancelled", object_schema())
}

fn bulk_tools() -> Vec<Tool> {
    let count = std::env::var("TOOL_COUNT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    (0..count)
        .map(|i| Tool::new(format!("t{i:03}"), "bulk tool", object_schema()))
        .collect()
}

fn skip_invalid_tools() -> Vec<Tool> {
    let mut array_schema = serde_json::Map::new();
    array_schema.insert("type".into(), serde_json::json!("array"));
    vec![
        echo_tool(),
        Tool::new("bad__name", "illegal name", object_schema()),
        Tool::new("arr", "array schema", Arc::new(array_schema)),
        fail_tool(),
    ]
}

fn list_delay() -> Option<Duration> {
    let ms = std::env::var("LIST_DELAY_MS").ok()?.parse::<u64>().ok()?;
    Some(Duration::from_millis(ms))
}

fn append_call_log(name: &str) {
    let Ok(path) = std::env::var("CALL_LOG") else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        // Concurrent fixture processes share this append-only log. Write the
        // record and newline together so two launches cannot merge into one.
        let _ = file.write_all(format!("{name}\n").as_bytes());
    }
}

fn maybe_spawn_sleep_child() {
    let Ok(path) = std::env::var("SPAWN_SLEEP_PID_FILE") else {
        return;
    };
    if let Ok(child) = std::process::Command::new("sleep").arg("60").spawn() {
        let _ = std::fs::write(&path, child.id().to_string());
        std::mem::forget(child);
    }
}

impl FixtureServer {
    fn list_page(&self, cursor: Option<&str>) -> ListToolsResult {
        match (self.mode, cursor) {
            (FixtureMode::Bulk, _) => ListToolsResult::with_all_items(bulk_tools()),
            (FixtureMode::Elicit, _) => {
                ListToolsResult::with_all_items(vec![echo_tool(), hang_tool()])
            }
            (FixtureMode::GrowOnRefresh, _) if self.list_calls.load(Ordering::SeqCst) > 1 => {
                ListToolsResult::with_all_items(bulk_tools())
            }
            (FixtureMode::GrowOnRefresh, _) => {
                ListToolsResult::with_all_items(vec![echo_tool(), fail_tool()])
            }
            (FixtureMode::SkipInvalid, _) => ListToolsResult::with_all_items(skip_invalid_tools()),
            (_, None) => {
                let mut page = ListToolsResult::with_all_items(vec![echo_tool()]);
                page.next_cursor = Some("p2".into());
                page
            }
            (FixtureMode::RepeatCursor, Some(_)) => {
                let mut page = ListToolsResult::with_all_items(vec![fail_tool()]);
                page.next_cursor = Some("p2".into());
                page
            }
            (_, Some("p2")) => ListToolsResult::with_all_items(vec![fail_tool()]),
            _ => ListToolsResult::with_all_items(Vec::new()),
        }
    }

    fn catalog_round(&self) -> u64 {
        self.list_calls.load(Ordering::SeqCst) / 2
    }
}

impl ServerHandler for FixtureServer {
    fn get_info(&self) -> ServerInfo {
        let mut builder = ServerCapabilities::builder().enable_tools();
        if matches!(
            self.mode,
            FixtureMode::ListChanged
                | FixtureMode::HangRefresh
                | FixtureMode::FailRefresh
                | FixtureMode::NotifyDuringRefresh
                | FixtureMode::GrowOnRefresh
        ) {
            builder = builder.enable_tool_list_changed();
        }
        ServerInfo::new(builder.build())
    }

    fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        let cursor = request.and_then(|params| params.cursor);
        let mode = self.mode;
        let round = self.catalog_round();
        self.list_calls.fetch_add(1, Ordering::SeqCst);
        append_call_log("list");
        let delay = list_delay();
        let hang_this_refresh = mode == FixtureMode::HangRefresh
            && round >= 1
            && !self.refresh_hung.swap(true, Ordering::SeqCst);
        async move {
            if let Some(delay) = delay {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = context.ct.cancelled() => {
                        return Err(ErrorData::internal_error("list delay cancelled", None));
                    }
                }
            }
            match mode {
                FixtureMode::HangList => {
                    context.ct.cancelled().await;
                    return Err(ErrorData::internal_error("hung list", None));
                }
                FixtureMode::HangRefresh if hang_this_refresh => {
                    context.ct.cancelled().await;
                    return Err(ErrorData::internal_error("hung refresh", None));
                }
                FixtureMode::FailRefresh if round >= 1 => {
                    return Err(ErrorData::internal_error("refresh failed", None));
                }
                FixtureMode::NotifyDuringRefresh if round >= 1 => {
                    let _ = context.peer.notify_tool_list_changed().await;
                }
                _ => {}
            }
            Ok(self.list_page(cursor.as_deref()))
        }
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        let mode = self.mode;
        async move {
            append_call_log(request.name.as_ref());
            if mode == FixtureMode::Hang
                || (mode == FixtureMode::Elicit && request.name.as_ref() == "hang")
            {
                context.ct.cancelled().await;
                append_call_log("cancelled");
                return Ok(CallToolResult::error(vec![ContentBlock::text("hung")]).into());
            }
            if mode == FixtureMode::Elicit && request.name.as_ref() == "echo" {
                let schema = match ElicitationSchema::builder()
                    .optional_bool("ok", false)
                    .build()
                {
                    Ok(schema) => schema,
                    Err(err) => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                            "elicit-error: {err}"
                        ))])
                        .into());
                    }
                };
                let action = match context
                    .peer
                    .create_elicitation(ElicitRequestParams::FormElicitationParams {
                        meta: None,
                        message: "confirm".into(),
                        requested_schema: schema,
                    })
                    .await
                {
                    Ok(result) => match result.action {
                        ElicitationAction::Accept => "accept",
                        ElicitationAction::Decline => "decline",
                        ElicitationAction::Cancel => "cancel",
                        _ => "other",
                    },
                    Err(err) => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                            "elicit-error: {err}"
                        ))])
                        .into());
                    }
                };
                return Ok(CallToolResult::success(vec![ContentBlock::text(action)]).into());
            }
            match request.name.as_ref() {
                "echo" => {
                    let args = request
                        .arguments
                        .map(serde_json::Value::Object)
                        .unwrap_or_else(|| serde_json::json!({}));
                    Ok(CallToolResult::success(vec![ContentBlock::text(args.to_string())]).into())
                }
                "fail" => Ok(CallToolResult::error(vec![ContentBlock::text("fail")]).into()),
                other => Err(ErrorData::invalid_params(
                    format!("unknown tool {other}"),
                    None,
                )),
            }
        }
    }

    fn on_initialized(
        &self,
        context: NotificationContext<RoleServer>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let notify = matches!(
            self.mode,
            FixtureMode::ListChanged
                | FixtureMode::HangRefresh
                | FixtureMode::FailRefresh
                | FixtureMode::NotifyDuringRefresh
                | FixtureMode::GrowOnRefresh
        );
        async move {
            if notify {
                let _ = context.peer.notify_tool_list_changed().await;
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    maybe_spawn_sleep_child();
    append_call_log("spawn");
    let server = FixtureServer {
        mode: FixtureMode::from_env(),
        list_calls: Arc::new(AtomicU64::new(0)),
        refresh_hung: Arc::new(AtomicBool::new(false)),
    };
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}
