//! MCP attachments registered on the connection. Tool interaction stays in task 23.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::resources::{OwnedResource, ResourceCleanupError};

/// Cancels one registered attachment. The SDK responder is not stored here.
pub struct CancelResource {
    cancel: CancellationToken,
    done: AtomicBool,
    armed: Arc<AtomicBool>,
}

/// Wins against cleanup. `disarm` returns false when cleanup already fired.
pub(crate) struct CancelGate {
    armed: Arc<AtomicBool>,
}

impl CancelGate {
    pub(crate) fn disarm(&self) -> bool {
        self.armed.swap(false, Ordering::SeqCst)
    }
}

impl CancelResource {
    pub fn new(cancel: CancellationToken) -> Self {
        Self::gated(cancel).0
    }

    pub(crate) fn gated(cancel: CancellationToken) -> (Self, CancelGate) {
        let armed = Arc::new(AtomicBool::new(true));
        (
            Self {
                cancel,
                done: AtomicBool::new(false),
                armed: Arc::clone(&armed),
            },
            CancelGate { armed },
        )
    }
}

#[async_trait]
impl OwnedResource for CancelResource {
    async fn cleanup(&mut self) -> Result<(), ResourceCleanupError> {
        if self.done.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if self.armed.swap(false, Ordering::SeqCst) {
            self.cancel.cancel();
        }
        Ok(())
    }
}

/// Validate every declaration before opening any transport. Outer metadata never
/// supplies roles, credentials, or authority for the inner MCP messages.
pub(crate) fn attach_servers(
    inner: &crate::gateway::GatewayInner,
    start: &mut crate::SessionStart,
    bindings: &mut crate::SessionBindings,
    servers: Vec<serde_json::Value>,
    flavor: crate::ProtocolFlavor,
) -> crate::AcpResult<()> {
    use mcp::{McpProtocolGeneration, McpRuntimeBinding, McpServerConfig, McpServerRole};
    use serde_json::Value;
    use std::collections::HashSet;
    // These are Agent capabilities (not fields in ClientCapabilities).
    let capabilities = agent_mcp_capabilities(flavor);
    let acp_enabled = match flavor {
        crate::ProtocolFlavor::V1 => capabilities.get("acp").and_then(Value::as_bool) == Some(true),
        crate::ProtocolFlavor::V2 => capabilities.get("acp").is_some_and(Value::is_object),
    };
    let generation = match flavor {
        crate::ProtocolFlavor::V1 => McpProtocolGeneration::V1,
        crate::ProtocolFlavor::V2 => McpProtocolGeneration::V2,
    };
    let mut names: HashSet<_> = start.mcp_servers.keys().cloned().collect();
    let mut ids = HashSet::new();
    let mut prepared = Vec::new();
    for server in servers {
        let name = server
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| crate::ProtocolError::invalid_params("MCP name is required"))?;
        if !names.insert(name.to_owned()) {
            return Err(crate::ProtocolError::invalid_params(
                "duplicate MCP server name",
            ));
        }
        let kind = server
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("stdio");
        let mut config = match kind {
            "acp" => {
                if !acp_enabled {
                    return Err(crate::ProtocolError::invalid_params(
                        "MCP over ACP was not negotiated",
                    ));
                }
                let id = server
                    .get("serverId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        crate::ProtocolError::invalid_params("MCP serverId is required")
                    })?;
                if !ids.insert(id.to_owned()) {
                    return Err(crate::ProtocolError::invalid_params(
                        "duplicate MCP serverId",
                    ));
                }
                let mut config: McpServerConfig =
                    serde_json::from_value(serde_json::json!({})).expect("default MCP config");
                config.name = name.to_owned();
                config
            }
            "stdio" => {
                if !crate::gateway::shares_local_filesystem(&inner.workspace.namespace) {
                    return Err(crate::ProtocolError::invalid_params(
                        "stdio MCP servers are not permitted for remote workspaces",
                    ));
                }
                let command = server
                    .get("command")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        crate::ProtocolError::invalid_params("MCP command is required")
                    })?;
                if !std::path::Path::new(command).is_absolute() {
                    return Err(crate::ProtocolError::invalid_params(
                        "MCP command must be absolute",
                    ));
                }
                let mut config = McpServerConfig::stdio(name, command);
                config.args = serde_json::from_value(
                    server
                        .get("args")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!([])),
                )
                .map_err(|_| crate::ProtocolError::invalid_params("invalid MCP arguments"))?;
                for env in server
                    .get("env")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let key = env.get("name").and_then(Value::as_str).ok_or_else(|| {
                        crate::ProtocolError::invalid_params("invalid MCP env name")
                    })?;
                    let value = env.get("value").and_then(Value::as_str).ok_or_else(|| {
                        crate::ProtocolError::invalid_params("invalid MCP env value")
                    })?;
                    if config
                        .env
                        .insert(key.to_owned(), value.to_owned())
                        .is_some()
                    {
                        return Err(crate::ProtocolError::invalid_params(
                            "duplicate MCP environment variable",
                        ));
                    }
                }
                config
            }
            "http" | "sse" => {
                let url = server
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| crate::ProtocolError::invalid_params("MCP url is required"))?;
                let mut config = if kind == "sse" {
                    McpServerConfig::sse(name, url)
                } else {
                    McpServerConfig::http(name, url)
                };
                for header in server
                    .get("headers")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let key = header.get("name").and_then(Value::as_str).ok_or_else(|| {
                        crate::ProtocolError::invalid_params("invalid MCP header name")
                    })?;
                    let value = header.get("value").and_then(Value::as_str).ok_or_else(|| {
                        crate::ProtocolError::invalid_params("invalid MCP header value")
                    })?;
                    if config
                        .headers
                        .insert(key.to_owned(), value.to_owned())
                        .is_some()
                    {
                        return Err(crate::ProtocolError::invalid_params("duplicate MCP header"));
                    }
                }
                config
            }
            _ => {
                return Err(crate::ProtocolError::invalid_params(
                    "unsupported MCP transport",
                ))
            }
        };
        config.cwd = Some(start.workspace.roots()[0].clone());
        config = config.for_generation(generation).map_err(|_| {
            crate::ProtocolError::invalid_params("MCP transport is not valid for this protocol")
        })?;
        let validation = if kind == "acp" {
            config.validate_injected()
        } else {
            config.validate()
        };
        validation.map_err(|_| {
            crate::ProtocolError::invalid_params("invalid MCP server configuration")
        })?;
        if kind == "http" || kind == "sse" {
            mcp::resolve_http_config(&config, |_| None).map_err(|_| {
                crate::ProtocolError::invalid_params("invalid MCP HTTP configuration")
            })?;
        }
        prepared.push((
            config,
            if kind == "acp" {
                Some(
                    serde_json::from_value::<agent_client_protocol::schema::v1::McpServerAcp>(
                        server,
                    )
                    .map_err(|_| {
                        crate::ProtocolError::invalid_params("invalid ACP MCP declaration")
                    })?,
                )
            } else {
                None
            },
        ));
    }
    let owner = crate::ResourceOwner::new(
        inner.connection_id,
        format!("pending-mcp-{}", crate::RpcToken::fresh().raw()),
    );
    for (config, acp) in prepared {
        if let Some(acp) = acp {
            let lease = inner.mcp_registry.bind(owner.clone(), acp)?;
            bindings.mcp_bindings.push(McpRuntimeBinding {
                config,
                role: McpServerRole::ModelTools,
                transport: Some(lease.transport()),
            });
            bindings.mcp_tunnel_leases.push(lease);
        } else {
            start.mcp_servers.insert(config.name.clone(), config);
        }
    }
    Ok(())
}

/// Shared with initialize, so accepting a declaration and advertising it cannot drift.
pub(crate) fn agent_mcp_capabilities(flavor: crate::ProtocolFlavor) -> serde_json::Value {
    match flavor {
        crate::ProtocolFlavor::V1 => serde_json::json!({"http":true,"sse":true,"acp":true}),
        crate::ProtocolFlavor::V2 => serde_json::json!({"stdio":{},"http":{},"acp":{}}),
    }
}
