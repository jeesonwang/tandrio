use nanobuild_mcp::{McpServerInfo, McpServerStatus};
use nanobuild_skills::{SkillDiagnostic, SkillInfo};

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

pub fn format_skills_status(skills: &[SkillInfo], diagnostics: &[SkillDiagnostic]) -> Vec<String> {
    let mut lines = Vec::new();
    if skills.is_empty() {
        lines.push("no skills found".into());
    } else {
        for skill in skills {
            let mut eligibility = Vec::new();
            if skill.enabled && skill.user_invocable {
                eligibility.push("user");
            }
            if skill.enabled && !skill.disable_model_invocation {
                eligibility.push("model");
            }
            let eligibility = if eligibility.is_empty() {
                "none".to_string()
            } else {
                eligibility.join("/")
            };
            let enabled = if skill.enabled { "enabled" } else { "disabled" };
            lines.push(format!(
                "{}  {}  {}  {enabled}  {eligibility}",
                skill.name, skill.description, skill.source
            ));
        }
    }
    for diagnostic in diagnostics {
        lines.push(format!(
            "{}  {:?}  {}",
            diagnostic.path.display(),
            diagnostic.kind,
            diagnostic.message
        ));
    }
    lines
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

    #[test]
    fn disabled_server_is_listed() {
        let lines = format_mcp_status(&[McpServerInfo {
            name: "docs".into(),
            status: McpServerStatus::Disabled,
            tool_count: 0,
            last_error: None,
        }]);
        assert_eq!(lines, vec!["docs  disabled  0 tools".to_string()]);
    }

    #[test]
    fn empty_skills_explains_none_found() {
        assert_eq!(
            format_skills_status(&[], &[]),
            vec!["no skills found".to_string()]
        );
    }
}
