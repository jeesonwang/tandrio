use std::collections::BTreeMap;
use std::path::PathBuf;

use agent::{AgentDefinition, AgentRole, PermissionMode, PromptMode};
use async_trait::async_trait;
use mcp::McpServerConfig;
use protocol::{ApiBackend, AuthScheme, ConversationItem, ThinkingLevel};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use skills::{DiscoveryRoots, SkillsConfig};
use tools::{
    BashEnforcement, ForkTurns, PermissionPolicy, PermissionRule, SessionPolicy, ToolScope,
    WaitBounds,
};

use crate::session::RouteSnapshot;

pub const DEFAULT_MAX_RESIDENT_SUBAGENTS: usize = 4;

pub fn default_child_role() -> AgentRole {
    AgentRole {
        name: "default".to_string(),
        description: "Full-capability general coding agent.".to_string(),
        can_delegate: true,
        can_background_bash: true,
        ..Default::default()
    }
}

/// Lowercase hex SHA-256 of the exact unexpanded definition bytes.
pub fn definition_fingerprint(unexpanded_definition: &str) -> String {
    let digest = Sha256::digest(unexpanded_definition.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSourceRef {
    File { path: PathBuf },
    Builtin { name: String, version: String },
    Ephemeral,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigRef {
    pub source: ConfigSourceRef,
    pub selector: String,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialRef {
    Env {
        name: String,
    },
    ConfigEntry {
        source: ConfigSourceRef,
        selector: String,
        revision: String,
    },
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadConfigError {
    SourceMissing,
    ConfigChanged,
    CredentialMissing,
    EphemeralConfig,
    MissingForkSurface,
}

impl ReloadConfigError {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SourceMissing => "source_missing",
            Self::ConfigChanged => "config_changed",
            Self::CredentialMissing => "credential_missing",
            Self::EphemeralConfig => "ephemeral_config",
            Self::MissingForkSurface => "missing_fork_surface",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForkRequestSurface {
    pub effective_system_prompt: String,
    pub tool_specs: Vec<protocol::ToolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_environment_context: Option<String>,
    pub effective_route: PersistedRouteSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_thinking_level: Option<ThinkingLevel>,
}

impl std::fmt::Display for ReloadConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAgentDefinition {
    pub name: String,
    pub description: String,
    pub prompt_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_system_prompt: Option<String>,
    pub permission_mode: String,
    pub tools: Vec<String>,
    pub agents_md: bool,
    pub model: Option<String>,
}

impl PersistedAgentDefinition {
    pub fn to_definition(&self) -> Result<AgentDefinition, String> {
        Ok(AgentDefinition {
            name: self.name.clone(),
            description: self.description.clone(),
            prompt_mode: parse_prompt_mode(&self.prompt_mode)?,
            custom_system_prompt: self.custom_system_prompt.clone(),
            interaction_mode: agent::InteractionMode::Interactive,
            permission_mode: parse_permission_mode(&self.permission_mode)?,
            tools: self.tools.clone(),
            agents_md: self.agents_md,
            model: self.model.clone(),
        })
    }

    pub fn from_definition(definition: &AgentDefinition) -> Self {
        Self {
            name: definition.name.clone(),
            description: definition.description.clone(),
            prompt_mode: prompt_mode_name(definition.prompt_mode).to_string(),
            custom_system_prompt: definition.custom_system_prompt.clone(),
            permission_mode: permission_mode_name(definition.permission_mode).to_string(),
            tools: definition.tools.clone(),
            agents_md: definition.agents_md,
            model: definition.model.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSessionPolicy {
    pub writable_roots: Vec<PathBuf>,
    pub enforce_workspace_boundary: bool,
    pub bash_enforcement: String,
    pub sandbox_available: bool,
    /// Permission rules the child was created with. No secrets; patterns only.
    #[serde(default)]
    pub rules: Vec<PermissionRule>,
    /// Layered permission rules when policy was tightened across layers (meet boundary).
    #[serde(default)]
    pub rule_layers: Vec<Vec<PermissionRule>>,
}

impl PersistedSessionPolicy {
    pub fn from_policy(policy: &SessionPolicy) -> Self {
        let layers = policy.policy.source_rule_layers();
        Self {
            writable_roots: policy.writable_roots.clone(),
            enforce_workspace_boundary: policy.enforce_workspace_boundary,
            bash_enforcement: bash_enforcement_name(policy.bash_enforcement).to_string(),
            sandbox_available: policy.sandbox_available,
            rules: policy.policy.source_rules(),
            rule_layers: if layers.len() > 1 { layers } else { Vec::new() },
        }
    }

    pub fn to_policy(&self) -> Result<SessionPolicy, String> {
        let policy = if self.rule_layers.is_empty() {
            PermissionPolicy::compile(&self.rules)
        } else {
            PermissionPolicy::compile_layers(&self.rule_layers)
        }
        .map_err(|err| err.to_string())?;
        Ok(SessionPolicy {
            policy,
            writable_roots: self.writable_roots.clone(),
            enforce_workspace_boundary: self.enforce_workspace_boundary,
            bash_enforcement: parse_bash_enforcement(&self.bash_enforcement)?,
            sandbox_available: self.sandbox_available,
        })
    }
}

/// Non-secret route settings. The fingerprint lives on [`ConfigRef::revision`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedRouteSettings {
    pub provider_id: String,
    pub model_id: String,
    pub api_backend: ApiBackend,
    pub auth_scheme: AuthScheme,
    pub base_url: String,
    pub context_window: u64,
    pub max_completion_tokens: u32,
    pub context_window_overridden: bool,
    pub max_completion_tokens_overridden: bool,
    #[serde(default)]
    pub parallel_tool_calls: Option<bool>,
    pub accepts_images: bool,
    pub reasoning: bool,
    pub thinking_level: Option<ThinkingLevel>,
    pub thinking_map: BTreeMap<ThinkingLevel, String>,
    pub model_discovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_overrides: Option<protocol::PromptCacheOverrides>,
    pub include_stream_options: bool,
}

impl PersistedRouteSettings {
    pub fn from_route(route: &RouteSnapshot, thinking_level: Option<ThinkingLevel>) -> Self {
        let endpoint = &route.endpoint;
        Self {
            provider_id: route.route_name.clone(),
            model_id: route.model_id.clone(),
            api_backend: endpoint.api_backend,
            auth_scheme: endpoint.auth_scheme,
            base_url: sanitize_base_url(&endpoint.base_url),
            context_window: endpoint.context_window,
            max_completion_tokens: endpoint.max_completion_tokens,
            context_window_overridden: endpoint.context_window_overridden,
            max_completion_tokens_overridden: endpoint.max_completion_tokens_overridden,
            parallel_tool_calls: route.parallel_tool_calls,
            accepts_images: endpoint.accepts_images,
            reasoning: route.reasoning,
            thinking_level,
            thinking_map: route.thinking_map.clone(),
            model_discovery: endpoint.model_discovery,
            prompt_cache_overrides: endpoint.persistable_prompt_cache_overrides(),
            include_stream_options: endpoint.include_stream_options,
        }
    }
}

/// Disk shape for a child. Version 1. Secrets stay out of this value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedChildConfig {
    pub version: u32,
    pub cwd: PathBuf,
    pub definition: PersistedAgentDefinition,
    pub policy: PersistedSessionPolicy,
    pub skills: SkillsConfig,
    pub discovery_roots: DiscoveryRoots,
    pub auto_compact_threshold_percent: u8,
    pub max_turns: u32,
    pub route: PersistedRouteSettings,
    pub provider: ConfigRef,
    pub mcp: BTreeMap<String, ConfigRef>,
    pub credential_refs: Vec<CredentialRef>,
    pub role_name: String,
    pub role_instructions: String,
    pub effective_tool_scope: ToolScope,
    #[serde(default)]
    pub tools_config: tools::ToolsConfig,
    pub can_delegate: bool,
    pub can_background_bash: bool,
    pub fork_turns: ForkTurns,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<agent::RoleOutputSchema>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_surface_path: Option<PathBuf>,
    pub wait_bounds: WaitBounds,
    pub max_resident_subagents: usize,
}

impl PersistedChildConfig {
    pub fn to_role(&self) -> AgentRole {
        let disallowed_tools = match &self.effective_tool_scope {
            ToolScope::Exclude(set) => set.clone(),
            _ => std::collections::BTreeSet::new(),
        };
        AgentRole {
            name: self.role_name.clone(),
            description: String::new(),
            instructions: self.role_instructions.clone(),
            allowed_tools: match &self.effective_tool_scope {
                ToolScope::All | ToolScope::Exclude(_) => None,
                ToolScope::AllowSet(set) => Some(set.iter().cloned().collect()),
            },
            disallowed_tools,
            default_model: Some(self.route.model_id.clone()),
            default_reasoning_effort: self.route.thinking_level,
            fork_turns: Some(self.fork_turns),
            output: self.output.clone(),
            can_delegate: self.can_delegate,
            can_background_bash: self.can_background_bash,
            max_turns: Some(self.max_turns),
            prompt_mode: parse_prompt_mode(&self.definition.prompt_mode).ok(),
        }
    }
}

/// In-memory child configuration. Expanded secrets stay here and are not serialized.
/// `initial_items` is runtime-only and must never be serialized into `PersistedChildConfig`.
#[derive(Clone, Debug)]
pub struct ChildSessionConfig {
    pub cwd: PathBuf,
    pub definition: AgentDefinition,
    pub route: RouteSnapshot,
    pub routes: Vec<RouteSnapshot>,
    pub thinking_level: Option<ThinkingLevel>,
    pub policy: SessionPolicy,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub skills: SkillsConfig,
    pub discovery_roots: DiscoveryRoots,
    pub auto_compact_threshold_percent: u8,
    pub max_turns: u32,
    pub role: AgentRole,
    pub effective_tool_scope: ToolScope,
    pub can_background_bash: bool,
    pub initial_items: Option<Vec<ConversationItem>>,
    pub fork_surface: Option<ForkRequestSurface>,
    pub reload_spec: PersistedChildConfig,
}

/// Provenance for one provider route. Secrets stay out of this value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderOrigin {
    pub config_ref: ConfigRef,
    pub credential_refs: Vec<CredentialRef>,
}

/// Provider and MCP origins captured when a root session is configured.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubagentOrigins {
    pub providers: BTreeMap<String, ProviderOrigin>,
    pub mcp: BTreeMap<String, ConfigRef>,
}

#[async_trait]
pub trait ChildConfigResolver: Send + Sync {
    async fn resolve(
        &self,
        saved: &PersistedChildConfig,
    ) -> Result<ChildSessionConfig, ReloadConfigError>;

    /// Validate current runtime dependencies of a cached creation config without
    /// replacing its provider configuration from disk.
    fn preflight_runtime(&self, _config: &ChildSessionConfig) -> Result<(), ReloadConfigError> {
        Ok(())
    }

    /// Synchronize updated catalog routes after runtime reloads such as `/model`.
    fn sync_catalog_routes(&self, _routes: &[crate::session::RouteSnapshot]) {}

    fn sync_catalog_with_prompt_cache(
        &self,
        routes: &[crate::session::RouteSnapshot],
        _global: bool,
    ) {
        self.sync_catalog_routes(routes);
    }

    /// Synchronize updated catalog provider origins after runtime catalog refreshes.
    fn sync_catalog_provider_origins(&self, _providers: &BTreeMap<String, ProviderOrigin>) {}

    /// Read the current live catalog provider origins if available.
    fn live_catalog_provider_origins(&self) -> Option<BTreeMap<String, ProviderOrigin>> {
        None
    }
}

pub(crate) fn sanitize_base_url(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, url),
    };
    let rest = rest.split('?').next().unwrap_or(rest);
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, suffix) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash..]),
        None => (rest, ""),
    };
    let authority = match authority.rfind('@') {
        Some(index) => &authority[index + 1..],
        None => authority,
    };
    match scheme {
        Some(scheme) => format!("{scheme}://{authority}{suffix}"),
        None => format!("{authority}{suffix}"),
    }
}

fn parse_prompt_mode(name: &str) -> Result<PromptMode, String> {
    match name {
        "extend" => Ok(PromptMode::Extend),
        "full" => Ok(PromptMode::Full),
        other => Err(format!("unknown prompt mode: {other}")),
    }
}

fn parse_permission_mode(name: &str) -> Result<PermissionMode, String> {
    match name {
        "default" => Ok(PermissionMode::Default),
        "accept_edits" => Ok(PermissionMode::AcceptEdits),
        "auto" => Ok(PermissionMode::Auto),
        "bypass_permissions" => Ok(PermissionMode::BypassPermissions),
        other => Err(format!("unknown permission mode: {other}")),
    }
}

fn prompt_mode_name(mode: PromptMode) -> &'static str {
    match mode {
        PromptMode::Extend => "extend",
        PromptMode::Full => "full",
    }
}

fn permission_mode_name(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Default => "default",
        PermissionMode::AcceptEdits => "accept_edits",
        PermissionMode::Auto => "auto",
        PermissionMode::BypassPermissions => "bypass_permissions",
    }
}

fn bash_enforcement_name(enforcement: BashEnforcement) -> &'static str {
    match enforcement {
        BashEnforcement::Unrestricted => "unrestricted",
        BashEnforcement::RequireSandbox => "require_sandbox",
    }
}

fn parse_bash_enforcement(name: &str) -> Result<BashEnforcement, String> {
    match name {
        "unrestricted" => Ok(BashEnforcement::Unrestricted),
        "require_sandbox" => Ok(BashEnforcement::RequireSandbox),
        other => Err(format!("unknown bash enforcement: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tools::{RuleAction, RuleTool, ToolAccess};

    #[test]
    fn persisted_session_policy_preserves_layered_tighten_meet() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();

        let saved = SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Allow,
                tool: RuleTool::Edit,
                pattern: Some("src/**".into()),
            }])
            .unwrap(),
            writable_roots: vec![cwd.to_path_buf()],
            enforce_workspace_boundary: true,
            bash_enforcement: BashEnforcement::Unrestricted,
            sandbox_available: true,
        };
        let live = SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Allow,
                tool: RuleTool::Edit,
                pattern: Some("src/safe/**".into()),
            }])
            .unwrap(),
            writable_roots: vec![cwd.to_path_buf()],
            enforce_workspace_boundary: true,
            bash_enforcement: BashEnforcement::Unrestricted,
            sandbox_available: true,
        };

        let tightened = saved.tighten_with(&live);
        let persisted = PersistedSessionPolicy::from_policy(&tightened);
        let json = serde_json::to_string(&persisted).unwrap();
        let reloaded_persisted: PersistedSessionPolicy = serde_json::from_str(&json).unwrap();
        let reloaded = reloaded_persisted.to_policy().unwrap();

        assert!(matches!(
            reloaded
                .policy
                .evaluate(&ToolAccess::Edit(cwd.join("src/safe/ok.rs")), cwd),
            Some(tools::PolicyVerdict::Allow)
        ));
        assert!(
            reloaded
                .policy
                .evaluate(&ToolAccess::Edit(cwd.join("src/other.rs")), cwd)
                .is_none(),
            "reloaded layered policy must preserve strict meet revocation on src/other.rs"
        );
    }

    #[test]
    fn permission_mode_roundtrip_includes_auto() {
        for (name, expected) in [
            ("default", PermissionMode::Default),
            ("accept_edits", PermissionMode::AcceptEdits),
            ("auto", PermissionMode::Auto),
            ("bypass_permissions", PermissionMode::BypassPermissions),
        ] {
            let parsed = parse_permission_mode(name).unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(permission_mode_name(parsed), name);
        }
    }

    #[test]
    fn sanitize_base_url_strips_authority_credentials_only() {
        assert_eq!(
            sanitize_base_url("https://user:secret@api.example.com:8443/v1/@org/models?key=1#top"),
            "https://api.example.com:8443/v1/@org/models"
        );
        assert_eq!(
            sanitize_base_url("https://api.example.com/users/@alice"),
            "https://api.example.com/users/@alice"
        );
    }
}
