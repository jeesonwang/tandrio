use crate::config::McpError;

const MAX_QUALIFIED_NAME_LEN: usize = 64;

pub fn is_name_segment(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn qualified_name(server: &str, tool: &str) -> Result<String, McpError> {
    if server.contains("__") || tool.contains("__") {
        return Err(McpError::InvalidCatalog(format!(
            "ambiguous MCP name '{server}' / '{tool}'"
        )));
    }
    if !is_name_segment(server) || !is_name_segment(tool) {
        return Err(McpError::InvalidCatalog(format!(
            "invalid MCP name '{server}' / '{tool}'"
        )));
    }
    let name = format!("{server}__{tool}");
    if name.len() > MAX_QUALIFIED_NAME_LEN {
        return Err(McpError::InvalidCatalog(format!(
            "MCP qualified name exceeds {MAX_QUALIFIED_NAME_LEN} characters: {name}"
        )));
    }
    Ok(name)
}
