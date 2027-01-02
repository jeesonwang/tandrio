use std::collections::BTreeMap;
use std::path::PathBuf;

use agent::{AgentRole, InteractionMode, PromptMode, PromptProfile, SystemPromptBase};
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

use crate::session::{PermissionMode, RouteSnapshot};

pub const DEFAULT_MAX_RESIDENT_SUBAGENTS: usize = 6;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origins: Option<ForkOrigins>,
    pub effective_system_prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_spans: Vec<agent::PromptSpan>,
    pub tool_specs: Vec<protocol::ToolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_environment_context: Option<String>,
    pub effective_route: PersistedRouteSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_thinking_level: Option<ThinkingLevel>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OriginClass {
    Builtin,
    Mcp,
    SkillLoader,
    Unknown,
}

impl From<tools::ToolOrigin> for OriginClass {
    fn from(origin: tools::ToolOrigin) -> Self {
        match origin {
            tools::ToolOrigin::Builtin => Self::Builtin,
            tools::ToolOrigin::Mcp { .. } => Self::Mcp,
            tools::ToolOrigin::SkillLoader => Self::SkillLoader,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DeclarationOrigin {
    position: usize,
    name: String,
    origin: OriginClass,
    deferred: bool,
    allows_block_until: bool,
    digest: String,
}

fn declaration_digest(spec: &protocol::ToolSpec) -> String {
    let mut value = serde_json::to_value(spec).expect("serializable tool declaration");
    value.sort_all_objects();
    definition_fingerprint(&value.to_string())
}

/// Only immutable declaration evidence. Never persist a registration or MCP credentials.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkOrigins {
    version: u8,
    session_id: String,
    boundary_row: usize,
    boundary_digest: String,
    entries: Vec<DeclarationOrigin>,
    checksum: String,
}

impl ForkOrigins {
    pub(crate) fn legacy(&self) -> bool {
        self.version == 0
    }

    fn checksum(&self) -> String {
        definition_fingerprint(
            &serde_json::to_string(&(
                self.version,
                &self.session_id,
                self.boundary_row,
                &self.boundary_digest,
                &self.entries,
            ))
            .expect("serializable fork origins"),
        )
    }

    pub(crate) fn bind(&mut self, id: &str, row: usize, boundary: &str) {
        self.session_id = id.into();
        self.boundary_row = row;
        self.boundary_digest = definition_fingerprint(boundary);
        self.checksum = self.checksum();
    }

    pub(crate) fn matches_boundary(&self, id: &str, row: usize, content: &str) -> bool {
        self.session_id == id
            && self.boundary_row == row
            && self.boundary_digest == definition_fingerprint(content)
    }

    fn direct(&self, name: &str) -> Option<OriginClass> {
        self.entries
            .iter()
            .find(|e| !e.deferred && e.name == name)
            .map(|e| e.origin)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BashOrigin {
    VerifiedBuiltin,
    External,
    Unknown,
}

fn classify_inherited_bash(
    spec: &protocol::ToolSpec,
    origin: Option<OriginClass>,
    allowed: bool,
) -> BashOrigin {
    if matches!(origin, Some(OriginClass::Mcp | OriginClass::SkillLoader))
        || tools::is_valid_mcp_qualified_tool_name(&spec.name)
    {
        return BashOrigin::External;
    }
    if allowed
        && spec.name == "bash"
        && matches!(origin, None | Some(OriginClass::Builtin))
        && legacy_origin(spec) == OriginClass::Builtin
    {
        return BashOrigin::VerifiedBuiltin;
    }
    BashOrigin::Unknown
}

// Canonical full declarations from the 2e2d3051 sidecar fixture. An old
// catalog needs both bridge declarations plus its persisted loading policy.
fn legacy_digest(name: &str) -> Option<&'static str> {
    Some(match name {
        "bash" => "6a0406797807aabb58c230df1d45e61159a1b8fd24cce2e606206b8a42849b97",
        "get_task_output" => "afd895fa77c666908c8e522851352b102cf7eae1d19edc43180d183f66319d3a",
        "kill_task" => "88430b6e4ef82f2b94e935a419b1f9fcb4728c8ac9a7001d9ab72bf1c6acbd38",
        "interrupt_agent" => "2bb5725530c31de05ad3cb27326403967f22561442b6377c528d706830aa79a8",
        "tool_call" => "e918ef5b8de4edb822360c57c04fe67ade3785c1b3720498845f9aceb073b21f",
        "tool_search" => "c9b0b1c817b47f86fbe95e9d922c879115575a7a0fdc410ff864579d75cf90e4",
        _ => return None,
    })
}

// Only complete historical host declarations may be upgraded. A property
// name alone is not evidence that an inherited tool was a builtin.
fn prior_task_declaration(name: &str, digest: &str) -> bool {
    match name {
        "interrupt_agent" => {
            // The frozen 2e2d3051 and c390d0a7 declarations both predate the direct-parent rule.
            Some(digest) == legacy_digest(name)
                || digest == "c08b86149aded778e4353982f78a93eae94ed9ea20e799da6df6f6a5514bd3ff"
        }
        "get_task_output" => {
            Some(digest) == legacy_digest(name)
                || matches!(
                    digest,
                    "02f09b816b5cf98e70fd1351715787e798b71d9086a7a5419d8cb1b57518f263"
                        | "e96d36685d5281b9f9bff2d8be2488067a937f76d458f57ebf499e802592d5de"
                        | "a3aae748570facdf818a3b13094faef4487687321ee4e701414a0814e1253161"
                        | "a5a4944a9a3db67b0735b17088b53f772ba5295e7584a639c3cd75016ba3fcd0"
                        | "f4dcc4719520c31052b0f573bfc49e04c5c9588aa972e2689b160c63d1b89575"
                )
        }
        "kill_task" => {
            Some(digest) == legacy_digest(name)
                || matches!(
                    digest,
                    "2693a511e8622b0248d7bfa93c5d8cb2d4435c8cb48c5011a923edc5c5c2b6cf"
                        | "7e5944c02cd24b9ee7309bac6e1ca21f7dba417730f3ac0ce30104ad7130160f"
                        | "a823d93c838df58ec17a48ce83b3c06d93972a1a50246f78af9c4a2be15f8408"
                        | "1830999e2ea58439709787f5f882089571e1749059245cabf26df1e5a8600029"
                )
        }
        _ => false,
    }
}

fn current_task_declaration(name: &str, digest: &str) -> bool {
    match name {
        "interrupt_agent" => {
            digest == "21c76d235882befdad854ac1f89437fba98d0f8a1ad96de4e9c23f1913e95011"
        }
        "get_task_output" => {
            digest == "e0be837c16391749a2e35168da4379ad4b67b9c0af9fed51ea1a48f6995934d0"
        }
        "kill_task" => digest == "3a260b0ad8838f7f4ef7c809d98b872e7656e8d9f4dd7baa6e42f8efa68c0f88",
        _ => false,
    }
}

fn legacy_origin(spec: &protocol::ToolSpec) -> OriginClass {
    if tools::is_valid_mcp_qualified_tool_name(&spec.name) {
        return OriginClass::Mcp;
    }
    let verified = if spec.name == "bash" {
        tools::matches_legacy_bash(spec)
            || tools::ToolSnapshot::current_bash_declaration(&declaration_digest(spec))
    } else {
        let digest = declaration_digest(spec);
        prior_task_declaration(&spec.name, &digest)
            || current_task_declaration(&spec.name, &digest)
            || legacy_digest(&spec.name) == Some(digest.as_str())
    };
    if verified {
        OriginClass::Builtin
    } else {
        OriginClass::Unknown
    }
}

// Both direct and deferred declarations must authenticate the actual child backend.
fn matches_prior_bash_digest(spec: &protocol::ToolSpec, expected: &str) -> bool {
    tools::ToolSnapshot::compatible_bash_declarations(expected, &declaration_digest(spec))
}

impl ForkRequestSurface {
    fn has_bridge(&self) -> bool {
        ["tool_search", "tool_call"].iter().all(|name| {
            self.tool_specs
                .iter()
                .find(|s| s.name == *name)
                .is_some_and(|spec| {
                    self.origins.as_ref().map_or_else(
                        || legacy_origin(spec) == OriginClass::Builtin,
                        |o| o.direct(name) == Some(OriginClass::Builtin),
                    )
                })
        })
    }

    pub(crate) fn permits_background(
        &self,
        config: &tools::ToolsConfig,
        scope: &tools::ToolScope,
    ) -> bool {
        let bridge = self.has_bridge() && scope.allows("tool_search") && scope.allows("tool_call");
        ["bash", "get_task_output", "kill_task"]
            .into_iter()
            .all(|name| {
                if let Some(spec) = self.tool_specs.iter().find(|s| s.name == name) {
                    let origin = self.origins.as_ref().and_then(|o| o.direct(name));
                    if name == "bash" {
                        return classify_inherited_bash(spec, origin, scope.allows(name))
                            == BashOrigin::VerifiedBuiltin
                            && spec.parameters["properties"]
                                .get("block_until_ms")
                                .is_some();
                    }
                    let digest = declaration_digest(spec);
                    return origin.unwrap_or_else(|| legacy_origin(spec)) == OriginClass::Builtin
                        && (current_task_declaration(name, &digest)
                            || prior_task_declaration(name, &digest));
                }
                bridge
                    && self.origins.as_ref().map_or_else(
                        || config.may_defer_tool_name(name),
                        |o| {
                            o.entries.iter().any(|e| {
                                e.name == name
                                    && e.deferred
                                    && e.origin == OriginClass::Builtin
                                    && (name != "bash" || e.allows_block_until)
                            })
                        },
                    )
            })
    }

    /// Resolve the complete declaration before exposing background arguments.
    /// Verify the actual child backend before enabling background execution.
    /// Direct declarations are migrated separately. Only deferred tools need pinning.
    pub(crate) fn verified_deferred_tasks(
        &self,
        child_tools: &tools::ToolSnapshot,
    ) -> Option<Vec<protocol::ToolSpec>> {
        let mut verified = Vec::new();
        for name in ["bash", "get_task_output", "kill_task"] {
            let direct = self.tool_specs.iter().find(|spec| spec.name == name);
            let expected = match (&self.origins, direct) {
                (Some(table), Some(_)) if table.direct(name) != Some(OriginClass::Builtin) => {
                    return None;
                }
                (_, Some(spec)) => declaration_digest(spec),
                (Some(table), None) => table
                    .entries
                    .iter()
                    .find(|e| e.deferred && e.name == name && e.origin == OriginClass::Builtin)?
                    .digest
                    .clone(),
                (None, None) => legacy_digest(name)?.to_owned(),
            };
            let registration = child_tools.get(name)?;
            if registration.origin != tools::ToolOrigin::Builtin {
                return None;
            }
            let spec = registration.tool.definition();
            let compatible = if name == "bash" {
                matches_prior_bash_digest(&spec, &expected)
            } else {
                let current = declaration_digest(&spec);
                current_task_declaration(name, &current)
                    && (current == expected || prior_task_declaration(name, &expected))
            };
            if !compatible {
                return None;
            }
            if direct.is_none() {
                verified.push(spec);
            }
        }
        Some(verified)
    }

    pub(crate) fn migrate(&mut self, snapshot: &tools::ToolSnapshot, allowed: bool) {
        if self.origins.is_none() {
            // Bind the original evidence before changing the request copy. Version
            // zero is in-memory only and never accepted from a sidecar.
            let old = self.clone();
            self.capture_origins(snapshot, Some(&old));
            self.origins.as_mut().expect("captured origins").version = 0;
        }
        if let Some(spec) = self.tool_specs.iter_mut().find(|s| s.name == "bash") {
            let origin = self.origins.as_ref().and_then(|o| o.direct("bash"));
            match classify_inherited_bash(spec, origin, true) {
                BashOrigin::VerifiedBuiltin => {
                    // Restricted snapshots supply only the foreground declaration.
                    if allowed
                        || snapshot.get("bash").is_none_or(|b| {
                            b.tool.definition().parameters["properties"]
                                .get("block_until_ms")
                                .is_none()
                        })
                    {
                        snapshot.migrate_verified_bash(spec);
                    }
                }
                BashOrigin::Unknown if origin == Some(OriginClass::Unknown) => {
                    tracing::warn!("unverified inherited Bash declaration, preserving original schema and disabling background use");
                }
                _ => {}
            }
        }
        for spec in &mut self.tool_specs {
            if matches!(
                spec.name.as_str(),
                "get_task_output" | "kill_task" | "interrupt_agent"
            ) && self.origins.as_ref().and_then(|o| o.direct(&spec.name))
                == Some(OriginClass::Builtin)
                && prior_task_declaration(&spec.name, &declaration_digest(spec))
            {
                if let Some(entry) = snapshot
                    .get(&spec.name)
                    .filter(|e| e.origin == tools::ToolOrigin::Builtin)
                {
                    let current = entry.tool.definition();
                    if current_task_declaration(&spec.name, &declaration_digest(&current)) {
                        *spec = current;
                    }
                }
            }
        }
        snapshot.migrate_inherited_declarations(&mut self.tool_specs);
    }

    pub(crate) fn capture_origins(
        &mut self,
        snapshot: &tools::ToolSnapshot,
        inherited: Option<&Self>,
    ) {
        let mut entries = Vec::new();
        let mut names = std::collections::BTreeSet::new();
        for (position, spec) in self.tool_specs.iter().enumerate() {
            names.insert(spec.name.as_str());
            // Compare the effective parent copy (which may have been migrated).
            // A new or changed direct declaration cannot borrow a namesake's origin.
            let origin = match inherited {
                Some(parent) if parent.tool_specs.get(position) != Some(spec) => None,
                Some(parent) => match &parent.origins {
                    Some(table) => table
                        .entries
                        .get(position)
                        .filter(|entry| !entry.deferred && entry.name == spec.name)
                        .map(|entry| entry.origin),
                    None => Some(legacy_origin(spec)),
                },
                None => snapshot
                    .get(&spec.name)
                    .filter(|entry| {
                        entry.origin != tools::ToolOrigin::Builtin
                            || entry.tool.definition() == *spec
                    })
                    .map(|entry| entry.origin.into()),
            }
            .unwrap_or(OriginClass::Unknown);
            entries.push(DeclarationOrigin {
                position,
                name: spec.name.clone(),
                origin,
                deferred: false,
                allows_block_until: spec.parameters["properties"]
                    .get("block_until_ms")
                    .is_some(),
                digest: declaration_digest(spec),
            });
        }
        if let Some(table) = inherited.and_then(|p| p.origins.as_ref()) {
            for entry in &table.entries {
                if entry.deferred && names.insert(entry.name.as_str()) {
                    entries.push(DeclarationOrigin {
                        position: entries.len(),
                        ..entry.clone()
                    });
                }
            }
        } else if let Some(parent) = inherited {
            if parent.has_bridge() {
                for name in ["bash", "get_task_output", "kill_task"] {
                    if !snapshot.tools_config().may_defer_tool_name(name)
                        || parent.tool_specs.iter().any(|s| s.name == name)
                        || names.contains(name)
                    {
                        continue;
                    }
                    entries.push(DeclarationOrigin {
                        position: entries.len(),
                        name: name.into(),
                        origin: OriginClass::Builtin,
                        deferred: true,
                        allows_block_until: name == "bash",
                        digest: legacy_digest(name).expect("pinned legacy task tool").into(),
                    });
                }
            }
        } else if snapshot.is_bridge_available() {
            for name in snapshot.hidden_deferred_names() {
                if names.contains(name.as_str()) {
                    continue;
                }
                if let Some(entry) = snapshot.get(&name) {
                    let spec = entry.tool.definition();
                    entries.push(DeclarationOrigin {
                        position: entries.len(),
                        name,
                        origin: entry.origin.into(),
                        deferred: true,
                        allows_block_until: spec.parameters["properties"]
                            .get("block_until_ms")
                            .is_some(),
                        digest: declaration_digest(&spec),
                    });
                }
            }
        }
        self.origins = Some(ForkOrigins {
            version: 1,
            session_id: String::new(),
            boundary_row: 0,
            boundary_digest: String::new(),
            entries,
            checksum: String::new(),
        });
    }

    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn refresh_test_declaration_digests(&mut self) {
        let table = self
            .origins
            .as_mut()
            .expect("fixture has declaration origins");
        for (entry, spec) in table.entries.iter_mut().zip(&self.tool_specs) {
            assert_eq!(entry.name, spec.name);
            entry.digest = declaration_digest(spec);
        }
        table.checksum = table.checksum();
    }

    pub(crate) fn valid_origins(&self, id: &str) -> bool {
        let Some(table) = &self.origins else {
            return true;
        };
        let mut names = std::collections::BTreeSet::new();
        table.version == 1
            && table.session_id == id
            && table.boundary_row >= 2
            && table.boundary_digest.len() == 64
            && table.checksum == table.checksum()
            && table.entries.len() >= self.tool_specs.len()
            && table.entries.iter().enumerate().all(|(position, e)| {
                position == e.position
                    && names.insert(&e.name)
                    && (e.origin == OriginClass::Unknown
                        || (e.origin == OriginClass::Mcp)
                            == tools::is_valid_mcp_qualified_tool_name(&e.name))
                    && match self.tool_specs.get(position) {
                        Some(spec) => {
                            !e.deferred
                                && spec.name == e.name
                                && e.allows_block_until
                                    == spec.parameters["properties"]
                                        .get("block_until_ms")
                                        .is_some()
                                && declaration_digest(spec) == e.digest
                        }
                        None => {
                            e.deferred
                                && e.digest.len() == 64
                                && e.digest.bytes().all(|b| b.is_ascii_hexdigit())
                        }
                    }
            })
    }
}

impl ChildSessionConfig {
    pub(crate) fn background_policy(&self) -> tools::BackgroundTaskPolicy {
        let allowed = self.can_background_bash
            && self.reload_spec.can_background_bash
            && super::fork::supports_background_bash(&self.effective_tool_scope)
            && super::fork::supports_background_bash(&self.reload_spec.effective_tool_scope)
            && self.fork_surface.as_ref().is_none_or(|s| {
                s.permits_background(&self.reload_spec.tools_config, &self.effective_tool_scope)
            });
        tools::BackgroundTaskPolicy {
            can_background_bash: allowed,
            auto_wake: false,
            finish_policy: tools::FinishPolicy::ChildBlock,
        }
    }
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
    pub fn to_prompt_profile(&self) -> Result<PromptProfile, String> {
        let _validated_permission = parse_permission_mode(&self.permission_mode)?;
        let base = match parse_prompt_mode(&self.prompt_mode)? {
            PromptMode::Extend => SystemPromptBase::Builtin,
            PromptMode::Full => {
                SystemPromptBase::Custom(self.custom_system_prompt.clone().unwrap_or_default())
            }
        };
        Ok(PromptProfile {
            base,
            interaction_mode: InteractionMode::Interactive,
            include_agents_md: self.agents_md,
        })
    }

    pub fn from_prompt_profile(profile: &PromptProfile) -> Self {
        let (prompt_mode, custom_system_prompt) = match &profile.base {
            SystemPromptBase::Builtin => ("extend".to_string(), None),
            SystemPromptBase::Custom(body) => ("full".to_string(), Some(body.clone())),
        };
        Self {
            name: "Tandrio".to_string(),
            description: "CLI coding assistant".to_string(),
            prompt_mode,
            custom_system_prompt,
            permission_mode: "default".to_string(),
            tools: agent::DEFAULT_MVP_PROMPT_TOOLS
                .iter()
                .map(|tool| (*tool).to_string())
                .collect(),
            agents_md: profile.include_agents_md,
            model: None,
        }
    }

    /// Update only runtime-owned prompt fields while preserving historical v1 metadata.
    pub fn sync_from_prompt_profile(&mut self, profile: &PromptProfile) {
        match &profile.base {
            SystemPromptBase::Builtin => {
                if self.prompt_mode != "extend" {
                    self.prompt_mode = "extend".to_string();
                    self.custom_system_prompt = None;
                }
            }
            SystemPromptBase::Custom(body) => {
                let keep_legacy_none = self.prompt_mode == "full"
                    && self.custom_system_prompt.is_none()
                    && body.is_empty();
                self.prompt_mode = "full".to_string();
                if !keep_legacy_none {
                    self.custom_system_prompt = Some(body.clone());
                }
            }
        }
        self.agents_md = profile.include_agents_md;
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
    pub prompt_profile: PromptProfile,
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
        "bypass_permissions" => Ok(PermissionMode::Bypass),
        other => Err(format!("unknown permission mode: {other}")),
    }
}

#[cfg(test)]
fn permission_mode_name(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Default => "default",
        PermissionMode::AcceptEdits => "accept_edits",
        PermissionMode::Auto => "auto",
        PermissionMode::Bypass => "bypass_permissions",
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
    fn bg_contract_fork_interrupt_agent_refreshes_only_verified_guidance() {
        let mut bridge = tools::ToolBridge::mvp();
        bridge.register_agents(
            crate::subagents::AgentControlSlot::new(),
            tools::WaitBounds::DEFAULT,
        );
        let snapshot = bridge.snapshot();
        let name = "interrupt_agent";
        let restricted = bridge
            .with_tool_scope(ToolScope::All.without_tool(name))
            .snapshot();
        let current = snapshot.get(name).unwrap().tool.definition();
        assert!(current_task_declaration(
            name,
            &declaration_digest(&current)
        ));
        let frozen: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        let index = frozen
            .tool_specs
            .iter()
            .position(|spec| spec.name == name)
            .unwrap();
        for baseline in [false, true] {
            let mut saved = frozen.clone();
            if baseline {
                saved.tool_specs[index].description =
                    "Cancel another agent's current turn, if any, and drop its pending queue and steer messages. \
                     Notes are kept. An agent with active commands cannot be interrupted. \
                     The agent stays loaded. Returns previous_status and dropped_followups.".into();
                saved.capture_origins(&snapshot, Some(&saved.clone()));
                saved.origins.as_mut().unwrap().bind("child", 3, "host");
                assert!(saved.valid_origins("child"));
            }
            let mut live = saved.clone();
            live.migrate(&snapshot, true);
            assert_eq!(live.tool_specs[index], current);
            assert_eq!(live.effective_system_prompt, frozen.effective_system_prompt);
            assert_ne!(saved.tool_specs[index], current);

            let mut disabled = saved.clone();
            disabled.migrate(&restricted, true);
            assert_eq!(disabled.tool_specs[index], saved.tool_specs[index]);

            let mut external = saved.clone();
            external.capture_origins(&snapshot, Some(&saved));
            let table = external.origins.as_mut().unwrap();
            table.entries[index].origin = OriginClass::SkillLoader;
            table.bind("child", 3, "host");
            assert!(external.valid_origins("child"));
            external.migrate(&snapshot, true);
            assert_eq!(external.tool_specs[index], saved.tool_specs[index]);

            let mut altered = saved;
            altered.tool_specs[index].parameters["properties"]["force"] =
                serde_json::json!({"type":"boolean"});
            let unverified = altered.tool_specs[index].clone();
            if let Some(table) = &mut altered.origins {
                table.entries[index].digest = declaration_digest(&unverified);
                table.bind("child", 3, "host");
                assert!(altered.valid_origins("child"));
            }
            altered.migrate(&snapshot, true);
            assert_eq!(altered.tool_specs[index], unverified);
        }
    }

    fn c390d0a7_tasks() -> [protocol::ToolSpec; 3] {
        serde_json::from_str(include_str!(
            "../../tests/fixtures/prompt_v1/tasks-c390d0a7.json"
        ))
        .unwrap()
    }

    fn pre_handoff_bash() -> protocol::ToolSpec {
        let [mut bash, _, _] = c390d0a7_tasks();
        bash.description = bash.description.replace(
            "Check terminal status before claiming success. Start long-lived services here by default. Service handoff is unavailable. Do not delegate service retention.",
            "Only interactive roots should start long-lived services. Subagents must run work with a definite end.",
        );
        bash
    }

    #[test]
    fn bg_contract_fork_c390d0a7_direct_and_deferred_task_declarations() {
        let child = tools::ToolBridge::mvp()
            .with_background_policy(tools::BackgroundTaskPolicy {
                can_background_bash: true,
                auto_wake: false,
                finish_policy: tools::FinishPolicy::ChildBlock,
            })
            .snapshot();
        let prior = c390d0a7_tasks();
        assert_eq!(
            prior.each_ref().map(declaration_digest),
            [
                "db531f948497d9db7d253c73de1657fbab337120a7eb31551ffff94203afe627",
                "a5a4944a9a3db67b0735b17088b53f772ba5295e7584a639c3cd75016ba3fcd0",
                "1830999e2ea58439709787f5f882089571e1749059245cabf26df1e5a8600029",
            ]
        );
        let current = prior
            .each_ref()
            .map(|spec| child.get(&spec.name).unwrap().tool.definition());
        let mut saved: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        for deferred in [false, true] {
            let parent = if deferred {
                child.with_tools_config(
                    tools::ToolsConfig::default().with_eager(["tool_search", "tool_call"]),
                )
            } else {
                child.clone()
            };
            saved.tool_specs = parent.definitions();
            saved.capture_origins(&parent, None);
            for previous in &prior {
                let entry = saved
                    .origins
                    .as_mut()
                    .unwrap()
                    .entries
                    .iter_mut()
                    .find(|entry| entry.name == previous.name)
                    .unwrap();
                assert_eq!(entry.deferred, deferred);
                entry.digest = declaration_digest(previous);
                if !deferred {
                    saved.tool_specs[entry.position] = previous.clone();
                }
            }
            saved.origins.as_mut().unwrap().bind("child", 3, "host");
            assert!(saved.valid_origins("child"));
            assert!(saved.permits_background(parent.tools_config(), parent.scope()));
            let pinned = saved.verified_deferred_tasks(&child).unwrap();
            let mut live = saved.clone();
            live.migrate(&child, true);
            if deferred {
                assert_eq!(pinned, current);
            } else {
                assert!(pinned.is_empty());
                assert!(current.iter().all(|spec| live.tool_specs.contains(spec)));
                assert!(prior.iter().all(|spec| saved.tool_specs.contains(spec)));
            }
            for previous in &prior {
                let mut external = saved.clone();
                let table = external.origins.as_mut().unwrap();
                let entry = table
                    .entries
                    .iter_mut()
                    .find(|e| e.name == previous.name)
                    .unwrap();
                entry.origin = OriginClass::SkillLoader;
                table.bind("child", 3, "host");
                assert!(external.valid_origins("child"));
                assert!(!external.permits_background(parent.tools_config(), parent.scope()));
                assert!(external.verified_deferred_tasks(&child).is_none());
                external.migrate(&child, true);
                assert!(!external
                    .tool_specs
                    .contains(&child.get(&previous.name).unwrap().tool.definition()));
            }
        }
    }

    #[test]
    fn bg_contract_restricted_posix_fork_strips_only_verified_conditions() {
        let snapshot = tools::ToolBridge::mvp().snapshot();
        let mut saved: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        saved.tool_specs = snapshot.definitions();
        saved.capture_origins(&snapshot, None);
        let i = saved
            .tool_specs
            .iter()
            .position(|s| s.name == "bash")
            .unwrap();
        let bash = &mut saved.tool_specs[i];
        bash.description = "Runs non-interactively via POSIX /bin/sh".into();
        bash.parameters["properties"]["command"]["description"] =
            "The portable POSIX shell command".into();
        bash.parameters["properties"]["detach"] = serde_json::json!({"type":"boolean"});
        bash.parameters["if"] =
            serde_json::json!({"required":["detach"],"properties":{"detach":{"const":true}}});
        bash.parameters["then"] = serde_json::json!({"required":["block_until_ms"]});
        let origin = saved.origins.as_mut().unwrap();
        origin.entries[i].digest = declaration_digest(bash);
        origin.bind("restricted", 3, "host");
        assert!(saved.valid_origins("restricted"));
        let restricted = tools::ToolBridge::mvp().with_can_background_bash(false);
        let mut copy: ForkRequestSurface =
            serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        copy.migrate(&restricted.snapshot(), false);
        // Resealing a partial POSIX lookalike cannot authenticate it.
        assert_eq!(copy.tool_specs[i], saved.tool_specs[i]);
        assert!(!copy.permits_background(snapshot.tools_config(), snapshot.scope()));
        assert!(saved.tool_specs[i].parameters.get("if").is_some());
        let mut posix = baseline_bash(true);
        posix.description = posix.description.replace(
            "Runs non-interactively via /bin/bash -c with stdin closed",
            "Runs non-interactively via POSIX /bin/sh with stdin closed (avoid bash-only syntax)",
        );
        posix.parameters["properties"]["command"]["description"] =
            "The portable POSIX shell command to run (stdin is closed; use non-interactive flags such as -y or --no-pager and avoid bash-only syntax).".into();
        posix.parameters["if"] = saved.tool_specs[i].parameters["if"].clone();
        posix.parameters["then"] = saved.tool_specs[i].parameters["then"].clone();
        let prior_digest = declaration_digest(&posix);
        let mut replacement = snapshot.get("bash").unwrap().tool.definition();
        assert!(!matches_prior_bash_digest(&replacement, &prior_digest));
        replacement.description = replacement.description.replace(
            "Runs non-interactively via /bin/bash -c with stdin closed",
            "Runs non-interactively via POSIX /bin/sh with stdin closed (avoid bash-only syntax)",
        );
        replacement.parameters["properties"]["command"] =
            posix.parameters["properties"]["command"].clone();
        assert!(matches_prior_bash_digest(&replacement, &prior_digest));
        replacement.description.push('!');
        assert!(!matches_prior_bash_digest(&replacement, &prior_digest));
        saved.tool_specs[i] = posix;
        saved.origins.as_mut().unwrap().entries[i].digest =
            declaration_digest(&saved.tool_specs[i]);
        saved
            .origins
            .as_mut()
            .unwrap()
            .bind("restricted", 3, "host");
        assert!(saved.valid_origins("restricted"));
        saved.migrate(&restricted.snapshot(), false);
        assert_eq!(
            saved.tool_specs[i],
            restricted.snapshot().get("bash").unwrap().tool.definition()
        );
        assert!(!restricted.can_background_bash());
    }

    #[test]
    fn bg_p0_tool_contract_current_and_baseline_fork_origins() {
        let snapshot = tools::ToolBridge::mvp().snapshot();
        let mut saved: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        saved.tool_specs = snapshot.definitions();
        saved.capture_origins(&snapshot, None);
        let bash = saved
            .tool_specs
            .iter()
            .position(|s| s.name == "bash")
            .unwrap();
        let current = saved.tool_specs[bash].clone();
        let before_handoff = pre_handoff_bash();
        assert_eq!(
            declaration_digest(&before_handoff),
            "74cfb2435ad5a2fae8884e562bc0cfc6859fcbcf60ae91daa585b1614b765d6e"
        );
        let mut intermediate = before_handoff.clone();
        intermediate.parameters["properties"]["detach"] =
            baseline_bash(true).parameters["properties"]["detach"].clone();
        intermediate.description = intermediate.description.replace(
            "Only interactive roots should start long-lived services. Subagents must run work with a definite end.",
            "Use detach=true with block_until_ms only for services intended to run across turns. Never detach verification work.",
        );
        for spec in [
            current.clone(),
            baseline_bash(true),
            intermediate,
            before_handoff,
        ] {
            for tamper in [false, true] {
                let mut candidate = saved.clone();
                candidate.tool_specs[bash] = spec.clone();
                if tamper {
                    candidate.tool_specs[bash].description.push('!');
                }
                let origin = candidate.origins.as_mut().unwrap();
                origin.entries[bash].digest = declaration_digest(&candidate.tool_specs[bash]);
                origin.bind("fork", 3, "host");
                let bytes = serde_json::to_vec(&candidate).unwrap();
                let mut copy: ForkRequestSurface = serde_json::from_slice(&bytes).unwrap();
                assert!(copy.valid_origins("fork"));
                assert_eq!(
                    copy.permits_background(snapshot.tools_config(), snapshot.scope()),
                    !tamper
                );
                copy.migrate(&snapshot, true);
                assert_eq!(
                    copy.tool_specs[bash],
                    if tamper {
                        candidate.tool_specs[bash].clone()
                    } else {
                        current.clone()
                    }
                );
                assert_eq!(serde_json::to_vec(&candidate).unwrap(), bytes);
            }
        }
    }

    #[test]
    fn bg_p0_external_task_ids_declaration() {
        let snapshot = tools::ToolBridge::mvp().snapshot();
        let current = snapshot.get("get_task_output").unwrap().tool.definition();
        let [_, mut prior, _] = c390d0a7_tasks();
        let old: [protocol::ToolSpec; 3] =
            serde_json::from_str(include_str!("../../../tools/src/tasks-4620d303.json")).unwrap();
        prior.parameters["properties"]["task_ids"] =
            old[1].parameters["properties"]["task_ids"].clone();
        assert_eq!(
            declaration_digest(&prior),
            "02f09b816b5cf98e70fd1351715787e798b71d9086a7a5419d8cb1b57518f263"
        );
        let description = current.parameters["properties"]["task_ids"]["description"]
            .as_str()
            .unwrap();
        assert!(description.contains("suspected_stall") && description.contains("peer_stalled"));
        assert!(current
            .description
            .contains("peer_stalled means another task in this query"));
        assert!(
            current_task_declaration(&current.name, &declaration_digest(&current)),
            "{}",
            declaration_digest(&current)
        );
        for tampered in [false, true] {
            let mut saved: ForkRequestSurface = serde_json::from_str(include_str!(
                "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
            ))
            .unwrap();
            let spec = saved
                .tool_specs
                .iter_mut()
                .find(|s| s.name == current.name)
                .unwrap();
            *spec = prior.clone();
            if tampered {
                spec.description.push('!');
            }
            saved.migrate(&snapshot, true);
            assert_eq!(saved.tool_specs.contains(&current), !tampered);
        }
    }

    #[test]
    fn bg_p0_stop_contract() {
        let snapshot = tools::ToolBridge::mvp().snapshot();
        let specs = ["bash", "get_task_output", "kill_task"]
            .map(|name| snapshot.get(name).unwrap().tool.definition());
        let old: [protocol::ToolSpec; 3] =
            serde_json::from_str(include_str!("../../../tools/src/tasks-4620d303.json")).unwrap();
        assert_eq!(
            old.each_ref().map(declaration_digest),
            [
                "da7b7bc25a570d17b142159481ccbd1ae79b15fed13b1b0e96f2bb11bac52b74",
                "a3aae748570facdf818a3b13094faef4487687321ee4e701414a0814e1253161",
                "a823d93c838df58ec17a48ce83b3c06d93972a1a50246f78af9c4a2be15f8408"
            ]
        );
        let mut saved: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        for spec in &mut saved.tool_specs {
            if let Some(previous) = old.iter().find(|s| s.name == spec.name) {
                *spec = previous.clone();
            }
        }
        let mut direct = saved.clone();
        direct.migrate(&snapshot, true);
        for current in &specs {
            assert!(direct.tool_specs.contains(current));
            let mut fake = saved.clone();
            let target = fake
                .tool_specs
                .iter_mut()
                .find(|s| s.name == current.name)
                .unwrap();
            target.description.push('!');
            fake.migrate(&snapshot, true);
            assert!(!fake.tool_specs.contains(current));
            assert!(!fake.permits_background(snapshot.tools_config(), snapshot.scope()));
        }
        saved
            .tool_specs
            .retain(|s| !matches!(s.name.as_str(), "bash" | "get_task_output" | "kill_task"));
        let deferred = snapshot.clone().with_tools_config(
            tools::ToolsConfig::default().with_eager(["tool_search", "tool_call"]),
        );
        saved.capture_origins(&deferred, Some(&saved.clone()));
        for entry in &mut saved.origins.as_mut().unwrap().entries {
            if let Some(previous) = old.iter().find(|s| s.name == entry.name && entry.deferred) {
                entry.digest = declaration_digest(previous);
            }
        }
        assert_eq!(saved.verified_deferred_tasks(&snapshot).unwrap(), specs);
        let kill_properties = specs[2].parameters["properties"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>();
        assert_eq!(kill_properties, ["task_id"]);
        assert!(!serde_json::to_string(&specs)
            .unwrap()
            .contains("progress_version"));
    }

    #[test]
    fn bg_contract_old_deferred_task_descriptions_preserve_verified_access() {
        let child = tools::ToolBridge::mvp().snapshot();
        let mut saved: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        let mut direct = saved.clone();
        direct.migrate(&child, true);
        let kill = direct
            .tool_specs
            .iter()
            .find(|spec| spec.name == "kill_task")
            .unwrap();
        assert_eq!(kill, &child.get("kill_task").unwrap().tool.definition());
        saved
            .tool_specs
            .retain(|spec| !matches!(spec.name.as_str(), "get_task_output" | "kill_task"));
        let snapshot = child.with_tools_config(
            tools::ToolsConfig::default().with_eager(["tool_search", "tool_call"]),
        );
        saved.capture_origins(&snapshot, Some(&saved.clone()));
        assert_eq!(saved.verified_deferred_tasks(&child).unwrap().len(), 2);
        for name in ["get_task_output", "kill_task"] {
            let mut changed = saved.clone();
            let entry = changed
                .origins
                .as_mut()
                .unwrap()
                .entries
                .iter_mut()
                .find(|e| e.deferred && e.name == name)
                .unwrap();
            entry.digest = definition_fingerprint("unverified");
            assert!(changed.verified_deferred_tasks(&child).is_none());
        }
    }

    fn baseline_bash(wake: bool) -> protocol::ToolSpec {
        let [mut old, _, _]: [protocol::ToolSpec; 3] =
            serde_json::from_str(include_str!("../../../tools/src/tasks-4620d303.json")).unwrap();
        if !wake {
            old.description=old.description.replace("Completion may wake an eligible idle session.","Completion will not wake this session. Before reporting in this turn, wait for ordinary tasks and check terminal status and exit code. Unresolved tasks block normal completion.");
        }
        old
    }

    #[test]
    fn bg_p1_direct_backend_mismatch_rejects_background_upgrade() {
        let host = tools::ToolBridge::mvp();
        let snapshot = host.snapshot();
        let mut surface: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        surface.tool_specs = snapshot.definitions();
        let i = surface
            .tool_specs
            .iter()
            .position(|s| s.name == "bash")
            .unwrap();
        let mut posix = pre_handoff_bash();
        posix.description = posix.description.replace(
            "Runs non-interactively via /bin/bash -c with stdin closed",
            "Runs non-interactively via POSIX /bin/sh with stdin closed (avoid bash-only syntax)",
        );
        posix.parameters["properties"]["command"]["description"] =
            "The portable POSIX shell command to run (stdin is closed; use non-interactive flags such as -y or --no-pager and avoid bash-only syntax).".into();
        assert_eq!(
            declaration_digest(&posix),
            "a1422b18aa68ad650583c25eddff98339378bbb43486b401d16801f2b69f4c3d"
        );
        surface.tool_specs[i] = posix.clone();
        surface.capture_origins(&snapshot, Some(&surface.clone()));
        surface.origins.as_mut().unwrap().bind("child", 3, "host");
        assert!(surface.valid_origins("child"));
        surface.migrate(&snapshot, true);
        assert_eq!(surface.tool_specs[i], posix);
        assert!(surface.verified_deferred_tasks(&snapshot).is_none());
    }

    #[test]
    fn bg_p1_guidance_deferred_bash_compatibility() {
        let child = tools::ToolBridge::mvp()
            .with_background_policy(tools::BackgroundTaskPolicy {
                can_background_bash: true,
                auto_wake: false,
                finish_policy: tools::FinishPolicy::ChildBlock,
            })
            .snapshot();
        let current = child.get("bash").unwrap().tool.definition();
        assert!(tools::ToolSnapshot::current_bash_declaration(
            &declaration_digest(&current)
        ));
        for prior in [
            "74cfb2435ad5a2fae8884e562bc0cfc6859fcbcf60ae91daa585b1614b765d6e",
            "062c3bc94d6ee2beccc8abcb50d267e2c2d999ea01656ab05cd9b465f72651df",
            "4e777d0a6bb6f99608a52a71b84123431ec4d1fc0e8b04630d697de633864e88",
            // c390d0a7 with the former embedding switch off and on.
            "db531f948497d9db7d253c73de1657fbab337120a7eb31551ffff94203afe627",
            "91f989644d05667d08fd0ad330a938f9b8868a07632661fb07f0b919d9765380",
        ] {
            assert!(matches_prior_bash_digest(&current, prior));
            let mut altered = current.clone();
            altered.parameters["properties"]["handoff"] = serde_json::json!({"type":"boolean"});
            assert!(!matches_prior_bash_digest(&altered, prior));
        }
        // A POSIX parent declaration cannot authenticate a native Bash tool.
        assert!(!matches_prior_bash_digest(
            &current,
            "a1422b18aa68ad650583c25eddff98339378bbb43486b401d16801f2b69f4c3d"
        ));
        assert!(!matches_prior_bash_digest(
            &current,
            "17ebbf84996bc6e0d6e123f3bf3bb09557edfb2736b9360fd103c3ed486b9733"
        ));
    }

    #[test]
    fn bg_p0_clock_prior_full_bash_declarations() {
        let child = tools::ToolBridge::mvp()
            .with_background_policy(tools::BackgroundTaskPolicy {
                can_background_bash: true,
                auto_wake: false,
                finish_policy: tools::FinishPolicy::ChildBlock,
            })
            .snapshot();
        let current = child.get("bash").unwrap().tool.definition();
        for (wake, digest) in [
            (
                true,
                "da7b7bc25a570d17b142159481ccbd1ae79b15fed13b1b0e96f2bb11bac52b74",
            ),
            (
                false,
                "9d6ed71ae012838815aaee36f9b61775f6668ad20423d1974c37046506a7a49f",
            ),
        ] {
            let mut old = baseline_bash(wake);
            assert_eq!(declaration_digest(&old), digest);
            assert_eq!(legacy_origin(&old), OriginClass::Builtin);
            assert!(matches_prior_bash_digest(&current, digest));
            old.description.push('!');
            assert_eq!(legacy_origin(&old), OriginClass::Unknown);
            assert!(!matches_prior_bash_digest(
                &current,
                &declaration_digest(&old)
            ));
        }
    }

    #[test]
    fn bg_contract_fork_origin_conditional_bash_requires_an_exact_declaration() {
        let child = tools::ToolBridge::mvp()
            .with_background_policy(tools::BackgroundTaskPolicy {
                can_background_bash: true,
                auto_wake: false,
                finish_policy: tools::FinishPolicy::ChildBlock,
            })
            .snapshot();
        let current = child.get("bash").unwrap().tool.definition();
        let fixture: ForkRequestSurface = serde_json::from_str(include_str!(
            "../../../tandrio/tests/fixtures/fork-2e2d3051.json"
        ))
        .unwrap();
        let bash = fixture
            .tool_specs
            .iter()
            .position(|s| s.name == "bash")
            .unwrap();
        let mut deferred = fixture.clone();
        deferred.tool_specs.remove(bash);
        let snapshot = child.with_tools_config(
            tools::ToolsConfig::default().with_eager(["tool_search", "tool_call"]),
        );
        let legacy = deferred.clone();
        deferred.capture_origins(&snapshot, Some(&legacy));
        assert_eq!(
            deferred.verified_deferred_tasks(&child),
            Some(vec![current.clone()])
        );

        let quiet = tools::ToolBridge::mvp()
            .with_background_policy(tools::BackgroundTaskPolicy {
                can_background_bash: true,
                auto_wake: false,
                finish_policy: tools::FinishPolicy::InteractiveRoot,
            })
            .snapshot();
        let quiet_bash = quiet.get("bash").unwrap().tool.definition();
        assert!(!quiet_bash.description.contains("Unresolved tasks block"));
        assert!(matches_prior_bash_digest(
            &current,
            &declaration_digest(&quiet_bash)
        ));
        for wake in [true, false] {
            let mut previous = baseline_bash(wake);
            previous.parameters["if"] =
                serde_json::json!({"required":["detach"],"properties":{"detach":{"const":true}}});
            previous.parameters["then"] = serde_json::json!({"required":["block_until_ms"]});
            let mut changed = previous.clone();
            changed.parameters["then"]["required"] = serde_json::json!(["command"]);
            for (spec, verified) in [(previous, true), (changed, false)] {
                let mut direct = fixture.clone();
                direct.tool_specs[bash] = spec.clone();
                let prior = direct.clone();
                direct.capture_origins(&child, Some(&prior));
                direct.origins.as_mut().unwrap().bind("nested", 3, "host");
                assert!(direct.valid_origins("nested"));
                assert_eq!(
                    direct.permits_background(child.tools_config(), child.scope()),
                    verified
                );
                let restricted = tools::ToolBridge::mvp().with_can_background_bash(false);
                let foreground = restricted.snapshot().get("bash").unwrap().tool.definition();
                let mut restricted_copy = direct.clone();
                restricted_copy.migrate(&restricted.snapshot(), false);
                assert_eq!(
                    &restricted_copy.tool_specs[bash],
                    if verified { &foreground } else { &spec }
                );
                assert!(!restricted.can_background_bash());
                direct.migrate(&child, true);
                assert_eq!(
                    &direct.tool_specs[bash],
                    if verified { &current } else { &spec }
                );
                let entry = deferred
                    .origins
                    .as_mut()
                    .unwrap()
                    .entries
                    .iter_mut()
                    .find(|e| e.deferred && e.name == "bash")
                    .unwrap();
                entry.digest = declaration_digest(&spec);
                deferred.origins.as_mut().unwrap().bind("nested", 3, "host");
                assert!(deferred.valid_origins("nested"));
                assert_eq!(
                    deferred.verified_deferred_tasks(&child),
                    verified.then(|| vec![current.clone()])
                );
            }
        }
    }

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
            ("bypass_permissions", PermissionMode::Bypass),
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

    #[test]
    fn v1_definition_wire_contract() {
        // 1. Raw JSON decoding: permission modes, prompt modes, custom historical fields,
        //    model: null, missing/null/empty/whitespace custom_system_prompt.
        for mode_str in ["default", "accept_edits", "auto", "bypass_permissions"] {
            let raw = serde_json::json!({
                "name": "Tandrio",
                "description": "CLI coding assistant",
                "prompt_mode": "extend",
                "permission_mode": mode_str,
                "tools": ["read_file", "bash"],
                "agents_md": true,
                "model": null
            });
            let parsed: PersistedAgentDefinition = serde_json::from_value(raw).unwrap();
            assert!(
                parsed.to_prompt_profile().is_ok(),
                "expected valid v1 definition for permission_mode={mode_str}"
            );
        }

        let bad_prompt = serde_json::json!({
            "name": "Tandrio",
            "description": "CLI coding assistant",
            "prompt_mode": "unknown_prompt_mode",
            "permission_mode": "default",
            "tools": ["read_file"],
            "agents_md": true,
            "model": null
        });
        let parsed_bad_prompt: PersistedAgentDefinition =
            serde_json::from_value(bad_prompt).unwrap();
        assert!(parsed_bad_prompt.to_prompt_profile().is_err());

        let bad_perm = serde_json::json!({
            "name": "Tandrio",
            "description": "CLI coding assistant",
            "prompt_mode": "extend",
            "permission_mode": "unknown_permission_mode",
            "tools": ["read_file"],
            "agents_md": true,
            "model": null
        });
        let parsed_bad_perm: PersistedAgentDefinition = serde_json::from_value(bad_perm).unwrap();
        assert!(parsed_bad_perm.to_prompt_profile().is_err());

        // Missing custom_system_prompt, null, empty, whitespace, distinct text, custom historical fields.
        let hist_missing_raw = r#"{
            "name": "legacy-custom-agent",
            "description": "Legacy custom description",
            "prompt_mode": "full",
            "permission_mode": "bypass_permissions",
            "tools": ["read_file", "custom_legacy_tool"],
            "agents_md": false,
            "model": null
        }"#;
        let hist_missing: PersistedAgentDefinition =
            serde_json::from_str(hist_missing_raw).unwrap();
        assert_eq!(hist_missing.name, "legacy-custom-agent");
        assert_eq!(hist_missing.description, "Legacy custom description");
        assert_eq!(
            hist_missing.tools,
            vec!["read_file".to_string(), "custom_legacy_tool".to_string()]
        );
        assert_eq!(hist_missing.model, None);
        assert_eq!(hist_missing.custom_system_prompt, None);
        let hist_missing_profile = hist_missing.to_prompt_profile().unwrap();
        assert_eq!(
            hist_missing_profile.base,
            SystemPromptBase::Custom(String::new())
        );
        assert_eq!(
            hist_missing_profile.interaction_mode,
            InteractionMode::Interactive
        );
        assert!(!hist_missing_profile.include_agents_md);

        let hist_null_raw = r#"{
            "name": "legacy-custom-agent",
            "description": "Legacy custom description",
            "prompt_mode": "full",
            "custom_system_prompt": null,
            "permission_mode": "auto",
            "tools": ["read_file"],
            "agents_md": true,
            "model": "legacy-model-v1"
        }"#;
        let hist_null: PersistedAgentDefinition = serde_json::from_str(hist_null_raw).unwrap();
        assert_eq!(hist_null.custom_system_prompt, None);
        assert_eq!(hist_null.model.as_deref(), Some("legacy-model-v1"));
        assert_eq!(
            hist_null.to_prompt_profile().unwrap().base,
            SystemPromptBase::Custom(String::new())
        );

        for (body, expected) in [
            ("", ""),
            ("   \n\t ", "   \n\t "),
            ("Custom body", "Custom body"),
        ] {
            let raw = serde_json::json!({
                "name": "Tandrio",
                "description": "CLI coding assistant",
                "prompt_mode": "full",
                "custom_system_prompt": body,
                "permission_mode": "accept_edits",
                "tools": ["read_file"],
                "agents_md": true,
                "model": null
            });
            let parsed: PersistedAgentDefinition = serde_json::from_value(raw).unwrap();
            let profile = parsed.to_prompt_profile().unwrap();
            assert_eq!(profile.base, SystemPromptBase::Custom(expected.to_string()));
        }

        // 2. New record creation: must write fixed v1 defaults and permission_mode = "default"
        //    even when interaction_mode differs from default.
        let expected_tools = vec![
            serde_json::json!("read_file"),
            serde_json::json!("list_dir"),
            serde_json::json!("grep"),
            serde_json::json!("write_file"),
            serde_json::json!("edit_file"),
            serde_json::json!("bash"),
            serde_json::json!("get_task_output"),
            serde_json::json!("kill_task"),
            serde_json::json!("todo_write"),
        ];
        for interaction_mode in [
            agent::InteractionMode::Interactive,
            agent::InteractionMode::Headless,
            agent::InteractionMode::Acp,
        ] {
            let parent_profile = PromptProfile::default().with_interaction_mode(interaction_mode);
            let created = PersistedAgentDefinition::from_prompt_profile(&parent_profile);
            let value = serde_json::to_value(&created).unwrap();
            let obj = value.as_object().unwrap();
            let keys: std::collections::BTreeSet<&str> = obj.keys().map(String::as_str).collect();
            let expected_keys: std::collections::BTreeSet<&str> = [
                "name",
                "description",
                "prompt_mode",
                "permission_mode",
                "tools",
                "agents_md",
                "model",
            ]
            .into_iter()
            .collect();
            assert_eq!(
                keys, expected_keys,
                "keys mismatch for {interaction_mode:?}"
            );
            assert_eq!(obj["name"], serde_json::json!("Tandrio"));
            assert_eq!(
                obj["description"],
                serde_json::json!("CLI coding assistant")
            );
            assert_eq!(obj["prompt_mode"], serde_json::json!("extend"));
            assert_eq!(
                obj["permission_mode"],
                serde_json::json!("default"),
                "new child record must write permission_mode = default"
            );
            assert_eq!(
                obj["tools"],
                serde_json::Value::Array(expected_tools.clone())
            );
            assert_eq!(obj["agents_md"], serde_json::json!(true));
            assert_eq!(obj["model"], serde_json::Value::Null);
        }

        let custom_profile = PromptProfile::default()
            .with_base(SystemPromptBase::Custom(String::new()))
            .with_agents_md(false);
        let created_custom = PersistedAgentDefinition::from_prompt_profile(&custom_profile);
        let custom_val = serde_json::to_value(&created_custom).unwrap();
        let custom_obj = custom_val.as_object().unwrap();
        assert_eq!(custom_obj["prompt_mode"], serde_json::json!("full"));
        assert_eq!(custom_obj["custom_system_prompt"], serde_json::json!(""));
        assert_eq!(custom_obj["agents_md"], serde_json::json!(false));

        // 3. Updating existing historical record (e.g. enforce_host_constraints) must preserve
        //    historical v1 fields (name, description, tools, model, permission_mode).
        let legacy_persisted: PersistedAgentDefinition =
            serde_json::from_str(hist_null_raw).unwrap();
        let legacy_profile = legacy_persisted.to_prompt_profile().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let route = RouteSnapshot {
            route_name: "openai".to_string(),
            model_id: "gpt-5".to_string(),
            endpoint: sampler::EndpointUpdate {
                base_url: "https://api.example.com/v1".to_string(),
                api_key: None,
                api_backend: ApiBackend::ChatCompletions,
                auth_scheme: AuthScheme::None,
                headers: Vec::new(),
                header_values: Default::default(),
                command_cwd: None,
                query_params: Vec::new(),
                model: "gpt-5".to_string(),
                context_window: 64_000,
                max_completion_tokens: 1024,
                context_window_overridden: false,
                max_completion_tokens_overridden: false,
                parallel_tool_calls: None,
                parallel_tool_calls_overridden: false,
                model_discovery: false,
                models_url: None,
                models_inherit_request_config: false,
                prompt_cache: Default::default(),
                prompt_cache_overrides: Default::default(),
                include_stream_options: false,
                accepts_images: false,
            },
            parallel_tool_calls: None,
            reasoning: false,
            startup_thinking: None,
            thinking_map: BTreeMap::new(),
        };
        let policy = SessionPolicy::default();
        let mut child_cfg = ChildSessionConfig {
            cwd: dir.path().to_path_buf(),
            prompt_profile: legacy_profile,
            route: route.clone(),
            routes: vec![route.clone()],
            thinking_level: None,
            policy: policy.clone(),
            mcp_servers: BTreeMap::new(),
            skills: SkillsConfig::default(),
            discovery_roots: DiscoveryRoots::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 50,
            role: default_child_role(),
            effective_tool_scope: ToolScope::All,
            can_background_bash: true,
            initial_items: None,
            fork_surface: None,
            reload_spec: PersistedChildConfig {
                version: crate::AGENT_RECORD_VERSION,
                cwd: dir.path().to_path_buf(),
                definition: legacy_persisted.clone(),
                policy: PersistedSessionPolicy::from_policy(&policy),
                skills: SkillsConfig::default(),
                discovery_roots: DiscoveryRoots::default(),
                auto_compact_threshold_percent: 85,
                max_turns: 50,
                route: PersistedRouteSettings::from_route(&route, None),
                provider: ConfigRef {
                    source: ConfigSourceRef::Ephemeral,
                    selector: "provider:openai".to_string(),
                    revision: "rev-1".to_string(),
                },
                mcp: BTreeMap::new(),
                credential_refs: Vec::new(),
                role_name: "default".to_string(),
                role_instructions: String::new(),
                effective_tool_scope: ToolScope::All,
                tools_config: tools::ToolsConfig::default(),
                can_delegate: true,
                can_background_bash: true,
                fork_turns: ForkTurns::None,
                output: None,
                fork_surface_path: None,
                wait_bounds: WaitBounds::default(),
                max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
            },
        };
        let factory = crate::subagents::factory::ChildSessionFactory::new(
            std::sync::Arc::new(tools::AtomicPermission::deny_by_default()),
            dir.path().to_path_buf(),
        )
        .with_host_interaction_mode(agent::InteractionMode::Headless);
        factory.enforce_host_constraints(&mut child_cfg);
        assert_eq!(
            child_cfg.prompt_profile.interaction_mode,
            agent::InteractionMode::Headless
        );
        assert_eq!(
            child_cfg.reload_spec.definition, legacy_persisted,
            "updating host constraints must preserve historical v1 definition fields"
        );
    }

    struct ConfigEnvGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl ConfigEnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for ConfigEnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(val) => std::env::set_var(self.key, val),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[cfg(unix)]
    fn sh_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    #[cfg(unix)]
    fn counter_cmd(count_file: &std::path::Path, body: &str) -> String {
        format!(
            "!printf 'x\\n' >> {}; {}",
            sh_quote(&count_file.to_string_lossy()),
            body
        )
    }

    #[cfg(unix)]
    fn runs(count_file: &std::path::Path) -> usize {
        match std::fs::read_to_string(count_file) {
            Ok(content) => content.lines().count(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
            Err(err) => panic!("failed to read count file {}: {err}", count_file.display()),
        }
    }

    #[test]
    fn headers_persisted_route_settings_omits_config_cache_overrides_without_running_commands() {
        let _env = ConfigEnvGuard::set("TANDRIO_HV_PERSIST_ROUTE", "dyn-env-secret");
        let dir = tempfile::tempdir().unwrap();
        let count_file = dir.path().join("count");
        #[cfg(unix)]
        let cmd = counter_cmd(&count_file, "echo cmd-secret");
        #[cfg(not(unix))]
        let cmd = "!echo cmd-secret".to_string();

        let base_route = RouteSnapshot {
            route_name: "openai".to_string(),
            model_id: "gpt-5".to_string(),
            endpoint: sampler::EndpointUpdate {
                base_url: "https://api.example.com/v1".to_string(),
                api_key: None,
                api_backend: ApiBackend::ChatCompletions,
                auth_scheme: AuthScheme::None,
                headers: vec![
                    ("X-Env".to_string(), "TANDRIO_HV_PERSIST_ROUTE".to_string()),
                    ("X-Cmd".to_string(), cmd),
                ],
                header_values: sampler::HeaderValues::Config,
                command_cwd: None,
                query_params: Vec::new(),
                model: "gpt-5".to_string(),
                context_window: 64_000,
                max_completion_tokens: 1024,
                context_window_overridden: false,
                max_completion_tokens_overridden: false,
                parallel_tool_calls: None,
                parallel_tool_calls_overridden: false,
                model_discovery: false,
                models_url: None,
                models_inherit_request_config: false,
                prompt_cache: Default::default(),
                prompt_cache_overrides: protocol::PromptCacheOverrides {
                    prompt_cache: Some(true),
                    prompt_cache_key: Some("dyn-env-secret".to_string()),
                    prompt_cache_session_header: Some("x-cache-sess".to_string()),
                    ..Default::default()
                },
                include_stream_options: false,
                accepts_images: false,
            },
            parallel_tool_calls: None,
            reasoning: false,
            startup_thinking: None,
            thinking_map: BTreeMap::new(),
        };

        let persisted = PersistedRouteSettings::from_route(&base_route, None);
        assert!(persisted.prompt_cache_overrides.is_none());
        let json = serde_json::to_string(&persisted).unwrap();
        assert!(!json.contains("prompt_cache_overrides"), "{json}");
        assert!(!json.contains("dyn-env-secret"), "{json}");
        assert!(!json.contains("x-cache-sess"), "{json}");
        #[cfg(unix)]
        assert_eq!(runs(&count_file), 0);

        // Config route without custom key/session header keeps non-secret cache overrides.
        let mut bool_only = base_route.clone();
        bool_only.endpoint.prompt_cache_overrides = protocol::PromptCacheOverrides {
            prompt_cache: Some(false),
            prompt_cache_key: None,
            prompt_cache_session_header: None,
            ..Default::default()
        };
        let bool_persisted = PersistedRouteSettings::from_route(&bool_only, None);
        assert_eq!(
            bool_persisted.prompt_cache_overrides,
            Some(bool_only.endpoint.prompt_cache_overrides)
        );
        #[cfg(unix)]
        assert_eq!(runs(&count_file), 0);

        // Literal route preserves exact redactor comparison.
        let mut literal_matching = base_route.clone();
        literal_matching.endpoint.header_values = sampler::HeaderValues::Literal;
        literal_matching.endpoint.headers = vec![("X-Lit".to_string(), "lit-secret".to_string())];
        literal_matching.endpoint.prompt_cache_overrides = protocol::PromptCacheOverrides {
            prompt_cache: Some(true),
            prompt_cache_key: Some("lit-secret".to_string()),
            ..Default::default()
        };
        assert!(PersistedRouteSettings::from_route(&literal_matching, None)
            .prompt_cache_overrides
            .is_none());

        let mut literal_safe = literal_matching;
        literal_safe
            .endpoint
            .prompt_cache_overrides
            .prompt_cache_key = Some("unrelated-key".to_string());
        assert_eq!(
            PersistedRouteSettings::from_route(&literal_safe, None).prompt_cache_overrides,
            Some(literal_safe.endpoint.prompt_cache_overrides.clone())
        );
    }
}
