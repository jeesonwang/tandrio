use std::future::Future;
use std::sync::Arc;

use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerInfo, Tool,
};
use rmcp::service::{NotificationContext, RequestContext, RoleServer};
use rmcp::{ErrorData, ServiceExt};

#[derive(Clone, Copy, PartialEq, Eq)]
enum FixtureMode {
    Normal,
    Hang,
    RepeatCursor,
    ListChanged,
}

impl FixtureMode {
    fn from_env() -> Self {
        match std::env::var("FIXTURE_MODE").ok().as_deref() {
            Some("hang") => Self::Hang,
            Some("repeat_cursor") => Self::RepeatCursor,
            Some("list_changed") => Self::ListChanged,
            _ => Self::Normal,
        }
    }
}

struct FixtureServer {
    mode: FixtureMode,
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

impl FixtureServer {
    fn list_page(&self, cursor: Option<&str>) -> ListToolsResult {
        match (self.mode, cursor) {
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
}

impl ServerHandler for FixtureServer {
    fn get_info(&self) -> ServerInfo {
        let mut builder = ServerCapabilities::builder().enable_tools();
        if self.mode == FixtureMode::ListChanged {
            builder = builder.enable_tool_list_changed();
        }
        ServerInfo::new(builder.build())
    }

    fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        let cursor = request.and_then(|params| params.cursor);
        std::future::ready(Ok(self.list_page(cursor.as_deref())))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        let mode = self.mode;
        async move {
            if mode == FixtureMode::Hang {
                context.ct.cancelled().await;
                return Ok(CallToolResult::error(vec![ContentBlock::text("hung")]).into());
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
        let notify = self.mode == FixtureMode::ListChanged;
        async move {
            if notify {
                let _ = context.peer.notify_tool_list_changed().await;
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let server = FixtureServer {
        mode: FixtureMode::from_env(),
    };
    let running = server.serve(rmcp::transport::stdio()).await?;
    running.waiting().await?;
    Ok(())
}
