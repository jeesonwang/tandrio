use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use protocol::ToolSpec;
use skills::{prepare_skill_call, InvocationSource, PreparedSkillCall, SkillCatalog};

use crate::deferred::{
    plan_surface, render_deferred_tools_reminder, DeferredToolSummary, ToolSurfacePlan, ToolsConfig,
};
use crate::dispatch::ErasedTool;
use crate::rules::{accesses_for_with_home, ToolAccess};
use crate::subagents::ToolScope;
use crate::tool::{ToolContext, ToolRunResult};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrepareError {
    #[error("invalid tool arguments: {message}")]
    InvalidArguments { message: String },
    #[error("unsupported access metadata: {message}")]
    UnsupportedAccess { message: String },
    #[error("{}", crate::implementations::load_skill::render_model_skill_error(.0))]
    Skill(#[from] skills::SkillError),
}

#[derive(Debug, Clone)]
pub enum PreparedInvocation {
    ToolArgs(serde_json::Value),
    Skill(PreparedSkillCall),
}

#[derive(Debug, Clone)]
pub struct PreparedAccess {
    pub accesses: Vec<ToolAccess>,
    pub invocation: PreparedInvocation,
}

const MAX_TOOL_NAME_LEN: usize = 64;

/// Host-assigned identity. MCP fingerprints are for in-memory grant matching only.
#[derive(Clone, PartialEq, Eq)]
pub enum ToolOrigin {
    Builtin,
    Mcp {
        server: String,
        tool: String,
        config_fingerprint: String,
    },
    SkillLoader,
}

impl fmt::Debug for ToolOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin => write!(f, "Builtin"),
            Self::SkillLoader => write!(f, "SkillLoader"),
            Self::Mcp { server, tool, .. } => f
                .debug_struct("Mcp")
                .field("server", server)
                .field("tool", tool)
                .finish_non_exhaustive(),
        }
    }
}

impl fmt::Display for ToolOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin => write!(f, "builtin"),
            Self::SkillLoader => write!(f, "skill_loader"),
            Self::Mcp { server, tool, .. } => write!(f, "{server}__{tool}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistrationAccess {
    Builtin,
    Mcp,
    Skill { catalog: Arc<SkillCatalog> },
}

#[derive(Clone)]
pub struct RegisteredTool {
    pub tool: Arc<dyn ErasedTool>,
    pub origin: ToolOrigin,
    pub access: RegistrationAccess,
}

impl fmt::Debug for RegisteredTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredTool")
            .field("id", &self.tool.id())
            .field("origin", &self.origin)
            .field("access", &self.access)
            .finish()
    }
}

impl RegisteredTool {
    pub fn prepare_access(
        &self,
        cwd: &Path,
        args: serde_json::Value,
    ) -> Result<PreparedAccess, PrepareError> {
        self.prepare_access_with_home(cwd, None, args)
    }

    pub fn prepare_access_with_home(
        &self,
        cwd: &Path,
        session_home: Option<&Path>,
        args: serde_json::Value,
    ) -> Result<PreparedAccess, PrepareError> {
        self.tool
            .validate_preflight(&args)
            .map_err(|message| PrepareError::InvalidArguments { message })?;
        if self.origin == ToolOrigin::Builtin && self.tool.id() == "spawn_agent" {
            serde_json::from_value::<crate::SpawnAgentArgs>(args.clone())
                .map_err(|e| e.to_string())
                .and_then(|request| request.validate_request())
                .map_err(|message| PrepareError::InvalidArguments { message })?;
        }
        match (&self.origin, &self.access) {
            (ToolOrigin::Mcp { server, tool, .. }, RegistrationAccess::Mcp) => Ok(PreparedAccess {
                accesses: vec![ToolAccess::Mcp {
                    server: server.clone(),
                    tool: tool.clone(),
                }],
                invocation: PreparedInvocation::ToolArgs(args),
            }),
            (ToolOrigin::Builtin, RegistrationAccess::Builtin) => Ok(PreparedAccess {
                accesses: accesses_for_with_home(cwd, session_home, self.tool.id(), &args),
                invocation: PreparedInvocation::ToolArgs(args),
            }),
            (ToolOrigin::SkillLoader, RegistrationAccess::Skill { catalog }) => {
                prepare_skill_access(catalog, session_home, args)
            }
            _ => Err(PrepareError::UnsupportedAccess {
                message: format!("origin/access mismatch for {}", self.tool.id()),
            }),
        }
    }
}

fn prepare_skill_access(
    catalog: &Arc<SkillCatalog>,
    session_home: Option<&Path>,
    args: serde_json::Value,
) -> Result<PreparedAccess, PrepareError> {
    let parsed: crate::implementations::load_skill::LoadSkillArgs = serde_json::from_value(args)
        .map_err(|err| PrepareError::InvalidArguments {
            message: err.to_string(),
        })?;
    let prepared = prepare_skill_call(
        Arc::clone(catalog),
        &parsed.name,
        &parsed.args,
        InvocationSource::Model,
    )
    .map_err(|err| {
        let enriched = crate::implementations::load_skill::enrich_model_skill_error(
            err,
            &parsed.name,
            catalog,
        );
        match enriched {
            skills::SkillError::NotFound(msg) => skills::SkillError::NotFound(
                crate::paths::scrub_home_dir_text_with_mode(&msg, session_home, true),
            ),
            other => other,
        }
    })?;
    Ok(PreparedAccess {
        accesses: vec![ToolAccess::Read(Some(prepared.path.clone()))],
        invocation: PreparedInvocation::Skill(prepared),
    })
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RegistrationError {
    #[error("duplicate tool name: {name}")]
    DuplicateName { name: String },
    #[error("invalid tool name: {name}")]
    InvalidName { name: String },
    #[error("invalid tool origin: {name}")]
    InvalidOrigin { name: String },
    #[error("stale tool catalog generation: current {current}, attempted {attempted}")]
    StaleGeneration { current: u64, attempted: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolLookupError {
    /// Tool is visible in declared surface or registered in runtime, but blocked by `ToolScope`.
    Disallowed { name: String },
    /// Tool was declared (e.g. inherited MCP/skill), allowed by `ToolScope`, but is absent after refresh.
    Unavailable { name: String },
    /// Tool is neither declared nor registered.
    Unknown { name: String },
}

impl fmt::Display for ToolLookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disallowed { name } => {
                write!(f, "tool '{name}' is not allowed in this agent session")
            }
            Self::Unavailable { name } => {
                write!(f, "tool '{name}' is currently unavailable in this session")
            }
            Self::Unknown { name } => write!(f, "unknown tool: {name}"),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ToolSnapshot {
    pub generation: u64,
    tools: BTreeMap<String, RegisteredTool>,
    scope: ToolScope,
    tools_config: ToolsConfig,
    inherited_declared_names: Option<Arc<BTreeSet<String>>>,
    // Only the three built-in task declarations can be pinned here. Preserve
    // the verified child projection across registry and review refreshes.
    pub(crate) inherited_task_specs: Arc<[ToolSpec]>,
    surface_cache: Arc<OnceLock<ToolSurfacePlan>>,
}

/// Exact standard native Bash declaration before detach was introduced.
/// The historical registry reserved unqualified names for host tools.
pub fn matches_legacy_bash(spec: &ToolSpec) -> bool {
    static LEGACY: OnceLock<ToolSpec> = OnceLock::new();
    let legacy = LEGACY.get_or_init(|| {
        serde_json::from_str(include_str!("bash-2e2d3051.json")).expect("pinned Bash declaration")
    });
    spec == legacy && is_host_tool_name(&spec.name) && !is_valid_mcp_qualified_tool_name(&spec.name)
}

impl ToolSnapshot {
    /// Caller has checked declaration provenance and the saved execution ceiling.
    pub fn migrate_verified_bash(&self, spec: &mut ToolSpec) {
        let props = &spec.parameters["properties"];
        if spec.name != "bash" || props.get("block_until_ms").is_none() {
            return;
        }
        let Some(entry) = self.get("bash").filter(|e| e.origin == ToolOrigin::Builtin) else {
            return;
        };
        let current = entry.tool.definition();
        let Some(detach) = current.parameters["properties"].get("detach") else {
            return;
        };
        if props.get("detach").is_none() {
            spec.parameters["properties"]["detach"] = detach.clone();
        } else if props.get("detach") == Some(detach)
            && spec.parameters["if"]
                == serde_json::json!({"required":["detach"],"properties":{"detach":{"const":true}}})
            && spec.parameters["then"] == serde_json::json!({"required":["block_until_ms"]})
        {
            // The previous host expressed the preflight rule in the provider schema.
            if let Some(schema) = spec.parameters.as_object_mut() {
                schema.remove("if");
                schema.remove("then");
            }
        }
    }

    pub fn tools_config(&self) -> &ToolsConfig {
        &self.tools_config
    }

    pub fn with_tools_config(&self, config: ToolsConfig) -> Self {
        Self {
            generation: self.generation,
            tools: self.tools.clone(),
            scope: self.scope.clone(),
            tools_config: config.normalized(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        }
    }

    pub fn with_inherited_declared_names(&self, names: Option<BTreeSet<String>>) -> Self {
        Self {
            generation: self.generation,
            tools: self.tools.clone(),
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: names.map(Arc::new),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        }
    }

    pub fn inherited_declared_names(&self) -> Option<&BTreeSet<String>> {
        self.inherited_declared_names.as_deref()
    }

    pub fn scope_allowed_tools(&self) -> impl Iterator<Item = (&str, &RegisteredTool)> {
        self.tools
            .iter()
            .filter(|(name, _)| self.scope.allows(name))
            .map(|(name, registered)| (name.as_str(), registered))
    }

    pub fn is_bridge_available(&self) -> bool {
        self.contains("tool_search") && self.contains("tool_call")
    }

    pub fn is_permission_deferred(&self, name: &str) -> bool {
        let Some(registered) = self.get(name) else {
            return false;
        };
        self.tools_config
            .is_permission_deferred(name, registered.tool.always_load())
    }

    pub fn project_tool_call_classifier_input(
        &self,
        args: &serde_json::Value,
    ) -> crate::tool::ClassifierProjection {
        crate::classifier_input::project_tool_call_classifier_input(self, args)
    }

    pub(crate) fn plan_surface(&self) -> &ToolSurfacePlan {
        self.surface_cache.get_or_init(|| plan_surface(self))
    }

    pub fn definitions(&self) -> Vec<ToolSpec> {
        self.plan_surface().active_specs.clone()
    }

    /// Upgrade obsolete built-in declarations in an in-memory full-history fork.
    /// Keep the inherited set and order, including declarations restricted in the
    /// child. Execution still goes through resolve_allowed and the child's scope.
    pub fn migrate_inherited_declarations(&self, specs: &mut [ToolSpec]) {
        for spec in specs {
            let props = &spec.parameters["properties"];
            let legacy = match spec.name.as_str() {
                "read_file" => ["target_file", "byte_offset", "byte_limit"]
                    .iter()
                    .any(|key| props.get(*key).is_some()),
                "list_dir" => props.get("target_directory").is_some(),
                "write_file" => props.get("path").is_some(),
                "ask_user" => props.get("question").is_some() || props.get("schema").is_some(),
                "get_task_output" => props.get("offset").is_some() || props.get("length").is_some(),
                "kill_task" => props.get("expected_progress_version").is_none(),
                "grep" => ["-B", "-A", "-C"]
                    .iter()
                    .any(|key| props.get(*key).is_some()),
                "todo_write" => props.get("merge").is_some(),
                _ => false,
            };
            if legacy {
                if let Some(entry) = self
                    .tools
                    .get(&spec.name)
                    .filter(|entry| entry.origin == ToolOrigin::Builtin)
                {
                    *spec = entry.tool.definition();
                }
            }
        }
    }

    pub fn hidden_deferred_names(&self) -> BTreeSet<String> {
        if let Some(declared) = &self.inherited_declared_names {
            return self
                .scope_allowed_tools()
                .filter(|(name, _)| {
                    !declared.contains(*name) && !matches!(*name, "tool_search" | "tool_call")
                })
                .map(|(name, _)| name.to_string())
                .collect();
        }
        self.plan_surface().hidden_deferred.clone()
    }

    /// Names of all tools callable in this session, either directly or via `tool_search` + `tool_call`.
    pub fn callable_tool_names(&self) -> BTreeSet<String> {
        if self.is_bridge_available() {
            self.scope_allowed_tools()
                .map(|(name, _)| name.to_string())
                .collect()
        } else {
            self.definitions()
                .into_iter()
                .map(|spec| spec.name)
                .collect()
        }
    }

    pub fn is_deferred_and_hidden(&self, name: &str) -> bool {
        if let Some(declared) = &self.inherited_declared_names {
            return self.scope.allows(name)
                && self.tools.contains_key(name)
                && !declared.contains(name)
                && !matches!(name, "tool_search" | "tool_call");
        }
        self.plan_surface().hidden_deferred.contains(name)
    }

    pub fn deferred_summaries(&self) -> Vec<DeferredToolSummary> {
        self.plan_surface().deferred_summaries.clone()
    }

    pub fn dropped_without_bridge(&self) -> BTreeSet<String> {
        self.plan_surface().dropped_without_bridge.clone()
    }

    pub fn render_deferred_tools_reminder(&self) -> String {
        render_deferred_tools_reminder(self)
    }

    /// A fresh tool_search review cannot authorize a different inherited tool.
    /// Bash also depends on both management tools retaining their declarations.
    pub(crate) fn matches_inherited_tasks(&self, name: &str) -> bool {
        !matches!(name, "bash" | "get_task_output" | "kill_task")
            || self.inherited_task_specs.iter().all(|spec| {
                self.tools.get(&spec.name).is_some_and(|registered| {
                    registered.origin == ToolOrigin::Builtin
                        && registered.tool.definition() == *spec
                })
            })
    }

    pub fn get(&self, name: &str) -> Option<RegisteredTool> {
        if !self.scope.allows(name) || !self.matches_inherited_tasks(name) {
            return None;
        }
        self.tools.get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.scope.allows(name) && self.tools.contains_key(name)
    }

    pub fn is_registered_anywhere(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn is_declared_anywhere(&self, name: &str) -> bool {
        self.inherited_declared_names
            .as_ref()
            .is_some_and(|declared| declared.contains(name))
    }

    pub fn registered_or_declared_names(&self) -> BTreeSet<String> {
        let mut names: BTreeSet<String> = self.tools.keys().cloned().collect();
        if let Some(declared) = &self.inherited_declared_names {
            names.extend(declared.iter().cloned());
        }
        names
    }

    pub fn resolve_allowed(&self, name: &str) -> Result<RegisteredTool, ToolLookupError> {
        let is_registered = self.tools.contains_key(name);
        let is_declared = self.is_declared_anywhere(name);
        if !self.scope.allows(name) {
            if self.inherited_declared_names.is_some() && (is_registered || is_declared) {
                return Err(ToolLookupError::Disallowed {
                    name: name.to_string(),
                });
            }
            return Err(ToolLookupError::Unknown {
                name: name.to_string(),
            });
        }
        if !self.matches_inherited_tasks(name) {
            return Err(ToolLookupError::Disallowed { name: name.into() });
        }
        match self.tools.get(name) {
            Some(registered) => Ok(registered.clone()),
            None if is_declared => Err(ToolLookupError::Unavailable {
                name: name.to_string(),
            }),
            None => Err(ToolLookupError::Unknown {
                name: name.to_string(),
            }),
        }
    }

    /// Suggest only tools declared for direct use. A fork inherits its parent's
    /// declarations, which can differ from a freshly planned tool surface.
    pub fn format_lookup_error(&self, error: &ToolLookupError) -> String {
        use crate::name_match::{whole_name_match, NameMatch, MAX_NAME_BYTES};

        let mut message = error.to_string();
        let ToolLookupError::Unknown { name } = error else {
            return message;
        };
        let visible: Vec<&str> = match self.inherited_declared_names() {
            Some(names) => names
                .iter()
                .map(String::as_str)
                .filter(|n| self.contains(n))
                .collect(),
            None => self
                .plan_surface()
                .active_specs
                .iter()
                .map(|spec| spec.name.as_str())
                .collect(),
        };
        if !name.is_empty() && name.len() <= MAX_NAME_BYTES {
            let query = name.to_ascii_lowercase();
            let mut matches: Vec<_> = visible
                .iter()
                .copied()
                .filter(|candidate| candidate.len() <= MAX_NAME_BYTES)
                .filter_map(|candidate| {
                    let score = whole_name_match(&query, &candidate.to_ascii_lowercase());
                    (score.0 != NameMatch::Distant).then_some((score, candidate))
                })
                .collect();
            matches.sort_unstable();
            let suggestions: Vec<_> = matches.into_iter().take(3).map(|(_, name)| name).collect();
            if !suggestions.is_empty() {
                message.push_str(&format!(". Did you mean: {}?", suggestions.join(", ")));
            }
        }
        if self.is_bridge_available() && visible.contains(&"tool_search") {
            if !message.ends_with('?') {
                message.push('.');
            }
            message.push_str(" Other tools can be discovered with tool_search.");
        }
        message
    }

    pub(crate) fn has_registered(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn scope(&self) -> &ToolScope {
        &self.scope
    }

    pub(crate) fn with_scope(&self, scope: ToolScope) -> Self {
        Self {
            generation: self.generation,
            tools: self.tools.clone(),
            scope,
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        }
    }

    pub async fn call(
        &self,
        ctx: ToolContext,
        name: &str,
        args: serde_json::Value,
    ) -> ToolRunResult {
        let registered = match self.resolve_allowed(name) {
            Ok(registered) => registered,
            Err(err) => {
                let message = self.format_lookup_error(&err);
                return ToolRunResult::new(false, message.clone(), message);
            }
        };
        let tool = Arc::clone(&registered.tool);
        tool.call(ctx, args).await
    }

    pub(crate) fn insert_host(
        &self,
        registered: RegisteredTool,
    ) -> Result<Self, RegistrationError> {
        if matches!(registered.origin, ToolOrigin::Mcp { .. }) {
            return Err(RegistrationError::InvalidOrigin {
                name: registered.tool.id().to_string(),
            });
        }
        let name = validate_registered(&registered)?;
        if self.tools.contains_key(&name) {
            return Err(RegistrationError::DuplicateName { name });
        }
        let mut tools = self.tools.clone();
        tools.insert(name, registered);
        Ok(Self {
            generation: self.generation,
            tools,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        })
    }

    pub(crate) fn replace_host(
        &self,
        registered: RegisteredTool,
    ) -> Result<Self, RegistrationError> {
        if matches!(registered.origin, ToolOrigin::Mcp { .. }) {
            return Err(RegistrationError::InvalidOrigin {
                name: registered.tool.id().to_string(),
            });
        }
        let name = validate_registered(&registered)?;
        let mut tools = self.tools.clone();
        tools.insert(name, registered);
        Ok(Self {
            generation: self.generation,
            tools,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        })
    }

    pub(crate) fn remove_host(&self, name: &str) -> Self {
        let mut tools = self.tools.clone();
        tools.remove(name);
        Self {
            generation: self.generation,
            tools,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        }
    }

    pub(crate) fn replace_mcp(
        &self,
        generation: u64,
        tools: Vec<RegisteredTool>,
    ) -> Result<Self, RegistrationError> {
        if generation <= self.generation {
            return Err(RegistrationError::StaleGeneration {
                current: self.generation,
                attempted: generation,
            });
        }

        let mut preserved = BTreeMap::new();
        for (name, registered) in &self.tools {
            if !matches!(registered.origin, ToolOrigin::Mcp { .. }) {
                preserved.insert(name.clone(), registered.clone());
            }
        }

        let mut incoming = BTreeMap::new();
        for registered in tools {
            let name = registered.tool.id().to_string();
            if incoming.contains_key(&name) || preserved.contains_key(&name) {
                return Err(RegistrationError::DuplicateName { name });
            }
            if !matches!(registered.origin, ToolOrigin::Mcp { .. }) {
                return Err(RegistrationError::InvalidOrigin { name });
            }
            validate_registered(&registered)?;
            incoming.insert(name, registered);
        }

        preserved.append(&mut incoming);
        Ok(Self {
            generation,
            tools: preserved,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        })
    }

    pub(crate) fn replace_skill_loader(
        &self,
        registered: RegisteredTool,
    ) -> Result<Self, RegistrationError> {
        if !matches!(registered.origin, ToolOrigin::SkillLoader) {
            return Err(RegistrationError::InvalidOrigin {
                name: registered.tool.id().to_string(),
            });
        }
        let name = validate_registered(&registered)?;
        let mut tools = self.tools.clone();
        tools.insert(name, registered);
        Ok(Self {
            generation: self.generation,
            tools,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        })
    }

    pub(crate) fn clear_skill_loader(&self) -> Self {
        let mut tools = self.tools.clone();
        if tools
            .get("load_skill")
            .is_some_and(|registered| matches!(registered.origin, ToolOrigin::SkillLoader))
        {
            tools.remove("load_skill");
        }
        Self {
            generation: self.generation,
            tools,
            scope: self.scope.clone(),
            tools_config: self.tools_config.clone(),
            inherited_declared_names: self.inherited_declared_names.clone(),
            inherited_task_specs: self.inherited_task_specs.clone(),
            surface_cache: Arc::new(OnceLock::new()),
        }
    }
}

fn is_name_segment(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_host_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_LEN
        && !name.contains("__")
        && is_name_segment(name)
}

fn split_qualified_name(name: &str) -> Option<(&str, &str)> {
    if name.len() > MAX_TOOL_NAME_LEN {
        return None;
    }
    let (server, tool) = name.split_once("__")?;
    if !is_name_segment(server) || !is_name_segment(tool) || tool.contains("__") {
        return None;
    }
    Some((server, tool))
}

/// Validates `<server>__<tool>` naming constraints (non-empty segments, `[A-Za-z0-9_-]`, max 64 bytes).
pub fn is_valid_mcp_qualified_tool_name(name: &str) -> bool {
    split_qualified_name(name).is_some()
}

fn validate_registered(registered: &RegisteredTool) -> Result<String, RegistrationError> {
    let name = registered.tool.id().to_string();
    if registered.tool.definition().name != name {
        return Err(RegistrationError::InvalidName { name });
    }
    match (&registered.origin, &registered.access) {
        (ToolOrigin::Builtin, RegistrationAccess::Builtin) => {
            if !is_host_tool_name(&name) {
                return Err(RegistrationError::InvalidName { name });
            }
            Ok(name)
        }
        (ToolOrigin::SkillLoader, RegistrationAccess::Skill { .. }) => {
            if !is_host_tool_name(&name) {
                return Err(RegistrationError::InvalidName { name });
            }
            Ok(name)
        }
        (ToolOrigin::Mcp { server, tool, .. }, RegistrationAccess::Mcp) => {
            let Some((name_server, name_tool)) = split_qualified_name(&name) else {
                return Err(RegistrationError::InvalidName { name });
            };
            if name_server != server.as_str() || name_tool != tool.as_str() {
                return Err(RegistrationError::InvalidOrigin { name });
            }
            Ok(name)
        }
        _ => Err(RegistrationError::InvalidOrigin { name }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Stub(&'static str);

    #[async_trait::async_trait]
    impl ErasedTool for Stub {
        fn id(&self) -> &str {
            self.0
        }

        fn definition(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.to_string(),
                description: "stub".into(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }

        async fn call(&self, _: ToolContext, args: serde_json::Value) -> ToolRunResult {
            ToolRunResult::new(true, args.to_string(), "stub")
        }
    }

    fn host(name: &'static str, origin: ToolOrigin) -> RegisteredTool {
        let access = match origin {
            ToolOrigin::SkillLoader => RegistrationAccess::Skill {
                catalog: Arc::new(SkillCatalog::default()),
            },
            _ => RegistrationAccess::Builtin,
        };
        RegisteredTool {
            tool: Arc::new(Stub(name)),
            origin,
            access,
        }
    }

    fn mcp(qualified: &'static str, server: &str, tool: &str) -> RegisteredTool {
        RegisteredTool {
            tool: Arc::new(Stub(qualified)),
            origin: ToolOrigin::Mcp {
                server: server.to_string(),
                tool: tool.to_string(),
                config_fingerprint: "fp".into(),
            },
            access: RegistrationAccess::Mcp,
        }
    }

    #[test]
    fn replace_mcp_keeps_builtin_and_skill_loader() {
        let snap = ToolSnapshot::default()
            .insert_host(host("read_file", ToolOrigin::Builtin))
            .unwrap()
            .insert_host(host("load_skill", ToolOrigin::SkillLoader))
            .unwrap();
        let next = snap
            .replace_mcp(1, vec![mcp("a__echo", "a", "echo")])
            .unwrap();
        assert!(next.get("read_file").is_some());
        assert!(next.get("load_skill").is_some());
        assert!(next.get("a__echo").is_some());

        let cleared = next.replace_mcp(2, vec![]).unwrap();
        assert!(cleared.get("read_file").is_some());
        assert!(cleared.get("load_skill").is_some());
        assert!(cleared.get("a__echo").is_none());
        assert_eq!(cleared.generation, 2);
    }

    #[test]
    fn clear_skill_loader_removes_only_the_loader() {
        let snap = ToolSnapshot::default()
            .insert_host(host("read_file", ToolOrigin::Builtin))
            .unwrap()
            .insert_host(host("load_skill", ToolOrigin::SkillLoader))
            .unwrap();
        let cleared = snap.clear_skill_loader();
        assert!(cleared.get("read_file").is_some());
        assert!(cleared.get("load_skill").is_none());
        assert_eq!(cleared.generation, snap.generation);
    }

    #[test]
    fn origin_must_match_qualified_name() {
        let err = ToolSnapshot::default()
            .replace_mcp(1, vec![mcp("a__echo", "b", "echo")])
            .unwrap_err();
        assert_eq!(
            err,
            RegistrationError::InvalidOrigin {
                name: "a__echo".into(),
            }
        );
    }

    #[test]
    fn invalid_qualified_name_is_rejected() {
        let err = ToolSnapshot::default()
            .replace_mcp(1, vec![mcp("not-qualified", "not-qualified", "x")])
            .unwrap_err();
        assert_eq!(
            err,
            RegistrationError::InvalidName {
                name: "not-qualified".into(),
            }
        );
    }
}
