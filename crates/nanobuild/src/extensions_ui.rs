use nanobuild_mcp::{McpServerInfo, McpServerStatus};

pub fn format_mcp_status(servers: &[McpServerInfo]) -> Vec<String> {
    if servers.is_empty() {
        return vec!["no MCP servers configured".into()];
    }
    servers
        .iter()
        .map(|server| {
            let mut line = format!(
                "{}  {}  {} tools",
                server.name,
                status_label(server.status),
                server.tool_count
            );
            if let Some(error) = &server.last_error {
                line.push_str("  ");
                line.push_str(error);
            }
            line
        })
        .collect()
}

fn status_label(status: McpServerStatus) -> &'static str {
    match status {
        McpServerStatus::Disabled => "disabled",
        McpServerStatus::Connecting => "connecting",
        McpServerStatus::Ready => "ready",
        McpServerStatus::Failed => "failed",
        McpServerStatus::AuthRequired => "auth required",
        McpServerStatus::Stopped => "stopped",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_status_explains_no_servers() {
        assert_eq!(
            format_mcp_status(&[]),
            vec!["no MCP servers configured".to_string()]
        );
    }

    #[test]
    fn ready_server_lists_tool_count_without_error() {
        let lines = format_mcp_status(&[McpServerInfo {
            name: "docs".into(),
            status: McpServerStatus::Ready,
            tool_count: 2,
            last_error: None,
        }]);
        assert_eq!(lines, vec!["docs  ready  2 tools".to_string()]);
    }

    #[test]
    fn failed_server_appends_redacted_error() {
        let lines = format_mcp_status(&[McpServerInfo {
            name: "broken".into(),
            status: McpServerStatus::Failed,
            tool_count: 0,
            last_error: Some("must set command or url".into()),
        }]);
        assert_eq!(
            lines,
            vec!["broken  failed  0 tools  must set command or url".to_string()]
        );
    }
}
