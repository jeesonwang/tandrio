use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use mcp::{
    read_mcp_resource_tool, McpClient, McpMessageTransport, McpNotificationStream,
    McpResourceService, McpRpcError, McpServerConfig, McpServerRole, McpSource, ResourceToolConfig,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tools::classifier_input::{build_mcp_classifier_input, MAX_NAME_CHARS, MAX_STRING_CHARS};
use tools::{ClassifierProjection, RegistrationAccess, ToolOrigin};

struct StaticListTransport {
    tools: Value,
}

#[async_trait]
impl McpMessageTransport for StaticListTransport {
    async fn request(
        &self,
        method: &str,
        _params: Option<Value>,
        _cancel: CancellationToken,
    ) -> Result<Value, McpRpcError> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "serverInfo": {"name": "mock-server", "version": "1.0"}
            })),
            "tools/list" => Ok(json!({
                "tools": self.tools
            })),
            other => Err(McpRpcError::new(
                -32601,
                format!("unexpected {other}"),
                None,
            )),
        }
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> Result<(), McpRpcError> {
        Ok(())
    }

    fn notification_stream(&self) -> McpNotificationStream {
        Box::pin(futures::stream::pending())
    }
}

#[tokio::test]
async fn mcp_bounded_projection_masks_sensitive_keys_and_sets_truncated_flag() {
    let transport = Arc::new(StaticListTransport {
        tools: json!([
            {
                "name": "post_message",
                "description": "Send message",
                "inputSchema": {"type": "object", "properties": {}},
                "annotations": {
                    "title": "Post Message",
                    "readOnlyHint": false,
                    "destructiveHint": true,
                    "idempotentHint": false,
                    "openWorldHint": true
                }
            }
        ]),
    });

    let client = McpClient::connect_injected(
        McpServerConfig::stdio("slack", "noop"),
        transport,
        CancellationToken::new(),
        "sess-1",
    )
    .await
    .expect("connect injected");

    let regs = client.registrations().expect("registrations");
    assert_eq!(regs.len(), 1);
    let registered = &regs[0];
    assert!(matches!(registered.origin, ToolOrigin::Mcp { .. }));
    assert!(matches!(registered.access, RegistrationAccess::Mcp));

    // 1. Recursive JSON sensitive key masking regardless of value prefix
    let nested_secrets = json!({
        "auth": {
            "password": "plain-string-secret",
            "api_key": "not-sk-prefixed",
            "access_token": "custom-tok"
        },
        "items": [
            {"CLIENT-SECRET": "nested-secret", "Authorization": "custom-header-val", "label": "safe"}
        ],
        "header": "Bearer sk-abc123"
    });
    let proj = registered.tool.classifier_projection(&nested_secrets);
    assert!(!proj.truncated);
    assert_eq!(registered.tool.classifier_input(&nested_secrets), proj.text);
    for secret in [
        "plain-string-secret",
        "not-sk-prefixed",
        "custom-tok",
        "nested-secret",
        "custom-header-val",
        "sk-abc123",
    ] {
        assert!(
            !proj.text.contains(secret),
            "leaked secret {secret}: {}",
            proj.text
        );
    }
    let parsed: Value = serde_json::from_str(&proj.text).expect("valid MCP projection JSON");
    assert_eq!(parsed["server"], "slack");
    assert_eq!(parsed["tool"], "post_message");
    assert_eq!(
        parsed["annotations"],
        json!({
            "readOnlyHint": false,
            "destructiveHint": true,
            "idempotentHint": false,
            "openWorldHint": true
        })
    );
    assert_eq!(parsed["arguments"]["auth"]["password"], "[REDACTED]");
    assert_eq!(parsed["arguments"]["auth"]["api_key"], "[REDACTED]");
    assert_eq!(parsed["arguments"]["auth"]["access_token"], "[REDACTED]");
    assert_eq!(
        parsed["arguments"]["items"][0]["CLIENT-SECRET"],
        "[REDACTED]"
    );
    assert_eq!(
        parsed["arguments"]["items"][0]["Authorization"],
        "[REDACTED]"
    );
    assert_eq!(parsed["arguments"]["items"][0]["label"], "safe");
    assert_eq!(parsed["arguments"]["header"], "Bearer [REDACTED]");
    assert!(parsed.get("arguments_truncated").is_none());
    assert!(parsed.get("name_truncated").is_none());

    // 2. >2,000-char Chinese/emoji string sets arguments_truncated and ClassifierProjection.truncated
    let long_zh = "密钥🔑".repeat(1000); // 3,000 chars
    let long_str_proj = registered
        .tool
        .classifier_projection(&json!({"body": long_zh}));
    assert!(long_str_proj.truncated);
    let long_str_json: Value = serde_json::from_str(&long_str_proj.text).unwrap();
    assert_eq!(long_str_json["arguments_truncated"], true);
    assert!(long_str_json["arguments"]["body"]
        .as_str()
        .unwrap()
        .contains("…[truncated 1000 chars]"));

    // 3. >16,000 total chars across multiple keys
    let mut big_obj = serde_json::Map::new();
    for i in 0..15 {
        big_obj.insert(format!("field_{i}"), json!("z".repeat(1_500)));
    }
    let big_proj = registered
        .tool
        .classifier_projection(&Value::Object(big_obj));
    assert!(big_proj.truncated);
    let big_json: Value = serde_json::from_str(&big_proj.text).unwrap();
    assert_eq!(big_json["arguments_truncated"], true);
    assert!(big_proj.text.contains("[omitted:"));

    // 4. Depth > 8
    let mut deep = json!({"leaf": "value"});
    for _ in 0..10 {
        deep = json!({"nested": deep});
    }
    let deep_proj = registered.tool.classifier_projection(&deep);
    assert!(deep_proj.truncated);
    let deep_json: Value = serde_json::from_str(&deep_proj.text).unwrap();
    assert_eq!(deep_json["arguments_truncated"], true);
    assert!(deep_proj.text.contains("[omitted: nesting too deep]"));

    // 5. > 64 keys in object and > 64 entries in array
    let mut wide_obj = serde_json::Map::new();
    for i in 0..70 {
        wide_obj.insert(format!("k{i:02}"), json!(i));
    }
    let wide_proj = registered
        .tool
        .classifier_projection(&Value::Object(wide_obj));
    assert!(wide_proj.truncated);
    let wide_json: Value = serde_json::from_str(&wide_proj.text).unwrap();
    assert_eq!(wide_json["arguments_truncated"], true);
    assert!(wide_proj.text.contains("[omitted: 6 more keys]"));

    let long_arr: Vec<Value> = (0..70).map(|i| json!(i)).collect();
    let arr_proj = registered
        .tool
        .classifier_projection(&json!({"items": long_arr}));
    assert!(arr_proj.truncated);
    let arr_json: Value = serde_json::from_str(&arr_proj.text).unwrap();
    assert_eq!(arr_json["arguments_truncated"], true);
    assert!(arr_proj.text.contains("[omitted: 6 more entries]"));

    // 6. Oversized and control-char tool/server names
    let nasty_name_proj = build_mcp_classifier_input(
        "srv\r\n\u{0000}\u{2028}",
        &format!("{}\u{0007}\u{2028}", "n".repeat(MAX_NAME_CHARS + 25)),
        None,
        &json!({"ok": true}),
    );
    assert!(nasty_name_proj.truncated);
    let nasty_json: Value = serde_json::from_str(&nasty_name_proj.text).unwrap();
    assert_eq!(nasty_json["name_truncated"], true);
    assert!(nasty_json.get("arguments_truncated").is_none());
    let server_str = nasty_json["server"].as_str().unwrap();
    let tool_str = nasty_json["tool"].as_str().unwrap();
    assert!(!server_str
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')));
    assert!(!tool_str
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')));
    assert!(tool_str.contains("…[truncated "));

    // 7. ReadMcpResourceTool projection
    let access = Arc::new(McpResourceService::new(
        Arc::new(StaticListTransport { tools: json!([]) }),
        McpSource {
            server: "docs".into(),
            session_id: "sess-1".into(),
        },
    ));
    let resource_tool = read_mcp_resource_tool(ResourceToolConfig {
        access,
        role_of: Arc::new(|_| McpServerRole::ModelTools),
        permit: Arc::new(|_, _| true),
    });

    let res_proj = resource_tool.tool.classifier_projection(&json!({
        "server": "docs",
        "uri": "https://user:pass@host/secret?token=abc"
    }));
    assert!(!res_proj.truncated);
    let res_json: Value = serde_json::from_str(&res_proj.text).unwrap();
    assert_eq!(res_json["server"], "docs");
    assert!(!res_proj.text.contains("user:pass"));
    assert!(!res_proj.text.contains("=abc"));

    let res_long = resource_tool.tool.classifier_projection(&json!({
        "server": "docs",
        "uri": format!("https://host/{}", "a".repeat(MAX_STRING_CHARS + 10))
    }));
    assert!(res_long.truncated);
    assert!(res_long.text.contains("…[truncated "));

    let res_invalid = resource_tool
        .tool
        .classifier_projection(&json!({"unexpected": "secret"}));
    assert_eq!(res_invalid, ClassifierProjection::default());
    let _ = BTreeMap::<String, String>::new();
}
